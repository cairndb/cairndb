//! Computing a record's derived rows from the change log (`spec/storage.md` section 9.3).
//!
//! This version computes the log of one device, where every write saw every write before it:
//! a record's writes are applied in the order they were made. Merging writes from several
//! devices replaces this with the full rules of `spec/merge-rules.md`.
//!
//! Local writes update the derived tables directly ([`crate::write`]); this module recomputes
//! them from the log, for schema changes and to check that the two always agree.

use std::collections::BTreeMap;

use rusqlite::types::Value as SqlValue;
use rusqlite::{OptionalExtension, params, params_from_iter};

use crate::cbor::{self, Item};
use crate::chain::FieldId;
use crate::database::{Database, View};
use crate::error::{Error, ErrorKind, Result, err};
use crate::json::Json;
use crate::schema::{FieldDef, FieldType};
use crate::storage::{self, kind, op};
use crate::typed::{FieldValue, decode_field, sort_set, total_bytes, total_from_bytes};

/// A record's derived rows.
#[derive(Debug, PartialEq)]
pub(crate) struct Derived {
    /// The record row's columns, by field id; `None` if the record has no row.
    pub row: Option<BTreeMap<FieldId, SqlValue>>,
    /// Counter totals per field and device (`dev`), those that are not 0.
    pub counters: BTreeMap<(FieldId, i64), i128>,
}

fn corrupt(what: &str) -> Error {
    Error::new(ErrorKind::Storage, format!("the change log holds {what}"))
}

/// Computes one record from its writes in the log.
#[expect(
    clippy::too_many_lines,
    reason = "one pass over the writes, then the columns"
)]
pub(crate) fn compute(db: &Database, view: &View<'_>, key: &str) -> Result<Derived> {
    let fields: BTreeMap<FieldId, &FieldDef> =
        view.value_fields().map(|(_, id, def)| (id, def)).collect();
    let mut statement = db.conn.prepare_cached(
        "SELECT w.dev, w.number, w.kind, c.field, c.op, c.value
         FROM cairn_writes w LEFT JOIN cairn_changes c ON c.dev = w.dev AND c.number = w.number
         WHERE w.collection = ?1 AND w.key = ?2
         ORDER BY w.txn, w.number, c.field",
    )?;
    let mut rows = statement.query(params![view.id, key])?;
    let mut exists = false;
    let mut values: BTreeMap<FieldId, Option<FieldValue>> = BTreeMap::new();
    let mut sets: BTreeMap<FieldId, Vec<FieldValue>> = BTreeMap::new();
    let mut counters: BTreeMap<(FieldId, i64), i128> = BTreeMap::new();
    let mut current: Option<(i64, i64)> = None;
    while let Some(row) = rows.next()? {
        let (dev, number, write_kind): (i64, i64, i64) = (row.get(0)?, row.get(1)?, row.get(2)?);
        if current != Some((dev, number)) {
            current = Some((dev, number));
            match write_kind {
                kind::INSERT => {
                    exists = true;
                    values.clear();
                    sets.clear();
                    counters.clear();
                }
                kind::DELETE => exists = false,
                kind::KEEP => exists = true,
                _ => {}
            }
        }
        let Some(field) = row.get::<_, Option<FieldId>>(3)? else {
            continue;
        };
        let Some(def) = fields.get(&field) else {
            continue;
        };
        let change_op: i64 = row.get(4)?;
        let bytes: Vec<u8> = row.get(5)?;
        let item =
            cbor::decode(&bytes).map_err(|_| corrupt("a value that is not deterministic CBOR"))?;
        match change_op {
            op::SET if def.is_set() => {
                let Some(FieldValue::Array(items)) = decode_field(&item, def) else {
                    return Err(corrupt("a set's starting values that do not fit it"));
                };
                sets.insert(field, items);
            }
            op::SET => {
                let value = match item {
                    Item::Null => None,
                    _ => Some(
                        decode_field(&item, def)
                            .ok_or_else(|| corrupt("a value that does not fit its field"))?,
                    ),
                };
                values.insert(field, value);
            }
            op::ADD => {
                let amount = item
                    .as_i64()
                    .ok_or_else(|| corrupt("a counter amount beyond 64 bits"))?;
                let total = counters.entry((field, dev)).or_insert(0);
                *total = total
                    .checked_add(i128::from(amount))
                    .ok_or_else(|| corrupt("a counter total beyond 128 bits"))?;
            }
            op::SET_ADD | op::SET_REMOVE => {
                let item_def = FieldDef {
                    ty: FieldType::from_item(def.items),
                    ..(*def).clone()
                };
                let value = decode_field(&item, &item_def)
                    .ok_or_else(|| corrupt("a set value that does not fit it"))?;
                let set = sets.entry(field).or_default();
                if change_op == op::SET_ADD {
                    set.push(value);
                    sort_set(set);
                } else {
                    set.retain(|v| *v != value);
                }
            }
            _ => return Err(corrupt("an unknown change operation")),
        }
    }
    counters.retain(|_, total| *total != 0);
    if !exists {
        return Ok(Derived {
            row: None,
            counters,
        });
    }
    let mut columns = BTreeMap::new();
    for (&field, def) in &fields {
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
            _ if def.is_set() => {
                let items = sets.get(&field).map_or(&[][..], Vec::as_slice);
                SqlValue::Text(
                    Json::Array(items.iter().map(FieldValue::to_json).collect()).to_canonical(),
                )
            }
            _ => match values.get(&field) {
                Some(Some(value)) => value.to_sql(),
                Some(None) => SqlValue::Null,
                // No write in the record's current life: the default of the running version.
                None => def
                    .default
                    .as_ref()
                    .map_or(SqlValue::Null, FieldValue::to_sql),
            },
        };
        columns.insert(field, column);
    }
    Ok(Derived {
        row: Some(columns),
        counters,
    })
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
    Ok(Derived { row, counters })
}

