//! Merging one record from its writes, by the rules of `spec/merge-rules.md`
//! (`spec/storage.md` section 9.3).
//!
//! The steps:
//!
//! 1. The record's **current life**: its writes that no insert of the record saw.
//! 2. **Counter totals**: each device's additions in the current life.
//! 3. **Open deletes** and **unseen edits** decide whether the record exists, with the delete
//!    rule chosen from the competing writes (`spec/data-model.md` section 9.2).
//! 4. For each value field: its **current versions** (writes to it that no other write to it
//!    saw), the versions one migration step gave collapsed into one computed version
//!    (`spec/migrations.md` section 4.5), equal values counted as one, and the field's rule,
//!    chosen from the versions' recorded rules. `keepBoth` gives a conflict with a base;
//!    `lastWins` the latest version; a custom rule its function's result.
//! 5. For each set: the values some addition of which no removal of that value saw.
//!
//! Concurrency comes only from what each write saw ([`RecordLog::saw`]), never from clocks;
//! clocks only order writes.
//!
//! The merge works on any set of the record's writes, each in its shape at one schema version
//! ([`Input`]): the writes as stored, or as migrations translate them (`spec/migrations.md`
//! section 4). Translation needs the record as an older version shows it, from some of its
//! writes, so the same merge serves both.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use rusqlite::types::Value as SqlValue;

use crate::database::{Database, View};
use crate::encoding::cbor::{self, Item};
use crate::encoding::json::Json;
use crate::encoding::typed::{FieldValue, decode_field, sort_set, total_bytes};
use crate::error::{Error, ErrorKind, Result};
use crate::merge::custom::{CustomInput, RuleFailure, RuleFunction, Version};
use crate::merge::record_log::{LogChange, LogWrite, Prefix, RecordLog};
use crate::merge::rounds::Rounds;
use crate::merge::standing::{Competing, ON_DELETE_DELETE_WINS, ON_DELETE_KEEP_BOTH, Standing};
use crate::merge::{WriteId, to_value};
use crate::migrate::stand_in;
use crate::schema::chain::FieldId;
use crate::schema::{FieldDef, FieldType};
use crate::sort::{sort, sort_by};
use crate::storage::derived::{ConflictRow, Derived, role};
use crate::storage::{kind, op};
use crate::value::Value;

/// CBOR `null`.
const NULL: [u8; 1] = [0xf6];

fn corrupt(what: &str) -> Error {
    Error::new(ErrorKind::Storage, format!("the change log holds {what}"))
}

/// What a merge of translated writes asks of the translation, for the version and the current
/// life it merges.
pub(crate) trait Translation {
    /// Collapses the current versions of an output that one migration step gave
    /// (`spec/migrations.md` section 4.5).
    ///
    /// The computed value of `group`, two or more writes whose changes to `field` come from
    /// the step `(version, place)`: deterministic CBOR, `null` for unset. `None` if the group
    /// stays as it is: the step's inputs conflict, the record does not show, or the step fails.
    fn collapse(
        &self,
        group: &[usize],
        field: FieldId,
        step: (u32, u32),
    ) -> Result<Option<Vec<u8>>>;

    /// The value the step `(version, place)` gave `field` in write `w`, where the write's shape
    /// holds only its stand-in. `None` if it cannot be worked out again: the step, or a
    /// function or rule that feeds it, now fails or gives something else.
    fn output(
        &self,
        w: usize,
        field: FieldId,
        step: (u32, u32),
        stand_in: &[u8],
    ) -> Result<Option<Vec<u8>>>;

    /// Says that the merge needed a value that cannot be worked out again, and is not right.
    fn lose(&self);

    /// What [`Self::keep_base`] kept for `field` and `within`, if it is still held.
    fn known_base(&self, field: FieldId, within: &Prefix) -> Option<Base>;

    /// Keeps what `field` shows counted with only the writes of `within`: the base of a
    /// conflict whose versions all saw just those.
    fn keep_base(&self, field: FieldId, within: Prefix, base: &Base);
}

/// What a merge counts: some of a record's writes, each in its shape at one schema version.
pub(crate) struct Input<'a> {
    pub db: &'a Database,
    /// The collection in schema version `version`.
    pub view: &'a View<'a>,
    /// The schema version whose shapes `writes` are.
    pub version: u32,
    pub key: &'a str,
    /// The record's writes as stored, for what each saw and their order.
    pub log: &'a RecordLog,
    /// Each write in its shape at `version`, indexed as `log.writes`.
    pub writes: &'a [Rc<LogWrite>],
    /// The writes the merge counts, in write order.
    pub subset: &'a [usize],
    /// The translation that gave `writes`; `None` where no write has a step's change.
    pub translation: Option<&'a dyn Translation>,
    /// Whether custom rule failures are reported to the app (not for older versions' states).
    pub report: bool,
}

/// What a field shows.
#[derive(Clone, Debug)]
pub(crate) enum Shown {
    /// The value of one write (an index into the record's writes).
    Write(usize),
    /// A value that is no write's value: a custom rule's result or a computed version. `None`
    /// is unset.
    Value(Option<FieldValue>),
}

/// The base of a conflict (`spec/merge-rules.md` section 6.2, `spec/storage.md` section 8).
#[derive(Clone, Debug)]
pub(crate) enum Base {
    Absent,
    Write(usize),
    /// Deterministic CBOR of the value; `null` for unset.
    Value(Vec<u8>),
    /// The result of a custom rule that needs a value that cannot be worked out again
    /// ([`Translation::output`]).
    Unknown,
}

/// Why a custom rule gave no value.
enum Failed {
    /// The function failed, with its message.
    Rule(String),
    /// A value it takes cannot be worked out again ([`Translation::output`]).
    Unknown,
}

/// One current version of a field: a write's change, or a **computed version** that stands for
/// a group of writes of one migration step (`spec/migrations.md` section 4.5).
#[derive(Clone, Debug)]
struct Ver {
    /// The write; for a computed version, the latest of its group in write order.
    write: usize,
    /// A computed version's group and value.
    computed: Option<(Vec<usize>, Vec<u8>)>,
}

/// A field's merged state.
struct Evaluation {
    shown: Shown,
    /// For an open conflict: its versions (one per distinct value, in write order) and its base.
    conflict: Option<(Vec<Ver>, Base)>,
}

