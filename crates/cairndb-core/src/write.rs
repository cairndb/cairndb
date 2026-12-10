//! Writes by the app (`spec/storage.md` section 9.1): checking each write, numbering it, adding
//! it to the change log, and computing the records it touched again, all in one SQLite
//! transaction.
//!
//! Each write goes into the log as soon as it is checked, and the record it touched is computed
//! again from the log ([`crate::derive`]), or for a plain edit updated in place with the same
//! result ([`crate::derive::local_edit`]). So the derived tables always equal what the log
//! gives, and each later write of the transaction is checked against the state the earlier ones
//! left.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};

use crate::cbor::Encoder;
use crate::chain::{CollectionId, FieldId};
use crate::database::{Database, SqlTransaction, View, set_meta, write_number_to_i64};
use crate::derive;
use crate::error::{Error, ErrorKind, Result, err};
use crate::live::Touched;
use crate::log::{LogLevel, describe_error};
use crate::merge::exchange::encode_transaction;
use crate::platform::DeviceId;
use crate::schema::{FieldDef, FieldType, Rule};
use crate::storage::{self, kind, op};
use crate::typed::{
    FieldValue, check_key, coerce, coerce_set_item, counter_units, total_from_bytes,
};
use crate::value::Value;

/// The largest encoding of a transaction the app may write: the largest entry a device takes
/// in (4 MiB, `spec/sync.md` section 14), less room for the `saw` entry a move to a new device
/// id adds (`spec/storage.md` section 4.5).
const MAX_WRITTEN_BYTES: usize = crate::merge::exchange::MAX_ENTRY_BYTES - 64;

/// Clock counts stay below this; received readings at or above it are refused.
pub(crate) const MAX_CLOCK_COUNT: i64 = 1 << 32;
/// The largest *wall* a device takes from its own clock, and the largest a received reading may
/// have unless it follows readings this device holds (`spec/merge-rules.md` section 3.2). It is
/// far beyond any real time, and far below the largest wall, so that a device can always follow
/// any reading it accepted.
pub(crate) const WALL_CEILING: i64 = 1 << 62;
/// CBOR `null`: the value of an op 1 change that unsets a field.
const NULL: [u8; 1] = [0xf6];
/// An empty CBOR map: what a local-only transaction saw.
const EMPTY_MAP: [u8; 1] = [0xa0];

/// What [`Database::write`] changes once its transaction commits.
struct Finished {
    /// The new device id and `dev`, if the transaction moved to one (`spec/storage.md` 4.5).
    moved: Option<(DeviceId, i64)>,
    shared_last: u64,
    local_last: u64,
}

/// One change of a write, before it is stored.
pub(crate) struct Change {
    pub field: FieldId,
    pub op: i64,
    pub rule: Option<Rule>,
    pub value: Vec<u8>,
}

/// The writes of a transaction under one device id.
#[derive(Clone, Copy, Debug, Default)]
struct Lane {
    /// The row in `cairn_transactions`, once there is a write.
    txn: Option<i64>,
    /// How many writes it holds so far.
    writes: u64,
}

/// An app transaction: several writes that are stored together or not at all.
///
/// Get one from [`Database::write`]. Each write is checked against the database as the
/// transaction's earlier writes left it. If a write fails, return its error from the closure:
/// the whole transaction is rolled back.
pub struct Transaction<'db> {
    pub(crate) db: &'db Database,
    /// Writes to collections that sync, under this device's id.
    shared: Lane,
    /// Writes to local-only collections, under the local id (`spec/storage.md` section 4.7).
    /// Both are stored in one SQLite transaction, so they still commit together.
    local: Lane,
    clock: (i64, i64),
    /// The first write that failed: a transaction with a failed write never commits.
    failed: Option<Error>,
    /// The records and fields its writes touched, for live queries.
    touched: Touched,
}