/// Writes a record's derived rows. A row that exists is updated in place, so the columns of
/// removed fields keep their last values.
pub(crate) fn write(db: &Database, view: &View<'_>, key: &str, derived: &Derived) -> Result<()> {
    let table = storage::table(view.id);
    // Only the counters the schema knows: rows of removed fields are left as they are.
    for (_, id, def) in view.value_fields() {
        if def.ty == FieldType::Counter {
            db.conn.execute(
                "DELETE FROM cairn_counters WHERE collection = ?1 AND key = ?2 AND field = ?3",
                params![view.id, key, id],
            )?;
        }
    }
    for (&(field, dev), &total) in &derived.counters {
        db.conn.execute(
            "INSERT INTO cairn_counters (collection, key, field, dev, total) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![view.id, key, field, dev, total_bytes(total)],
        )?;
    }
    let Some(columns) = &derived.row else {
        db.conn
            .execute(&format!("DELETE FROM {table} WHERE key = ?1"), [key])?;
        return Ok(());
    };
    let names: Vec<String> = columns.keys().map(|&f| storage::column(f)).collect();
    let mut values: Vec<SqlValue> = vec![SqlValue::Text(key.to_owned())];
    values.extend(columns.values().cloned());
    let sets: Vec<String> = names
        .iter()
        .enumerate()
        .map(|(i, n)| format!("{n} = ?{}", i + 2))
        .collect();
    let update = format!(
        "UPDATE {table} SET conflict = 0{}{} WHERE key = ?1",
        if sets.is_empty() { "" } else { ", " },
        sets.join(", ")
    );
    if db.conn.execute(&update, params_from_iter(&values))? == 0 {
        let placeholders: Vec<String> = (1..=values.len()).map(|i| format!("?{i}")).collect();
        let insert = format!(
            "INSERT INTO {table} (key{}{}) VALUES ({})",
            if names.is_empty() { "" } else { ", " },
            names.join(", "),
            placeholders.join(", ")
        );
        db.conn.execute(&insert, params_from_iter(&values))?;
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
        let expected = compute(db, view, &key)?;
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
