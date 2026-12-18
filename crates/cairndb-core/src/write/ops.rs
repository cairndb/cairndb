//! The writes a transaction makes: insert, update, delete, counters and sets, each checked
//! against its collection's fields, and the one-write shortcuts on [`Database`].

use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, params};

use super::Transaction;
use super::append::Change;
use super::flatten::{Flat, flatten, flatten_one};
use super::keys::new_key;
use crate::database::{Database, View};
use crate::encoding::cbor::Encoder;
use crate::encoding::typed::{
    FieldValue, check_key, coerce, coerce_set_item, counter_units, total_from_bytes,
};
use crate::error::{Error, ErrorKind, Result, err};
use crate::schema::chain::{CollectionId, FieldId};
use crate::schema::{FieldDef, FieldType};
use crate::storage::{self, kind, op};
use crate::value::Value;

/// CBOR `null`: the value of an op 1 change that unsets a field.
const NULL: [u8; 1] = [0xf6];

impl Database {
    /// Inserts a record in its own transaction and returns its key.
    ///
    /// # Errors
    ///
    /// As [`Transaction::insert`].
    pub fn insert(&mut self, collection: &str, record: &BTreeMap<String, Value>) -> Result<String> {
        self.write(|tx| tx.insert(collection, record))
    }

    /// Changes fields of a record in its own transaction.
    ///
    /// # Errors
    ///
    /// As [`Transaction::update`].
    pub fn update(
        &mut self,
        collection: &str,
        key: &str,
        values: &BTreeMap<String, Value>,
    ) -> Result<()> {
        self.write(|tx| tx.update(collection, key, values))
    }

    /// Deletes a record in its own transaction.
    ///
    /// # Errors
    ///
    /// As [`Transaction::delete`].
    pub fn delete(&mut self, collection: &str, key: &str) -> Result<()> {
        self.write(|tx| tx.delete(collection, key))
    }

    /// Adds to a counter in its own transaction.
    ///
    /// # Errors
    ///
    /// As [`Transaction::add`].
    pub fn add(&mut self, collection: &str, key: &str, field: &str, amount: &Value) -> Result<()> {
        self.write(|tx| tx.add(collection, key, field, amount))
    }

    /// Adds a value to a set in its own transaction.
    ///
    /// # Errors
    ///
    /// As [`Transaction::set_add`].
    pub fn set_add(
        &mut self,
        collection: &str,
        key: &str,
        field: &str,
        value: &Value,
    ) -> Result<()> {
        self.write(|tx| tx.set_add(collection, key, field, value))
    }

    /// Removes a value from a set in its own transaction.
    ///
    /// # Errors
    ///
    /// As [`Transaction::set_remove`].
    pub fn set_remove(
        &mut self,
        collection: &str,
        key: &str,
        field: &str,
        value: &Value,
    ) -> Result<()> {
        self.write(|tx| tx.set_remove(collection, key, field, value))
    }
}

