//! An import's replacing of a live record (`spec/data-model.md` section 12): ordinary writes
//! that leave the record showing what an insert of the import's line would give it.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use rusqlite::OptionalExtension;
use rusqlite::types::Value as SqlValue;

use super::Transaction;
use super::append::Change;
use super::flatten::{Flat, flatten};
use crate::database::{Database, View};
use crate::encoding::typed::{
    FieldValue, coerce, column_to_value, counter_units, total_from_bytes,
};
use crate::error::{Error, ErrorKind, Result, err};
use crate::schema::chain::FieldId;
use crate::schema::{FieldDef, FieldType};
use crate::storage::{self, kind, op};
use crate::value::Value;

/// CBOR `null`: the value of an op 1 change that unsets a field.
const NULL: [u8; 1] = [0xf6];

impl Transaction<'_> {
    /// Makes the live record `key` show `record`'s values, as an insert of `record` would give
    /// them: fields left out get their default, or no value. It writes only what differs, by
    /// ordinary writes:
    /// - one update of every value field whose value differs, or that has an open conflict,
    ///   which the update closes;
    /// - for each counter whose total differs, a counter addition of the difference;
    /// - for each set, an addition of each value it lacks and a removal of each value it has
    ///   that `record` does not.
    ///
    /// A record that already shows those values, with no field in conflict, gets no write. A
    /// delete conflict stays open.
    ///
    /// # Errors
    ///
    /// - `notFound` if there is no such record;
    /// - `invalidValue` if a value does not fit its field or a field is unknown;
    /// - `required` if a required field gets no value;
    /// - `counterOverflow` if an addition would take this device's total out of 64 bits.
    pub(crate) fn replace(
        &mut self,
        collection: &str,
        key: &str,
        record: &BTreeMap<String, Value>,
    ) -> Result<()> {
        let result = self.replace_unguarded(collection, key, record);
        self.guard(result)
    }

    fn replace_unguarded(
        &mut self,
        collection: &str,
        key: &str,
        record: &BTreeMap<String, Value>,
    ) -> Result<()> {
        let db = self.db;
        let view = db.view(collection)?;
        let mut flat = Flat::new();
        flatten(&view, "", record, &mut flat)?;
        flat.remove(&view.def.primary_key);
        let fields: Vec<_> = view.value_fields().collect();
        let row = shown_row(db, &view, &fields, key)?;
        let Some(row) = row else {
            return err(
                ErrorKind::NotFound,
                format!("collection `{collection}` has no record `{key}`"),
            );
        };
        let in_conflict: BTreeSet<String> = if matches!(row[0], SqlValue::Integer(1)) {
            db.read_conflicts(&view, key)?.fields.into_keys().collect()
        } else {
            BTreeSet::new()
        };

        // Every value is checked before anything is written.
        let mut update = Vec::new();
        let mut additions: Vec<(FieldId, i128, &str)> = Vec::new();
        let mut set_changes: Vec<(FieldId, i64, FieldValue)> = Vec::new();
        for ((path, id, field), shown) in fields.iter().zip(&row[1..]) {
            let given = flat.get(path.as_str()).copied();
            match field.ty {
                FieldType::Counter => {
                    let target = match given {
                        Some(Value::Null) => {
                            return err(
                                ErrorKind::InvalidValue,
                                format!("{path}: a counter always has a value"),
                            );
                        }
                        Some(value) => counter_units(value, field.scale, path)?,
                        None => field.counter_default.unwrap_or(0),
                    };
                    let total = match shown {
                        SqlValue::Blob(bytes) => total_from_bytes(bytes).ok_or_else(|| {
                            Error::new(ErrorKind::Storage, "a counter total that is not 16 bytes")
                        })?,
                        _ => 0,
                    };
                    let difference = i128::from(target) - total;
                    if difference != 0 {
                        additions.push((*id, difference, path));
                    }
                }
                _ if field.is_set() => {
                    for (change_op, item) in set_difference(given, field, path, shown)? {
                        set_changes.push((*id, change_op, item));
                    }
                }
                _ => {
                    // Absent and `null` are the same (`spec/data-model.md` section 6): both
                    // get the default, as in an insert.
                    let value = match given {
                        Some(Value::Null) | None => field.default.clone(),
                        Some(value) => Some(coerce(value, field, path)?),
                    };
                    if value.is_none() && field.required {
                        return err(ErrorKind::Required, format!("{path} is required"));
                    }
                    let column = value.as_ref().map_or(SqlValue::Null, FieldValue::to_sql);
                    if &column != shown || in_conflict.contains(path.as_str()) {
                        update.push(Change {
                            field: *id,
                            op: op::SET,
                            rule: field.rule.clone(),
                            value: value
                                .as_ref()
                                .map_or_else(|| NULL.to_vec(), FieldValue::to_cbor),
                        });
                    }
                }
            }
        }

        if !update.is_empty() {
            self.push(&view, kind::UPDATE, key, update)?;
        }
        for (id, mut units, path) in additions {
            // A difference beyond 64 bits (from -5 to 2^63 - 1, say) is two additions: this
            // device's total moves from one value that fits to another, so it fits throughout.
            while units != 0 {
                let step = units.clamp(i64::MIN.into(), i64::MAX.into());
                self.push_addition(&view, key, id, step, path)?;
                units -= step;
            }
        }
        for (id, change_op, item) in set_changes {
            let change = Change {
                field: id,
                op: change_op,
                rule: None,
                value: item.to_cbor(),
            };
            self.push(&view, kind::UPDATE, key, vec![change])?;
        }
        Ok(())
    }
}

