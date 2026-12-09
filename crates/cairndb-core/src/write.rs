//! Writes by the app (`spec/storage.md` section 9.1): checking each write, numbering it, adding
//! it to the change log, and updating the derived tables, all in one SQLite transaction.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use rusqlite::types::Value as SqlValue;
use rusqlite::{OptionalExtension, params, params_from_iter};
use sha2::{Digest, Sha256};

use crate::cbor::Encoder;
use crate::chain::{CollectionId, FieldId};
use crate::database::{Database, SqlTransaction, View, set_meta, write_number_to_i64};
use crate::error::{Error, ErrorKind, Result, err};
use crate::json::Json;
use crate::platform::DeviceId;
use crate::schema::{FieldDef, FieldType, OnDelete, Rule};
use crate::storage::{self, kind, op};
use crate::typed::{
    FieldValue, check_key, coerce, coerce_set_item, column_to_value, counter_units, sort_set,
    total_bytes, total_from_bytes,
};
use crate::value::Value;

/// CBOR `null`: the value of an op 1 change that unsets a field.
const NULL: [u8; 1] = [0xf6];

/// One change of a write, before it is stored.
struct Change {
    field: FieldId,
    op: i64,
    rule: Option<Rule>,
    value: Vec<u8>,
}

/// One write, before it is stored.
struct PendingWrite {
    wall: i64,
    count: i64,
    kind: i64,
    collection: CollectionId,
    key: String,
    on_delete: OnDelete,
    changes: Vec<Change>,
}

/// An app transaction: several writes that are stored together or not at all.
///
/// Get one from [`Database::write`]. Each write is checked against the database as the
/// transaction's earlier writes left it. If a write fails, return its error from the closure:
/// the whole transaction is rolled back.
pub struct Transaction<'db> {
    db: &'db Database,
    writes: Vec<PendingWrite>,
    clock: (i64, i64),
    /// The first write that failed: a transaction with a failed write never commits.
    failed: Option<Error>,
}

impl std::fmt::Debug for Transaction<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transaction")
            .field("writes", &self.writes.len())
            .finish_non_exhaustive()
    }
}