/// The rule that merges a field's current versions.
enum Chosen {
    KeepBoth,
    LastWins,
    Custom(String),
}

/// One record being merged.
struct Context<'a> {
    input: &'a Input<'a>,
    /// The writes of the current life, in write order, once they are needed.
    life: OnceCell<Vec<usize>>,
    /// What is known already of how the record stands after the writes merged.
    standing: Option<&'a Standing>,
}

/// Merges the writes of `input`: the record's derived rows.
pub(crate) fn merge(input: &Input<'_>) -> Result<Derived> {
    Context::new(input).derive()
}

/// How the record stands after the writes of `input`, which are those of `counted`, with the
/// current versions of the value fields `fields`.
pub(crate) fn standing(input: &Input<'_>, counted: Prefix, fields: &[FieldId]) -> Standing {
    let context = Context::new(input);
    let inserts: Vec<usize> = (input.subset.iter().copied())
        .filter(|&i| kind::is_insert(input.writes[i].kind))
        .collect();
    let open = context.open_deletes();
    Standing {
        counted,
        seen: input.log.seen_by_any(input.subset),
        ended: input.log.seen_by_any(&inserts),
        begun: context.begun(),
        open,
        current: fields
            .iter()
            .map(|&field| (field, input.log.unseen(&context.setting(field))))
            .filter(|(_, current)| !current.is_empty())
            .collect(),
    }
}

/// What value field `field` shows in a record that stands as `standing`, and whether it has an
/// open conflict. `input.subset` is not read. `None` if no write of the current life sets it.
pub(crate) fn show(
    input: &Input<'_>,
    standing: &Standing,
    field: FieldId,
) -> Result<Option<(Shown, bool)>> {
    let Some(current) = standing.current.get(&field) else {
        return Ok(None);
    };
    let record = Context {
        input,
        life: OnceCell::new(),
        standing: Some(standing),
    };
    let Some((path, _, def)) = input.view.value_fields().find(|(_, id, _)| *id == field) else {
        return Ok(None);
    };
    let context = FieldContext {
        record: &record,
        path,
        field,
        def,
    };
    context.show(current.clone(), &standing.counted).map(Some)
}

/// The value `shape`, write `w` in its shape, sets `field` to: deterministic CBOR, `null` for
/// unset. `None` if the shape does not keep it and it cannot be worked out again.
pub(crate) fn value_of<'w>(
    translation: Option<&dyn Translation>,
    shape: &'w LogWrite,
    w: usize,
    field: FieldId,
) -> Result<Option<Cow<'w, [u8]>>> {
    let Some(change) = shape.changes.get(&field) else {
        return Ok(Some(Cow::Borrowed(&NULL)));
    };
    match (change.step, translation) {
        (Some(step), Some(translation)) if stand_in::is_one(&change.value) => {
            let value = translation.output(w, field, step, &change.value)?;
            Ok(value.map(Cow::Owned))
        }
        _ => Ok(Some(Cow::Borrowed(&change.value))),
    }
}

/// The value of field `def` that `shown` stands for; `None` if unset. `of_write` gives the
/// bytes a write sets the field to.
pub(crate) fn shown_value<'w>(
    def: &FieldDef,
    shown: &Shown,
    of_write: impl FnOnce(usize) -> Result<Cow<'w, [u8]>>,
) -> Result<std::result::Result<Option<FieldValue>, Misfit>> {
    match shown {
        Shown::Write(w) => decode_or_misfit(&of_write(*w)?, def),
        Shown::Value(value) => Ok(Ok(value.clone())),
    }
}

/// A value that does not fit its field. No device takes one in (`spec/storage.md` section 5.5,
/// check 3), but a log written before that check covered removed fields can hold one.
pub(crate) struct Misfit;

/// A value as field `def` holds it, `None` for unset; or that it does not fit.
fn decode_or_misfit(
    bytes: &[u8],
    def: &FieldDef,
) -> Result<std::result::Result<Option<FieldValue>, Misfit>> {
    let item =
        cbor::decode(bytes).map_err(|_| corrupt("a value that is not deterministic CBOR"))?;
    if matches!(item, Item::Null) {
        return Ok(Ok(None));
    }
    Ok(decode_field(&item, def).map(Some).ok_or(Misfit))
}

/// A value as field `def` holds it; `None` for unset.
fn decode(bytes: &[u8], def: &FieldDef) -> Result<Option<FieldValue>> {
    decode_or_misfit(bytes, def)?.map_err(|Misfit| corrupt("a value that does not fit its field"))
}

/// The writes of the current life, in write order: those no insert saw.
fn current_life(input: &Input<'_>) -> Vec<usize> {
    let inserts: Vec<usize> = input
        .subset
        .iter()
        .copied()
        .filter(|&i| kind::is_insert(input.writes[i].kind))
        .collect();
    input.log.unseen_by(input.subset, &inserts)
}

impl<'a> Context<'a> {
    fn new(input: &'a Input<'a>) -> Self {
        Self {
            input,
            life: OnceCell::new(),
            standing: None,
        }
    }

    /// The writes merged, with those of their devices before them.
    fn counted(&self) -> Prefix {
        let mut counted = Prefix::default();
        for &w in self.input.subset {
            counted.add(self.write(w));
        }
        counted
    }

    /// The writes of the current life, in write order.
    fn life(&self) -> &[usize] {
        self.life.get_or_init(|| match self.standing {
            None => current_life(self.input),
            Some(standing) => {
                let mut life = self.input.log.members(&standing.counted);
                life.retain(|&w| !standing.ended.holds(self.write(w)));
                life
            }
        })
    }

    /// The writes of the current life that set value field `field`, in write order.
    fn setting(&self, field: FieldId) -> Vec<usize> {
        self.life()
            .iter()
            .copied()
            .filter(|&w| {
                self.write(w)
                    .changes
                    .get(&field)
                    .is_some_and(|c| c.op == op::SET)
            })
            .collect()
    }

    /// Whether the current life has an insert.
    fn begun(&self) -> bool {
        (self.life().iter()).any(|&w| kind::is_insert(self.write_kind(w)))
    }

