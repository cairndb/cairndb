//! A record's writes in their shapes at each schema version (`spec/migrations.md` section 4),
//! and the record computed from them with the derived rows of `spec/storage.md` section 13.
//!
//! A write's shape at the version it was made under, and at older versions, is the write as
//! stored. At a newer version *k* it is its shape at *k* − 1, translated by version *k*'s steps
//! for its collection. Translating needs the record as version *k* − 1 shows it from the
//! write's past, with and without the write (its **old states**), and as version *k* shows it
//! from the past (its **new state**). Shapes are memoised for one computation of a record, and
//! so are the states used last at each version ([`States`]) and the computed versions of groups
//! ([`Collapsed`]), both keyed by the version vector of the writes they count.
//!
//! That vector names the set exactly, whatever the clocks say. Every set a state counts is a
//! write's past, that past with the write, or a group of writes with all they saw. A write saw
//! every earlier write of its own device, and of each other device all up to one number
//! (`spec/storage.md` section 5.4). So such a set holds, of each device, every write of the
//! record up to the last one it holds.
//!
//! Write order does not put every write after those it saw: that holds only for devices whose
//! clocks follow what they receive, and nothing checks it on receipt. The order this device took
//! the writes in does, since a transaction is taken in only once all it saw is held. So shapes are
//! computed in that order ([`Shaper::in_taken_order`]): a state then only needs shapes already
//! worked out at its version, and the recursion is only as deep as the number of versions, also
//! when a state is computed again, since shapes are kept. (That a write also saw what the writes
//! it saw had seen is likewise not checked on receipt: where it did not, the recursion can go
//! deeper, with the same result.)
//!
//! Held shapes are kept at the last version with steps only. A write that arrives late is
//! translated from its stored form through each version with steps, which reads its past at
//! each version below: about one merge per earlier write and version, once per write taken in.
//!
//! Shapes the database holds in `cairn_migrated` are reused ([`Reuse`]): a translation changes
//! only when a function's result changes for it (section 13).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::rc::Rc;

use rusqlite::types::Value as SqlValue;
use rusqlite::{OptionalExtension, params};

use crate::database::{Database, View};
use crate::encoding::typed::{FieldValue, column_to_value};
use crate::error::{Error, ErrorKind, Result};
use crate::merge::WriteId;
use crate::merge::record::{self, Collapse, Input};
use crate::merge::record_log::{LogChange, LogWrite, RecordLog};
use crate::migrate::steps::Step;
use crate::migrate::{MigrationFailure, run};
use crate::schema::chain::{CollectionId, FieldId};
use crate::schema::{CollectionDef, FieldDef};
use crate::storage::derived::{Derived, FailureRow, MigratedChange, MigratedRow};
use crate::storage::{kind, op};
use crate::value::Value;

/// CBOR `null`.
const NULL: [u8; 1] = [0xf6];

fn corrupt(what: &str) -> Error {
    Error::new(ErrorKind::Storage, format!("the change log holds {what}"))
}

/// The field a step reads at `path` in the version before.
pub(crate) fn input_def<'a>(collection: &'a CollectionDef, path: &str) -> Option<&'a FieldDef> {
    collection.fields.get(path)
}

impl Database {
    /// A collection, by id, as schema version `version` has it; `None` if that version does not
    /// have it.
    pub(crate) fn view_at(&self, version: u32, collection: CollectionId) -> Option<View<'_>> {
        if version == 0 || version > self.chain.newest() {
            return None;
        }
        let ids = self.chain.version_ids(version);
        let (name, _) = ids.collections.iter().find(|(_, id)| **id == collection)?;
        let (name, def) = self.chain.schema(version).collections.get_key_value(name)?;
        Some(View {
            id: collection,
            name,
            def,
            ids: &ids.fields[&collection],
        })
    }

    /// Version `version`'s steps for a collection.
    pub(crate) fn steps_at(&self, version: u32, collection: CollectionId) -> &[Step] {
        self.view_at(version, collection)
            .map_or(&[], |view| view.def.migrate.as_slice())
    }

    /// The last version up to `version` with steps for a collection, or 0: the `shape` a
    /// translated write is kept under (`spec/storage.md` section 13).
    pub(crate) fn last_steps(&self, version: u32, collection: CollectionId) -> u32 {
        (2..=version.min(self.chain.newest()))
            .rev()
            .find(|&v| !self.steps_at(v, collection).is_empty())
            .unwrap_or(0)
    }
}

/// The record as one version shows it from some of its writes.
struct State {
    exists: bool,
    /// Each value field's column.
    columns: BTreeMap<FieldId, SqlValue>,
    /// The fields with an open conflict.
    conflicts: BTreeSet<FieldId>,
    /// Whether a migration delete is open.
    open_migration_delete: bool,
}

/// A write's shape kept in `cairn_migrated`.
struct Held {
    shape: u32,
    kind: i64,
    outputs: BTreeMap<FieldId, LogChange>,
    /// Its failures: version and step.
    failures: Vec<(u32, u32)>,
}

/// The writes a state counts, as the last write of each device (`dev`, number): their version
/// vector.
type Counted = Vec<(i64, i64)>;

/// The states used last at each version, the latest last. Each holds the record's every value,
/// so keeping one for each write would cost a long run of small writes to a large record its
/// size times the length of the run.
///
/// A write's state is needed again by the next write of its device, and by the groups of
/// current versions a later state collapses ([`Collapse`]). So the last few serve a run, also
/// one of several devices at once; a state needed again later is computed again.
#[derive(Default)]
struct States(BTreeMap<u32, VecDeque<(Counted, Rc<State>)>>);

impl States {
    /// The most states kept for each version.
    const KEPT: usize = 8;

    fn get(&mut self, version: u32, counted: &Counted) -> Option<Rc<State>> {
        let kept = self.0.get_mut(&version)?;
        let place = kept.iter().rposition(|(of, _)| of == counted)?;
        let found = kept.remove(place)?;
        let state = Rc::clone(&found.1);
        kept.push_back(found);
        Some(state)
    }