impl Database {
    /// Runs `body` as one transaction. If it returns `Ok`, every write it made is stored; if it
    /// returns an error, nothing is.
    ///
    /// # Errors
    ///
    /// The error `body` returns, or `storage` if SQLite or the platform fails on commit.
    pub fn write<T>(&mut self, body: impl FnOnce(&mut Transaction<'_>) -> Result<T>) -> Result<T> {
        let tx = SqlTransaction::begin(&self.conn)?;
        let mut transaction = Transaction {
            db: self,
            writes: Vec::new(),
            clock: self.clock,
            failed: None,
        };
        let out = body(&mut transaction)?;
        let Transaction {
            writes,
            clock,
            failed,
            ..
        } = transaction;
        if let Some(error) = failed {
            // A write failed and the closure went on: nothing is stored.
            return Err(error);
        }
        if writes.is_empty() {
            tx.commit()?;
            return Ok(out);
        }
        let last = self.store_log(&writes)?;
        set_meta(&self.conn, "clockWall", clock.0)?;
        set_meta(&self.conn, "clockCount", clock.1)?;
        self.platform.store_write_number(&self.device, last)?;
        tx.commit()?;
        self.held = last;
        self.clock = clock;
        Ok(out)
    }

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

    /// The number of a rule in `cairn_rules`, adding a custom rule the first time it is used.
    fn rule_number(&self, rule: &Rule) -> Result<i64> {
        let name = rule.name();
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT rule FROM cairn_rules WHERE name = ?1",
                [&name],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(number) = found {
            return Ok(number);
        }
        self.conn.execute(
            "INSERT INTO cairn_rules (rule, name) VALUES ((SELECT max(rule) + 1 FROM cairn_rules), ?1)",
            [&name],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Adds a transaction's writes to the log (`spec/storage.md` sections 5 and 9.1, step 3) and
    /// returns its last write number.
    fn store_log(&self, writes: &[PendingWrite]) -> Result<u64> {
        let first = self.held + 1;
        let last = self.held + writes.len() as u64;
        let saw = self.saw()?;
        let hash = self.chain.hash(self.version);
        let digest = digest(&self.device, first, &saw, self.version, &hash, writes);
        self.conn.execute(
            "INSERT INTO cairn_transactions (dev, first, last, saw, schema, hash, digest)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                self.dev,
                write_number_to_i64(first)?,
                write_number_to_i64(last)?,
                saw,
                self.version,
                hash.to_vec(),
                digest.to_vec()
            ],
        )?;
        let txn = self.conn.last_insert_rowid();
        let mut insert_write = self.conn.prepare_cached(
            "INSERT INTO cairn_writes (dev, number, txn, wall, count, kind, collection, key, onDelete)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        let mut insert_change = self.conn.prepare_cached(
            "INSERT INTO cairn_changes (dev, number, field, op, rule, value) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for (number, write) in (first..).zip(writes) {
            let number = write_number_to_i64(number)?;
            insert_write.execute(params![
                self.dev,
                number,
                txn,
                write.wall,
                write.count,
                write.kind,
                write.collection,
                write.key,
                write.on_delete as i64
            ])?;
            for change in &write.changes {
                let rule = change
                    .rule
                    .as_ref()
                    .map(|r| self.rule_number(r))
                    .transpose()?;
                insert_change.execute(params![
                    self.dev,
                    number,
                    change.field,
                    change.op,
                    rule,
                    change.value
                ])?;
            }
        }
        self.conn.execute(
            "UPDATE cairn_devices SET held = ?1 WHERE dev = ?2",
            params![write_number_to_i64(last)?, self.dev],
        )?;
        Ok(last)
    }

    /// What a new transaction saw: the version vector without this device, as deterministic
    /// CBOR (`spec/storage.md` section 5.4).
    fn saw(&self) -> Result<Vec<u8>> {
        let vector: Vec<(DeviceId, u64)> = self
            .version_vector()?
            .into_iter()
            .filter(|(id, _)| *id != self.device)
            .collect();
        let mut e = Encoder::new();
        e.map(vector.len());
        for (id, held) in vector {
            e.bytes(&id);
            e.unsigned(held);
        }
        Ok(e.into_bytes())
    }
}

/// SHA-256 of a transaction's canonical encoding (`spec/storage.md` section 5.6).
fn digest(
    device: &DeviceId,
    first: u64,
    saw: &[u8],
    schema: u32,
    hash: &[u8; 32],
    writes: &[PendingWrite],
) -> [u8; 32] {
    let mut e = Encoder::new();
    e.array(6);
    e.bytes(device);
    e.unsigned(first);
    e.raw(saw);
    e.unsigned(u64::from(schema));
    e.bytes(hash);
    e.array(writes.len());
    for write in writes {
        e.array(7);
        e.integer(write.wall);
        e.integer(write.count);
        e.integer(write.kind);
        e.integer(write.collection);
        e.text(&write.key);
        e.integer(write.on_delete as i64);
        e.array(write.changes.len());
        for change in &write.changes {
            e.array(4);
            e.integer(change.field);
            e.integer(change.op);
            match &change.rule {
                Some(rule) => e.text(&rule.name()),
                None => e.null(),
            }
            e.raw(&change.value);
        }
    }
    Sha256::digest(e.into_bytes()).into()
}

/// The field ids and settings a write touches, flattened from nested objects.
type Flat<'v> = BTreeMap<String, &'v Value>;

/// Flattens a record or an update into field paths. An object value sets the nested fields it
/// lists; `null` for an object unsets every field inside it.
fn flatten<'v>(
    view: &View<'_>,
    prefix: &str,
    values: &'v BTreeMap<String, Value>,
    out: &mut Flat<'v>,
) -> Result<()> {
    for (name, value) in values {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        flatten_one(view, &path, value, out)?;
    }
    Ok(())
}

fn flatten_one<'v>(
    view: &View<'_>,
    path: &str,
    value: &'v Value,
    out: &mut Flat<'v>,
) -> Result<()> {
    let Some(field) = view.def.fields.get(path) else {
        return err(
            ErrorKind::InvalidValue,
            format!("collection `{}` has no field `{path}`", view.name),
        );
    };
    if field.ty == FieldType::Object {
        match value {
            Value::Object(inner) => return flatten(view, path, inner, out),
            Value::Null => {
                let inside = format!("{path}.");
                for nested in view.def.fields.keys().filter(|p| p.starts_with(&inside)) {
                    let def = &view.def.fields[nested];
                    let always_set = def.ty == FieldType::Counter || def.is_set();
                    if def.has_value() && !always_set && out.insert(nested.clone(), value).is_some()
                    {
                        return err(
                            ErrorKind::InvalidValue,
                            format!("the field `{nested}` is given twice"),
                        );
                    }
                }
                return Ok(());
            }
            _ => {
                return err(
                    ErrorKind::InvalidValue,
                    format!("{path}: expected an object"),
                );
            }
        }
    }
    if out.insert(path.to_owned(), value).is_some() {
        return err(
            ErrorKind::InvalidValue,
            format!("the field `{path}` is given twice"),
        );
    }
    Ok(())
}

