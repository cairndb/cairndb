//! How a record stands after some of its writes, kept so that one more write is added without
//! merging them all again.
//!
//! Translating a write reads the record as an older version shows it from the write's past
//! (`spec/migrations.md` section 4). Along a run of writes each past is the one before plus a
//! write or two, so merging each from its first write would take the square of the run.
//! [`Standing::with`] adds a write in time that does not depend on how many came before, for
//! the writes that long runs are made of; for any other it gives `None`, and the whole set is
//! merged ([`crate::merge::record::standing`]).

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::rc::Rc;

use crate::merge::record_log::{LogWrite, Prefix, RecordLog};
use crate::schema::chain::FieldId;
use crate::storage::{kind, op};

/// `onDelete` as the log stores it (`spec/storage.md` section 5.2).
pub(super) const ON_DELETE_KEEP_BOTH: i64 = 1;
pub(super) const ON_DELETE_DELETE_WINS: i64 = 3;

/// What the choice of the delete rule needs of some competing writes (`spec/storage.md`
/// section 9.3, step 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Competing {
    /// Whether any of them records `keepBoth`.
    keep_both: bool,
    /// The latest in write order of those of the newest schema version.
    newest: usize,
}

impl Competing {
    /// Of `writes`, or `None` if there is none.
    pub fn of(log: &RecordLog, writes: impl IntoIterator<Item = usize>) -> Option<Self> {
        (writes.into_iter())
            .map(|w| Self::one(log, w))
            .reduce(|found, one| found.and(log, one))
    }

    fn one(log: &RecordLog, w: usize) -> Self {
        Self {
            keep_both: log.writes[w].on_delete == ON_DELETE_KEEP_BOTH,
            newest: w,
        }
    }

    /// Of the writes of both.
    fn and(self, log: &RecordLog, other: Self) -> Self {
        let (a, b) = (&log.writes[self.newest], &log.writes[other.newest]);
        let newer = (b.schema.cmp(&a.schema)).then_with(|| b.order(a));
        Self {
            keep_both: self.keep_both || other.keep_both,
            newest: if newer.is_gt() {
                other.newest
            } else {
                self.newest
            },
        }
    }

    /// The delete rule that applies once the open deletes `open` compete too.
    pub fn rule_with(self, log: &RecordLog, open: &[usize]) -> i64 {
        let all = (open.iter()).fold(self, |found, &d| found.and(log, Self::one(log, d)));
        if all.keep_both {
            ON_DELETE_KEEP_BOTH
        } else {
            log.writes[all.newest].on_delete
        }
    }
}

/// The edits of a record at one version, for the choice of the delete rule: those of a
/// device between two of its writes, however many, in a few looks.
///
/// Of each device's writes, by number, in blocks of 1, 2, 4 and so on: what the choice needs
/// of the edits among them. A set of writes only ever reads those it counts, whose shapes are
/// worked out, so blocks are added as they are asked for.
#[derive(Default)]
pub(crate) struct Edits(HashMap<i64, Vec<Vec<Option<Competing>>>>);

impl Edits {
    /// Of the edits of device `dev` at the places `range` among its writes.
    fn of(
        &mut self,
        log: &RecordLog,
        shapes: &[Rc<LogWrite>],
        dev: i64,
        range: Range<usize>,
    ) -> Option<Competing> {
        let join = |a: Option<Competing>, b: Option<Competing>| match (a, b) {
            (Some(a), Some(b)) => Some(a.and(log, b)),
            (a, b) => a.or(b),
        };
        let levels = self.0.entry(dev).or_insert_with(|| vec![Vec::new()]);
        while levels[0].len() < range.end {
            let w = log.of_device(dev, levels[0].len())?;
            let edit = !kind::is_delete(shapes[w].kind);
            levels[0].push(edit.then(|| Competing::one(log, w)));
            let mut level = 0;
            while levels[level].len().is_multiple_of(2) {
                let last = levels[level].len() - 1;
                let both = join(levels[level][last - 1], levels[level][last]);
                level += 1;
                if levels.len() == level {
                    levels.push(Vec::new());
                }
                levels[level].push(both);
            }
        }
        let (mut from, mut to, mut level) = (range.start, range.end, 0);
        let mut found = None;
        while from < to {
            if from % 2 == 1 {
                found = join(found, levels[level][from]);
                from += 1;
            }
            if to % 2 == 1 {
                to -= 1;
                found = join(found, levels[level][to]);
            }
            (from, to, level) = (from / 2, to / 2, level + 1);
        }
        found
    }
}