/// A set's values, from the array a set field's value coerces to.
fn items(value: FieldValue) -> Vec<FieldValue> {
    match value {
        FieldValue::Array(items) => items,
        other => vec![other],
    }
}

/// The record's row: its `conflict` flag, then the column of each of `fields`.
fn shown_row(
    db: &Database,
    view: &View<'_>,
    fields: &[(&String, FieldId, &FieldDef)],
    key: &str,
) -> Result<Option<Vec<SqlValue>>> {
    let mut sql = String::from("SELECT conflict");
    for (_, id, _) in fields {
        sql.push_str(", ");
        sql.push_str(&storage::column(*id));
    }
    sql.push_str(" FROM ");
    sql.push_str(&storage::table(view.id));
    sql.push_str(" WHERE key = ?1");
    Ok(db
        .conn
        .query_row(&sql, [key], |r| {
            (0..=fields.len()).map(|i| r.get(i)).collect()
        })
        .optional()?)
}

/// The set additions and removals that make a set hold what `given` gives, as an insert would
/// give it, from what its column `shown` holds.
fn set_difference(
    given: Option<&Value>,
    field: &FieldDef,
    path: &str,
    shown: &SqlValue,
) -> Result<Vec<(i64, FieldValue)>> {
    let target = match given {
        Some(Value::Null) => {
            return err(
                ErrorKind::InvalidValue,
                format!("{path}: a set always has a value"),
            );
        }
        Some(value) => coerce(value, field, path)?,
        None => field
            .default
            .clone()
            .unwrap_or(FieldValue::Array(Vec::new())),
    };
    let target = items(target);
    let held = match column_to_value(shown, field) {
        Some(value) => items(coerce(&value, field, path)?),
        None => Vec::new(),
    };
    // Both are in set order without repeats (`coerce`): one walk finds what each lacks.
    let (mut added, mut removed) = (Vec::new(), Vec::new());
    let (mut t, mut h) = (target.into_iter().peekable(), held.into_iter().peekable());
    loop {
        let order = match (t.peek(), h.peek()) {
            (None, None) => break,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(a), Some(b)) => a.set_order(b),
        };
        match order {
            Ordering::Less => added.extend(t.next().map(|item| (op::SET_ADD, item))),
            Ordering::Greater => removed.extend(h.next().map(|item| (op::SET_REMOVE, item))),
            Ordering::Equal => {
                t.next();
                h.next();
            }
        }
    }
    added.append(&mut removed);
    Ok(added)
}