    /// The edits of the current life some delete in `open` did not see, for the choice of the
    /// delete rule: every write but a delete is an edit.
    fn unseen_edits(&self, open: &[usize]) -> Option<Competing> {
        if open.is_empty() {
            return None;
        }
        let log = self.input.log;
        let seen = log.seen_by_all(&log.whole(), open);
        let unseen = (self.life().iter().copied())
            .filter(|&e| !kind::is_delete(self.write_kind(e)) && !seen.holds(self.write(e)));
        Competing::of(log, unseen)
    }

    fn write(&self, w: usize) -> &LogWrite {
        &self.input.writes[w]
    }

    fn write_kind(&self, w: usize) -> i64 {
        self.write(w).kind
    }

    fn derive(&self) -> Result<Derived> {
        let counters = self.counters()?;
        let Some(delete_conflicts) = self.existence() else {
            return Ok(Derived {
                counters,
                ..Derived::default()
            });
        };
        let mut columns = BTreeMap::new();
        let mut conflicts = Vec::new();
        for (path, field, def) in self.input.view.value_fields() {
            let column = match def.ty {
                FieldType::Counter => {
                    let mut sum: i128 = 0;
                    for (_, total) in counters.range((field, i64::MIN)..=(field, i64::MAX)) {
                        sum = sum
                            .checked_add(*total)
                            .ok_or_else(|| corrupt("a counter total beyond 128 bits"))?;
                    }
                    SqlValue::Blob(total_bytes(sum))
                }
                _ if def.is_set() => self.set(field, def)?,
                _ => self.value_field(path, field, def, &mut conflicts)?,
            };
            columns.insert(field, column);
        }
        sort(&mut conflicts);
        // Attachment changes to a collection whose attachments this version does not turn on
        // are kept, and merged once a version turns them on (`spec/storage.md` section 15.2).
        let (attachments, attachment_conflict) = if self.input.view.def.attachments.is_some() {
            super::attachments::merge(self.input.log, self.input.writes, self.life())
        } else {
            (Vec::new(), false)
        };
        Ok(Derived {
            row: Some(columns),
            conflict: !conflicts.is_empty() || !delete_conflicts.is_empty() || attachment_conflict,
            counters,
            conflicts,
            delete_conflicts,
            attachments,
            ..Derived::default()
        })
    }

    /// Each device's counter additions in the current life, those that are not 0.
    fn counters(&self) -> Result<BTreeMap<(FieldId, i64), i128>> {
        let mut out: BTreeMap<(FieldId, i64), i128> = BTreeMap::new();
        for (_, field, def) in self.input.view.value_fields() {
            if def.ty != FieldType::Counter {
                continue;
            }
            for &w in self.life() {
                let write = self.write(w);
                let Some(change) = write.changes.get(&field).filter(|c| c.op == op::ADD) else {
                    continue;
                };
                let amount = cbor::decode(&change.value)
                    .ok()
                    .and_then(|item| item.as_i64())
                    .ok_or_else(|| corrupt("a counter amount that is not a 64-bit integer"))?;
                let total = out.entry((field, write.dev)).or_insert(0);
                *total = total
                    .checked_add(i128::from(amount))
                    .ok_or_else(|| corrupt("a counter total beyond 128 bits"))?;
            }
        }
        out.retain(|_, total| *total != 0);
        Ok(out)
    }

    /// The deletes of the current life that are open, in write order: those no write that closes
    /// them saw.
    fn open_deletes(&self) -> Vec<usize> {
        let (by_users, by_migrations): (Vec<usize>, Vec<usize>) = self
            .life()
            .iter()
            .copied()
            .filter(|&d| kind::is_delete(self.write_kind(d)))
            .partition(|&d| self.write_kind(d) == kind::DELETE);
        let mut open = Vec::new();
        for (deletes, by_user) in [(by_users, true), (by_migrations, false)] {
            if deletes.is_empty() {
                continue;
            }
            let closing: Vec<usize> = self
                .input
                .subset
                .iter()
                .copied()
                .filter(|&x| self.closes(x, by_user))
                .collect();
            open.extend(self.input.log.unseen_by(&deletes, &closing));
        }
        open.sort_unstable();
        open
    }

    /// Whether write `x` closes the deletes it saw (`spec/storage.md` section 9.3), those
    /// `by_user` or those by migrations: a migration delete is closed by any insert, delete or
    /// keep; a user's delete only by a write whose stored kind is an insert, a delete or a keep,
    /// or by an insert a migration deleted.
    fn closes(&self, x: usize, by_user: bool) -> bool {
        let x_kind = self.write_kind(x);
        if by_user {
            matches!(
                self.write(x).stored_kind,
                kind::INSERT | kind::DELETE | kind::KEEP
            ) || x_kind == kind::MIGRATION_INSERT_DELETE
        } else {
            matches!(
                x_kind,
                kind::INSERT
                    | kind::DELETE
                    | kind::KEEP
                    | kind::MIGRATION_INSERT_DELETE
                    | kind::MIGRATION_DELETE
                    | kind::MIGRATION_KEEP
            )
        }
    }

    /// Whether the record exists (`spec/merge-rules.md` section 8.1): `None` if it does not,
    /// otherwise the open deletes of its delete conflict (empty without one).
    fn existence(&self) -> Option<Vec<(i64, i64)>> {
        if !self.begun() {
            return None;
        }
        // A device's delete closes its earlier ones of the same kind, so there are at most two
        // open ones for each device, however many writes the record has.
        let open = self.open_deletes();
        if open.is_empty() {
            return Some(Vec::new());
        }
        // The delete rule, chosen from the competing writes as a merge rule is.
        let rule = self.unseen_edits(&open)?.rule_with(self.input.log, &open);
        match rule {
            ON_DELETE_KEEP_BOTH => {
                let mut rows: Vec<(i64, i64)> = open
                    .iter()
                    .map(|&d| (self.write(d).dev, self.write(d).number))
                    .collect();
                sort(&mut rows);
                Some(rows)
            }
            ON_DELETE_DELETE_WINS => None,
            _ => Some(Vec::new()),
        }
    }