/// Makes a new key: a `UUIDv7` in lower case with hyphens (`spec/data-model.md` section 5).
fn uuid_v7(db: &Database) -> Result<String> {
    let mut bytes = [0u8; 16];
    db.platform.fill_random(&mut bytes[6..])?;
    let time = u64::try_from(db.platform.now()).unwrap_or(0) & 0xffff_ffff_ffff;
    bytes[..6].copy_from_slice(&time.to_be_bytes()[2..]);
    bytes[6] = 0x70 | (bytes[6] & 0x0f);
    bytes[8] = 0x80 | (bytes[8] & 0x3f);
    let mut out = String::with_capacity(36);
    for (i, b) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

impl Transaction<'_> {
    /// Remembers the first failed write, so the transaction cannot commit after it.
    fn guard<T>(&mut self, result: Result<T>) -> Result<T> {
        if let Err(e) = &result {
            self.failed.get_or_insert_with(|| e.clone());
        }
        result
    }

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

    /// The next clock reading (`spec/merge-rules.md` section 3.2).
    fn tick(&mut self) -> (i64, i64) {
        let now = self.db.platform.now();
        self.clock = if now > self.clock.0 {
            (now, 0)
        } else {
            (self.clock.0, self.clock.1 + 1)
        };
        self.clock
    }

    fn push(&mut self, view: &View<'_>, write_kind: i64, key: &str, mut changes: Vec<Change>) {
        changes.sort_by_key(|c| c.field);
        let (wall, count) = self.tick();
        self.writes.push(PendingWrite {
            wall,
            count,
            kind: write_kind,
            collection: view.id,
            key: key.to_owned(),
            on_delete: view.def.on_delete,
            changes,
        });
    }

    fn exists(&self, view: &View<'_>, key: &str) -> Result<bool> {
        let sql = format!("SELECT 1 FROM {} WHERE key = ?1", storage::table(view.id));
        Ok(self
            .db
            .conn
            .query_row(&sql, [key], |_| Ok(()))
            .optional()?
            .is_some())
    }

    fn must_exist(&self, view: &View<'_>, key: &str) -> Result<()> {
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
    #[expect(
        clippy::too_many_lines,
        reason = "the insert rules of the spec, field type by field type"
    )]
    ///
    /// `record` holds values in the record's shape, nested objects as [`Value::Object`]. If it
    /// leaves out the primary key, the key is a new `UUIDv7`. Fields left out get their default;
    /// counters start at their value (an addition from zero); sets hold their values.
    ///
    /// # Errors
    ///
    /// - `invalidValue` if a value does not fit its field, a field is unknown, the key is not a
    ///   valid key, or there is no such collection;
    /// - `exists` if a live record has the key;
    /// - `required` if a required field gets no value;
    /// - `counterOverflow` if a counter's starting amount does not fit 64 bits.
    fn insert_unguarded(
        &mut self,
        collection: &str,
        record: &BTreeMap<String, Value>,
    ) -> Result<String> {
        let db = self.db;
        let view = db.view(collection)?;
        let mut flat = Flat::new();
        flatten(&view, "", record, &mut flat)?;
        let key = match flat.remove(&view.def.primary_key) {
            None | Some(Value::Null) => uuid_v7(db)?,
            Some(Value::String(key)) => key.clone(),
            Some(_) => return err(ErrorKind::InvalidValue, "the primary key must be a string"),
        };
        check_key(&key)?;
        let mut changes = Vec::new();
        let mut columns: Vec<(FieldId, SqlValue)> = Vec::new();
        let mut counters: Vec<(FieldId, i64)> = Vec::new();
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
                        counters.push((id, amount));
                    }
                    columns.push((id, SqlValue::Blob(total_bytes(i128::from(amount)))));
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
                    columns.push((id, items.to_sql()));
                }
                _ => {
                    let value = match given {
                        Some(Value::Null) => None,
                        Some(value) => Some(coerce(value, field, path)?),
                        None => field.default.clone(),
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
                    columns.push((
                        id,
                        value.as_ref().map_or(SqlValue::Null, FieldValue::to_sql),
                    ));
                }
            }
        }
        if self.exists(&view, &key)? {
            return err(
                ErrorKind::Exists,
                format!("collection `{collection}` already has a record `{key}`"),
            );
        }
        // A local insert saw everything before it, so it starts a new life: counter totals of
        // an earlier life go. Rows of fields the schema no longer has are left alone, as their
        // columns are (`spec/storage.md` section 10).
        let mut delete_counters = db.conn.prepare_cached(
            "DELETE FROM cairn_counters WHERE collection = ?1 AND key = ?2 AND field = ?3",
        )?;
        for (_, id, def) in view.value_fields() {
            if def.ty == FieldType::Counter {
                delete_counters.execute(params![view.id, key, id])?;
            }
        }
        for (field, amount) in counters {
            db.conn.execute(
                "INSERT INTO cairn_counters (collection, key, field, dev, total) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![view.id, key, field, db.dev, total_bytes(i128::from(amount))],
            )?;
        }
        let names: Vec<String> = columns.iter().map(|(f, _)| storage::column(*f)).collect();
        let placeholders: Vec<String> = (1..=columns.len() + 1).map(|i| format!("?{i}")).collect();
        let sql = format!(
            "INSERT INTO {} (key{}{}) VALUES ({})",
            storage::table(view.id),
            if names.is_empty() { "" } else { ", " },
            names.join(", "),
            placeholders.join(", ")
        );
        let mut values = vec![SqlValue::Text(key.clone())];
        values.extend(columns.into_iter().map(|(_, v)| v));
        db.conn.execute(&sql, params_from_iter(values))?;
        self.push(&view, kind::INSERT, &key, changes);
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
    fn update_unguarded(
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
        let mut columns = Vec::new();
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
            columns.push((
                id,
                value.as_ref().map_or(SqlValue::Null, FieldValue::to_sql),
            ));
        }
        self.must_exist(&view, key)?;
        let sets: Vec<String> = columns
            .iter()
            .enumerate()
            .map(|(i, (f, _))| format!("{} = ?{}", storage::column(*f), i + 2))
            .collect();
        let sql = format!(
            "UPDATE {} SET {} WHERE key = ?1",
            storage::table(view.id),
            sets.join(", ")
        );
        let mut params = vec![SqlValue::Text(key.to_owned())];
        params.extend(columns.into_iter().map(|(_, v)| v));
        db.conn.execute(&sql, params_from_iter(params))?;
        self.push(&view, kind::UPDATE, key, changes);
        Ok(())
    }

    /// Deletes a record. Its counter totals are kept in the log's derived tables, as the spec
    /// asks, but it no longer shows in reads.
    ///
    /// # Errors
    ///
    /// `notFound` if there is no such record.
    fn delete_unguarded(&mut self, collection: &str, key: &str) -> Result<()> {
        let view = self.db.view(collection)?;
        self.must_exist(&view, key)?;
        self.db.conn.execute(
            &format!("DELETE FROM {} WHERE key = ?1", storage::table(view.id)),
            [key],
        )?;
        self.push(&view, kind::DELETE, key, Vec::new());
        Ok(())
    }

    fn field<'v>(view: &'v View<'_>, path: &str) -> Result<(FieldId, &'v FieldDef)> {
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
        let totals = counter_totals(db, view.id, key, id)?;
        let own = totals.get(&db.dev).copied().unwrap_or(0);
        let new_own = own + i128::from(units);
        if i64::try_from(new_own).is_err() {
            return err(
                ErrorKind::CounterOverflow,
                format!("{field}: this device's total would leave 64 bits"),
            );
        }
        let sum: i128 = totals
            .iter()
            .filter(|(dev, _)| **dev != db.dev)
            .map(|(_, t)| *t)
            .sum::<i128>()
            + new_own;
        db.conn.execute(
            "DELETE FROM cairn_counters WHERE collection = ?1 AND key = ?2 AND field = ?3 AND dev = ?4",
            params![view.id, key, id, db.dev],
        )?;
        if new_own != 0 {
            db.conn.execute(
                "INSERT INTO cairn_counters (collection, key, field, dev, total) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![view.id, key, id, db.dev, total_bytes(new_own)],
            )?;
        }
        db.conn.execute(
            &format!(
                "UPDATE {} SET {} = ?2 WHERE key = ?1",
                storage::table(view.id),
                storage::column(id)
            ),
            params![key, total_bytes(sum)],
        )?;
        let mut e = Encoder::new();
        e.integer(units);
        self.push(
            &view,
            kind::UPDATE,
            key,
            vec![Change {
                field: id,
                op: op::ADD,
                rule: None,
                value: e.into_bytes(),
            }],
        );
        Ok(())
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
        let table = storage::table(view.id);
        let column = storage::column(id);
        let current: SqlValue = db.conn.query_row(
            &format!("SELECT {column} FROM {table} WHERE key = ?1"),
            [key],
            |r| r.get(0),
        )?;
        let Some(Ok(FieldValue::Array(mut items))) =
            column_to_value(&current, def).map(|v| coerce(&v, def, field))
        else {
            return Err(Error::new(
                ErrorKind::Storage,
                format!("{field}: the set column is not a JSON list"),
            ));
        };
        if change_op == op::SET_ADD {
            items.push(item.clone());
            sort_set(&mut items);
        } else {
            items.retain(|v| *v != item);
        }
        let text = Json::Array(items.iter().map(FieldValue::to_json).collect()).to_canonical();
        db.conn.execute(
            &format!("UPDATE {table} SET {column} = ?2 WHERE key = ?1"),
            params![key, text],
        )?;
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
        );
        Ok(())
    }
}

/// The counter totals of one field of one record, by device.
fn counter_totals(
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