/// How a record stands after a set of its writes, each in its shape at one schema version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Standing {
    /// The set.
    pub counted: Prefix,
    /// The writes some write of the set saw.
    pub seen: Prefix,
    /// The writes some insert of the set saw: the rest are the current life.
    pub ended: Prefix,
    /// Whether the current life has an insert.
    pub begun: bool,
    /// The open deletes, in write order.
    pub open: Vec<usize>,
    /// The current versions of each field asked for that has one, in write order, before
    /// migration steps' versions are collapsed.
    pub current: BTreeMap<FieldId, Vec<usize>>,
}

impl Standing {
    /// Of no writes.
    pub fn empty() -> Self {
        Self {
            counted: Prefix::default(),
            seen: Prefix::default(),
            ended: Prefix::default(),
            begun: false,
            open: Vec::new(),
            current: BTreeMap::new(),
        }
    }

    /// Whether the record exists (`spec/merge-rules.md` section 8.1). `shapes` are the writes in
    /// the shapes this was made from, and `edits` is kept for them.
    pub fn exists(&self, log: &RecordLog, shapes: &[Rc<LogWrite>], edits: &mut Edits) -> bool {
        if !self.begun || self.open.is_empty() {
            return self.begun;
        }
        // The edits of the current life that some open delete did not see: of each device, those
        // after the last one all of them saw.
        let seen = log.seen_by_all(&self.counted, &self.open);
        let unseen = (self.counted.last().iter())
            .filter_map(|&(dev, up_to)| {
                let after = seen.up_to(dev).max(self.ended.up_to(dev));
                edits.of(log, shapes, dev, log.between(dev, after, up_to))
            })
            .reduce(|found, more| found.and(log, more));
        unseen.is_some_and(|edits| edits.rule_with(log, &self.open) != ON_DELETE_DELETE_WINS)
    }

    /// Whether the record's current life has an open migration delete (`spec/migrations.md`
    /// section 4.2). `shapes` are the writes in the shapes this was made from.
    pub fn open_migration_delete(&self, shapes: &[Rc<LogWrite>]) -> bool {
        self.begun && self.open.iter().any(|&d| shapes[d].kind != kind::DELETE)
    }

    /// This set with write `w`; `fields` are those whose current versions are kept. `None` if
    /// that takes a merge of the whole set: for a write that one of the set saw, and for an
    /// insert, as stored or by a migration, that did not see all of the set.
    pub fn with(
        &self,
        log: &RecordLog,
        shapes: &[Rc<LogWrite>],
        fields: &[FieldId],
        w: usize,
    ) -> Option<Self> {
        let write = &shapes[w];
        if self.seen.holds(write) {
            return None;
        }
        let past = log.past(w);
        let edits_only = |k: i64| matches!(k, kind::UPDATE | kind::RESOLVE);
        let mut next = self.clone();
        next.counted.add(write);
        next.seen.raise(&past);
        if kind::is_insert(write.kind) {
            if past != self.counted {
                return None;
            }
            next.ended.raise(&past);
            next.begun = true;
            next.current.clear();
        }
        // What it closes of the deletes it saw (`spec/storage.md` section 9.3).
        let closes_users = kind::is_insert(write.kind) || !edits_only(write.stored_kind);
        let closes_migrations = !edits_only(write.kind);
        next.open.retain(|&d| {
            let closes = if shapes[d].kind == kind::DELETE {
                closes_users
            } else {
                closes_migrations
            };
            !(closes && log.saw(w, d))
        });
        if kind::is_delete(write.kind) {
            let place = next.open.partition_point(|&d| d < w);
            next.open.insert(place, w);
        }
        for field in fields {
            if write.changes.get(field).is_some_and(|c| c.op == op::SET) {
                let current = next.current.entry(*field).or_default();
                current.retain(|&v| !log.saw(w, v));
                let place = current.partition_point(|&v| v < w);
                current.insert(place, w);
            }
        }
        Some(next)
    }
}
