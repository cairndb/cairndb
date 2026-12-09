//! A record's derived rows (`spec/storage.md` sections 7 and 8): computing them from the change
//! log, writing them, and checking that the tables hold what the log gives.
//!
//! The computation itself, by the merge rules, is [`crate::merge::record::compute`]. Every write,
//! local or received, computes the records it touched again from the log, so the derived tables
//! are always a function of the log (`spec/storage.md` section 1).

use crate::migrate::Reuse;
use std::collections::BTreeMap;

use rusqlite::types::Value as SqlValue;
use rusqlite::{OptionalExtension, params, params_from_iter};

use crate::chain::{CollectionId, FieldId};
use crate::database::{Database, View};
use crate::error::{Error, ErrorKind, Result, err};
use crate::schema::FieldType;
use crate::storage;
use crate::typed::{total_bytes, total_from_bytes};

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
    Ok(Derived {
        row,
        conflict,
        counters,
        conflicts,
        delete_conflicts,
        migrated,
        migrated_changes,
        failures,
        failure_messages: BTreeMap::new(),
    })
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