    fn keep(&mut self, version: u32, counted: Counted, state: Rc<State>) {
        let kept = self.0.entry(version).or_default();
        if kept.len() == Self::KEPT {
            kept.pop_front();
        }
        kept.push_back((counted, state));
    }

    /// How many are kept, of all versions.
    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.values().map(VecDeque::len).sum()
    }
}

/// A group of writes one step collapses, by what the result depends on: the step (version and
/// place), its output, and the writes counted.
type GroupKey = ((u32, u32), FieldId, Counted);

/// What [`Collapse::collapse`] gave for a group: its computed value, or `None` if it stays.
#[derive(Clone)]
struct Given(Option<Vec<u8>>);

/// What [`Collapse::collapse`] gave for each group, up to a bound of bytes.
///
/// Each merge asks again for every group of the record, one for each output with concurrent
/// changes, so more groups than [`States::KEPT`] would compute every one of their states again
/// for each write, and that again for each further version. A result is one output's value, much
/// smaller than a state, so many more of them fit.
///
/// The entries are in two halves: when the newer one is full, the older one is dropped. One used
/// again moves to the newer half.
#[derive(Default)]
struct Collapsed {
    newer: HashMap<GroupKey, Given>,
    older: HashMap<GroupKey, Given>,
    /// The size of `newer`.
    bytes: usize,
}

impl Collapsed {
    /// The most bytes one half keeps, unless a single entry is larger.
    const HALF: usize = 8 << 20;

    fn get(&mut self, key: &GroupKey) -> Option<Given> {
        if let Some(value) = self.newer.get(key) {
            return Some(value.clone());
        }
        let (key, value) = self.older.remove_entry(key)?;
        self.keep(key, value.clone());
        Some(value)
    }

    fn keep(&mut self, key: GroupKey, value: Given) {
        let bytes = size_of::<GroupKey>()
            + key.2.len() * size_of::<(i64, i64)>()
            + value.0.as_ref().map_or(0, Vec::len);
        if self.bytes + bytes > Self::HALF {
            self.older = std::mem::take(&mut self.newer);
            self.bytes = 0;
        }
        self.bytes += bytes;
        self.newer.insert(key, value);
    }
}

/// Which of the shapes the database holds a computation reuses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reuse {
    /// Every one that is in use.
    All,
    /// Those of writes whose translations did not fail and did not see a write whose
    /// translation failed: a retry gives results only where a failure was, or where a failure
    /// fed the input (`spec/migrations.md` section 4.4).
    Succeeded,
    /// None: every write is translated again.
    None,
}

/// What the translations of a database took, for tests.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Translating {
    /// How many states were computed.
    pub states: u64,
    /// The most states one computation kept at once.
    pub most_kept: usize,
    /// How many translations are under way inside one another.
    depth: usize,
    /// The most that were.
    pub deepest: usize,
}

/// One record's writes, translated as needed.
struct Shaper<'a> {
    db: &'a Database,
    collection: CollectionId,
    key: &'a str,
    log: &'a RecordLog,
    raw: Vec<Rc<LogWrite>>,
    /// Shapes the database holds, by write; empty for a fresh computation.
    held: HashMap<usize, Held>,
    shapes: RefCell<HashMap<(usize, u32), Rc<LogWrite>>>,
    states: RefCell<States>,
    collapsed: RefCell<Collapsed>,
    /// Failed steps: by write, version and step, what went wrong.
    failures: RefCell<BTreeMap<(usize, u32, u32), String>>,
}