impl std::fmt::Debug for Transaction<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transaction")
            .field("writes", &(self.shared.writes + self.local.writes))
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
            shared: Lane::default(),
            local: Lane::default(),
            clock: self.clock,
            failed: None,
            touched: Touched::default(),
        };
        let out = body(&mut transaction)?;
        let Transaction {
            shared,
            local,
            clock,
            failed,
            touched,
            ..
        } = transaction;
        if let Some(error) = failed {
            // A write failed and the closure went on: nothing is stored.
            return Err(error);
        }
        if shared.txn.is_none() && local.txn.is_none() {
            tx.commit()?;
            return Ok(out);
        }
        let mut recorded = None;
        let committed = self
            .finish(shared, local, clock, &mut recorded)
            .and_then(|done| {
                tx.commit()?;
                Ok(done)
            });
        let done = match committed {
            Ok(done) => done,
            Err(error) => {
                if let Some(last) = recorded {
                    // Give back the write numbers recorded for the failed commit, so the next
                    // transaction need not move to a new device id (`spec/storage.md` 4.8).
                    let _ =
                        self.platform
                            .compare_and_set_write_number(&self.device, last, self.held);
                }
                self.log(LogLevel::Error, "writeFailed", |data| {
                    format!(
                        "a transaction was rolled back: {}",
                        describe_error(&error, data)
                    )
                });
                return Err(error);
            }
        };
        if let Some((device, dev)) = done.moved {
            self.device = device;
            self.dev = dev;
            self.log(LogLevel::Warn, "deviceMoved", |_| {
                "another copy of this database used its write numbers: the transaction moved to a new device id"
                    .to_owned()
            });
        }
        self.held = done.shared_last;
        self.local.held = done.local_last;
        self.clock = clock;
        self.log(LogLevel::Debug, "committed", |_| {
            format!(
                "committed a transaction of {} writes",
                shared.writes + local.writes
            )
        });
        self.notify_live(&touched);
        Ok(out)
    }

    /// Completes the log rows of a transaction before it commits (`spec/storage.md` section
    /// 9.1, step 4): each lane's `last` and digest, `held`, the clock, and the write-number
    /// record, which may first move the shared lane to a new device id (section 4.5).
    ///
    /// `recorded` is set to the write number recorded for this device's id, once it is.
    fn finish(
        &self,
        shared: Lane,
        local: Lane,
        clock: (i64, i64),
        recorded: &mut Option<u64>,
    ) -> Result<Finished> {
        let mut done = Finished {
            moved: None,
            shared_last: self.held,
            local_last: self.local.held,
        };
        if let Some(txn) = shared.txn {
            let mut last = self.held + shared.writes;
            self.conn.execute(
                "UPDATE cairn_transactions SET last = ?1 WHERE txn = ?2",
                params![write_number_to_i64(last)?, txn],
            )?;
            // Every transaction must be one other devices can take in (`spec/sync.md` section
            // 14), checked before the write number is recorded. A move to a new device id
            // below adds one entry to `saw`, which the room left covers.
            let size = encode_transaction(&self.conn, txn)?.len();
            if size > MAX_WRITTEN_BYTES {
                return err(
                    ErrorKind::InvalidValue,
                    format!(
                        "the transaction's encoding is {size} bytes, more than a transaction may \
                         be ({MAX_WRITTEN_BYTES}); split it into smaller transactions"
                    ),
                );
            }
            let mut dev = self.dev;
            if self
                .platform
                .compare_and_set_write_number(&self.device, self.held, last)?
            {
                *recorded = Some(last);
            } else {
                // Another copy of this file used these write numbers.
                let (device, new_dev) = self.move_transaction(txn, shared.writes)?;
                done.moved = Some((device, new_dev));
                dev = new_dev;
                last = shared.writes;
            }
            self.seal(txn, dev, last)?;
            done.shared_last = last;
        }
        if let Some(txn) = local.txn {
            let last = self.local.held + local.writes;
            self.conn.execute(
                "UPDATE cairn_transactions SET last = ?1 WHERE txn = ?2",
                params![write_number_to_i64(last)?, txn],
            )?;
            self.seal(txn, self.local.dev, last)?;
            done.local_last = last;
        }
        set_meta(&self.conn, "clockWall", clock.0)?;
        set_meta(&self.conn, "clockCount", clock.1)?;
        Ok(done)
    }

    /// Stores a transaction's digest and its device's new `held`.
    fn seal(&self, txn: i64, dev: i64, last: u64) -> Result<()> {
        let digest = Sha256::digest(encode_transaction(&self.conn, txn)?);
        self.conn.execute(
            "UPDATE cairn_transactions SET digest = ?1 WHERE txn = ?2",
            params![digest.to_vec(), txn],
        )?;
        self.conn.execute(
            "UPDATE cairn_devices SET held = ?1 WHERE dev = ?2",
            params![write_number_to_i64(last)?, dev],
        )?;
        Ok(())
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

    /// The number of a rule in `cairn_rules`, by its name (`keepBoth`, `lastWins` or
    /// `custom:<name>`), adding a custom rule the first time it is used.
    pub(crate) fn rule_number_by_name(&self, name: &str) -> Result<i64> {
        let found: Option<i64> = self
            .conn
            .prepare_cached("SELECT rule FROM cairn_rules WHERE name = ?1")?
            .query_row([name], |r| r.get(0))
            .optional()?;
        if let Some(number) = found {
            return Ok(number);
        }
        self.conn.execute(
            "INSERT INTO cairn_rules (rule, name) VALUES ((SELECT max(rule) + 1 FROM cairn_rules), ?1)",
            [name],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// What a new transaction saw: the version vector without this device, as deterministic
    /// CBOR (`spec/storage.md` section 5.4).
    fn saw(&self) -> Result<Vec<u8>> {
        self.saw_excluding(&self.device)
    }

    /// The version vector without `device`, as deterministic CBOR.
    pub(crate) fn saw_excluding(&self, device: &DeviceId) -> Result<Vec<u8>> {
        let vector: Vec<(DeviceId, u64)> = self
            .version_vector()?
            .into_iter()
            .filter(|(id, _)| id != device)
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
    /// How many writes the transaction holds so far, under both ids.
    pub(crate) fn write_count(&self) -> u64 {
        self.shared.writes + self.local.writes
    }

    /// Remembers the first failed write, so the transaction cannot commit after it.
    pub(crate) fn guard<T>(&mut self, result: Result<T>) -> Result<T> {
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

    /// The next clock reading (`spec/merge-rules.md` section 3.2). The platform's time counts
    /// up to [`WALL_CEILING`]. When the count is used up, the reading moves on a millisecond.
    ///
    /// # Errors
    ///
    /// `storage` when the reading cannot move on: its *wall* is the largest there is. A device
    /// that keeps to the ceiling on receipt never gets there.
    fn tick(&mut self) -> Result<(i64, i64)> {
        let now = self.db.platform.now().min(WALL_CEILING);
        self.clock = if now > self.clock.0 {
            (now, 0)
        } else if self.clock.1 + 1 < MAX_CLOCK_COUNT {
            (self.clock.0, self.clock.1 + 1)
        } else {
            let Some(wall) = self.clock.0.checked_add(1) else {
                return err(
                    ErrorKind::Storage,
                    "the clock cannot move past its last reading (a received reading took it \
                     to the end of its range)",
                );
            };
            (wall, 0)
        };
        Ok(self.clock)
    }

    /// Adds a checked write to the log and computes its record again.
    pub(crate) fn push(
        &mut self,
        view: &View<'_>,
        write_kind: i64,
        key: &str,
        mut changes: Vec<Change>,
    ) -> Result<()> {
        changes.sort_by_key(|c| c.field);
        // A local update sees every write the device holds: it changes the values and conflicts
        // of the fields it writes, and the record's existence only through an open delete
        // (its `onDelete` can differ from theirs), which is checked after it is computed.
        let edit = matches!(write_kind, kind::UPDATE | kind::RESOLVE);
        if edit {
            self.touched
                .fields(view.id, key, changes.iter().map(|c| c.field));
        } else {
            self.touched.whole(view.id, key);
        }
        let (wall, count) = self.tick()?;
        let db = self.db;
        let local = view.def.local;
        let (dev, held, lane) = if local {
            (db.local.dev, db.local.held, &mut self.local)
        } else {
            (db.dev, db.held, &mut self.shared)
        };
        let txn = if let Some(txn) = lane.txn {
            txn
        } else {
            // `last` and the digest are set when the transaction commits. A local-only
            // transaction saw no other device: it is never sent (`spec/storage.md` 4.7).
            let first = write_number_to_i64(held + 1)?;
            let saw = if local { EMPTY_MAP.to_vec() } else { db.saw()? };
            db.conn.execute(
                "INSERT INTO cairn_transactions (dev, first, last, saw, schema, hash, digest)
                 VALUES (?1, ?2, ?2, ?3, ?4, ?5, x'')",
                params![
                    dev,
                    first,
                    saw,
                    db.version,
                    db.chain.hash(db.version).to_vec()
                ],
            )?;
            let txn = db.conn.last_insert_rowid();
            lane.txn = Some(txn);
            txn
        };
        lane.writes += 1;
        let number = write_number_to_i64(held + lane.writes)?;
        db.conn
            .prepare_cached(
                "INSERT INTO cairn_writes (dev, number, txn, wall, count, kind, collection, key, onDelete)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?
            .execute(params![
                dev,
                number,
                txn,
                wall,
                count,
                write_kind,
                view.id,
                key,
                view.def.on_delete as i64
            ])?;
        for change in &changes {
            let rule = change
                .rule
                .as_ref()
                .map(|r| db.rule_number_by_name(&r.name()))
                .transpose()?;
            db.conn
                .prepare_cached(
                    "INSERT INTO cairn_changes (dev, number, field, op, rule, value)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?
                .execute(params![
                    dev,
                    number,
                    change.field,
                    change.op,
                    rule,
                    change.value
                ])?;
        }
        if derive::local_edit(db, view, key, write_kind, &changes, dev)? {
            // The shortcut changes no record's existence.
            return Ok(());
        }
        // The log rows just added leave the record table as it was.
        let existed = if edit {
            Some(self.exists(view, key)?)
        } else {
            None
        };
        let derived = derive::compute(db, view, key)?;
        derive::write(db, view, key, &derived)?;
        if let Some(before) = existed
            && before != self.exists(view, key)?
        {
            self.touched.whole(view.id, key);
        }
        Ok(())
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
    /// leaves out the primary key, the key is a new `UUIDv7`. Fields left out get their default;
    /// counters start at their value (an addition from zero); sets hold their values.
    ///
    /// # Errors
    ///
    /// - `invalidValue` if a value does not fit its field (a counter's starting amount that
    ///   does not fit 64 bits included), a field is unknown, the key is not a valid key, or
    ///   there is no such collection;
    /// - `exists` if a live record has the key;
    /// - `required` if a required field gets no value.
    pub(crate) fn insert_unguarded(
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
        self.push(&view, kind::INSERT, &key, changes)?;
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
        let totals = counter_totals(db, view.id, key, id)?;
        let own_dev = if view.def.local { db.local.dev } else { db.dev };
        let own = totals.get(&own_dev).copied().unwrap_or(0);
        let new_own = own + i128::from(units);
        if i64::try_from(new_own).is_err() {
            return err(
                ErrorKind::CounterOverflow,
                format!("{field}: this device's total would leave 64 bits"),
            );
        }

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
