//! A record's writes in their shapes at each schema version (`spec/migrations.md` section 4),
//! and the record computed from them with the derived rows of `spec/storage.md` section 13.
//!
//! A write's shape at the version it was made under, and at older versions, is the write as
//! stored. At a newer version *k* it is its shape at *k* − 1, translated by version *k*'s steps
//! for its collection. Translating needs the record as version *k* − 1 shows it from the
//! write's past, with and without the write (its **old states**), and as version *k* shows it
//! from the past (its **new state**). Shapes are kept for one computation of a record, and so
//! are the states used last at each version ([`Shaper::state`]), what collapsing groups of versions
//! gave and what custom rules gave at earlier rounds ([`Bounded`]), all keyed by the writes they
//! count ([`Prefix`]).
//!
//! A [`Prefix`] names such a set exactly, whatever the clocks say. Every set a state counts is
//! a write's past, that past with the write, or a group of writes with all they saw. A write
//! saw every earlier write of its own device, and of each other device all up to one number
//! (`spec/storage.md` section 5.4). So such a set holds, of each device, every write of the
//! record up to the last one it holds.
//!
//! How long a log is, and what each write of it saw, comes from other devices, so neither may
//! decide how deep the computation nests or make each write cost all those before it. Shapes are
//! worked out in the order this device took the writes in ([`Shaper::ready`]), which puts each
//! after the writes it saw, so nesting is only as deep as the number of versions. A state is
//! mostly the one before with a write or two added ([`Shaper::state`]).
//!
//! Held shapes are kept at the last version with steps only. A write that arrives late is
//! translated from its stored form through each version with steps, which reads its past at
//! each version below: with several such versions, each call works out the shapes of its past
//! at the older ones again.
//!
//! Shapes the database holds in `cairn_migrated` are reused ([`Reuse`]): a translation changes
//! only when a function's result changes for it (section 13).

use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use rusqlite::{OptionalExtension, params};

use crate::database::{Database, View};
use crate::encoding::typed::{FieldValue, column_to_value};
use crate::error::{Error, ErrorKind, Result};
use crate::merge::WriteId;
use crate::merge::record::{self, Base, Input, Shown, Translation};
use crate::merge::record_log::{LogChange, LogWrite, Prefix, RecordLog};
use crate::merge::standing::{Edits, Standing};
use crate::migrate::steps::Step;
use crate::migrate::{MigrationFailure, run, stand_in};
use crate::schema::chain::{CollectionId, FieldId};
use crate::schema::{CollectionDef, FieldDef};
use crate::sort::sort;
use crate::storage::derived::{Derived, FailureRow, MigratedChange, MigratedRow};
use crate::storage::{kind, op};
use crate::value::Value;

mod memo;

use memo::Bounded;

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
    standing: Standing,
}

/// A write's shape kept in `cairn_migrated`.
struct Held {
    shape: u32,
    kind: i64,
    outputs: BTreeMap<FieldId, LogChange>,
    /// Its failures: version and step.
    failures: Vec<(u32, u32)>,
}

/// A group of writes one step collapses, by what the result depends on: the step (version and
/// place), its output, and the writes counted.
type GroupKey = ((u32, u32), FieldId, Prefix);

/// What a field shows from some writes, by what it depends on: the version, the field, the
/// writes that inserts ended (the rest are the current life), and the writes counted.
type BaseKey = (u32, FieldId, Prefix, Prefix);

/// A step's output for a write: the write, the step (version and place), and the field.
type OutputKey = (usize, (u32, u32), FieldId);

/// A long output of a step, with what stands for it where it is not kept.
struct Output {
    value: Vec<u8>,
    stand_in: Vec<u8>,
}

/// The values of steps' outputs worked out again, by write and field; `None` where that does
/// not give the same value.
type OutputsAgain = HashMap<(usize, FieldId), Option<Vec<u8>>>;

/// The version, and the writes counted.
type StateKey = (u32, Prefix);

/// What a field a step reads shows in a state.
struct ShownField {
    shown: Shown,
    /// Whether it has an open conflict.
    conflict: bool,
    /// The size of its value, unless it is a write's.
    bytes: usize,
}

/// About what a set of writes holds outside its own size.
fn size_of_set(set: &Prefix) -> usize {
    size_of_val(set.last())
}

