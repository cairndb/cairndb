//! A record's writes in their shapes at each schema version (`spec/migrations.md` section 4),
//! and the record computed from them with the derived rows of `spec/storage.md` section 13.
//!
//! A write's shape at the version it was made under, and at older versions, is the write as
//! stored. At a newer version *k* it is its shape at *k* − 1, translated by version *k*'s steps
//! for its collection. Translating needs the record as version *k* − 1 shows it from the
//! write's past, with and without the write (its **old states**), and as version *k* shows it
//! from the past (its **new state**). Shapes and states are memoised for one computation of a
//! record; states are keyed by the version vector of the writes they count.
//!
//! Every set of writes a state counts is closed under "saw": a write's past, that past with the
//! write, or the writes a group of writes saw with the group. Within such a set every write
//! comes after the writes it saw in write order (a write's clock reading is above theirs). So,
//! computing the shapes of the record's writes in write order, a state only ever needs shapes
//! already worked out at its version, and the recursion is only as deep as the number of
//! versions. The version vector names such a set exactly.
//!
//! Held shapes are kept at the last version with steps only. A write that arrives late is
//! translated from its stored form through each version with steps, which reads its past at
//! each version below: about one merge per earlier write and version, once per write taken in.
//!
//! Shapes the database holds in `cairn_migrated` are reused ([`Reuse`]): a translation changes
//! only when a function's result changes for it (section 13).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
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

/// A state's version and the writes it counts, as the last write of each device (`dev`,
/// number): its version vector.
type StateKey = (u32, Vec<(i64, i64)>);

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
    states: RefCell<HashMap<StateKey, Rc<State>>>,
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
        let shape = Rc::new(self.translate(w, version)?);
        self.shapes
            .borrow_mut()
            .insert((w, version), Rc::clone(&shape));
        Ok(shape)
    }

    /// The writes `w` saw, in write order.
    fn past(&self, w: usize) -> Vec<usize> {
        (0..w).filter(|&x| self.log.saw(w, x)).collect()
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
        // Every set of writes a state counts is closed under "saw", and a write sees the
        // earlier writes of its device: the last write of each device names the set.
        let mut last: BTreeMap<i64, i64> = BTreeMap::new();
        for &x in writes {
            let write = &self.raw[x];
            let number = last.entry(write.dev).or_insert(write.number);
            *number = (*number).max(write.number);
        }
        let key = (version, last.into_iter().collect());
        if let Some(state) = self.states.borrow().get(&key) {
            return Ok(Rc::clone(state));
        }
        let state = Rc::new(self.merge_state(writes, version)?);
        self.states.borrow_mut().insert(key, Rc::clone(&state));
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
        for &x in writes {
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
    /// One step run on the old state of a group and every write it saw
    /// (`spec/migrations.md` section 4.5).
    fn collapse(
        &self,
        group: &[usize],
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
        let writes: Vec<usize> = (0..self.raw.len())
            .filter(|&x| group.contains(&x) || group.iter().any(|&g| self.log.saw(g, x)))
            .collect();
        let state = self.state(&writes, version - 1)?;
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
        states: RefCell::new(HashMap::new()),
        failures: RefCell::new(BTreeMap::new()),
    };
    let mut translated = Vec::with_capacity(raw.len());
    for w in 0..raw.len() {
        translated.push(shaper.shape(w, version)?);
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