impl Transaction<'_> {
    /// Inserts a record and returns its key. See [`Database::insert`] for the rules.
    ///
    /// # Errors
    ///
    /// - `invalidValue` if a value does not fit its field, a field is unknown, the key is not a
    ///   valid key, or there is no such collection;
    /// - `exists` if a live record has the key;
    /// - `required` if a required field gets no value.
    pub fn insert(&mut self, collection: &str, record: &BTreeMap<String, Value>) -> Result<String> {
        let result = self.insert_unguarded(collection, record);
        self.guard(result)
    }

    /// Changes fields of a record. Keys of `values` are field paths (`address.city`) or names
    /// with nested objects; `null` unsets a field. An object value sets the nested fields it
    /// lists; `null` for an object unsets every value field inside it.
    ///
    /// # Errors
    ///
    /// - `notFound` if there is no such record;
    /// - `invalidValue` if a value does not fit its field, a field is unknown, the primary key,
    ///   a counter or a set is given, or `values` is empty;
    /// - `required` if a required field is unset.
    pub fn update(
        &mut self,
        collection: &str,
        key: &str,
        values: &BTreeMap<String, Value>,
    ) -> Result<()> {
        let result = self.update_unguarded(collection, key, values);
        self.guard(result)
    }

    /// Deletes a record.
    ///
    /// # Errors
    ///
    /// `notFound` if there is no such record.
    pub fn delete(&mut self, collection: &str, key: &str) -> Result<()> {
        let result = self.delete_unguarded(collection, key);
        self.guard(result)
    }

    /// Adds `amount` to a counter: an integer, or for a scaled counter a decimal string or
    /// [`Value::Decimal`] with at most `scale` decimal places. A negative amount subtracts.
    ///
    /// # Errors
    ///
    /// - `notFound` if there is no such record;
    /// - `invalidValue` if the field is not a counter, or the amount does not fit its scale or
    ///   64 bits;
    /// - `counterOverflow` if this device's total would leave 64 bits.
    pub fn add(&mut self, collection: &str, key: &str, field: &str, amount: &Value) -> Result<()> {
        let result = self.add_unguarded(collection, key, field, amount);
        self.guard(result)
    }

    /// Adds a value to a set.
    ///
    /// # Errors
    ///
    /// `notFound` if there is no such record; `invalidValue` if the field is not a set or the
    /// value does not fit its items.
    pub fn set_add(
        &mut self,
        collection: &str,
        key: &str,
        field: &str,
        value: &Value,
    ) -> Result<()> {
        let result = self.set_add_unguarded(collection, key, field, value);
        self.guard(result)
    }

    /// Removes a value from a set. Removing a value the set does not hold is still a write.
    ///
    /// # Errors
    ///
    /// As [`Transaction::set_add`].
    pub fn set_remove(
        &mut self,
        collection: &str,
        key: &str,
        field: &str,
        value: &Value,
    ) -> Result<()> {
        let result = self.set_remove_unguarded(collection, key, field, value);
        self.guard(result)
    }

    pub(crate) fn exists(&self, view: &View<'_>, key: &str) -> Result<bool> {
        let sql = format!("SELECT 1 FROM {} WHERE key = ?1", storage::table(view.id));
        Ok(self
            .db
            .conn
            .query_row(&sql, [key], |_| Ok(()))
            .optional()?
            .is_some())
    }

    pub(crate) fn must_exist(&self, view: &View<'_>, key: &str) -> Result<()> {
        if self.exists(view, key)? {
            Ok(())
        } else {
            err(
                ErrorKind::NotFound,
                format!("collection `{}` has no record `{key}`", view.name),
            )
        }
    }

    /// Inserts a record and returns its key.
    ///
    /// `record` holds values in the record's shape, nested objects as [`Value::Object`]. If it
    /// leaves out the primary key, the key is the app's key generator's, or a new `UUIDv7`,
    /// checked as a key given. Fields left out get their default;
    /// counters start at their value (an addition from zero); sets hold their values.
    ///
    /// # Errors
    ///
    /// - `invalidValue` if a value does not fit its field (a counter's starting amount that
    ///   does not fit 64 bits included), a field is unknown, the key is not a valid key, the
    ///   key generator fails, or there is no such collection;
    /// - `exists` if a live record has the key;
    /// - `required` if a required field gets no value.
    pub(crate) fn insert_unguarded(
        &mut self,
        collection: &str,
        record: &BTreeMap<String, Value>,
    ) -> Result<String> {
        self.insert_with(collection, record, Vec::new())
    }

    /// Inserts a record with attachment changes, checked, and returns its key.
    pub(crate) fn insert_with(
        &mut self,
        collection: &str,
        record: &BTreeMap<String, Value>,
        attachments: Vec<super::AttachmentChange>,
    ) -> Result<String> {
        let db = self.db;
        let view = db.view(collection)?;
        let mut flat = Flat::new();
        flatten(&view, "", record, &mut flat)?;
        let key = match flat.remove(&view.def.primary_key) {
            None | Some(Value::Null) => new_key(db, collection)?,
            Some(Value::String(key)) => key.clone(),
            Some(_) => return err(ErrorKind::InvalidValue, "the primary key must be a string"),
        };
        check_key(&key)?;
        let mut changes = Vec::new();
        for (path, id, field) in view.value_fields() {
            let given = flat.get(path).copied();
            match field.ty {
                FieldType::Counter => {
                    let amount = match given {
                        Some(Value::Null) => {
                            return err(
                                ErrorKind::InvalidValue,
                                format!("{path}: a counter always has a value"),
                            );
                        }
                        Some(value) => counter_units(value, field.scale, path)?,
                        None => field.counter_default.unwrap_or(0),
                    };
                    if amount != 0 {
                        let mut e = Encoder::new();
                        e.integer(amount);
                        changes.push(Change {
                            field: id,
                            op: op::ADD,
                            rule: None,
                            value: e.into_bytes(),
                        });
                    }
                }
                _ if field.is_set() => {
                    let items = match given {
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
                    let FieldValue::Array(list) = &items else {
                        unreachable!("a set coerces to an array")
                    };
                    if !list.is_empty() {
                        changes.push(Change {
                            field: id,
                            op: op::SET,
                            rule: None,
                            value: items.to_cbor(),
                        });
                    }
                }
                _ => {
                    // Absent and `null` are the same (`spec/data-model.md` section 6): both
                    // get the default.
                    let value = match given {
                        Some(Value::Null) | None => field.default.clone(),
                        Some(value) => Some(coerce(value, field, path)?),
                    };
                    if value.is_none() && field.required {
                        return err(ErrorKind::Required, format!("{path} is required"));
                    }
                    changes.push(Change {
                        field: id,
                        op: op::SET,
                        rule: field.rule.clone(),
                        value: value
                            .as_ref()
                            .map_or_else(|| NULL.to_vec(), FieldValue::to_cbor),
                    });
                }
            }
        }
        if self.exists(&view, &key)? {
            return err(
                ErrorKind::Exists,
                format!("collection `{collection}` already has a record `{key}`"),
            );
        }
        // A local insert saw everything before it, so it starts a new life: computing the record
        // again leaves nothing of an earlier one.
        self.push_with_attachments(&view, kind::INSERT, &key, changes, attachments)?;
        Ok(key)
    }

    /// Changes fields of a record. Keys of `values` are field paths (`address.city`) or names
    /// with nested objects; `null` unsets a field.
    ///
    /// # Errors
    ///
    /// - `notFound` if there is no such record;
    /// - `invalidValue` if a value does not fit its field, a field is unknown, the primary key,
    ///   a counter or a set is given, or `values` is empty;
    /// - `required` if a required field is unset.
    pub(crate) fn update_unguarded(
        &mut self,
        collection: &str,
        key: &str,
        values: &BTreeMap<String, Value>,
    ) -> Result<()> {
        let db = self.db;
        let view = db.view(collection)?;
        let mut flat = Flat::new();
        for (path, value) in values {
            flatten_one(&view, path, value, &mut flat)?;
        }
        if flat.is_empty() {
            return err(
                ErrorKind::InvalidValue,
                "an update gives at least one field",
            );
        }
        let mut changes = Vec::new();
        for (path, value) in &flat {
            let field = &view.def.fields[path];
            if path == &view.def.primary_key {
                return err(ErrorKind::InvalidValue, "a record's key never changes");
            }
            if field.ty == FieldType::Counter || field.is_set() {
                return err(
                    ErrorKind::InvalidValue,
                    format!(
                        "{path}: a counter changes only by additions, a set only by adding and removing values"
                    ),
                );
            }
            let value = match value {
                Value::Null if field.required => {
                    return err(ErrorKind::Required, format!("{path} is required"));
                }
                Value::Null => None,
                value => Some(coerce(value, field, path)?),
            };
            let id = view.ids[path];
            changes.push(Change {
                field: id,
                op: op::SET,
                rule: field.rule.clone(),
                value: value
                    .as_ref()
                    .map_or_else(|| NULL.to_vec(), FieldValue::to_cbor),
            });
        }
        self.must_exist(&view, key)?;
        self.push(&view, kind::UPDATE, key, changes)
    }

    /// Deletes a record. Its counter totals are kept in the log's derived tables, as the spec
    /// asks, but it no longer shows in reads.
    ///
    /// # Errors
    ///
    /// `notFound` if there is no such record.
    pub(crate) fn delete_unguarded(&mut self, collection: &str, key: &str) -> Result<()> {
        let view = self.db.view(collection)?;
        self.must_exist(&view, key)?;
        self.push(&view, kind::DELETE, key, Vec::new())
    }

    pub(crate) fn field<'v>(view: &'v View<'_>, path: &str) -> Result<(FieldId, &'v FieldDef)> {
        match (view.def.fields.get(path), view.ids.get(path)) {
            (Some(def), Some(&id)) => Ok((id, def)),
            _ => err(
                ErrorKind::InvalidValue,
                format!("collection `{}` has no field `{path}`", view.name),
            ),
        }
    }

    /// Adds `amount` to a counter: an integer, or for a scaled counter a decimal string or
    /// [`Value::Decimal`] with at most `scale` decimal places. A negative amount subtracts.
    ///
    /// # Errors
    ///
    /// - `notFound` if there is no such record;
    /// - `invalidValue` if the field is not a counter or the amount does not fit its scale;
    /// - `counterOverflow` if this device's total would leave 64 bits.
    fn add_unguarded(
        &mut self,
        collection: &str,
        key: &str,
        field: &str,
        amount: &Value,
    ) -> Result<()> {
        let db = self.db;
        let view = db.view(collection)?;
        let (id, def) = Self::field(&view, field)?;
        if def.ty != FieldType::Counter {
            return err(ErrorKind::InvalidValue, format!("{field} is not a counter"));
        }
        let units = counter_units(amount, def.scale, field)?;
        self.must_exist(&view, key)?;
        self.push_addition(&view, key, id, i128::from(units), field)
    }

    /// Writes a counter addition of `units` to the counter `id` of a live record, once this
    /// device's total is known to stay within 64 bits.
    pub(super) fn push_addition(
        &mut self,
        view: &View<'_>,
        key: &str,
        id: FieldId,
        units: i128,
        path: &str,
    ) -> Result<()> {
        let db = self.db;
        let totals = counter_totals(db, view.id, key, id)?;
        let own_dev = if view.def.local {
            db.local.dev
        } else {
            self.numbers.device_row
        };
        let own = totals.get(&own_dev).copied().unwrap_or(0);
        let (Ok(units), Ok(_)) = (i64::try_from(units), i64::try_from(own + units)) else {
            return err(
                ErrorKind::CounterOverflow,
                format!("{path}: this device's total would leave 64 bits"),
            );
        };
        let mut e = Encoder::new();
        e.integer(units);
        self.push(
            view,
            kind::UPDATE,
            key,
            vec![Change {
                field: id,
                op: op::ADD,
                rule: None,
                value: e.into_bytes(),
            }],
        )
    }

    /// Adds a value to a set.
    ///
    /// # Errors
    ///
    /// `notFound` if there is no such record; `invalidValue` if the field is not a set or the
    /// value does not fit its items.
    fn set_add_unguarded(
        &mut self,
        collection: &str,
        key: &str,
        field: &str,
        value: &Value,
    ) -> Result<()> {
        self.set_change(collection, key, field, value, op::SET_ADD)
    }

    /// Removes a value from a set. Removing a value the set does not hold is still a write.
    ///
    /// # Errors
    ///
    /// As [`Transaction::set_add`].
    fn set_remove_unguarded(
        &mut self,
        collection: &str,
        key: &str,
        field: &str,
        value: &Value,
    ) -> Result<()> {
        self.set_change(collection, key, field, value, op::SET_REMOVE)
    }

    fn set_change(
        &mut self,
        collection: &str,
        key: &str,
        field: &str,
        value: &Value,
        change_op: i64,
    ) -> Result<()> {
        let db = self.db;
        let view = db.view(collection)?;
        let (id, def) = Self::field(&view, field)?;
        if !def.is_set() {
            return err(ErrorKind::InvalidValue, format!("{field} is not a set"));
        }
        let item = coerce_set_item(value, def, field)?;
        self.must_exist(&view, key)?;
        self.push(
            &view,
            kind::UPDATE,
            key,
            vec![Change {
                field: id,
                op: change_op,
                rule: None,
                value: item.to_cbor(),
            }],
        )
    }
}

/// The counter totals of one field of one record, by device.
pub(super) fn counter_totals(
    db: &Database,
    collection: CollectionId,
    key: &str,
    field: FieldId,
) -> Result<BTreeMap<i64, i128>> {
    let mut statement = db.conn.prepare_cached(
        "SELECT dev, total FROM cairn_counters WHERE collection = ?1 AND key = ?2 AND field = ?3",
    )?;
    let rows = statement.query_map(params![collection, key, field], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
    })?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (dev, bytes) = row?;
        let total = total_from_bytes(&bytes).ok_or_else(|| {
            Error::new(ErrorKind::Storage, "a counter total that is not 16 bytes")
        })?;
        out.insert(dev, total);
    }
    Ok(out)
}