/// The writes in their shapes at one version, as far as they are worked out.
struct Layer {
    /// By write; as stored where not `done`.
    writes: Vec<Rc<LogWrite>>,
    done: Vec<bool>,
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
    /// How many outputs of steps were worked out again.
    pub again: u64,
    /// How many states were computed.
    pub states: u64,
    /// How many of them by merging all their writes, not by adding a few to another state.
    pub merged: u64,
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
    /// By version, from 0: the last version up to it with steps for the collection, or 0.
    last_steps: Vec<u32>,
    /// By version, from 0: the fields the next version's steps read.
    read: Vec<Vec<FieldId>>,
    /// By version, from 0.
    layers: Vec<OnceCell<RefCell<Layer>>>,
    /// The edits in those shapes, by version.
    edits: RefCell<HashMap<u32, Edits>>,
    /// The states used last: a write's state is needed again by the next write of its device,
    /// and by the groups of versions a step collapses at every later round.
    states: RefCell<Bounded<StateKey, Rc<State>>>,
    /// The state asked for last for each device, by version and device: a device's next write
    /// mostly saw all of it and a few writes more.
    latest: RefCell<Bounded<(u32, i64), Rc<State>>>,
    /// Outputs of steps that are not kept with their writes: see [`Self::output`].
    outputs: RefCell<Bounded<OutputKey, Rc<Output>>>,
    /// Whether the merge needed an output that cannot be worked out again, other than as the
    /// base of an open conflict.
    lost: Cell<bool>,
    /// What the fields asked for show in them.
    shown: RefCell<Bounded<(FieldId, StateKey), Rc<ShownField>>>,
    /// What collapsing each group gave: its computed value, or `None` if it stays.
    collapsed: RefCell<Bounded<GroupKey, Option<Vec<u8>>>>,
    /// What fields showed at earlier rounds of conflicts, for custom rules.
    bases: RefCell<Bounded<BaseKey, Base>>,
    /// Failed steps: by write, version and step, what went wrong.
    failures: RefCell<BTreeMap<(usize, u32, u32), String>>,
}

impl<'a> Shaper<'a> {
    /// Translates the writes of `log`, `raw`, up to version `newest`.
    fn new(
        db: &'a Database,
        collection: CollectionId,
        key: &'a str,
        newest: u32,
        log: &'a RecordLog,
        raw: Vec<Rc<LogWrite>>,
        held: HashMap<usize, Held>,
    ) -> Self {
        let read = |version: u32| -> Vec<FieldId> {
            let Some(view) = db.view_at(version, collection) else {
                return Vec::new();
            };
            let steps = db.steps_at(version + 1, collection);
            let fields: BTreeSet<FieldId> = steps
                .iter()
                .flat_map(|step| &step.from)
                .filter_map(|path| view.ids.get(path).copied())
                .collect();
            fields.into_iter().collect()
        };
        Self {
            db,
            collection,
            key,
            log,
            raw,
            held,
            last_steps: (0..=newest)
                .map(|version| db.last_steps(version, collection))
                .collect(),
            read: (0..=newest).map(read).collect(),
            layers: (0..=newest).map(|_| OnceCell::new()).collect(),
            edits: RefCell::default(),
            states: RefCell::default(),
            latest: RefCell::default(),
            outputs: RefCell::default(),
            lost: Cell::new(false),
            shown: RefCell::default(),
            collapsed: RefCell::default(),
            bases: RefCell::default(),
            failures: RefCell::new(BTreeMap::new()),
        }
    }

    /// The writes in their shapes at `version`. The shapes at a version are worked out from
    /// those at older ones, so a layer that is being read is never written.
    fn layer(&self, version: u32) -> &RefCell<Layer> {
        self.layers[version as usize].get_or_init(|| {
            RefCell::new(Layer {
                writes: self.raw.clone(),
                done: self.raw.iter().map(|w| version <= w.schema).collect(),
            })
        })
    }

    /// Whether write `w`'s shape at `version` is worked out.
    fn is_done(&self, w: usize, version: u32) -> bool {
        version <= self.raw[w].schema || self.layer(version).borrow().done[w]
    }

    /// The shape at `version` the database holds of write `w`, if it is kept as such.
    fn held_at(&self, w: usize, version: u32) -> Option<&Held> {
        let last = self.last_steps[version as usize];
        self.held
            .get(&w)
            .filter(|held| held.shape == last && last > self.raw[w].schema)
    }

    /// Works out the shapes at `version` of the writes of `set`.
    ///
    /// Each needs the shapes of writes it saw, at this version and at older ones. How many of
    /// those wait for one another depends on the writes received, so they are not worked out
    /// inside one another: this finds every shape needed, then works them out version by
    /// version, each version's writes in the order this device took them in. That order puts a
    /// write after those it saw whatever the clocks say, and whether or not it also saw what
    /// those had seen; nothing checks either on receipt.
    fn ready(&self, set: &Prefix, version: u32) -> Result<()> {
        let mut missing: Vec<(u32, Vec<usize>)> = Vec::new();
        let mut needed = set.clone();
        for version in (1..=version).rev() {
            let mut before = Prefix::default();
            let mut writes = Vec::new();
            // From the last down, so that what a write needs is known before it comes.
            for &w in self.log.in_causal_order().iter().rev() {
                if !needed.holds(&self.raw[w]) || self.is_done(w, version) {
                    continue;
                }
                writes.push(w);
                if self.held_at(w, version).is_none() {
                    let past = self.log.past(w);
                    needed.raise(&past);
                    before.raise(&past);
                    before.add(&self.raw[w]);
                }
            }
            missing.push((version, writes));
            if before.is_empty() {
                break;
            }
            needed = before;
        }
        for (version, writes) in missing.into_iter().rev() {
            for w in writes.into_iter().rev() {
                self.shape(w, version)?;
            }
        }
        Ok(())
    }

