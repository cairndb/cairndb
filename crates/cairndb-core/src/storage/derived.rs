//! A record's derived rows (`spec/storage.md` sections 7 and 8): computing them from the change
//! log, writing them, and checking that the tables hold what the log gives.
//!
//! The computation itself, by the merge rules, is [`crate::merge::record::compute`]. Every write,
//! local or received, computes the records it touched again from the log, so the derived tables
//! are always a function of the log (`spec/storage.md` section 1). The one exception is the
//! common local edit, which updates the rows it changes in place ([`local_edit`]) with the same
//! result.

use crate::migrate::Reuse;
use std::collections::{BTreeMap, BTreeSet};

use rusqlite::types::Value as SqlValue;
use rusqlite::{OptionalExtension, params, params_from_iter};

use crate::database::{Database, View};
use crate::encoding::cbor::{self, Item};
use crate::encoding::typed::{decode_field, total_bytes, total_from_bytes};
use crate::error::{Error, ErrorKind, Result, err};
use crate::schema::FieldType;
use crate::schema::chain::{CollectionId, FieldId};
use crate::storage::{self, kind, op};

/// Roles of `cairn_conflicts` rows (`spec/storage.md` section 8).
pub(crate) mod role {
    /// The base, from a write.
    pub const BASE_WRITE: i64 = 1;
    /// A current version.
    pub const VERSION: i64 = 2;
    /// The base, by value.
    pub const BASE_VALUE: i64 = 3;
    /// A computed version of one migration step (`spec/migrations.md` section 4.5).
    pub const COMPUTED: i64 = 4;
}

/// A `cairn_migrated` row: write (`dev`, number), shape, kind (`spec/storage.md` section 13).
pub(crate) type MigratedRow = (i64, i64, u32, i64);

/// A `cairn_migrated_changes` row: write, shape, field, rule name, value, made, step.
pub(crate) type MigratedChange = (i64, i64, u32, FieldId, String, Vec<u8>, u32, u32);

/// A `cairn_migration_failures` row: write, shape, version, step.
pub(crate) type FailureRow = (i64, i64, u32, u32, u32);

/// One `cairn_conflicts` row of a record.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ConflictRow {
    pub field: FieldId,
    pub role: i64,
    pub dev: Option<i64>,
    pub number: Option<i64>,
    pub value: Option<Vec<u8>>,
}

/// Roles of `cairn_attachments` rows (`spec/storage.md` section 15.2).
pub(crate) mod attachment_role {
    /// The base of an open conflict, when it is a put.
    pub const BASE: i64 = 1;
    /// A current version: of an open conflict, or a put the record shows.
    pub const VERSION: i64 = 2;
}

/// One `cairn_attachments` row of a record.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct AttachmentRow {
    pub id: String,
    pub role: i64,
    pub dev: i64,
    pub number: i64,
}

/// A record's derived rows.
#[derive(Debug, Default)]
pub(crate) struct Derived {
    /// The record row's columns, by field id; `None` if the record has no row.
    pub row: Option<BTreeMap<FieldId, SqlValue>>,
    /// The row's `conflict` flag.
    pub conflict: bool,
    /// Counter totals per field and device (`dev`), those that are not 0.
    pub counters: BTreeMap<(FieldId, i64), i128>,
    /// Open field conflicts, sorted.
    pub conflicts: Vec<ConflictRow>,
    /// The open deletes of a delete conflict, as (`dev`, write number), sorted.
    pub delete_conflicts: Vec<(i64, i64)>,
    /// Its attachments: what it shows and the versions and bases of open conflicts, sorted
    /// (`spec/storage.md` section 15.2).
    pub attachments: Vec<AttachmentRow>,
    /// The shapes of its writes that migrations translated, sorted (`spec/storage.md`
    /// section 13).
    pub migrated: Vec<MigratedRow>,
    /// The changes migration steps made in those shapes, sorted.
    pub migrated_changes: Vec<MigratedChange>,
    /// The translations whose step failed, sorted.
    pub failures: Vec<FailureRow>,
    /// What went wrong in each failure, by write, version and step. Not a derived table: only
    /// for the reports to the app.
    pub failure_messages: BTreeMap<(i64, i64, u32, u32), String>,
}