    /// A set's column: each value some addition of which no removal of it saw
    /// (`spec/merge-rules.md` section 5.4).
    fn set(&self, field: FieldId, def: &FieldDef) -> Result<SqlValue> {
        let item_def = FieldDef {
            ty: FieldType::from_item(def.items),
            ..def.clone()
        };
        let mut additions: Vec<(usize, Vec<u8>, FieldValue)> = Vec::new();
        // By each removed value's bytes: the writes that removed it, and those that added it.
        let mut removals: HashMap<Vec<u8>, (Vec<usize>, Vec<usize>)> = HashMap::new();
        for &w in self.life() {
            let Some(change) = self.write(w).changes.get(&field) else {
                continue;
            };
            let item = cbor::decode(&change.value)
                .map_err(|_| corrupt("a value that is not deterministic CBOR"))?;
            match change.op {
                op::SET => {
                    let Some(FieldValue::Array(items)) = decode_field(&item, def) else {
                        return Err(corrupt("a set's starting values that do not fit it"));
                    };
                    for value in items {
                        additions.push((w, value.to_cbor(), value));
                    }
                }
                op::SET_ADD | op::SET_REMOVE => {
                    let value = decode_field(&item, &item_def)
                        .ok_or_else(|| corrupt("a set value that does not fit it"))?;
                    if change.op == op::SET_ADD {
                        additions.push((w, value.to_cbor(), value));
                    } else {
                        removals.entry(value.to_cbor()).or_default().0.push(w);
                    }
                }
                _ => return Err(corrupt("a change that does not fit a set")),
            }
        }
        // Only removed values are grouped: a set may start with very many values, and a map of
        // them all would take much more memory than they do.
        for (w, bytes, _) in &additions {
            if let Some((_, added)) = removals.get_mut(bytes) {
                added.push(*w);
            }
        }
        // What is left are the values every addition of which some removal saw.
        removals.retain(|_, (removed, added)| self.input.log.unseen_by(added, removed).is_empty());
        let mut items: Vec<FieldValue> = additions
            .into_iter()
            .filter(|(_, bytes, _)| !removals.contains_key(bytes))
            .map(|(_, _, value)| value)
            .collect();
        sort_set(&mut items);
        Ok(SqlValue::Text(
            Json::Array(items.iter().map(FieldValue::to_json).collect()).to_canonical(),
        ))
    }

    /// A value field's column, and its conflict rows if it has an open conflict.
    fn value_field(
        &self,
        path: &str,
        field: FieldId,
        def: &FieldDef,
        conflicts: &mut Vec<ConflictRow>,
    ) -> Result<SqlValue> {
        let candidates = self.setting(field);
        if candidates.is_empty() {
            // No write in the record's current life: the default of this version.
            return Ok(def
                .default
                .as_ref()
                .map_or(SqlValue::Null, FieldValue::to_sql));
        }
        let field_ctx = FieldContext {
            record: self,
            path,
            field,
            def,
        };
        let evaluation = field_ctx.evaluate(&candidates)?;
        if let Some((versions, base)) = &evaluation.conflict {
            for version in versions {
                let write = self.write(version.write);
                conflicts.push(ConflictRow {
                    field,
                    role: if version.computed.is_some() {
                        role::COMPUTED
                    } else {
                        role::VERSION
                    },
                    dev: Some(write.dev),
                    number: Some(write.number),
                    value: version.computed.as_ref().map(|(_, bytes)| bytes.clone()),
                });
            }
            match base {
                Base::Absent => {}
                Base::Write(w) => {
                    let write = self.write(*w);
                    conflicts.push(ConflictRow {
                        field,
                        role: role::BASE_WRITE,
                        dev: Some(write.dev),
                        number: Some(write.number),
                        value: None,
                    });
                }
                Base::Value(_) | Base::Unknown => conflicts.push(ConflictRow {
                    field,
                    role: role::BASE_VALUE,
                    dev: None,
                    number: None,
                    value: Some(match base {
                        Base::Value(bytes) => bytes.clone(),
                        _ => stand_in::UNKNOWN.to_vec(),
                    }),
                }),
            }
        }
        let value = match evaluation.shown {
            Shown::Write(w) => {
                if let Some(bytes) = field_ctx.bytes_of(w)? {
                    field_ctx.decode(&bytes)?
                } else {
                    field_ctx.lose();
                    None
                }
            }
            Shown::Value(value) => value,
        };
        Ok(value.as_ref().map_or(SqlValue::Null, FieldValue::to_sql))
    }
}

/// The latest of a field's current versions, which are in write order.
fn latest(versions: &[Ver]) -> Result<&Ver> {
    versions
        .last()
        .ok_or_else(|| corrupt("a field with writes but no current version"))
}

/// What a field shows, as the base of a conflict above it.
fn base_of(shown: Shown) -> Base {
    match shown {
        Shown::Write(w) => Base::Write(w),
        Shown::Value(value) => Base::Value(value.map_or_else(|| NULL.to_vec(), |v| v.to_cbor())),
    }
}

/// One value field of the record being merged.
struct FieldContext<'a> {
    record: &'a Context<'a>,
    path: &'a str,
    field: FieldId,
    def: &'a FieldDef,
}