    /// A write's shape at `version`. The shapes it needs are worked out before
    /// ([`Self::ready`]).
    fn shape(&self, w: usize, version: u32) -> Result<Rc<LogWrite>> {
        if version <= self.raw[w].schema {
            return Ok(Rc::clone(&self.raw[w]));
        }
        if self.is_done(w, version) {
            return Ok(Rc::clone(&self.layer(version).borrow().writes[w]));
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
        let mut shape = shape?;
        for (&field, change) in &mut shape.changes {
            if let Some(step) = change.step
                && change.value.len() > stand_in::KEPT
            {
                let value = std::mem::take(&mut change.value);
                let output = self.keep_output((w, step, field), value);
                change.value.clone_from(&output.stand_in);
            }
        }
        let shape = Rc::new(shape);
        let mut layer = self.layer(version).borrow_mut();
        layer.writes[w] = Rc::clone(&shape);
        layer.done[w] = true;
        Ok(shape)
    }

    fn keep_output(&self, key: OutputKey, value: Vec<u8>) -> Rc<Output> {
        let bytes = value.len();
        let output = Rc::new(Output {
            stand_in: stand_in::of(&value),
            value,
        });
        (self.outputs.borrow_mut()).keep(key, Rc::clone(&output), bytes);
        output
    }

    /// The value a step gave `field` in write `w`, whose shape holds only `stand_in` for it. If
    /// it is no longer held, the step runs again on the same state, which gives the same value.
    /// `None` if it does not, whatever the cause: this step or an earlier one that feeds it
    /// fails now, or a function or merge rule is missing or gives something else.
    fn output(
        &self,
        w: usize,
        field: FieldId,
        step: (u32, u32),
        stand_in: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        let key = (w, step, field);
        if let Some(value) = self.outputs.borrow_mut().get(&key)
            && value.stand_in == stand_in
        {
            return Ok(Some(value.value.clone()));
        }
        #[cfg(test)]
        {
            let mut counts = self.db.translating.get();
            counts.again += 1;
            self.db.translating.set(counts);
        }
        let (version, place) = step;
        let missing = || corrupt("an output of a step its schema does not have");
        let view = (self.db.view_at(version, self.collection)).ok_or_else(missing)?;
        let before = (self.db.view_at(version - 1, self.collection)).ok_or_else(missing)?;
        let run = (view.def.migrate.get(place as usize)).ok_or_else(missing)?;
        let mut counted = self.log.past(w);
        counted.add(&self.raw[w]);
        let state = self.state(&counted, version - 1, self.raw[w].dev)?;
        let input = self.input(run, &state, version - 1, &before)?;
        let result = self.run(run, version, place, input, &before, &view);
        let mut found = None;
        if let Ok(Outcome::Values(values)) = result {
            for (path, value) in values {
                let value = value.map_or_else(|| NULL.to_vec(), |v| v.to_cbor());
                let id = view.ids[&path];
                let output = self.keep_output((w, step, id), value);
                if id == field && output.stand_in == stand_in {
                    found = Some(output.value.clone());
                }
            }
        }
        Ok(found)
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
        if let Some(held) = self.held_at(w, version) {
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
        let device = self.raw[w].dev;
        let past = self.log.past(w);
        let mut with_w = past.clone();
        with_w.add(&self.raw[w]);
        // First the state before it: the one after it adds one write to that.
        let earlier = self.state(&past, version - 1, device)?;
        let prior = self.exists(&earlier, version - 1);
        let after = self.state(&with_w, version - 1, device)?;
        if !self.exists(&after, version - 1) {
            return Ok(out);
        }
        let appears = !prior;
        // The migration deleted the record before w: a migration delete is open in the new
        // state before it.
        let deleted = prior
            && steps.iter().any(Step::is_delete)
            && (self.state(&past, version, device)?.standing)
                .open_migration_delete(&self.layer(version).borrow().writes);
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
            let input = self.input(step, &after, version - 1, &before)?;
            let result = self.run(step, version, place, input, &before, &view);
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

    /// The input of a step of the version after `version`: each of its `from` fields that has
    /// a value in `state`, by path. `before` is the collection at `version`. The inner error
    /// says that a value does not fit its field: the step fails, as if its function had
    /// (`spec/migrations.md` section 4.4).
    fn input(
        &self,
        step: &Step,
        state: &State,
        version: u32,
        before: &View<'_>,
    ) -> Result<std::result::Result<BTreeMap<String, Value>, String>> {
        let mut input = BTreeMap::new();
        for path in &step.from {
            if *path == before.def.primary_key {
                input.insert(path.clone(), Value::String(self.key.to_owned()));
                continue;
            }
            let (Some(&field), Some(def)) = (before.ids.get(path), before.def.fields.get(path))
            else {
                continue;
            };
            let value = match self.shown(state, version, before, field)? {
                Some(shown) => {
                    let layer = self.layer(version).borrow();
                    let at = At {
                        shaper: self,
                        version,
                        ended: &state.standing.ended,
                    };
                    let value = record::shown_value(def, &shown.shown, |w| {
                        self.value_or_lose(&at, &layer.writes[w], w, field)
                    })?;
                    match value {
                        Ok(value) => value,
                        Err(record::Misfit) => {
                            return Ok(Err(format!(
                                "the value of `{path}` does not fit its field"
                            )));
                        }
                    }
                }
                // No write in the current life sets it: the default of this version.
                None => def.default.clone(),
            };
            if let Some(value) = value.and_then(|v| column_to_value(&v.to_sql(), def)) {
                input.insert(path.clone(), value);
            }
        }
        Ok(Ok(input))
    }

    /// The value write `w` sets `field` to; unset, and [`Self::lost`] set, if it cannot be
    /// worked out again.
    fn value_or_lose<'w>(
        &self,
        at: &At<'_, '_>,
        shape: &'w LogWrite,
        w: usize,
        field: FieldId,
    ) -> Result<Cow<'w, [u8]>> {
        let value = record::value_of(Some(at), shape, w, field)?;
        Ok(value.unwrap_or_else(|| {
            self.lost.set(true);
            Cow::Borrowed(&NULL[..])
        }))
    }

    /// What `field`, one the next version's steps read, shows in `state` at `version`, and
    /// whether it has an open conflict; `None` if no write of the current life sets it.
    fn shown(
        &self,
        state: &State,
        version: u32,
        view: &View<'_>,
        field: FieldId,
    ) -> Result<Option<Rc<ShownField>>> {
        let key = (field, (version, state.standing.counted.clone()));
        if let Some(shown) = self.shown.borrow_mut().get(&key) {
            return Ok(Some(shown));
        }
        let layer = self.layer(version).borrow();
        let shown = record::show(
            &Input {
                db: self.db,
                view,
                version,
                key: self.key,
                log: self.log,
                writes: &layer.writes,
                subset: &[],
                translation: Some(&At {
                    shaper: self,
                    version,
                    ended: &state.standing.ended,
                }),
                report: false,
            },
            &state.standing,
            field,
        )?;
        let shown = shown.map(|(shown, conflict)| {
            let bytes = match &shown {
                Shown::Value(Some(value)) => value.to_cbor().len(),
                Shown::Value(None) | Shown::Write(_) => 0,
            };
            Rc::new(ShownField {
                shown,
                conflict,
                bytes,
            })
        });
        if let Some(shown) = &shown {
            self.keep_shown(key, Rc::clone(shown));
        }
        Ok(shown)
    }

    /// Runs one step of `version` on its input, which fails it if a value of it does not fit.
    fn run(
        &self,
        step: &Step,
        version: u32,
        place: u32,
        input: std::result::Result<BTreeMap<String, Value>, String>,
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
        let functions = &self.db.migrations.functions;
        if step.is_delete() {
            let inputs: BTreeMap<String, &FieldDef> = step
                .from
                .iter()
                .filter_map(|p| Some((p.clone(), input_def(before.def, p)?)))
                .collect();
            return run::delete_step(step, &input?, &inputs, functions).map(Outcome::Delete);
        }
        let outputs: BTreeMap<String, &FieldDef> = step
            .outputs()
            .into_iter()
            .map(|p| (p.to_owned(), &view.def.fields[p]))
            .collect();
        run::value_step(step, &input?, &outputs, functions).map(Outcome::Values)
    }

    /// The record as `version` shows it from the writes `counted`, each in its shape at
    /// `version`.
    ///
    /// Where a state kept has all but a few of them, those are added to it
    /// ([`Standing::with`]): along a run of writes each state then takes the same time, not
    /// a merge of all the writes before. That is the state asked for last for `device`, whose
    /// write the state is for, or one that lacks only the last writes.
    fn state(&self, counted: &Prefix, version: u32, device: i64) -> Result<Rc<State>> {
        let key = (version, counted.clone());
        if let Some(state) = self.states.borrow_mut().get(&key) {
            self.keep_latest(version, device, &state);
            return Ok(state);
        }
        let latest = self.latest.borrow_mut().get(&(version, device));
        let state = match latest.and_then(|state| self.with_lacking(state, counted, version)) {
            Some(state) => state,
            None => self.with_last(&key, version)?,
        };
        #[cfg(debug_assertions)]
        if self.raw.len() <= 64 {
            self.check(&state, version)?;
        }
        self.keep_state(version, &state);
        self.keep_latest(version, device, &state);
        #[cfg(test)]
        {
            let mut counts = self.db.translating.get();
            counts.states += 1;
            self.db.translating.set(counts);
        }
        Ok(state)
    }

    /// `state` with the writes of `counted` it lacks; `None` if they are not a few that can be
    /// added, or their shapes are not worked out.
    fn with_lacking(
        &self,
        mut state: Rc<State>,
        counted: &Prefix,
        version: u32,
    ) -> Option<Rc<State>> {
        for w in (self.log).lacking(&state.standing.counted, counted, Self::ADDED)? {
            if !self.is_done(w, version) {
                return None;
            }
            state = self.with(&state, w, version)?;
        }
        Some(state)
    }

    /// The state of `key` from one kept that lacks only its last writes, or by a merge.
    fn with_last(&self, key: &StateKey, version: u32) -> Result<Rc<State>> {
        let mut added: Vec<usize> = Vec::new();
        let mut rest = key.clone();
        let mut state = loop {
            let Some(w) = self.log.last_taken(&rest.1) else {
                break Rc::new(State {
                    standing: Standing::empty(),
                });
            };
            if let Some(state) = self.states.borrow_mut().get(&rest) {
                break state;
            }
            if added.len() == Self::ADDED {
                // Merged so far back, it serves the states between, which older rounds of a
                // conflict ask for next.
                break self.merged_state(&rest.1, version)?;
            }
            if !self.is_done(w, version) {
                self.ready(&rest.1, version)?;
            }
            rest.1 = self.log.without(&rest.1, w);
            added.push(w);
        };
        for w in added.into_iter().rev() {
            let Some(next) = self.with(&state, w, version) else {
                state = self.merged_state(&key.1, version)?;
                break;
            };
            state = next;
            self.keep_state(version, &state);
        }
        Ok(state)
    }

    /// The most writes added to a state, rather than merging them all.
    const ADDED: usize = 64;

    fn keep_latest(&self, version: u32, device: i64, state: &Rc<State>) {
        let bytes = Self::size_of_state(&state.standing);
        (self.latest.borrow_mut()).keep((version, device), Rc::clone(state), bytes);
    }

    /// About what a state takes, its key included.
    fn size_of_state(standing: &Standing) -> usize {
        let versions: usize = standing.current.values().map(Vec::len).sum();
        2 * size_of_set(&standing.counted)
            + size_of_set(&standing.seen)
            + size_of_set(&standing.ended)
            + size_of::<State>()
            + standing.current.len() * size_of::<(FieldId, Vec<usize>)>()
            + (standing.open.len() + versions) * size_of::<usize>()
    }

    /// Whether the record exists in a state at `version`.
    fn exists(&self, state: &State, version: u32) -> bool {
        let mut edits = self.edits.borrow_mut();
        let edits = edits.entry(version).or_default();
        (state.standing).exists(self.log, &self.layer(version).borrow().writes, edits)
    }

    fn keep_state(&self, version: u32, state: &Rc<State>) {
        let standing = &state.standing;
        let bytes = Self::size_of_state(standing);
        let key = (version, standing.counted.clone());
        (self.states.borrow_mut()).keep(key, Rc::clone(state), bytes);
    }

    fn keep_shown(&self, key: (FieldId, StateKey), shown: Rc<ShownField>) {
        let bytes = size_of_set(&key.1.1) + size_of::<ShownField>() + shown.bytes;
        self.shown.borrow_mut().keep(key, shown, bytes);
    }

    /// `state` with write `w`; `None` if that takes a merge.
    fn with(&self, state: &State, w: usize, version: u32) -> Option<Rc<State>> {
        let layer = self.layer(version).borrow();
        let fields = &self.read[version as usize];
        let standing = (state.standing).with(self.log, &layer.writes, fields, w)?;
        // A field with the same versions in the same life shows the same.
        if standing.ended == state.standing.ended {
            for field in fields {
                if standing.current.get(field) != state.standing.current.get(field) {
                    continue;
                }
                let before = (*field, (version, state.standing.counted.clone()));
                let shown = self.shown.borrow_mut().get(&before);
                if let Some(shown) = shown {
                    self.keep_shown((*field, (version, standing.counted.clone())), shown);
                }
            }
        }
        Some(Rc::new(State { standing }))
    }

    /// [`Self::state`] by merging every write of `counted`.
    fn merged_state(&self, counted: &Prefix, version: u32) -> Result<Rc<State>> {
        #[cfg(test)]
        {
            let mut counts = self.db.translating.get();
            counts.merged += 1;
            self.db.translating.set(counts);
        }
        self.ready(counted, version)?;
        let view = (self.db.view_at(version, self.collection))
            .ok_or_else(|| corrupt("a migration of a collection the version before lacks"))?;
        let layer = self.layer(version).borrow();
        let input = Input {
            db: self.db,
            view: &view,
            version,
            key: self.key,
            log: self.log,
            writes: &layer.writes,
            subset: &self.log.members(counted),
            // How the record stands does not depend on the versions steps collapse.
            translation: None,
            report: false,
        };
        let standing = record::standing(&input, counted.clone(), &self.read[version as usize]);
        Ok(Rc::new(State { standing }))
    }

    /// Checks a state against a merge of all its writes: whether the record exists, and what
    /// each field the next version's steps read shows.
    #[cfg(debug_assertions)]
    fn check(&self, state: &State, version: u32) -> Result<()> {
        let standing = &state.standing;
        #[cfg(test)]
        let counts = self.db.translating.get();
        let merged = self.merged_state(&standing.counted, version)?;
        #[cfg(test)]
        self.db.translating.set(counts);
        assert!(
            *standing == merged.standing,
            "adding writes to a state gives {standing:?}, not {:?}",
            merged.standing
        );
        let Some(view) = self.db.view_at(version, self.collection) else {
            return Ok(());
        };
        let writes = self.layer(version).borrow().writes.clone();
        let at = At {
            shaper: self,
            version,
            ended: &standing.ended,
        };
        // A value that does not fit its field fails a merge that shows it: there is nothing to
        // compare with then, and a step that reads it fails.
        let Ok(derived) = record::merge(&Input {
            db: self.db,
            view: &view,
            version,
            key: self.key,
            log: self.log,
            writes: &writes,
            subset: &self.log.members(&standing.counted),
            translation: Some(&at),
            report: false,
        }) else {
            return Ok(());
        };
        assert_eq!(derived.row.is_some(), self.exists(state, version));
        for (field, column) in derived.row.iter().flatten() {
            if !self.read[version as usize].contains(field) {
                continue;
            }
            let Some(def) = view.value_fields().find(|f| f.1 == *field).map(|f| f.2) else {
                continue;
            };
            let (value, conflict) = match self.shown(state, version, &view, *field)? {
                Some(shown) => (
                    record::shown_value(def, &shown.shown, |w| {
                        self.value_or_lose(&at, &writes[w], w, *field)
                    })?
                    .map_err(|record::Misfit| corrupt("a value that does not fit its field"))?,
                    shown.conflict,
                ),
                None => (def.default.clone(), false),
            };
            let value = value.map_or(rusqlite::types::Value::Null, |v| v.to_sql());
            assert_eq!(value, *column, "field {field} at version {version}");
            let open = derived.conflicts.iter().any(|c| c.field == *field);
            assert_eq!(conflict, open, "field {field} at version {version}");
        }
        Ok(())
    }
}

/// The translation, for merges at one version in one current life.
struct At<'s, 'a> {
    shaper: &'s Shaper<'a>,
    version: u32,
    /// The writes some insert saw: the others are the current life.
    ended: &'s Prefix,
}

/// A step's result.
enum Outcome {
    Values(BTreeMap<String, Option<FieldValue>>),
    Delete(bool),
}

impl Translation for At<'_, '_> {
    fn output(
        &self,
        w: usize,
        field: FieldId,
        step: (u32, u32),
        stand_in: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        self.shaper.output(w, field, step, stand_in)
    }