impl Shaper<'_> {
    /// A write's shape at `version`.
    fn shape(&self, w: usize, version: u32) -> Result<Rc<LogWrite>> {
        if version <= self.raw[w].schema {
            return Ok(Rc::clone(&self.raw[w]));
        }
        if let Some(shape) = self.shapes.borrow().get(&(w, version)) {
            return Ok(Rc::clone(shape));
        }
        #[cfg(test)]
        {
            let mut counts = self.db.translating.get();
            counts.depth += 1;
            counts.deepest = counts.deepest.max(counts.depth);
            self.db.translating.set(counts);
        }
        let shape = self.translate(w, version);
        #[cfg(test)]
        {
            let mut counts = self.db.translating.get();
            counts.depth -= 1;
            self.db.translating.set(counts);
        }
        let shape = Rc::new(shape?);
        self.shapes
            .borrow_mut()
            .insert((w, version), Rc::clone(&shape));
        Ok(shape)
    }

    /// The writes `w` saw, in write order.
    fn past(&self, w: usize) -> Vec<usize> {
        (0..self.raw.len())
            .filter(|&x| self.log.saw(w, x))
            .collect()
    }

    /// `writes` in the order this device took them in: each after every write it saw.
    fn in_taken_order(&self, writes: &[usize]) -> Vec<usize> {
        let mut writes = writes.to_vec();
        writes.sort_unstable_by_key(|&x| (self.raw[x].txn, self.raw[x].number));
        writes
    }

    /// The version vector of `writes`, a set a state counts.
    fn counted(&self, writes: &[usize]) -> Counted {
        let mut last: BTreeMap<i64, i64> = BTreeMap::new();
        for &x in writes {
            let write = &self.raw[x];
            let number = last.entry(write.dev).or_insert(write.number);
            *number = (*number).max(write.number);
        }
        debug_assert!(
            self.raw.len() > 64
                || (0..self.raw.len()).all(|x| {
                    let write = &self.raw[x];
                    writes.contains(&x) == last.get(&write.dev).is_some_and(|&n| write.number <= n)
                }),
            "a version vector that does not name its set of writes"
        );
        last.into_iter().collect()
    }

    /// A shape the database holds, as it stands at `version`.
    fn shape_held(&self, w: usize, held: &Held, view: &View<'_>) -> LogWrite {
        let mut out = (*self.raw[w]).clone();
        out.kind = held.kind;
        let known: BTreeSet<FieldId> = view.ids.values().copied().collect();
        out.changes.retain(|f, _| known.contains(f));
        for (field, change) in &held.outputs {
            if known.contains(field) {
                out.changes.insert(*field, change.clone());
            }
        }
        let mut failures = self.failures.borrow_mut();
        for &(v, step) in &held.failures {
            failures.entry((w, v, step)).or_default();
        }
        out
    }

    /// Translates write `w` from its shape at `version` − 1 (`spec/migrations.md` section 4).
    fn translate(&self, w: usize, version: u32) -> Result<LogWrite> {
        let db = self.db;
        let (Some(view), Some(before)) = (
            db.view_at(version, self.collection),
            db.view_at(version - 1, self.collection),
        ) else {
            return Ok((*self.shape(w, version - 1)?).clone());
        };
        let last = db.last_steps(version, self.collection);
        if let Some(held) = self.held.get(&w)
            && held.shape == last
            && last > self.raw[w].schema
        {
            return Ok(self.shape_held(w, held, &view));
        }
        let previous = self.shape(w, version - 1)?;
        // 1. Kept changes: those to fields this version still has.
        let mut out = (*previous).clone();
        let known: BTreeSet<FieldId> = view.ids.values().copied().collect();
        out.changes.retain(|f, _| known.contains(f));
        let steps = &view.def.migrate;
        // 2. Not translated: a delete, or a write after which the old state shows no record.
        if steps.is_empty() || kind::is_delete(previous.kind) {
            return Ok(out);
        }
        let past = self.past(w);
        let mut with_w = past.clone();
        with_w.push(w);
        with_w.sort_unstable();
        let after = self.state(&with_w, version - 1)?;
        if !after.exists {
            return Ok(out);
        }
        let prior = self.state(&past, version - 1)?;
        let appears = !prior.exists;
        // The migration deleted the record before w: a migration delete is open in the new
        // state before it.
        let deleted = prior.exists
            && steps.iter().any(Step::is_delete)
            && self.state(&past, version)?.open_migration_delete;
        let input = self.input(&after, &before);
        let mut write_kind = previous.kind;
        for (place, step) in steps.iter().enumerate() {
            let place = u32::try_from(place).map_err(|_| corrupt("a step list beyond 32 bits"))?;
            let changed = step.from.iter().any(|p| {
                before
                    .ids
                    .get(p)
                    .is_some_and(|f| previous.changes.contains_key(f))
            });
            if !(appears || changed || (step.is_delete() && deleted)) {
                continue;
            }
            let result = self.run(step, version, place, &input, &before, &view);
            match result {
                Ok(Outcome::Delete(true)) => {
                    write_kind = if previous.kind == kind::INSERT {
                        kind::MIGRATION_INSERT_DELETE
                    } else {
                        kind::MIGRATION_DELETE
                    };
                }
                Ok(Outcome::Delete(false)) => {
                    if deleted {
                        write_kind = kind::MIGRATION_KEEP;
                    }
                }
                Ok(Outcome::Values(values)) => {
                    for (path, value) in values {
                        let field = view.ids[&path];
                        let rule = view.def.fields[&path]
                            .rule
                            .as_ref()
                            .map(crate::schema::Rule::name);
                        out.changes.insert(
                            field,
                            LogChange {
                                op: op::SET,
                                rule,
                                value: value.map_or_else(|| NULL.to_vec(), |v| v.to_cbor()),
                                made: version,
                                step: Some((version, place)),
                            },
                        );
                    }
                }
                Err(message) => {
                    // A failed value step gives no change; a failed delete step counts as
                    // returning false (section 4.4).
                    if step.is_delete() && deleted {
                        write_kind = kind::MIGRATION_KEEP;
                    }
                    self.failures
                        .borrow_mut()
                        .insert((w, version, place), message);
                }
            }
        }
        out.kind = write_kind;
        Ok(out)
    }

    /// The input of a step: each field of the version before that has a value in `state`, by
    /// path, with the primary key.
    fn input(&self, state: &State, before: &View<'_>) -> BTreeMap<String, Value> {
        let mut input = BTreeMap::new();
        input.insert(
            before.def.primary_key.clone(),
            Value::String(self.key.to_owned()),
        );
        for (path, field, def) in before.value_fields() {
            if let Some(value) = state
                .columns
                .get(&field)
                .and_then(|c| column_to_value(c, def))
            {
                input.insert(path.clone(), value);
            }
        }
        input
    }

    /// Runs one step of `version` on the whole input; the step sees only its `from` fields.
    fn run(
        &self,
        step: &Step,
        version: u32,
        place: u32,
        input: &BTreeMap<String, Value>,
        before: &View<'_>,
        view: &View<'_>,
    ) -> std::result::Result<Outcome, String> {
        if let Some(why) = self
            .db
            .migrations
            .bad_steps
            .get(&(version, view.name.to_owned(), place))
        {
            return Err(format!("the step's examples do not match: {why}"));
        }
        let input: BTreeMap<String, Value> = step
            .from
            .iter()
            .filter_map(|p| Some((p.clone(), input.get(p)?.clone())))
            .collect();
        let functions = &self.db.migrations.functions;
        if step.is_delete() {
            let inputs: BTreeMap<String, &FieldDef> = step
                .from
                .iter()
                .filter_map(|p| Some((p.clone(), input_def(before.def, p)?)))
                .collect();
            return run::delete_step(step, &input, &inputs, functions).map(Outcome::Delete);
        }
        let outputs: BTreeMap<String, &FieldDef> = step
            .outputs()
            .into_iter()
            .map(|p| (p.to_owned(), &view.def.fields[p]))
            .collect();
        run::value_step(step, &input, &outputs, functions).map(Outcome::Values)
    }

    /// The record as `version` shows it from `writes` (in write order), each in its shape at
    /// `version`.
    fn state(&self, writes: &[usize], version: u32) -> Result<Rc<State>> {
        let counted = self.counted(writes);
        if let Some(state) = self.states.borrow_mut().get(version, &counted) {
            return Ok(state);
        }
        let state = Rc::new(self.merge_state(writes, version)?);
        let mut states = self.states.borrow_mut();
        states.keep(version, counted, Rc::clone(&state));
        #[cfg(test)]
        {
            let mut counts = self.db.translating.get();
            counts.states += 1;
            counts.most_kept = counts.most_kept.max(states.len());
            self.db.translating.set(counts);
        }
        Ok(state)
    }

    fn merge_state(&self, writes: &[usize], version: u32) -> Result<State> {
        let Some(view) = self.db.view_at(version, self.collection) else {
            return Ok(State {
                exists: false,
                columns: BTreeMap::new(),
                conflicts: BTreeSet::new(),
                open_migration_delete: false,
            });
        };
        let mut shapes = self.raw.clone();
        for x in self.in_taken_order(writes) {
            shapes[x] = self.shape(x, version)?;
        }
        let merged = record::merge(&Input {
            db: self.db,
            view: &view,
            version,
            key: self.key,
            log: self.log,
            writes: &shapes,
            subset: writes,
            collapse: Some(self),
            report: false,
        })?;
        Ok(State {
            exists: merged.derived.row.is_some(),
            conflicts: merged.derived.conflicts.iter().map(|c| c.field).collect(),
            columns: merged.derived.row.unwrap_or_default(),
            open_migration_delete: merged.open_migration_delete,
        })
    }
}