impl FieldContext<'_> {
    fn change(&self, w: usize) -> Option<&LogChange> {
        self.record.write(w).changes.get(&self.field)
    }

    fn bytes_of(&self, w: usize) -> Result<Option<Cow<'_, [u8]>>> {
        let translation = self.record.input.translation;
        value_of(translation, self.record.write(w), w, self.field)
    }

    fn bytes<'v>(&'v self, v: &'v Ver) -> Result<Option<Cow<'v, [u8]>>> {
        match &v.computed {
            Some((_, bytes)) => Ok(Some(Cow::Borrowed(bytes))),
            None => self.bytes_of(v.write),
        }
    }

    /// The value of a version, or what stands for it.
    fn stored<'v>(&'v self, v: &'v Ver) -> &'v [u8] {
        match &v.computed {
            Some((_, bytes)) => bytes,
            None => self.change(v.write).map_or(&NULL, |c| &c.value),
        }
    }

    /// Says that a value the merge needed cannot be worked out again.
    fn lose(&self) {
        if let Some(translation) = self.record.input.translation {
            translation.lose();
        }
    }

    /// The version a change counts as made under (`spec/storage.md` section 13).
    fn made(&self, v: &Ver) -> u32 {
        self.change(v.write)
            .map_or(self.record.write(v.write).schema, |c| c.made)
    }

    /// A value as the field holds it; `None` for unset.
    fn decode(&self, bytes: &[u8]) -> Result<Option<FieldValue>> {
        decode(bytes, self.def)
    }

    fn shown_of(&self, v: &Ver) -> Result<Shown> {
        Ok(match &v.computed {
            Some((_, bytes)) => Shown::Value(self.decode(bytes)?),
            None => Shown::Write(v.write),
        })
    }

    /// The current versions: the writes `current`, in write order, each group of one migration
    /// step collapsed into a computed version where it can be (`spec/migrations.md`
    /// section 4.5). Equal values are not counted as one yet.
    fn versions(&self, current: Vec<usize>) -> Result<Vec<Ver>> {
        let log = self.record.input.log;
        let plain = |w: usize| Ver {
            write: w,
            computed: None,
        };
        let Some(hook) = self.record.input.translation else {
            return Ok(current.into_iter().map(plain).collect());
        };
        let mut groups: BTreeMap<(u32, u32), Vec<usize>> = BTreeMap::new();
        for &w in &current {
            if let Some(step) = self.change(w).and_then(|c| c.step) {
                groups.entry(step).or_default().push(w);
            }
        }
        let mut out: Vec<Ver> = Vec::with_capacity(current.len());
        let mut collapsed: Vec<usize> = Vec::new();
        for (step, group) in groups {
            if group.len() < 2 {
                continue;
            }
            if let Some(bytes) = hook.collapse(&group, self.field, step)? {
                let latest = *group
                    .iter()
                    .max_by(|&&a, &&b| log.writes[a].order(&log.writes[b]))
                    .ok_or_else(|| corrupt("an empty group of a step"))?;
                collapsed.extend(&group);
                out.push(Ver {
                    write: latest,
                    computed: Some((group, bytes)),
                });
            }
        }
        out.extend(
            current
                .into_iter()
                .filter(|w| !collapsed.contains(w))
                .map(plain),
        );
        sort_by(&mut out, |a, b| {
            log.writes[a.write].order(&log.writes[b.write])
        });
        Ok(out)
    }

    /// Equal values count as one: the latest of them stands for them all.
    fn distinct(&self, versions: &[Ver]) -> Vec<Ver> {
        let mut out: Vec<Ver> = Vec::new();
        let mut values: Vec<Cow<'_, [u8]>> = Vec::new();
        let short = versions.iter().any(|v| stand_in::is_one(self.stored(v)));
        for v in versions.iter().rev() {
            let mut value = Cow::Borrowed(self.stored(v));
            if short {
                value = stand_in::short(self.stored(v));
            }
            if !values.contains(&value) {
                values.push(value);
                out.push(v.clone());
            }
        }
        out.reverse();
        out
    }

    /// The merged state of the field, counting only `candidates`: writes to it, in write order.
    fn evaluate(&self, candidates: &[usize]) -> Result<Evaluation> {
        let all = self.versions(self.record.input.log.unseen(candidates))?;
        let versions = self.distinct(&all);
        let shown = self.shown_of(latest(&all)?)?;
        if versions.len() == 1 {
            return Ok(Evaluation {
                shown,
                conflict: None,
            });
        }
        let keep_both = |base| Evaluation {
            shown: shown.clone(),
            conflict: Some((versions.clone(), base)),
        };
        match self.choose_rule(&all) {
            Chosen::LastWins => Ok(Evaluation {
                shown: shown.clone(),
                conflict: None,
            }),
            Chosen::KeepBoth => Ok(keep_both(self.base(
                &self.record.counted(),
                || candidates.to_vec(),
                &all,
            )?)),
            Chosen::Custom(name) => {
                let base = self.base(&self.record.counted(), || candidates.to_vec(), &all)?;
                let Some(function) = self.record.input.db.rules.get(&name) else {
                    // Not registered on this device: keepBoth until it is.
                    return Ok(keep_both(base));
                };
                match self.call_custom(&name, function.as_ref(), &base, &versions)? {
                    Ok(value) => Ok(Evaluation {
                        shown: Shown::Value(value),
                        conflict: None,
                    }),
                    Err(failed) => {
                        let message = match failed {
                            Failed::Rule(message) => message,
                            // The conflict stays open until the value can be worked out.
                            Failed::Unknown => {
                                "a value it needs cannot be worked out again by its migration step"
                                    .to_owned()
                            }
                        };
                        if self.record.input.report {
                            self.record.input.db.report_rule_failure(RuleFailure {
                                collection: self.record.input.view.name.to_owned(),
                                key: self.record.input.key.to_owned(),
                                field: self.path.to_owned(),
                                rule: format!("custom:{name}"),
                                message,
                            });
                        }
                        Ok(keep_both(base))
                    }
                }
            }
        }
    }

    /// What the field shows and whether it is in open conflict, given its current versions
    /// before collapsing: as [`Self::evaluate`] gives them, but without the conflict, whose
    /// base only a registered custom rule needs. Its failures are not reported here.
    fn show(&self, current: Vec<usize>, counted: &Prefix) -> Result<(Shown, bool)> {
        let all = self.versions(current)?;
        let versions = self.distinct(&all);
        let shown = self.shown_of(latest(&all)?)?;
        if versions.len() == 1 || matches!(self.choose_rule(&all), Chosen::LastWins) {
            return Ok((shown, false));
        }
        let Some((name, function)) = self.registered_rule(&all) else {
            return Ok((shown, true));
        };
        let base = self.base(counted, || self.record.setting(self.field), &all)?;
        let (shown, conflict) = match self.call_custom(name, function, &base, &versions)? {
            Ok(value) => (Shown::Value(value), false),
            Err(failed) => {
                if matches!(failed, Failed::Unknown) {
                    self.lose();
                }
                (shown, true)
            }
        };
        // It is the base of the next round.
        if let Some(translation) = self.record.input.translation {
            translation.keep_base(self.field, counted.clone(), &base_of(shown.clone()));
        }
        Ok((shown, conflict))
    }

    /// The rule of the current versions (`spec/data-model.md` section 9.2): `keepBoth` if any
    /// was made under it, otherwise the rule of the newest schema version among them.
    fn choose_rule(&self, current: &[Ver]) -> Chosen {
        let log = self.record.input.log;
        let rule_of = |v: &Ver| self.change(v.write).and_then(|c| c.rule.as_deref());
        if current
            .iter()
            .any(|v| matches!(rule_of(v), None | Some("keepBoth")))
        {
            return Chosen::KeepBoth;
        }
        let newest = current.iter().max_by(|a, b| {
            self.made(a)
                .cmp(&self.made(b))
                .then_with(|| log.writes[a.write].order(&log.writes[b.write]))
        });
        match newest.and_then(rule_of) {
            Some("lastWins") => Chosen::LastWins,
            Some(name) => name
                .strip_prefix("custom:")
                .map_or(Chosen::KeepBoth, |n| Chosen::Custom(n.to_owned())),
            None => Chosen::KeepBoth,
        }
    }

    /// The base: the field's value counted with only the writes every current version saw. At
    /// an earlier round, those are also among the writes every later round's versions saw, which
    /// matters only where a faulty device's `saw` leaves some out.
    ///
    /// Where those are in conflict under a registered custom rule, their value depends on a base
    /// of their own, and so on back, once for each round of conflict. The number of rounds
    /// comes from the writes received, so they are not worked out inside one another: this goes
    /// back to the oldest base that needs no other, then runs the rule for each round, oldest
    /// first.
    ///
    /// `counted` holds the writes the merge counts, and `candidates` gives those of the current
    /// life that set the field.
    fn base(
        &self,
        counted: &Prefix,
        candidates: impl FnOnce() -> Vec<usize>,
        current: &[Ver],
    ) -> Result<Base> {
        let translation = self.record.input.translation;
        let known = |within: &Prefix| translation.and_then(|t| t.known_base(self.field, within));
        let mut within = self.seen_by_all(counted, current);
        if let Some(base) = known(&within) {
            return Ok(base);
        }
        let rounds = Rounds::new(self.record.input.log, &candidates());
        // The rounds whose rule still waits for its base, latest first.
        let mut waiting: Vec<(&str, &RuleFunction, Vec<Ver>, Prefix)> = Vec::new();
        let mut base = loop {
            if let Some(base) = known(&within) {
                break base;
            }
            let below = rounds.current(&within);
            if below.is_empty() {
                let of = waiting.last().map_or(current, |(_, _, all, _)| all);
                break self.base_without_write(&within, of);
            }
            let all = self.versions(below)?;
            match self.registered_rule(&all) {
                Some((name, function)) if self.distinct(&all).len() > 1 => {
                    let next = self.seen_by_all(&within, &all);
                    waiting.push((name, function, all, std::mem::replace(&mut within, next)));
                }
                // Only a registered custom rule needs the base: any other shows the latest.
                _ => {
                    let base = base_of(self.shown_of(latest(&all)?)?);
                    if let Some(translation) = translation {
                        translation.keep_base(self.field, within, &base);
                    }
                    break base;
                }
            }
        };
        // A failure of the function is not reported here: the value is only a base of a later
        // conflict.
        while let Some((name, function, all, within)) = waiting.pop() {
            let versions = self.distinct(&all);
            base = match self.call_custom(name, function, &base, &versions)? {
                Ok(value) => base_of(Shown::Value(value)),
                Err(Failed::Rule(_)) => base_of(self.shown_of(latest(&all)?)?),
                // What the rule gave in this round is unknown, and so is each round after it.
                Err(Failed::Unknown) => Base::Unknown,
            };
            if let Some(translation) = translation {
                translation.keep_base(self.field, within, &base);
            }
        }
        Ok(base)
    }

    /// The writes of `within` that every version saw.
    fn seen_by_all(&self, within: &Prefix, versions: &[Ver]) -> Prefix {
        // A computed version saw what every write of its group saw.
        let writes: Vec<usize> = versions
            .iter()
            .flat_map(|v| match &v.computed {
                Some((group, _)) => group.as_slice(),
                None => std::slice::from_ref(&v.write),
            })
            .copied()
            .collect();
        self.record.input.log.seen_by_all(within, &writes)
    }

    /// The base when no write that all of `current` saw, those of `seen`, sets the field: if
    /// the record existed before them, the field's default, if it has one, of the oldest
    /// version they count as made under.
    fn base_without_write(&self, seen: &Prefix, current: &[Ver]) -> Base {
        let input = self.record.input;
        let mut life = self.record.life().iter();
        if !life.any(|&w| seen.holds(&input.log.writes[w])) {
            return Base::Absent;
        }
        let oldest = current
            .iter()
            .map(|v| self.made(v))
            .min()
            .unwrap_or(input.version)
            .min(input.version);
        match input.db.default_in(oldest, input.view, self.field) {
            Some(value) => Base::Value(value.to_cbor()),
            None => Base::Absent,
        }
    }

    /// The custom rule that merges `current`, if it is one and the app registered it: its name
    /// and function.
    fn registered_rule(&self, current: &[Ver]) -> Option<(&str, &RuleFunction)> {
        let Chosen::Custom(name) = self.choose_rule(current) else {
            return None;
        };
        let rules = &self.record.input.db.rules;
        let (name, function) = rules.get_key_value(&name)?;
        Some((name, function.as_ref()))
    }

    /// The base's value, or why the rule cannot be given it.
    fn base_value(&self, base: &Base) -> Result<std::result::Result<Value, Failed>> {
        match base {
            Base::Absent => Ok(Ok(to_value(None, self.def))),
            Base::Write(w) => self.rule_input(self.bytes_of(*w)?),
            Base::Value(bytes) => self.rule_input(Some(Cow::Borrowed(bytes))),
            Base::Unknown => Ok(Err(Failed::Unknown)),
        }
    }

    /// A value given to a custom rule, or why it cannot be: `bytes` is `None` if it cannot be
    /// worked out again, and a value that does not fit the field fails the rule.
    fn rule_input(
        &self,
        bytes: Option<Cow<'_, [u8]>>,
    ) -> Result<std::result::Result<Value, Failed>> {
        let Some(bytes) = bytes else {
            return Ok(Err(Failed::Unknown));
        };
        Ok(match decode_or_misfit(&bytes, self.def)? {
            Ok(value) => Ok(to_value(value, self.def)),
            Err(Misfit) => Err(Failed::Rule("a value does not fit the field".to_owned())),
        })
    }

    /// Runs a custom rule. The outer error is a storage failure; the inner one, the
    /// function's failure or a value it cannot be given, which makes the field `keepBoth`
    /// (`spec/merge-rules.md` section 5.6).
    fn call_custom(
        &self,
        name: &str,
        function: &RuleFunction,
        base: &Base,
        versions: &[Ver],
    ) -> Result<std::result::Result<Option<FieldValue>, Failed>> {
        let base = match self.base_value(base)? {
            Ok(base) => base,
            Err(failed) => return Ok(Err(failed)),
        };
        let mut inputs = Vec::with_capacity(versions.len());
        for v in versions {
            let write = self.record.write(v.write);
            let value = match self.rule_input(self.bytes(v)?)? {
                Ok(value) => value,
                Err(failed) => return Ok(Err(failed)),
            };
            inputs.push(Version {
                value,
                author: None,
                device: write.device,
                time: write.wall,
                write: WriteId {
                    device: write.device,
                    number: u64::try_from(write.number).unwrap_or(0),
                },
            });
        }
        let input = CustomInput {
            collection: self.record.input.view.name,
            field: self.path,
            base: &base,
            versions: &inputs,
        };
        let result = match function(&input) {
            Ok(Value::Null) if !self.def.required => Ok(None),
            Ok(Value::Null) => Err(format!(
                "custom:{name} returned no value for a required field"
            )),
            Ok(value) => crate::encoding::typed::coerce(&value, self.def, self.path)
                .map(Some)
                .map_err(|e| format!("custom:{name} returned a value that does not fit: {e}")),
            Err(message) => Err(message),
        };
        Ok(result.map_err(Failed::Rule))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use super::*;
    use crate::test_random::Random;
    use crate::{Location, Schema, TestPlatform};

    fn open() -> Database {
        let schema = Schema::parse(
            r#"{"version": 1, "collections": {"notes": {"primaryKey": "id", "fields": {
                "id": {"type": "string"},
                "tags": {"type": "array", "items": "string", "conflicts": "set"}}}}}"#,
        )
        .unwrap();
        let platform = Box::new(Arc::new(TestPlatform::new(1_000, 1)));
        Database::open(Location::Memory, "test", &[schema], platform).unwrap()
    }

    /// The field id of `tags`.
    fn tags(view: &View<'_>) -> FieldId {
        view.value_fields().next().unwrap().1
    }

    /// Write `place` of a log made by hand: number `number` of device `dev`.
    fn write(place: usize, dev: u8, number: i64, txn: i64, write_kind: i64) -> LogWrite {
        LogWrite {
            dev: i64::from(dev),
            number,
            device: [dev; 16],
            wall: i64::try_from(place).unwrap(),
            count: 0,
            kind: write_kind,
            stored_kind: match write_kind {
                kind::MIGRATION_INSERT_DELETE => kind::INSERT,
                kind::MIGRATION_DELETE | kind::MIGRATION_KEEP => kind::UPDATE,
                stored => stored,
            },
            on_delete: 1,
            schema: 1,
            txn,
            changes: BTreeMap::new(),
            attachments: BTreeMap::new(),
        }
    }

    fn change(op: i64, value: &FieldValue) -> LogChange {
        LogChange {
            op,
            rule: None,
            value: value.to_cbor(),
            made: 1,
            step: None,
        }
    }

    fn tag(n: usize) -> FieldValue {
        FieldValue::Str(format!("t{n}"))
    }

    /// Runs `check` on the writes `subset` of `log` as version 1 shows them.
    fn with_input<T>(
        db: &Database,
        log: &RecordLog,
        subset: &[usize],
        check: impl FnOnce(&Input<'_>) -> T,
    ) -> T {
        let view = db.view("notes").unwrap();
        let writes: Vec<Rc<LogWrite>> = log.writes.iter().cloned().map(Rc::new).collect();
        check(&Input {
            db,
            view: &view,
            version: 1,
            key: "k",
            log,
            writes: &writes,
            subset,
            translation: None,
            report: false,
        })
    }

    /// Every write of `log`.
    fn all(log: &RecordLog) -> Vec<usize> {
        (0..log.writes.len()).collect()
    }

    /// The current life, the open deletes and the set's values, each by its definition: one
    /// pair of writes at a time.
    fn by_definition(input: &Input<'_>, field: FieldId) -> (Vec<usize>, Vec<usize>, String) {
        let all = input.subset;
        let saw = |a: usize, b: usize| input.log.saw(a, b);
        let life: Vec<usize> = all
            .iter()
            .copied()
            .filter(|&w| {
                !all.iter()
                    .any(|&i| kind::is_insert(input.writes[i].kind) && saw(i, w))
            })
            .collect();
        // The kinds that close a delete it saw, written out as `spec/storage.md` section 9.3
        // gives them.
        let closes = |x: usize, d: usize| {
            let (made, stored) = (input.writes[x].kind, input.writes[x].stored_kind);
            if input.writes[d].kind == kind::DELETE {
                [kind::INSERT, kind::DELETE, kind::KEEP].contains(&stored)
                    || made == kind::MIGRATION_INSERT_DELETE
            } else {
                [
                    kind::INSERT,
                    kind::DELETE,
                    kind::KEEP,
                    kind::MIGRATION_INSERT_DELETE,
                    kind::MIGRATION_DELETE,
                    kind::MIGRATION_KEEP,
                ]
                .contains(&made)
            }
        };
        let open = life
            .iter()
            .copied()
            .filter(|&d| kind::is_delete(input.writes[d].kind))
            .filter(|&d| !all.iter().any(|&x| saw(x, d) && closes(x, d)))
            .collect();
        let change_of = |w: usize| input.writes[w].changes.get(&field);
        let mut values: Vec<String> = Vec::new();
        for &a in &life {
            let Some(added) = change_of(a).filter(|c| c.op != op::SET_REMOVE) else {
                continue;
            };
            let items = match cbor::decode(&added.value).unwrap() {
                Item::Array(items) => items,
                item => vec![item],
            };
            for item in items {
                let Item::Text(text) = item else {
                    panic!("a tag that is not text")
                };
                let bytes = FieldValue::Str(text.clone()).to_cbor();
                let removed = life.iter().any(|&r| {
                    saw(r, a)
                        && change_of(r).is_some_and(|c| c.op == op::SET_REMOVE && c.value == bytes)
                });
                if !removed {
                    values.push(text);
                }
            }
        }
        sort(&mut values);
        values.dedup();
        (life, open, serde_json::to_string(&values).unwrap())
    }

    /// A random log whose writes add, remove and set values of the set `field`, each device's in
    /// transactions of one to four writes.
    fn random_log(rng: &mut Random, field: FieldId) -> RecordLog {
        let devices = 1 + rng.below(5);
        let inserts = [2, 10, 40][rng.below(3)];
        let mut held = vec![0_i64; devices];
        let (mut writes, mut vectors) = (Vec::new(), HashMap::new());
        // The running transaction: its device, its number and how many writes it still gets.
        let (mut dev, mut txn, mut left) = (0, 0, 0);
        for place in 0..=rng.below(90) {
            if left == 0 {
                dev = rng.below(devices);
                txn += 1;
                left = 1 + rng.below(4);
                let mut vector = HashMap::new();
                for (other, &number) in held.iter().enumerate() {
                    if other != dev && number > 0 && rng.chance(50) {
                        let seen = 1 + rng.below(usize::try_from(number).unwrap());
                        vector.insert(i64::try_from(other).unwrap(), i64::try_from(seen).unwrap());
                    }
                }
                vectors.insert(txn, vector);
            }
            left -= 1;
            held[dev] += 1;
            let write_kind = if rng.chance(inserts) {
                *rng.pick(&[kind::INSERT, kind::MIGRATION_INSERT_DELETE])
            } else {
                *rng.pick(&[
                    kind::UPDATE,
                    kind::UPDATE,
                    kind::UPDATE,
                    kind::DELETE,
                    kind::RESOLVE,
                    kind::KEEP,
                    kind::MIGRATION_DELETE,
                    kind::MIGRATION_KEEP,
                ])
            };
            let mut made = write(
                place,
                u8::try_from(dev).unwrap(),
                held[dev],
                txn,
                write_kind,
            );
            let tagged = if kind::is_insert(write_kind) {
                Some(change(op::SET, &FieldValue::Array(vec![tag(0), tag(1)])))
            } else if rng.chance(80) {
                let which = *rng.pick(&[op::SET_ADD, op::SET_REMOVE]);
                Some(change(which, &tag(rng.below(4))))
            } else {
                None
            };
            made.changes.extend(tagged.map(|c| (field, c)));
            writes.push(made);
        }
        RecordLog::of(writes, vectors)
    }

    #[test]
    fn life_open_deletes_and_sets_are_those_of_the_definition() {
        let db = open();
        let field = tags(&db.view("notes").unwrap());
        let mut rng = Random(11);
        // How many cases had each result worth comparing.
        let (mut ended, mut opened, mut closed, mut removed) = (0, 0, 0, 0);
        for case in 0..1_500 {
            let log = random_log(&mut rng, field);
            let whole = all(&log);
            let some = [30, 70].map(|percent| -> Vec<usize> {
                whole
                    .iter()
                    .copied()
                    .filter(|_| rng.chance(percent))
                    .collect()
            });
            let mut check = |input: &Input<'_>| {
                let (life, open, values) = by_definition(input, field);
                let context = Context::new(input);
                assert_eq!(context.life(), life, "case {case}: the current life");
                assert_eq!(context.open_deletes(), open, "case {case}: open deletes");
                let (_, _, def) = input.view.value_fields().next().unwrap();
                assert_eq!(
                    context.set(field, def).unwrap(),
                    SqlValue::Text(values.clone()),
                    "case {case}: the set"
                );
                let deletes = life
                    .iter()
                    .filter(|&&d| kind::is_delete(input.writes[d].kind))
                    .count();
                ended += u32::from(life.len() < input.subset.len());
                opened += u32::from(!open.is_empty());
                closed += u32::from(open.len() < deletes);
                removed += u32::from(values.len() < r#"["t0","t1"]"#.len());
            };
            for subset in [&whole, &some[0], &some[1]] {
                with_input(&db, &log, subset, &mut check);
            }
        }
        assert!(
            ended.min(opened).min(closed).min(removed) > 300,
            "{ended} {opened} {closed} {removed}"
        );
    }

    /// Gives the kind and the set change of the write at a place of a log.
    type Make<'a> = &'a dyn Fn(usize) -> (i64, Option<LogChange>);

    /// How often a merge of `log` looks at what a write saw.
    fn looks(db: &Database, log: &RecordLog) -> u64 {
        let before = log.looks.get();
        with_input(db, log, &all(log), |input| merge(input).unwrap());
        log.looks.get() - before
    }

    /// One transaction with `count` writes of each kind that was compared with every other:
    /// a merge looks at each a few times, not at each pair.
    #[test]
    fn a_merge_grows_linearly_with_the_writes_of_a_transaction() {
        let db = open();
        let field = tags(&db.view("notes").unwrap());
        let one_transaction = |count: usize, make: Make<'_>| {
            let mut writes = vec![write(0, 1, 1, 0, kind::INSERT)];
            for place in 1..=count {
                let (write_kind, tagged) = make(place);
                let mut made = write(place, 2, i64::try_from(place).unwrap(), 1, write_kind);
                made.changes.extend(tagged.map(|c| (field, c)));
                writes.push(made);
            }
            RecordLog::of(
                writes,
                HashMap::from([(0, HashMap::new()), (1, HashMap::from([(1, 1)]))]),
            )
        };
        let cases: [(&str, Make<'_>); 5] = [
            ("deletes", &|_| (kind::DELETE, None)),
            ("migration deletes", &|_| (kind::MIGRATION_DELETE, None)),
            ("inserts", &|_| (kind::INSERT, None)),
            ("one value added and removed", &|n| {
                let which = [op::SET_ADD, op::SET_REMOVE][n % 2];
                (kind::UPDATE, Some(change(which, &tag(0))))
            }),
            ("many values added and removed", &|n| {
                let which = [op::SET_ADD, op::SET_REMOVE][n % 2];
                (kind::UPDATE, Some(change(which, &tag(n / 2))))
            }),
        ];
        for (what, make) in cases {
            let (one, two) = (
                looks(&db, &one_transaction(1_000, make)),
                looks(&db, &one_transaction(2_000, make)),
            );
            assert!(one <= 10 * 1_000, "{what}: {one} looks at 1,000 writes");
            assert!(two <= 2 * one + 10, "{what}: {one} looks, then {two}");
        }
    }
}