    fn lose(&self) {
        self.shaper.lost.set(true);
    }

    fn collapse(
        &self,
        group: &[usize],
        field: FieldId,
        step: (u32, u32),
    ) -> Result<Option<Vec<u8>>> {
        let shaper = self.shaper;
        let mut counted = shaper.log.seen_by_any(group);
        for &w in group {
            counted.add(&shaper.raw[w]);
        }
        let key = (step, field, counted);
        let device = group.last().map_or(0, |&w| shaper.raw[w].dev);
        if let Some(value) = shaper.collapsed.borrow_mut().get(&key) {
            return Ok(value);
        }
        let value = shaper.collapse_state(&key.2, field, step, device)?;
        let bytes = size_of_set(&key.2) + value.as_ref().map_or(0, Vec::len);
        (shaper.collapsed.borrow_mut()).keep(key, value.clone(), bytes);
        Ok(value)
    }

    fn known_base(&self, field: FieldId, within: &Prefix) -> Option<Base> {
        let key = (self.version, field, self.ended.clone(), within.clone());
        self.shaper.bases.borrow_mut().get(&key)
    }

    fn keep_base(&self, field: FieldId, within: Prefix, base: &Base) {
        let value = match base {
            Base::Value(bytes) => bytes.len(),
            Base::Absent | Base::Write(_) | Base::Unknown => 0,
        };
        let bytes = size_of_set(self.ended) + size_of_set(&within) + value;
        let key = (self.version, field, self.ended.clone(), within);
        (self.shaper.bases.borrow_mut()).keep(key, base.clone(), bytes);
    }
}

impl Shaper<'_> {
    /// One step run on the old state of `writes`, a group and every write it saw
    /// (`spec/migrations.md` section 4.5): its output `field`.
    fn collapse_state(
        &self,
        writes: &Prefix,
        field: FieldId,
        (version, place): (u32, u32),
        device: i64,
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
        let state = self.state(writes, version - 1, device)?;
        if !self.exists(&state, version - 1) {
            return Ok(None);
        }
        for path in &step.from {
            if let Some(&field) = before.ids.get(path)
                && (self.shown(&state, version - 1, &before, field)?)
                    .is_some_and(|shown| shown.conflict)
            {
                return Ok(None);
            }
        }
        let input = self.input(step, &state, version - 1, &before)?;
        let Ok(Outcome::Values(values)) = self.run(step, version, place, input, &before, &view)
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
        return record::merge(&Input {
            db,
            view,
            version,
            key,
            log: &log,
            writes: &raw,
            subset: &all,
            translation: None,
            report,
        });
    }
    let mut held = if reuse == Reuse::None {
        HashMap::new()
    } else {
        load_held(db, &log, view.id, key, version)?
    };
    if reuse == Reuse::Succeeded {
        drop_failed(&log, &mut held);
    }
    let shaper = Shaper::new(db, view.id, key, version, &log, raw.clone(), held);
    let whole = log.whole();
    shaper.ready(&whole, version)?;
    let translated = shaper.layer(version).borrow().writes.clone();
    let inserts: Vec<usize> = (all.iter().copied())
        .filter(|&w| kind::is_insert(translated[w].kind))
        .collect();
    let mut derived = record::merge(&Input {
        db,
        view,
        version,
        key,
        log: &log,
        writes: &translated,
        subset: &all,
        translation: Some(&At {
            shaper: &shaper,
            version,
            ended: &log.seen_by_any(&inserts),
        }),
        report,
    })?;
    let kept = outputs_in_use(&log, &translated, &derived);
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
                let mut value = change.value.clone();
                if let Some(&used) = kept.get(&(w, field)) {
                    match shaper.output(w, field, (made, step), &value)? {
                        Some(output) => value = output,
                        // The base of a conflict: only it is unknown, until its step gives
                        // the value again.
                        None if used == Used::AsBase => {}
                        None => shaper.lost.set(true),
                    }
                }
                derived.migrated_changes.push((
                    write.dev,
                    write.number,
                    last,
                    field,
                    rule.clone(),
                    value,
                    made,
                    step,
                ));
            }
        }
    }
    if shaper.lost.get() && reuse != Reuse::None {
        // A value the record shows cannot be worked out again: the shapes the database holds
        // no longer hold together, so every write is translated again and failures recorded.
        return compute_at(db, view, key, version, Reuse::None, report);
    }
    for ((w, failed, step), message) in shaper.failures.into_inner() {
        // Working out a value again also runs older steps for writes whose shape is held. One
        // that fails now gave its result before, and that result stays (`spec/migrations.md`
        // section 4.4).
        let gave = |held: &Held| failed <= held.shape && !held.failures.contains(&(failed, step));
        if shaper.held.get(&w).is_some_and(gave) {
            continue;
        }
        let write = &raw[w];
        derived
            .failures
            .push((write.dev, write.number, last, failed, step));
        derived
            .failure_messages
            .insert((write.dev, write.number, failed, step), message);
    }
    sort(&mut derived.migrated);
    sort(&mut derived.migrated_changes);
    sort(&mut derived.failures);
    Ok(derived)
}