/// A step's result.
enum Outcome {
    Values(BTreeMap<String, Option<FieldValue>>),
    Delete(bool),
}

impl Collapse for Shaper<'_> {
    fn collapse(
        &self,
        group: &[usize],
        field: FieldId,
        step: (u32, u32),
    ) -> Result<Option<Vec<u8>>> {
        let writes: Vec<usize> = (0..self.raw.len())
            .filter(|&x| group.contains(&x) || group.iter().any(|&g| self.log.saw(g, x)))
            .collect();
        let key = (step, field, self.counted(&writes));
        if let Some(Given(value)) = self.collapsed.borrow_mut().get(&key) {
            return Ok(value);
        }
        let value = self.collapse_state(&writes, field, step)?;
        self.collapsed.borrow_mut().keep(key, Given(value.clone()));
        Ok(value)
    }
}

impl Shaper<'_> {
    /// One step run on the old state of `writes`, a group and every write it saw
    /// (`spec/migrations.md` section 4.5): its output `field`.
    fn collapse_state(
        &self,
        writes: &[usize],
        field: FieldId,
        (version, place): (u32, u32),
    ) -> Result<Option<Vec<u8>>> {
        let (Some(view), Some(before)) = (
            self.db.view_at(version, self.collection),
            self.db.view_at(version - 1, self.collection),
        ) else {
            return Ok(None);
        };
        let Some(step) = view.def.migrate.get(place as usize) else {
            return Ok(None);
        };
        let state = self.state(writes, version - 1)?;
        let conflicted = step.from.iter().any(|p| {
            before
                .ids
                .get(p)
                .is_some_and(|f| state.conflicts.contains(f))
        });
        if !state.exists || conflicted {
            return Ok(None);
        }
        let input = self.input(&state, &before);
        let Ok(Outcome::Values(values)) = self.run(step, version, place, &input, &before, &view)
        else {
            return Ok(None);
        };
        let path = view
            .ids
            .iter()
            .find_map(|(p, &id)| (id == field).then_some(p));
        Ok(path.and_then(|p| values.get(p)).map(|value| {
            value
                .as_ref()
                .map_or_else(|| NULL.to_vec(), FieldValue::to_cbor)
        }))
    }
}

/// The shapes the database holds for a record's writes at shape `shape` or below, by write.
fn load_held(
    db: &Database,
    log: &RecordLog,
    collection: CollectionId,
    key: &str,
    up_to: u32,
) -> Result<HashMap<usize, Held>> {
    let index: HashMap<(i64, i64), usize> = log
        .writes
        .iter()
        .enumerate()
        .map(|(i, w)| ((w.dev, w.number), i))
        .collect();
    let (migrated, changes, failures) = held_rows(db, collection, key, up_to)?;
    let mut out: HashMap<usize, Held> = HashMap::new();
    for (dev, number, shape, write_kind) in migrated {
        if let Some(&w) = index.get(&(dev, number)) {
            out.insert(
                w,
                Held {
                    shape,
                    kind: write_kind,
                    outputs: BTreeMap::new(),
                    failures: Vec::new(),
                },
            );
        }
    }
    for (dev, number, shape, field, rule, value, made, step) in changes {
        if let Some(held) = index
            .get(&(dev, number))
            .and_then(|w| out.get_mut(w))
            .filter(|h| h.shape == shape)
        {
            held.outputs.insert(
                field,
                LogChange {
                    op: op::SET,
                    rule: Some(rule),
                    value,
                    made,
                    step: Some((made, step)),
                },
            );
        }
    }
    for (dev, number, shape, version, step) in failures {
        if let Some(held) = index
            .get(&(dev, number))
            .and_then(|w| out.get_mut(w))
            .filter(|h| h.shape == shape)
        {
            held.failures.push((version, step));
        }
    }
    Ok(out)
}

/// Computes one record at its database's version: see [`compute_at`].
pub(crate) fn compute(db: &Database, view: &View<'_>, key: &str, reuse: Reuse) -> Result<Derived> {
    compute_at(db, view, key, db.version, reuse, true)
}