impl PartialEq for Derived {
    fn eq(&self, other: &Self) -> bool {
        self.row == other.row
            && self.conflict == other.conflict
            && self.counters == other.counters
            && self.conflicts == other.conflicts
            && self.delete_conflicts == other.delete_conflicts
            && self.attachments == other.attachments
            && self.migrated == other.migrated
            && self.migrated_changes == other.migrated_changes
            && self.failures == other.failures
    }
}

fn corrupt(what: &str) -> Error {
    Error::new(ErrorKind::Storage, format!("the change log holds {what}"))
}

/// Computes one record from its writes in the log, reusing the translations the database
/// holds (`spec/storage.md` section 13).
pub(crate) fn compute(db: &Database, view: &View<'_>, key: &str) -> Result<Derived> {
    crate::migrate::compute(db, view, key, Reuse::All)
}

/// Computes one record from its writes in the log, translating every write again.
pub(crate) fn compute_fresh(db: &Database, view: &View<'_>, key: &str) -> Result<Derived> {
    crate::migrate::compute(db, view, key, Reuse::None)
}

/// The derived rows the database holds for one record.
fn held(db: &Database, view: &View<'_>, key: &str) -> Result<Derived> {
    let fields: Vec<FieldId> = view.value_fields().map(|(_, id, _)| id).collect();
    let columns: Vec<String> = fields.iter().map(|&f| storage::column(f)).collect();
    let sql = format!(
        "SELECT conflict{}{} FROM {} WHERE key = ?1",
        if columns.is_empty() { "" } else { ", " },
        columns.join(", "),
        storage::table(view.id)
    );
    let row: Option<Vec<SqlValue>> = db
        .conn
        .query_row(&sql, [key], |r| {
            (0..=fields.len()).map(|i| r.get(i)).collect()
        })
        .optional()?;
    let conflict = row
        .as_ref()
        .is_some_and(|values| matches!(values[0], SqlValue::Integer(1)));
    let row = row.map(|values| {
        fields
            .iter()
            .copied()
            .zip(values.into_iter().skip(1))
            .collect()
    });
    let mut statement = db.conn.prepare_cached(
        "SELECT field, dev, total FROM cairn_counters WHERE collection = ?1 AND key = ?2",
    )?;
    let mut counters = BTreeMap::new();
    let mut rows = statement.query(params![view.id, key])?;
    while let Some(r) = rows.next()? {
        let total: Vec<u8> = r.get(2)?;
        let total = total_from_bytes(&total)
            .ok_or_else(|| corrupt("a counter total that is not 16 bytes"))?;
        if fields.contains(&r.get(0)?) {
            counters.insert((r.get(0)?, r.get(1)?), total);
        }
    }
    let mut statement = db.conn.prepare_cached(
        "SELECT field, role, dev, number, value FROM cairn_conflicts WHERE collection = ?1 AND key = ?2",
    )?;
    let mut conflicts = statement
        .query_map(params![view.id, key], |r| {
            Ok(ConflictRow {
                field: r.get(0)?,
                role: r.get(1)?,
                dev: r.get(2)?,
                number: r.get(3)?,
                value: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    conflicts.sort();
    let mut statement = db.conn.prepare_cached(
        "SELECT dev, number FROM cairn_delete_conflicts WHERE collection = ?1 AND key = ?2
         ORDER BY dev, number",
    )?;
    let delete_conflicts = statement
        .query_map(params![view.id, key], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let (migrated, migrated_changes, failures) =
        crate::migrate::held_rows(db, view.id, key, db.version)?;
    let mut statement = db.conn.prepare_cached(
        "SELECT id, role, dev, number FROM cairn_attachments WHERE collection = ?1 AND key = ?2
         ORDER BY id, role, dev, number",
    )?;
    let attachments = statement
        .query_map(params![view.id, key], |r| {
            Ok(AttachmentRow {
                id: r.get(0)?,
                role: r.get(1)?,
                dev: r.get(2)?,
                number: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Derived {
        row,
        conflict,
        counters,
        conflicts,
        delete_conflicts,
        attachments,
        migrated,
        migrated_changes,
        failures,
        failure_messages: BTreeMap::new(),
    })
}

/// Writes a record's `cairn_attachments` rows: those it gains, then those it loses, so that an
/// address a row keeps never looks out of use. Each row keeps the address its attachment
/// names, so what is in use is one indexed lookup. The addresses of the rows it loses and
/// gains go to the device store's accounting of what is in use (`spec/storage.md` section
/// 15.2).
fn write_attachments(
    db: &Database,
    view: &View<'_>,
    key: &str,
    rows: &[AttachmentRow],
) -> Result<()> {
    let mut statement = db.conn.prepare_cached(
        "SELECT id, role, dev, number, address FROM cairn_attachments
         WHERE collection = ?1 AND key = ?2",
    )?;
    let old = statement
        .query_map(params![view.id, key], |r| {
            Ok((
                AttachmentRow {
                    id: r.get(0)?,
                    role: r.get(1)?,
                    dev: r.get(2)?,
                    number: r.get(3)?,
                },
                r.get::<_, Option<Vec<u8>>>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    if old.is_empty() && rows.is_empty() {
        return Ok(());
    }
    let mut came = BTreeSet::new();
    let mut insert = db.conn.prepare_cached(
        "INSERT INTO cairn_attachments (collection, key, id, role, dev, number, address)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    let mut value = db.conn.prepare_cached(
        "SELECT value FROM cairn_attachment_changes WHERE dev = ?1 AND number = ?2 AND id = ?3",
    )?;
    for a in rows {
        if old.contains_key(a) {
            continue;
        }
        let bytes: Vec<u8> = value.query_row(params![a.dev, a.number, a.id], |r| r.get(0))?;
        let address = crate::attachment::address_of(&bytes)?;
        insert.execute(params![
            view.id,
            key,
            a.id,
            a.role,
            a.dev,
            a.number,
            address.map(|a| a.to_vec())
        ])?;
        came.extend(address);
    }
    let new: BTreeSet<&AttachmentRow> = rows.iter().collect();
    let mut gone = BTreeSet::new();
    let mut delete = db.conn.prepare_cached(
        "DELETE FROM cairn_attachments
         WHERE collection = ?1 AND key = ?2 AND id = ?3 AND role = ?4 AND dev = ?5 AND number = ?6",
    )?;
    for (a, address) in &old {
        if new.contains(a) {
            continue;
        }
        delete.execute(params![view.id, key, a.id, a.role, a.dev, a.number])?;
        if let Some(address) = address {
            gone.insert(<[u8; 32]>::try_from(address.as_slice()).map_err(|_| {
                Error::new(
                    ErrorKind::Storage,
                    "an attachment row holds an address that is not 32 bytes",
                )
            })?);
        }
    }
    crate::attachment::left_use(db, &gone, &came, view.def.local)
}

/// Writes a record's derived rows: counter totals, conflicts, delete conflicts, then the record
/// row (`spec/storage.md` section 9.3, step 5). A row that exists is updated in place, so the
/// columns of removed fields keep their last values.
pub(crate) fn write(db: &Database, view: &View<'_>, key: &str, derived: &Derived) -> Result<()> {
    let table = storage::table(view.id);
    // Only the counters the schema knows: rows of removed fields are left as they are.
    for (_, id, def) in view.value_fields() {
        if def.ty == FieldType::Counter {
            db.conn
                .prepare_cached(
                    "DELETE FROM cairn_counters WHERE collection = ?1 AND key = ?2 AND field = ?3",
                )?
                .execute(params![view.id, key, id])?;
        }
    }
    let mut insert_counter = db.conn.prepare_cached(
        "INSERT INTO cairn_counters (collection, key, field, dev, total) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for (&(field, dev), &total) in &derived.counters {
        insert_counter.execute(params![view.id, key, field, dev, total_bytes(total)])?;
    }
    db.conn
        .prepare_cached("DELETE FROM cairn_conflicts WHERE collection = ?1 AND key = ?2")?
        .execute(params![view.id, key])?;
    let mut insert_conflict = db.conn.prepare_cached(
        "INSERT INTO cairn_conflicts (collection, key, field, role, dev, number, value)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    for c in &derived.conflicts {
        insert_conflict.execute(params![
            view.id, key, c.field, c.role, c.dev, c.number, c.value
        ])?;
    }
    db.conn
        .prepare_cached("DELETE FROM cairn_delete_conflicts WHERE collection = ?1 AND key = ?2")?
        .execute(params![view.id, key])?;
    let mut insert_delete = db.conn.prepare_cached(
        "INSERT INTO cairn_delete_conflicts (collection, key, dev, number) VALUES (?1, ?2, ?3, ?4)",
    )?;
    for (dev, number) in &derived.delete_conflicts {
        insert_delete.execute(params![view.id, key, dev, number])?;
    }
    write_attachments(db, view, key, &derived.attachments)?;
    crate::migrate::write_rows(db, view, key, derived)?;
    let Some(columns) = &derived.row else {
        db.conn
            .execute(&format!("DELETE FROM {table} WHERE key = ?1"), [key])?;
        return Ok(());
    };
    let names: Vec<String> = columns.keys().map(|&f| storage::column(f)).collect();
    let mut values: Vec<SqlValue> = vec![
        SqlValue::Text(key.to_owned()),
        SqlValue::Integer(i64::from(derived.conflict)),
    ];
    values.extend(columns.values().cloned());
    let sets: Vec<String> = names
        .iter()
        .enumerate()
        .map(|(i, n)| format!("{n} = ?{}", i + 3))
        .collect();
    let update = format!(
        "UPDATE {table} SET conflict = ?2{}{} WHERE key = ?1",
        if sets.is_empty() { "" } else { ", " },
        sets.join(", ")
    );
    if db.conn.execute(&update, params_from_iter(&values))? == 0 {
        let placeholders: Vec<String> = (1..=values.len()).map(|i| format!("?{i}")).collect();
        let insert = format!(
            "INSERT INTO {table} (key, conflict{}{}) VALUES ({})",
            if names.is_empty() { "" } else { ", " },
            names.join(", "),
            placeholders.join(", ")
        );
        db.conn.execute(&insert, params_from_iter(&values))?;
    }
    Ok(())
}

/// Whether a record has a delete write as the app stores it. `kind = 3` (`kind::DELETE`) is
/// written out, so the partial index `cairn_writes_deletes` serves it: one lookup, however many
/// writes the record has.
pub(crate) const ANY_DELETE: &str =
    "SELECT EXISTS (SELECT 1 FROM cairn_writes WHERE collection = ?1 AND key = ?2 AND kind = 3)";

/// The shortcut of `spec/storage.md` section 9.1 for a local edit, already in the log: updates
/// the record's derived rows from the rows it holds, without reading its log. Returns `false`,
/// having changed nothing, when the write is not one the shortcut covers; the caller then
/// computes the record from its log.
///
/// A local write saw every write its device holds. So a value it sets is the field's only
/// current version, which closes any conflict on the field, and an addition it makes counts in
/// its own device's counter total. Nothing else of the record changes, as long as:
///
/// - the write is an update (`kind::UPDATE`): it neither starts a new life nor closes a delete;
/// - each change sets a value field or adds to a counter;
/// - the collection has no migration steps, so no write is translated (`spec/storage.md`
///   section 13);
/// - the database knows no rule but `keepBoth` and `lastWins`: a custom rule's function would
///   run again, and could fail again, on fields the write does not touch;
/// - the record has no delete write: a new edit can change which delete rule applies to an
///   open delete (`spec/storage.md` section 9.3, step 3).
/// - the record has no conflict rows of a removed field, which a schema move can leave until
///   the record is computed again.
///
/// In debug builds the result is checked against the full computation.
pub(crate) fn local_edit(
    db: &Database,
    view: &View<'_>,
    key: &str,
    write_kind: i64,
    changes: &[crate::write::Change],
    dev: i64,
) -> Result<bool> {
    // A write made while what this device saw of an id is capped (`spec/storage.md` section 4.5)
    // may not have seen every write held here, so it need not replace them.
    if !db.saw_caps()?.is_empty() {
        return Ok(false);
    }
    let changes = changes.iter().map(|c| (c.field, c.op, c.value.as_slice()));
    let done = edit(db, view, key, write_kind, changes, dev, "a local edit")?;
    #[cfg(test)]
    if done {
        db.local_edits.set(db.local_edits.get() + 1);
    }
    Ok(done)
}

/// The same shortcut for a write received from another device (`spec/storage.md` section 9.2),
/// already in the log, that saw every write of its record this device holds: the caller checks
/// that, and that the write was made under the running schema version, so its fields are the
/// running version's. Such a write is as a local edit of its sender: `dev`, the sender's local
/// number, is the device whose counter total its additions go to. The same conditions apply.
pub(crate) fn received_edit<'v>(
    db: &Database,
    view: &View<'_>,
    key: &str,
    write_kind: i64,
    changes: impl IntoIterator<Item = (FieldId, i64, &'v [u8])>,
    dev: i64,
) -> Result<bool> {
    let done = edit(db, view, key, write_kind, changes, dev, "a received edit")?;
    #[cfg(test)]
    if done {
        db.received_edits.set(db.received_edits.get() + 1);
    }
    Ok(done)
}

/// The shortcut of [`local_edit`] and [`received_edit`], for a write of device row `dev` whose
/// changes are (field, op, value). `what` names the write in the message of a mismatch.
fn edit<'v>(
    db: &Database,
    view: &View<'_>,
    key: &str,
    write_kind: i64,
    changes: impl IntoIterator<Item = (FieldId, i64, &'v [u8])>,
    dev: i64,
    what: &str,
) -> Result<bool> {
    if write_kind != kind::UPDATE || db.last_steps(db.version, view.id) != 0 {
        return Ok(false);
    }
    let Some(edit) = Edit::of(view, changes)? else {
        return Ok(false);
    };
    if !edit_allowed(db, view, key)? {
        return Ok(false);
    }
    // Everything is read and computed before anything is written, so `false` changes nothing.
    let Some(held) = HeldForEdit::read(db, view, key, &edit.additions, dev)? else {
        return Ok(false);
    };
    if held.conflict && has_conflicts_of_removed_fields(db, view, key)? {
        // A schema move that only removes fields leaves their conflict rows until the record
        // is computed again: the full computation drops them (`spec/storage.md` section 8).
        return Ok(false);
    }
    edit.write(db, view, key, dev, &held)?;
    #[cfg(debug_assertions)]
    {
        let expected = compute_fresh(db, view, key)?;
        let actual = self::held(db, view, key)?;
        // A mismatch is a bug in the core. An error, not a panic: the write is rolled back and
        // an app's debug build keeps running; tests fail on it all the same.
        if expected != actual {
            // Field names only: the message may reach a log, and values are the app's data.
            return err(
                ErrorKind::Storage,
                format!(
                    "collection `{}`, record `{key}`: the shortcut of {what} differs from the log in {}; please report this bug",
                    view.name,
                    differences(view, &expected, &actual)
                ),
            );
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = what;
    Ok(true)
}

/// Where two computations of a record differ, by field name and table, without any value.
#[cfg(debug_assertions)]
fn differences(view: &View<'_>, expected: &Derived, actual: &Derived) -> String {
    let name = |field: FieldId| {
        view.value_fields()
            .find_map(|(path, id, _)| (id == field).then(|| path.clone()))
            .unwrap_or_else(|| format!("field {field}"))
    };
    let mut fields = std::collections::BTreeSet::new();
    match (&expected.row, &actual.row) {
        (Some(e), Some(a)) => {
            for (field, value) in e {
                if a.get(field) != Some(value) {
                    fields.insert(name(*field));
                }
            }
            for field in a.keys().filter(|f| !e.contains_key(f)) {
                fields.insert(name(*field));
            }
        }
        (None, None) => {}
        _ => {
            fields.insert("whether the record exists".to_owned());
        }
    }
    let mut parts: Vec<String> = Vec::new();
    if !fields.is_empty() {
        parts.push(format!(
            "the row ({})",
            fields.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    let named = |list: Vec<FieldId>| {
        let names: std::collections::BTreeSet<String> = list.into_iter().map(name).collect();
        names.into_iter().collect::<Vec<_>>().join(", ")
    };
    if expected.conflict != actual.conflict {
        parts.push("the conflict flag".to_owned());
    }
    if expected.counters != actual.counters {
        let keys = expected.counters.keys().chain(actual.counters.keys());
        let differ = keys
            .filter(|k| expected.counters.get(k) != actual.counters.get(k))
            .map(|(field, _)| *field)
            .collect();
        parts.push(format!("counter totals ({})", named(differ)));
    }
    if expected.conflicts != actual.conflicts {
        let all = expected.conflicts.iter().chain(&actual.conflicts);
        parts.push(format!(
            "conflicts ({})",
            named(all.map(|c| c.field).collect())
        ));
    }
    if expected.delete_conflicts != actual.delete_conflicts {
        parts.push("delete conflicts".to_owned());
    }
    if expected.attachments != actual.attachments {
        parts.push("attachments".to_owned());
    }
    if expected.migrated != actual.migrated
        || expected.migrated_changes != actual.migrated_changes
        || expected.failures != actual.failures
    {
        parts.push("migration rows".to_owned());
    }
    parts.join("; ")
}

/// Whether the record has conflict rows of fields the running version does not have.
fn has_conflicts_of_removed_fields(db: &Database, view: &View<'_>, key: &str) -> Result<bool> {
    let fields = db
        .conn
        .prepare_cached(
            "SELECT DISTINCT field FROM cairn_conflicts WHERE collection = ?1 AND key = ?2",
        )?
        .query_map(params![view.id, key], |r| r.get::<_, FieldId>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(fields
        .iter()
        .any(|&field| !view.value_fields().any(|(_, id, _)| id == field)))
}

/// Whether the database and the record allow the shortcut: no rule but `keepBoth` and
/// `lastWins` is known, and the record has no delete write.
fn edit_allowed(db: &Database, view: &View<'_>, key: &str) -> Result<bool> {
    let other_rules: bool = db
        .conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM cairn_rules WHERE name NOT IN ('keepBoth', 'lastWins'))",
        )?
        .query_row([], |r| r.get(0))?;
    if other_rules {
        return Ok(false);
    }
    let any_delete: bool = db
        .conn
        .prepare_cached(ANY_DELETE)?
        .query_row(params![view.id, key], |r| r.get(0))?;
    Ok(!any_delete)
}

/// An edit's changes, as the shortcut applies them.
struct Edit {
    /// Value fields set, with their new columns.
    sets: Vec<(FieldId, SqlValue)>,
    /// Counter additions.
    additions: Vec<(FieldId, i64)>,
}

impl Edit {
    /// The changes, given as (field, op, value), or `None` if there are none or one of them is
    /// not a value set or a counter addition of a field the running version knows.
    fn of<'v>(
        view: &View<'_>,
        changes: impl IntoIterator<Item = (FieldId, i64, &'v [u8])>,
    ) -> Result<Option<Self>> {
        let mut edit = Self {
            sets: Vec::new(),
            additions: Vec::new(),
        };
        for (field, change_op, value) in changes {
            let Some(def) = view
                .value_fields()
                .find_map(|(_, id, def)| (id == field).then_some(def))
            else {
                return Ok(None);
            };
            match change_op {
                op::SET if def.ty != FieldType::Counter && !def.is_set() => {
                    // The column as the merge decodes it (`merge::record`).
                    let item = cbor::decode(value)
                        .map_err(|_| corrupt("a value that is not deterministic CBOR"))?;
                    let column = if matches!(item, Item::Null) {
                        SqlValue::Null
                    } else {
                        decode_field(&item, def)
                            .ok_or_else(|| corrupt("a value that does not fit its field"))?
                            .to_sql()
                    };
                    edit.sets.push((field, column));
                }
                op::ADD if def.ty == FieldType::Counter => {
                    let amount = cbor::decode(value)
                        .ok()
                        .and_then(|item| item.as_i64())
                        .ok_or_else(|| corrupt("a counter amount that is not a 64-bit integer"))?;
                    edit.additions.push((field, amount));
                }
                _ => return Ok(None),
            }
        }
        if edit.sets.is_empty() && edit.additions.is_empty() {
            return Ok(None);
        }
        Ok(Some(edit))
    }

    /// Writes the edit's rows: counter totals, closed conflicts, then the record row.
    fn write(
        self,
        db: &Database,
        view: &View<'_>,
        key: &str,
        dev: i64,
        held: &HeldForEdit,
    ) -> Result<()> {
        for &(field, own, _) in &held.totals {
            if own == 0 {
                db.conn
                    .prepare_cached(
                        "DELETE FROM cairn_counters
                         WHERE collection = ?1 AND key = ?2 AND field = ?3 AND dev = ?4",
                    )?
                    .execute(params![view.id, key, field, dev])?;
            } else {
                db.conn
                    .prepare_cached(
                        "INSERT OR REPLACE INTO cairn_counters (collection, key, field, dev, total)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                    )?
                    .execute(params![view.id, key, field, dev, total_bytes(own)])?;
            }
        }
        let mut conflict = held.conflict;
        if conflict {
            let mut close = db.conn.prepare_cached(
                "DELETE FROM cairn_conflicts WHERE collection = ?1 AND key = ?2 AND field = ?3",
            )?;
            for &(field, _) in &self.sets {
                close.execute(params![view.id, key, field])?;
            }
            // No delete write, so no delete conflict: only field conflicts can be left, and
            // attachment conflicts, which an edit without attachment changes leaves as they are.
            conflict = db
                .conn
                .prepare_cached(
                    "SELECT EXISTS (SELECT 1 FROM cairn_conflicts WHERE collection = ?1 AND key = ?2)",
                )?
                .query_row(params![view.id, key], |r| r.get(0))?
                || crate::attachment::any_conflict(db, view, key)?;
        }
        let mut values = vec![
            SqlValue::Text(key.to_owned()),
            SqlValue::Integer(i64::from(conflict)),
        ];
        let mut assignments = Vec::with_capacity(self.sets.len() + held.totals.len());
        for (field, column) in self.sets {
            values.push(column);
            assignments.push(format!("{} = ?{}", storage::column(field), values.len()));
        }
        for &(field, _, sum) in &held.totals {
            values.push(SqlValue::Blob(total_bytes(sum)));
            assignments.push(format!("{} = ?{}", storage::column(field), values.len()));
        }
        db.conn
            .prepare_cached(&format!(
                "UPDATE {} SET conflict = ?2, {} WHERE key = ?1",
                storage::table(view.id),
                assignments.join(", ")
            ))?
            .execute(params_from_iter(&values))?;
        Ok(())
    }
}

/// What a local edit needs of the record's derived rows.
struct HeldForEdit {
    /// The record row's `conflict` flag.
    conflict: bool,
    /// For each counter added to: its field, this device's new total and the column's new sum.
    totals: Vec<(FieldId, i128, i128)>,
}

impl HeldForEdit {
    /// Reads the rows, or `None` if the record has no row or a counter column is not a total.
    fn read(
        db: &Database,
        view: &View<'_>,
        key: &str,
        additions: &[(FieldId, i64)],
        dev: i64,
    ) -> Result<Option<Self>> {
        let counter_columns: Vec<String> = additions
            .iter()
            .map(|&(field, _)| storage::column(field))
            .collect();
        let sql = format!(
            "SELECT conflict{}{} FROM {} WHERE key = ?1",
            if counter_columns.is_empty() { "" } else { ", " },
            counter_columns.join(", "),
            storage::table(view.id)
        );
        let Some(row) = db
            .conn
            .prepare_cached(&sql)?
            .query_row([key], |r| {
                (0..=additions.len())
                    .map(|i| r.get::<_, SqlValue>(i))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .optional()?
        else {
            return Ok(None);
        };
        let mut totals = Vec::with_capacity(additions.len());
        for (&(field, amount), column) in additions.iter().zip(&row[1..]) {
            let SqlValue::Blob(bytes) = column else {
                return Ok(None);
            };
            let Some(sum) = total_from_bytes(bytes) else {
                return Ok(None);
            };
            let own: Option<Vec<u8>> = db
                .conn
                .prepare_cached(
                    "SELECT total FROM cairn_counters
                     WHERE collection = ?1 AND key = ?2 AND field = ?3 AND dev = ?4",
                )?
                .query_row(params![view.id, key, field, dev], |r| r.get(0))
                .optional()?;
            let own = match own {
                None => 0,
                Some(bytes) => total_from_bytes(&bytes)
                    .ok_or_else(|| corrupt("a counter total that is not 16 bytes"))?,
            };
            let (Some(own), Some(sum)) = (
                own.checked_add(i128::from(amount)),
                sum.checked_add(i128::from(amount)),
            ) else {
                return Ok(None);
            };
            totals.push((field, own, sum));
        }
        Ok(Some(Self {
            conflict: matches!(row[0], SqlValue::Integer(1)),
            totals,
        }))
    }
}

/// Computes the records `(collection id, key)` again and writes them. Records of collections
/// the running schema version does not know are left: they have no table yet.
pub(crate) fn recompute(
    db: &Database,
    records: impl IntoIterator<Item = (CollectionId, String)>,
) -> Result<()> {
    for (collection, key) in records {
        if let Some(view) = db.view_by_id(collection) {
            let derived = compute(db, &view, &key)?;
            write(db, &view, &key, &derived)?;
        }
    }
    Ok(())
}

/// As [`recompute`], reusing the translations the database holds as `reuse` says: for when a
/// function's result may have changed (`spec/storage.md` section 13).
pub(crate) fn recompute_with(
    db: &Database,
    records: impl IntoIterator<Item = (CollectionId, String)>,
    reuse: Reuse,
) -> Result<()> {
    for (collection, key) in records {
        if let Some(view) = db.view_by_id(collection) {
            let derived = crate::migrate::compute(db, &view, &key, reuse)?;
            write(db, &view, &key, &derived)?;
        }
    }
    Ok(())
}

/// Computes every record of a collection again and writes it.
pub(crate) fn refresh_collection(db: &Database, view: &View<'_>) -> Result<()> {
    for key in keys(db, view)? {
        let derived = compute(db, view, &key)?;
        write(db, view, &key, &derived)?;
    }
    Ok(())
}

/// Checks that every record of a collection holds what the log gives.
pub(crate) fn check_collection(db: &Database, view: &View<'_>) -> Result<()> {
    let table = storage::table(view.id);
    let mut statement = db.conn.prepare(&format!(
        "SELECT key FROM {table} WHERE key NOT IN (SELECT key FROM cairn_writes WHERE collection = ?1)"
    ))?;
    if let Some(key) = statement
        .query_row([view.id], |r| r.get::<_, String>(0))
        .optional()?
    {
        return err(
            ErrorKind::Storage,
            format!(
                "collection `{}`: the record `{key}` has no writes",
                view.name
            ),
        );
    }
    for key in keys(db, view)? {
        let expected = compute_fresh(db, view, &key)?;
        let actual = held(db, view, &key)?;
        if expected != actual {
            return err(
                ErrorKind::Storage,
                format!(
                    "collection `{}`, record `{key}`: the record table holds {actual:?}, the log gives {expected:?}",
                    view.name
                ),
            );
        }
    }
    Ok(())
}

/// Every key with a write in the collection, in order.
fn keys(db: &Database, view: &View<'_>) -> Result<Vec<String>> {
    let mut statement = db.conn.prepare_cached(
        "SELECT DISTINCT key FROM cairn_writes WHERE collection = ?1 ORDER BY key",
    )?;
    let keys = statement
        .query_map([view.id], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(keys)
}