/// Drops the shapes held of each write whose translation failed, and of each that read one that
/// did, directly or through others: `saw` need not name what the writes it names had seen
/// (`spec/storage.md` section 5.5).
fn drop_failed(log: &RecordLog, held: &mut HashMap<usize, Held>) {
    // Of each device, its first such write.
    let mut failed: BTreeMap<i64, i64> = BTreeMap::new();
    for &w in log.in_causal_order() {
        let own = held.get(&w).is_some_and(|h| !h.failures.is_empty());
        let saw_one = |(&dev, &first): (&i64, &i64)| log.seen_of(w, dev) >= first;
        if own || failed.iter().any(saw_one) {
            held.remove(&w);
            let write = &log.writes[w];
            failed.entry(write.dev).or_insert(write.number);
        }
    }
}

/// The outputs of steps, by write and field, whose values the database keeps whatever their
/// length: those no other write of the record that sets the field saw, and those an open
/// conflict names (`spec/storage.md` section 13). Of `translated`, the writes in their shapes, only
/// outputs whose value is not with them.
fn outputs_in_use(
    log: &RecordLog,
    translated: &[Rc<LogWrite>],
    derived: &Derived,
) -> HashMap<(usize, FieldId), Used> {
    let fields: BTreeSet<FieldId> = translated
        .iter()
        .flat_map(|shape| &shape.changes)
        .filter(|(_, change)| stand_in::is_one(&change.value))
        .map(|(&field, _)| field)
        .collect();
    let mut kept = HashMap::new();
    let mut keep = |w: usize, field: FieldId, used: Used| {
        let change = translated[w].changes.get(&field);
        if change.is_some_and(|c| c.step.is_some() && stand_in::is_one(&c.value)) {
            kept.entry((w, field)).or_insert(used);
        }
    };
    for &field in &fields {
        let setting: Vec<usize> = (0..translated.len())
            .filter(|&w| translated[w].changes.contains_key(&field))
            .collect();
        for w in log.unseen(&setting) {
            keep(w, field, Used::AsCurrent);
        }
    }
    for conflict in &derived.conflicts {
        if let (Some(dev), Some(number)) = (conflict.dev, conflict.number)
            && let Some(w) = log.place(dev, number)
        {
            keep(w, conflict.field, Used::AsBase);
        }
    }
    kept
}

