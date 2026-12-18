//! Merging a record's attachments (`spec/merge-rules.md` section 5.7, `spec/storage.md`
//! section 15.2, step 4 of section 9.3).
//!
//! Each attachment id merges as a field does: its current versions are the puts and removals
//! of that id in the record's current life that no other one saw. Equal versions (the same
//! media type, size and hash, or two removals) count as one; the record shows the latest. Under
//! `keepBoth`, versions that are not all equal are an open conflict, with a base: the latest of
//! the versions every current version saw, when it is a put. Attachments have no defaults,
//! custom rules or migrations, so the base is always one write's value or none.

use std::collections::BTreeMap;
use std::rc::Rc;

use crate::attachment::{AttachmentManifest, same_change};
use crate::merge::record_log::{LogWrite, RecordLog};
use crate::storage::derived::{AttachmentRow, attachment_role};

/// The rows of `cairn_attachments` for a record that exists, given the writes of its current
/// life in write order, and whether any attachment id has an open conflict.
pub(super) fn merge(
    log: &RecordLog,
    writes: &[Rc<LogWrite>],
    life: &[usize],
) -> (Vec<AttachmentRow>, bool) {
    // Each id's writes, in write order, found in one pass over the life: a record with many
    // attachments merges in time near its number of attachment changes, not ids times writes.
    let mut by_id: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for &w in life {
        for id in writes[w].attachments.keys() {
            by_id.entry(id.as_str()).or_default().push(w);
        }
    }
    let mut rows = Vec::new();
    let mut conflict = false;
    for (id, candidates) in by_id {
        let one = Id {
            log,
            writes,
            name: id,
        };
        conflict |= one.merge(&candidates, &mut rows);
    }
    rows.sort();
    (rows, conflict)
}

/// One attachment id of the record being merged.
struct Id<'a> {
    log: &'a RecordLog,
    writes: &'a [Rc<LogWrite>],
    name: &'a str,
}

impl Id<'_> {
    /// The put of write `w`; `None` for a removal.
    fn value(&self, w: usize) -> Option<&AttachmentManifest> {
        self.writes[w]
            .attachments
            .get(self.name)
            .and_then(|a| a.value.as_deref())
    }

    /// Whether two writes' changes are equal (`spec/merge-rules.md` section 10).
    fn equal(&self, a: usize, b: usize) -> bool {
        same_change(self.value(a), self.value(b))
    }

    /// The current versions among `candidates`, in write order.
    fn current(&self, candidates: &[usize]) -> Vec<usize> {
        self.log.unseen(candidates)
    }

    /// Adds the id's rows, given the life's writes with a change to it in write order; returns
    /// whether it has an open conflict.
    fn merge(&self, candidates: &[usize], rows: &mut Vec<AttachmentRow>) -> bool {
        let current = self.current(candidates);
        let Some(&latest) = current.last() else {
            return false;
        };
        let row = |role: i64, w: usize| AttachmentRow {
            id: self.name.to_owned(),
            role,
            dev: self.writes[w].dev,
            number: self.writes[w].number,
        };
        let all_equal = current.iter().all(|&v| self.equal(v, latest));
        if !all_equal && self.keep_both(&current) {
            // An open conflict: every current version, removals included, and the base when it
            // is a put.
            rows.extend(current.iter().map(|&v| row(attachment_role::VERSION, v)));
            if let Some(base) = self.base(candidates, &current) {
                rows.push(row(attachment_role::BASE, base));
            }
            return true;
        }
        // The latest version shows. When it is a put, every current version equal to it keeps
        // its content in use, so a read can fall back on it.
        if self.value(latest).is_some() {
            rows.extend(
                current
                    .iter()
                    .filter(|&&v| self.equal(v, latest))
                    .map(|&v| row(attachment_role::VERSION, v)),
            );
        }
        false
    }

    /// Whether the current versions merge by `keepBoth` (`spec/data-model.md` section 9.2):
    /// if any was made under it. Otherwise all were made under `lastWins`, the only other rule
    /// attachments have, and the newest schema version's rule is `lastWins` too.
    fn keep_both(&self, current: &[usize]) -> bool {
        current.iter().any(|&v| {
            self.writes[v]
                .attachments
                .get(self.name)
                .is_none_or(|a| a.rule != "lastWins")
        })
    }

    /// The base of a conflict (`spec/merge-rules.md` section 6.2): the value shown when only
    /// the writes every current version saw count. Either rule shows the latest current
    /// version, so the base is that write when it is a put.
    fn base(&self, candidates: &[usize], current: &[usize]) -> Option<usize> {
        let below: Vec<usize> = candidates
            .iter()
            .copied()
            .filter(|&w| current.iter().all(|&v| self.log.saw(v, w)))
            .collect();
        let latest = *self.current(&below).last()?;
        self.value(latest).is_some().then_some(latest)
    }
}