/// Computes one record from its writes as schema version `version` (whose collection `view`
/// is) shows it, each write in its shape at `version`, with the record's rows of
/// `cairn_migrated`, `cairn_migrated_changes` and `cairn_migration_failures` under the last
/// version with steps, reusing the shapes the database holds as `reuse` says. With `report`,
/// custom rule failures are reported.
pub(crate) fn compute_at(
    db: &Database,
    view: &View<'_>,
    key: &str,
    version: u32,
    reuse: Reuse,
    report: bool,
) -> Result<Derived> {
    let log = RecordLog::load(&db.conn, view.id, key)?;
    let raw: Vec<Rc<LogWrite>> = log.writes.iter().cloned().map(Rc::new).collect();
    let all: Vec<usize> = (0..raw.len()).collect();
    let last = db.last_steps(version, view.id);
    if last == 0 || raw.iter().all(|w| w.schema >= last) {
        // Nothing to translate: every write is used as stored.
        let merged = record::merge(&Input {
            db,
            view,
            version,
            key,
            log: &log,
            writes: &raw,
            subset: &all,
            collapse: None,
            report,
        })?;
        return Ok(merged.derived);
    }
    let mut held = if reuse == Reuse::None {
        HashMap::new()
    } else {
        load_held(db, &log, view.id, key, version)?
    };
    if reuse == Reuse::Succeeded {
        let failed: Vec<usize> = held
            .iter()
            .filter(|(_, h)| !h.failures.is_empty())
            .map(|(&w, _)| w)
            .collect();
        held.retain(|&w, _| !failed.iter().any(|&f| f == w || log.saw(w, f)));
    }
    let shaper = Shaper {
        db,
        collection: view.id,
        key,
        log: &log,
        raw: raw.clone(),
        held,
        shapes: RefCell::new(HashMap::new()),
        states: RefCell::default(),
        collapsed: RefCell::default(),
        failures: RefCell::new(BTreeMap::new()),
    };
    let mut translated = raw.clone();
    for w in shaper.in_taken_order(&all) {
        translated[w] = shaper.shape(w, version)?;
    }
    let merged = record::merge(&Input {
        db,
        view,
        version,
        key,
        log: &log,
        writes: &translated,
        subset: &all,
        collapse: Some(&shaper),
        report,
    })?;
    let mut derived = merged.derived;
    for (w, shape) in translated.iter().enumerate() {
        let write = &raw[w];
        if write.schema >= last {
            continue;
        }
        derived
            .migrated
            .push((write.dev, write.number, last, shape.kind));
        for (&field, change) in &shape.changes {
            if let (Some((made, step)), Some(rule)) = (change.step, &change.rule) {
                derived.migrated_changes.push((
                    write.dev,
                    write.number,
                    last,
                    field,
                    rule.clone(),
                    change.value.clone(),
                    made,
                    step,
                ));
            }
        }
    }
    for ((w, failed, step), message) in shaper.failures.into_inner() {
        let write = &raw[w];
        derived
            .failures
            .push((write.dev, write.number, last, failed, step));
        derived
            .failure_messages
            .insert((write.dev, write.number, failed, step), message);
    }
    derived.migrated.sort_unstable();
    derived.migrated_changes.sort();
    derived.failures.sort_unstable();
    Ok(derived)
}

/// The op 1 value a write sets a field to in its shape at the database's version: a step's
/// output if its shape has one, otherwise its stored change (`spec/storage.md` section 13).
pub(crate) fn change_bytes(
    db: &Database,
    dev: i64,
    number: i64,
    field: FieldId,
) -> Result<Option<Vec<u8>>> {
    let migrated: Option<Vec<u8>> = db
        .conn
        .prepare_cached(
            "SELECT value FROM cairn_migrated_changes
             WHERE dev = ?1 AND number = ?2 AND field = ?3 AND shape <= ?4
             ORDER BY shape DESC LIMIT 1",
        )?
        .query_row(params![dev, number, field, db.version], |r| r.get(0))
        .optional()?;
    if migrated.is_some() {
        return Ok(migrated);
    }
    Ok(db
        .conn
        .prepare_cached(
            "SELECT value FROM cairn_changes WHERE dev = ?1 AND number = ?2 AND field = ?3 AND op = 1",
        )?
        .query_row(params![dev, number, field], |r| r.get(0))
        .optional()?)
}

/// Puts a record's writes in their shapes at the database's version, as the database holds
/// them: for history (`spec/migrations.md` section 6).
pub(crate) fn apply_held_shapes(
    db: &Database,
    log: &mut RecordLog,
    collection: CollectionId,
    key: &str,
) -> Result<()> {
    let held = load_held(db, log, collection, key, db.version)?;
    for (w, held) in held {
        let write = &mut log.writes[w];
        write.kind = held.kind;
        for (field, change) in held.outputs {
            write.changes.insert(field, change);
        }
    }
    Ok(())
}

type HeldRows = (Vec<MigratedRow>, Vec<MigratedChange>, Vec<FailureRow>);