/// What the record uses a step's output for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Used {
    /// It is a current version of its field.
    AsCurrent,
    /// It is only the base of an open conflict.
    AsBase,
}

/// Works out again the values steps gave, each `wanted` one by write of `log` (the record's
/// writes as stored), step and field, with its stand-in.
fn outputs_again(
    db: &Database,
    log: &RecordLog,
    collection: CollectionId,
    key: &str,
    wanted: &[(OutputKey, Vec<u8>)],
) -> Result<OutputsAgain> {
    let raw = log.writes.iter().cloned().map(Rc::new).collect();
    let shaper = Shaper::new(db, collection, key, db.version, log, raw, HashMap::new());
    let mut by_write: HashMap<usize, Vec<&(OutputKey, Vec<u8>)>> = HashMap::new();
    for output in wanted {
        by_write.entry(output.0.0).or_default().push(output);
    }
    let mut out = HashMap::new();
    // Each state is then mostly the one before with a write more.
    for &w in log.in_causal_order() {
        for ((_, step, field), stand_in) in by_write.get(&w).into_iter().flatten() {
            let value = shaper.output(w, *field, *step, stand_in)?;
            out.insert((w, *field), value);
        }
    }
    Ok(out)
}

/// What a write sets a field to.
pub(crate) enum ChangeBytes {
    /// Deterministic CBOR, `null` for unset.
    Known(Vec<u8>),
    /// A step gave a value that is not kept and cannot be worked out again.
    Unknown,
}

/// The op 1 value a write sets a field to in its shape at the database's version: a step's
/// output if its shape has one, otherwise its stored change (`spec/storage.md` section 13);
/// `None` if it does not set it.
pub(crate) fn change_bytes(
    db: &Database,
    dev: i64,
    number: i64,
    field: FieldId,
) -> Result<Option<ChangeBytes>> {
    let migrated: Option<(Vec<u8>, u32, u32)> = db
        .conn
        .prepare_cached(
            "SELECT value, made, step FROM cairn_migrated_changes
             WHERE dev = ?1 AND number = ?2 AND field = ?3 AND shape <= ?4
             ORDER BY shape DESC LIMIT 1",
        )?
        .query_row(params![dev, number, field, db.version], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    match migrated {
        Some((value, made, step)) if stand_in::is_one(&value) => {
            let (collection, key): (CollectionId, String) = db.conn.query_row(
                "SELECT collection, key FROM cairn_writes WHERE dev = ?1 AND number = ?2",
                params![dev, number],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let log = RecordLog::load(&db.conn, collection, &key)?;
            let w = (log.place(dev, number)).ok_or_else(|| corrupt("a shape without its write"))?;
            let wanted = [((w, (made, step), field), value)];
            let mut again = outputs_again(db, &log, collection, &key, &wanted)?;
            let value = again.remove(&(w, field)).flatten();
            return Ok(Some(value.map_or(ChangeBytes::Unknown, ChangeBytes::Known)));
        }
        Some((value, ..)) => return Ok(Some(ChangeBytes::Known(value))),
        None => {}
    }
    Ok(db
        .conn
        .prepare_cached(
            "SELECT value FROM cairn_changes WHERE dev = ?1 AND number = ?2 AND field = ?3 AND op = 1",
        )?
        .query_row(params![dev, number, field], |r| r.get(0))
        .optional()?
        .map(ChangeBytes::Known))
}

/// Puts a record's writes in their shapes at the database's version, as the database holds
/// them: for history (`spec/migrations.md` section 6). `read` says of each write whether its
/// values are read: values the database does not keep are worked out again only for those.
pub(crate) fn apply_held_shapes(
    db: &Database,
    log: &mut RecordLog,
    collection: CollectionId,
    key: &str,
    read: &[bool],
) -> Result<()> {
    let held = load_held(db, log, collection, key, db.version)?;
    let wanted: Vec<(OutputKey, Vec<u8>)> = held
        .iter()
        .filter(|&(&w, _)| read[w])
        .flat_map(|(&w, held)| held.outputs.iter().map(move |(&field, c)| (w, field, c)))
        .filter(|(_, _, change)| stand_in::is_one(&change.value))
        .filter_map(|(w, field, change)| Some(((w, change.step?, field), change.value.clone())))
        .collect();
    let mut again = if wanted.is_empty() {
        HashMap::new()
    } else {
        outputs_again(db, log, collection, key, &wanted)?
    };
    for (w, held) in held {
        let write = &mut log.writes[w];
        write.kind = held.kind;
        for (field, mut change) in held.outputs {
            if stand_in::is_one(&change.value) && read[w] {
                // A value that cannot be worked out again shows as no change by the step.
                let Some(value) = again.remove(&(w, field)).flatten() else {
                    continue;
                };
                change.value = value;
            }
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
    sort(&mut changes);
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
    /// at version 1 and concurrent with B's own update. Gives how many states B computed.
    fn migrated_run(run: usize) -> u64 {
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
        counts.states
    }

    #[test]
    fn a_long_run_of_migrated_writes_computes_few_states() {
        let computed = migrated_run(60);
        assert!(computed <= 2 * 60 + 10, "{computed} states computed");
        let twice = migrated_run(120);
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

    /// Many groups of concurrent outputs, in a record two versions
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
}