/// The rows of `cairn_migrated`, `cairn_migrated_changes` and `cairn_migration_failures` a
/// record's writes have under shapes up to `up_to`, sorted.
pub(crate) fn held_rows(
    db: &Database,
    collection: CollectionId,
    key: &str,
    up_to: u32,
) -> Result<HeldRows> {
    let migrated = db
        .conn
        .prepare_cached(
            "SELECT m.dev, m.number, m.shape, m.kind FROM cairn_migrated m
             JOIN cairn_writes w ON w.dev = m.dev AND w.number = m.number
             WHERE w.collection = ?1 AND w.key = ?2 AND m.shape <= ?3
             ORDER BY m.dev, m.number, m.shape",
        )?
        .query_map(params![collection, key, up_to], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<Vec<MigratedRow>>>()?;
    let mut changes = db
        .conn
        .prepare_cached(
            "SELECT m.dev, m.number, m.shape, m.field, r.name, m.value, m.made, m.step
             FROM cairn_migrated_changes m
             JOIN cairn_writes w ON w.dev = m.dev AND w.number = m.number
             JOIN cairn_rules r ON r.rule = m.rule
             WHERE w.collection = ?1 AND w.key = ?2 AND m.shape <= ?3",
        )?
        .query_map(params![collection, key, up_to], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<MigratedChange>>>()?;
    changes.sort();
    let failures = db
        .conn
        .prepare_cached(
            "SELECT f.dev, f.number, f.shape, f.version, f.step FROM cairn_migration_failures f
             JOIN cairn_writes w ON w.dev = f.dev AND w.number = f.number
             WHERE w.collection = ?1 AND w.key = ?2 AND f.shape <= ?3
             ORDER BY f.dev, f.number, f.shape, f.version, f.step",
        )?
        .query_map(params![collection, key, up_to], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<rusqlite::Result<Vec<FailureRow>>>()?;
    Ok((migrated, changes, failures))
}

/// Which of a record's rows a computation replaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rows {
    /// The rows in use (shapes up to the database's version). The failures not among those of
    /// shapes up to `reported` are new, and reported.
    InUse { reported: u32 },
    /// The pending rows of a move to this version, which reads ignore: rows in use stay until
    /// the move's last transaction (`spec/storage.md` section 10). Nothing is reported yet.
    Pending(u32),
}

/// Writes a record's rows of `cairn_migrated`, `cairn_migrated_changes` and
/// `cairn_migration_failures` in use, replacing those it holds, and reports the failures that
/// are new.
pub(crate) fn write_rows(
    db: &Database,
    view: &View<'_>,
    key: &str,
    derived: &Derived,
) -> Result<()> {
    let reported = db.migrations.reported_up_to.get().unwrap_or(db.version);
    replace_rows(db, view, key, derived, Rows::InUse { reported })
}

/// A step's place in its collection's `migrate` list as the app wrote it, from its place in
/// resolved order, which the database stores (`spec/migrations.md` sections 4.4 and 4.5).
/// The app knows its steps by the place as written.
pub(crate) fn written_step(
    db: &Database,
    version: u32,
    collection: CollectionId,
    step: u32,
) -> Result<u32> {
    db.view_at(version, collection)
        .and_then(|v| v.def.migrate.get(step as usize).map(|s| s.written))
        .and_then(|w| u32::try_from(w).ok())
        .ok_or_else(|| {
            Error::new(
                ErrorKind::Storage,
                format!("a migration failure at a step version {version} does not have"),
            )
        })
}

/// Writes a record's rows as `rows` says.
pub(crate) fn replace_rows(
    db: &Database,
    view: &View<'_>,
    key: &str,
    derived: &Derived,
    rows: Rows,
) -> Result<()> {
    // A failure is known by its write, version and step: its shape changes with each move.
    let known: BTreeSet<(i64, i64, u32, u32)> = match rows {
        Rows::InUse { reported } => held_rows(db, view.id, key, reported)?
            .2
            .into_iter()
            .map(|(dev, number, _, version, step)| (dev, number, version, step))
            .collect(),
        Rows::Pending(_) => BTreeSet::new(),
    };
    let (condition, shape) = match rows {
        Rows::InUse { .. } => ("shape <= ?3", db.version),
        Rows::Pending(version) => ("shape = ?3", version),
    };
    // Most databases never translate a write. Their three tables stay empty, and the deletes,
    // which make SQLite build a temporary list of the record's writes, are skipped.
    let any_rows: bool = db
        .conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM cairn_migrated)
                 OR EXISTS (SELECT 1 FROM cairn_migrated_changes)
                 OR EXISTS (SELECT 1 FROM cairn_migration_failures)",
        )?
        .query_row([], |r| r.get(0))?;
    let tables: &[&str] = if any_rows {
        &[
            "cairn_migrated",
            "cairn_migrated_changes",
            "cairn_migration_failures",
        ]
    } else {
        &[]
    };
    for table in tables {
        db.conn
            .prepare_cached(&format!(
                "DELETE FROM {table} WHERE {condition} AND (dev, number) IN
                 (SELECT dev, number FROM cairn_writes WHERE collection = ?1 AND key = ?2)"
            ))?
            .execute(params![view.id, key, shape])?;
    }
    let mut insert = db.conn.prepare_cached(
        "INSERT INTO cairn_migrated (dev, number, shape, kind) VALUES (?1, ?2, ?3, ?4)",
    )?;
    for (dev, number, shape, write_kind) in &derived.migrated {
        insert.execute(params![dev, number, shape, write_kind])?;
    }
    for (dev, number, shape, field, rule, value, made, step) in &derived.migrated_changes {
        let rule = db.rule_number_by_name(rule)?;
        db.conn
            .prepare_cached(
                "INSERT INTO cairn_migrated_changes (dev, number, shape, field, rule, value, made, step)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?
            .execute(params![dev, number, shape, field, rule, value, made, step])?;
    }
    let mut insert = db.conn.prepare_cached(
        "INSERT INTO cairn_migration_failures (dev, number, shape, version, step)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for row in &derived.failures {
        let (dev, number, shape, version, step) = *row;
        insert.execute(params![dev, number, shape, version, step])?;
        if matches!(rows, Rows::Pending(_)) || known.contains(&(dev, number, version, step)) {
            continue;
        }
        let device: Vec<u8> =
            db.conn
                .query_row("SELECT id FROM cairn_devices WHERE dev = ?1", [dev], |r| {
                    r.get(0)
                })?;
        let written = written_step(db, version, view.id, step)?;
        db.report_migration_failure(MigrationFailure {
            version,
            collection: view.name.to_owned(),
            key: key.to_owned(),
            step: written,
            write: WriteId {
                device: device
                    .try_into()
                    .map_err(|_| corrupt("a device id that is not 16 bytes"))?,
                number: u64::try_from(number).unwrap_or(0),
            },
            message: derived
                .failure_messages
                .get(&(dev, number, version, step))
                .cloned()
                .unwrap_or_default(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use super::{Collapsed, Given, States};
    use crate::encoding::cbor::Encoder;
    use crate::storage::{kind, op};
    use crate::{Database, Entry, Location, Schema, TestPlatform, Value};

    /// Version 1, and version 2 with a step that copies the small field.
    fn schemas() -> [Schema; 2] {
        [
            r#"{"version": 1, "collections": {"notes": {"primaryKey": "id", "fields": {
                "id": {"type": "string"}, "small": {"type": "string"},
                "large": {"type": "string"}}}}}"#,
            r#"{"version": 2, "collections": {"notes": {"primaryKey": "id", "fields": {
                "id": {"type": "string"}, "small": {"type": "string"},
                "large": {"type": "string"}, "copied": {"type": "string"}},
                "migrate": [{"from": ["small"], "set": {"copied": {"copy": "small"}}}]}}}"#,
        ]
        .map(|text| Schema::parse(text).unwrap())
    }

    fn open(device: u8, schemas: &[Schema]) -> Database {
        let platform = TestPlatform::new(1_000, u64::from(device)).with_device_byte(device);
        Database::open(
            Location::Memory,
            "test",
            schemas,
            Box::new(Arc::new(platform)),
        )
        .unwrap()
    }

    fn small(value: &str) -> BTreeMap<String, Value> {
        BTreeMap::from([("small".to_owned(), Value::from(value))])
    }

    /// B, at version 2, takes in a run of A's small updates of a record with a large field, made
    /// at version 1 and concurrent with B's own update. Gives how many states B computed, and
    /// the most it held at once.
    fn migrated_run(run: usize) -> (u64, usize) {
        let schemas = schemas();
        let mut a = open(b'A', &schemas[..1]);
        let mut b = open(b'B', &schemas);
        let mut k = small("first");
        k.insert("id".to_owned(), Value::from("k"));
        k.insert("large".to_owned(), Value::from("x".repeat(10_000)));
        a.insert("notes", &k).unwrap();
        b.apply(&a.entries_since(&BTreeMap::new()).unwrap())
            .unwrap();
        b.update("notes", "k", &small("b")).unwrap();
        for i in 0..run {
            a.update("notes", "k", &small(&format!("a{i}"))).unwrap();
        }
        let entries = a.entries_since(&b.version_vector().unwrap()).unwrap();
        b.translating.take();
        assert_eq!(b.apply(&entries).unwrap().applied, run);
        let counts = b.translating.get();
        b.check_derived_tables().unwrap();
        let k = b.get("notes", "k").unwrap().unwrap();
        assert!(k.in_conflict);
        assert_eq!(k.values["large"], Value::from("x".repeat(10_000)));
        assert_eq!(k.values["copied"], k.values["small"]);
        (counts.states, counts.most_kept)
    }

    #[test]
    fn a_long_run_of_migrated_writes_keeps_few_states() {
        let (computed, peak) = migrated_run(60);
        assert!(peak <= 2 * States::KEPT, "{peak} states at once");
        assert!(computed <= 2 * 60 + 10, "{computed} states computed");
        let (twice, peak) = migrated_run(120);
        assert!(peak <= 2 * States::KEPT, "{peak} states at once");
        assert!(
            twice <= 2 * computed + 10,
            "{computed} states computed, then {twice}"
        );
    }

    /// An update or insert as a device's log would give it, made by hand so that its clock
    /// reading need not follow what it saw: transaction `number` of `device`, one write, setting
    /// one field of record `k`.
    struct Made {
        device: u8,
        number: i64,
        /// The one other device it saw, and up to which write.
        saw: Option<(u8, i64)>,
        wall: i64,
        insert: bool,
        field: &'static str,
        value: &'static str,
    }

    impl Made {
        /// The entry, made under version 1 of `db`'s chain.
        fn entry(&self, db: &Database) -> Entry {
            let collection = db.view("notes").unwrap().id;
            let view = db.view_at(1, collection).unwrap();
            let mut e = Encoder::new();
            e.array(6);
            e.bytes(&[self.device; 16]);
            e.integer(self.number);
            e.map(usize::from(self.saw.is_some()));
            if let Some((device, number)) = self.saw {
                e.bytes(&[device; 16]);
                e.integer(number);
            }
            e.integer(1);
            e.bytes(&db.chain.hash(1));
            e.array(1);
            e.array(7);
            e.integer(self.wall);
            e.integer(0);
            e.integer(if self.insert {
                kind::INSERT
            } else {
                kind::UPDATE
            });
            e.integer(collection);
            e.text("k");
            e.integer(1);
            e.array(1);
            e.array(4);
            e.integer(view.ids[self.field]);
            e.integer(op::SET);
            e.text("keepBoth");
            e.text(self.value);
            Entry::from_bytes(e.into_bytes())
        }
    }

    /// H's second write has a lower clock reading than its first, which it saw, so it comes
    /// first in write order. K saw both, and each F only the first. Whatever else a call
    /// computes, and in however many calls the writes come, H's second write is translated from
    /// the record with both of its writes, and K, which changes no input of the step, sets no
    /// output (`spec/migrations.md` section 4).
    #[test]
    fn a_clock_that_went_back_changes_no_translation() {
        let update = |device, number, saw, wall, field, value| Made {
            device,
            number,
            saw,
            wall,
            insert: false,
            field,
            value,
        };
        let of_h = [
            Made {
                insert: true,
                ..update(b'H', 1, None, 100, "small", "x")
            },
            update(b'H', 2, None, 50, "small", "y"),
        ];
        let others: Vec<Made> = (0..8)
            .map(|i| {
                update(
                    b'a' + i,
                    1,
                    Some((b'H', 1)),
                    101 + i64::from(i),
                    "large",
                    "f",
                )
            })
            .collect();
        let k = update(b'k', 1, Some((b'H', 2)), 200, "large", "k");
        let run = |calls: &[Vec<&Made>]| {
            let mut db = open(b'B', &schemas());
            for call in calls {
                let entries: Vec<Entry> = call.iter().map(|made| made.entry(&db)).collect();
                let report = db.apply(&entries).unwrap();
                assert_eq!(report.applied, entries.len(), "{:?}", report.refused);
            }
            db.check_derived_tables().unwrap();
            db
        };
        let all: Vec<&Made> = of_h.iter().chain(&others).chain([&k]).collect();
        let without: Vec<&Made> = of_h.iter().chain([&k]).collect();
        let one_call = run(std::slice::from_ref(&all));
        let two_calls = run(&[all[..10].to_vec(), vec![&k]]);
        let one_each = run(&all.iter().map(|&made| vec![made]).collect::<Vec<_>>());
        let without = run(&[without]);
        for (what, db) in [
            ("one call", &one_call),
            ("two calls", &two_calls),
            ("one call each", &one_each),
            ("without the F writes", &without),
        ] {
            let record = db.get("notes", "k").unwrap().unwrap();
            assert_eq!(record.values["small"], Value::from("y"), "{what}");
            assert_eq!(record.values["copied"], Value::from("y"), "{what}");
            let conflicts = db.conflicts("notes", "k").unwrap();
            let text = format!("{conflicts:?}");
            assert!(!text.contains("\"copied\""), "{what}: {text}");
        }
        for db in [&two_calls, &one_each] {
            assert_eq!(
                db.get("notes", "k").unwrap(),
                one_call.get("notes", "k").unwrap()
            );
            assert_eq!(
                db.conflicts("notes", "k").unwrap(),
                one_call.conflicts("notes", "k").unwrap()
            );
        }
    }

    /// Clock readings that go down along a long chain of writes, each of which saw the ones
    /// before, with a step that reads the new state (a delete step): the depth of the
    /// computation does not follow the chain.
    #[test]
    fn a_long_chain_of_falling_clocks_is_not_a_deep_computation() {
        let [first, _] = schemas();
        let second = Schema::parse(
            r#"{"version": 2, "collections": {"notes": {"primaryKey": "id", "fields": {
                "id": {"type": "string"}, "small": {"type": "string"},
                "large": {"type": "string"}, "copied": {"type": "string"}},
                "migrate": [{"from": ["small"], "set": {"copied": {"copy": "small"}}},
                    {"from": ["small"], "deleteIf": {"small": "gone"}}]}}}"#,
        )
        .unwrap();
        let schemas = [first, second];
        let mut db = open(b'B', &schemas);
        let entries: Vec<Entry> = (1..=100)
            .map(|number| {
                Made {
                    device: b'H',
                    number,
                    saw: None,
                    wall: 1_000 - number,
                    insert: number == 1,
                    field: "small",
                    value: if number == 100 { "last" } else { "gone" },
                }
                .entry(&db)
            })
            .collect();
        assert_eq!(db.apply(&entries).unwrap().applied, entries.len());
        let deepest = db.translating.get().deepest;
        assert!(deepest <= 2, "{deepest} translations inside one another");
        let record = db.get("notes", "k").unwrap().unwrap();
        assert_eq!(record.values["copied"], Value::from("last"));
        db.check_derived_tables().unwrap();
    }

    /// More groups of concurrent outputs than states are kept, in a record two versions
    /// translate: each further write computes a few states, not one for each group.
    #[test]
    fn many_groups_add_nothing_to_the_states_of_each_write() {
        const GROUPS: usize = 12;
        let fields = |names: &[&str]| -> String {
            (0..GROUPS)
                .flat_map(|i| {
                    names
                        .iter()
                        .map(move |n| format!(r#""{n}{i}": {{"type": "string"}}"#))
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        let steps = |step: &dyn Fn(usize) -> String| -> String {
            (0..GROUPS).map(step).collect::<Vec<_>>().join(", ")
        };
        let schema = |version: u32, names: &[&str], steps: &str| {
            Schema::parse(&format!(
                r#"{{"version": {version}, "collections": {{"notes": {{"primaryKey": "id",
                    "fields": {{"id": {{"type": "string"}}, "text": {{"type": "string"}}, {}}}
                    {steps}}}}}}}"#,
                fields(names)
            ))
            .unwrap()
        };
        let join = steps(&|i| {
            format!(
                r#"{{"from": ["a{i}", "b{i}"], "set": {{"c{i}": {{"join": ["a{i}", "b{i}"], "by": " "}}}}}}"#
            )
        });
        let upper =
            steps(&|i| format!(r#"{{"from": ["c{i}"], "set": {{"d{i}": {{"upper": "c{i}"}}}}}}"#));
        let schemas = [
            schema(1, &["a", "b"], ""),
            schema(2, &["a", "b", "c"], &format!(r#", "migrate": [{join}]"#)),
            schema(
                3,
                &["a", "b", "c", "d"],
                &format!(r#", "migrate": [{upper}]"#),
            ),
        ];
        let set = |field: String, value: &str| BTreeMap::from([(field, Value::from(value))]);
        let computed = |run: usize| {
            let mut a = open(b'A', &schemas[..1]);
            let mut b = open(b'B', &schemas[..1]);
            let mut new = open(b'D', &schemas);
            a.insert("notes", &set("id".to_owned(), "k")).unwrap();
            b.apply(&a.entries_since(&BTreeMap::new()).unwrap())
                .unwrap();
            for i in 0..GROUPS {
                a.update("notes", "k", &set(format!("a{i}"), "x")).unwrap();
                b.update("notes", "k", &set(format!("b{i}"), "y")).unwrap();
            }
            let of_a = a.entries_since(&b.version_vector().unwrap()).unwrap();
            b.apply(&of_a).unwrap();
            for i in 0..run {
                b.update("notes", "k", &set("text".to_owned(), &format!("t{i}")))
                    .unwrap();
            }
            new.translating.take();
            new.apply(&b.entries_since(&BTreeMap::new()).unwrap())
                .unwrap();
            let computed = new.translating.get().states;
            new.check_derived_tables().unwrap();
            let k = new.get("notes", "k").unwrap().unwrap();
            for i in 0..GROUPS {
                assert_eq!(k.values[&format!("c{i}")], Value::from("x y"));
                assert_eq!(k.values[&format!("d{i}")], Value::from("X Y"));
            }
            computed
        };
        let (one, two) = (computed(20), computed(40));
        assert!(
            two - one <= 3 * 20,
            "20 more writes computed {} more states",
            two - one
        );
        assert!(one <= 10 * (1 + 2 * GROUPS as u64 + 20), "{one} states");
    }

    #[test]
    fn collapsed_values_stay_within_their_bound() {
        let mut collapsed = Collapsed::default();
        let value = vec![0; 1 << 20];
        let key = |n: i64| ((2, 0), 1, vec![(1, n)]);
        for n in 0..100 {
            collapsed.keep(key(n), Given(Some(value.clone())));
            assert!(collapsed.get(&key(0)).is_some(), "one in use stays");
            let kept = collapsed.newer.len() + collapsed.older.len();
            assert!(kept * value.len() <= 2 * Collapsed::HALF, "{kept} values");
        }
        assert!(collapsed.get(&key(1)).is_none());
        assert!(collapsed.get(&key(99)).is_some());
    }
}
