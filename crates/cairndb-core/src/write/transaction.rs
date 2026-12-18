//! The app's transactions: [`Database::write`] runs one, numbers its writes under one device id
//! or two, seals each lane with its digest, and commits it with the write-number record
//! (`spec/storage.md` sections 4.5 and 9.1).

use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};

use crate::database::{Database, SqlTransaction, set_meta, write_number_to_i64};
use crate::encoding::cbor::Encoder;
use crate::error::{Error, ErrorKind, Result, err};
use crate::live::Touched;
use crate::log::{LogLevel, describe_error};
use crate::merge::exchange::encode_transaction;
use crate::platform::DeviceId;

/// The largest encoding of a transaction the app may write: the largest entry a device takes
/// in (4 MiB, `spec/sync.md` section 14), less room for the `saw` entry a move to a new device
/// id adds (`spec/storage.md` section 4.5).
const MAX_WRITTEN_BYTES: usize = crate::merge::exchange::MAX_ENTRY_BYTES - 64;

/// This device's ids and highest write numbers as a transaction sees them: the database's,
/// and after each CairnDB transaction it seals, what that left. The database takes them once
/// the SQLite transaction commits.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Numbers {
    /// This device's id, under which writes to collections that sync are numbered.
    pub(crate) device: DeviceId,
    /// Its `dev` number.
    pub(crate) device_row: i64,
    /// Its highest write number.
    pub(crate) held: u64,
    /// The batch numbers claimed under it: its record outside the file holds `held` plus
    /// these (`spec/storage.md` section 15.1).
    pub(crate) claimed: u64,
    /// The highest write number of the local id (`spec/storage.md` section 4.7).
    pub(crate) local_held: u64,
}

/// A write number recorded with the platform for a CairnDB transaction that has not committed
/// yet: if the SQLite transaction fails, the record is set back (`spec/storage.md` section 4.8).
#[derive(Clone, Copy, Debug)]
struct Recorded {
    device: DeviceId,
    /// What the record held before.
    before: u64,
    /// What it holds now.
    now: u64,
}

/// The writes of a transaction under one device id.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Lane {
    /// The row in `cairn_transactions`, once there is a write.
    pub(super) txn: Option<i64>,
    /// How many writes it holds so far.
    pub(super) writes: u64,
    /// The most bytes its encoding can take so far.
    pub(super) bytes: usize,
}

/// An app transaction: several writes that are stored together or not at all.
///
/// Get one from [`Database::write`]. Each write is checked against the database as the
/// transaction's earlier writes left it. If a write fails, return its error from the closure:
/// the whole transaction is rolled back.
pub struct Transaction<'db> {
    pub(crate) db: &'db Database,
    /// This device's ids and write numbers, as the transaction left them so far.
    pub(crate) numbers: Numbers,
    /// Writes to collections that sync, under this device's id.
    pub(super) shared: Lane,
    /// Writes to local-only collections, under the local id (`spec/storage.md` section 4.7).
    /// Both are stored in one SQLite transaction, so they still commit together.
    pub(super) local: Lane,
    pub(super) clock: (i64, i64),
    /// The first write that failed: a transaction with a failed write never commits.
    pub(super) failed: Option<Error>,
    /// The records and fields its writes touched, for live queries.
    pub(super) touched: Touched,
    /// Whether a write that would make the shared lane larger than a transaction may be first
    /// seals it, so that its writes are stored as several CairnDB transactions in the one
    /// SQLite transaction (an import, `spec/data-model.md` section 12).
    pub(super) split: bool,
    /// The writes of the CairnDB transactions sealed so far.
    sealed_writes: u64,
    /// Whether a sealed transaction moved to a new device id (`spec/storage.md` section 4.5).
    moved: bool,
    /// The write number recorded for this device's id, once one is.
    recorded: Option<Recorded>,
    /// Whether sealing the writes so far failed while the body ran (a split import).
    pub(super) seal_failed: bool,
}

impl std::fmt::Debug for Transaction<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transaction")
            .field("writes", &self.write_count())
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
        #[cfg(feature = "sync")]
        self.settle_take()?;
        let tx = SqlTransaction::begin(&self.conn)?;
        let claimed = self.claimed_of(self.device_row)?;
        let mut transaction = Transaction {
            db: self,
            numbers: Numbers {
                device: self.device,
                device_row: self.device_row,
                held: self.held,
                claimed,
                local_held: self.local.held,
            },
            shared: Lane::default(),
            local: Lane::default(),
            clock: self.clock,
            failed: None,
            touched: Touched::default(),
            split: false,
            sealed_writes: 0,
            moved: false,
            recorded: None,
            seal_failed: false,
        };
        let out = body(&mut transaction).and_then(|out| match transaction.failed.take() {
            // A write failed and the closure went on: nothing is stored.
            Some(error) => Err(error),
            None => Ok(out),
        });
        let mut sealing = false;
        let mut committing = false;
        let committed = out.and_then(|out| {
            sealing = true;
            transaction.seal()?;
            committing = true;
            tx.commit()?;
            Ok(out)
        });
        let Transaction {
            numbers,
            clock,
            touched,
            sealed_writes,
            moved,
            recorded,
            seal_failed,
            ..
        } = transaction;
        let out = match committed {
            Ok(out) => out,
            Err(error) => {
                // Write numbers recorded for a transaction that did not commit are given back,
                // so the next one need not move to a new device id (`spec/storage.md` section
                // 4.8). After a COMMIT that failed for another reason than a full disk, its
                // writes may still be in the file when it next opens: the record stays ahead,
                // the safe side (section 4.5).
                let given_back = !committing || error.kind() == ErrorKind::StorageFull;
                if let Some(recorded) = recorded.filter(|_| given_back) {
                    let _ = self.platform.compare_and_set_write_number(
                        &recorded.device,
                        recorded.now,
                        recorded.before,
                    );
                }
                if sealing || seal_failed {
                    self.log(LogLevel::Error, "writeFailed", |data| {
                        format!(
                            "a transaction was rolled back: {}",
                            describe_error(&error, data)
                        )
                    });
                }
                return Err(error);
            }
        };
        if sealed_writes == 0 {
            return Ok(out);
        }
        if moved {
            self.log(LogLevel::Warn, "deviceMoved", |_| {
                "another copy of this database used its write numbers: the transaction moved to a new device id"
                    .to_owned()
            });
        }
        self.device = numbers.device;
        self.device_row = numbers.device_row;
        self.held = numbers.held;
        self.local.held = numbers.local_held;
        self.clock = clock;
        self.log(LogLevel::Debug, "committed", |_| {
            format!("committed a transaction of {sealed_writes} writes")
        });
        self.notify_live(&touched);
        Ok(out)
    }

    /// Stores a transaction's digest and its device's new `held`.
    fn store_digest(&self, txn: i64, dev: i64, last: u64) -> Result<()> {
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

    /// The version vector without `device`, as deterministic CBOR: what a new transaction of
    /// `device` saw (`spec/storage.md` section 5.4).
    pub(crate) fn saw_excluding(&self, device: &DeviceId) -> Result<Vec<u8>> {
        let caps = self.saw_caps()?;
        let vector: Vec<(DeviceId, u64)> = self
            .version_vector()?
            .into_iter()
            .filter(|(id, _)| id != device)
            .filter_map(|(id, held)| {
                // An id another copy may send, or no device will: capped at what is sealed.
                let held = caps
                    .iter()
                    .find(|(capped, _)| *capped == id)
                    .map_or(held, |&(_, cap)| held.min(cap));
                (held > 0).then_some((id, held))
            })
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

impl Transaction<'_> {
    /// How many writes the transaction holds so far, under both ids.
    pub(crate) fn write_count(&self) -> u64 {
        self.sealed_writes + self.shared.writes + self.local.writes
    }

    /// Stores its writes as several CairnDB transactions if they do not fit in one: a write
    /// that would make the encoding larger than a transaction may be first seals the writes
    /// before it, inside the same SQLite transaction (`spec/data-model.md` section 12).
    pub(crate) fn split_when_full(&mut self) {
        self.split = true;
    }

    /// Whether a shared write that adds at most `bytes` to the encoding must start a new
    /// CairnDB transaction first.
    pub(super) fn full_before(&self, bytes: usize) -> bool {
        self.split && self.shared.txn.is_some() && self.shared.bytes + bytes > MAX_WRITTEN_BYTES
    }

    /// Completes the log rows of the writes so far before the SQLite transaction commits
    /// (`spec/storage.md` section 9.1, step 4): each lane's `last` and digest, `held`, the
    /// clock, and the write-number record, which may first move the shared lane to a new
    /// device id (section 4.5). Writes after it start new CairnDB transactions.
    pub(super) fn seal(&mut self) -> Result<()> {
        let db = self.db;
        let (shared, local) = (self.shared, self.local);
        if shared.txn.is_none() && local.txn.is_none() {
            return Ok(());
        }
        if let Some(txn) = shared.txn {
            let numbers = self.numbers;
            let mut last = numbers.held + shared.writes;
            db.conn.execute(
                "UPDATE cairn_transactions SET last = ?1 WHERE txn = ?2",
                params![write_number_to_i64(last)?, txn],
            )?;
            // Every transaction must be one other devices can take in (`spec/sync.md` section
            // 14), checked before the write number is recorded. A move to a new device id
            // below adds one entry to `saw`, which the room left covers.
            let size = encode_transaction(&db.conn, txn)?.len();
            if size > MAX_WRITTEN_BYTES {
                return err(
                    ErrorKind::InvalidValue,
                    format!(
                        "the transaction's encoding is {size} bytes, more than a transaction may \
                         be ({MAX_WRITTEN_BYTES}); split it into smaller transactions"
                    ),
                );
            }
            // The record holds the write number plus the batch numbers claimed: a write and a
            // claim each move it by one, so a copy is found at its first step that differs.
            let base = numbers.held + numbers.claimed;
            if db.platform.compare_and_set_write_number(
                &numbers.device,
                base,
                base + shared.writes,
            )? {
                let before = self.recorded.map_or(base, |r| r.before);
                self.recorded = Some(Recorded {
                    device: numbers.device,
                    before,
                    now: base + shared.writes,
                });
                // What it saw of an id another copy may send was capped: its records are
                // computed again from the log, as other devices will compute them.
                if !db.saw_caps()?.is_empty() {
                    db.recompute_transaction(txn)?;
                }
            } else {
                // Another copy of this file used these write numbers.
                let (device, device_row) =
                    db.move_transaction(txn, shared.writes, numbers.device_row, numbers.held)?;
                self.numbers.device = device;
                self.numbers.device_row = device_row;
                self.numbers.claimed = 0;
                self.moved = true;
                // Another copy changed the old id's record, so nothing can be given back to it;
                // the new id's record is new and its rows go if the transaction fails.
                self.recorded = None;
                last = shared.writes;
            }
            db.store_digest(txn, self.numbers.device_row, last)?;
            self.numbers.held = last;
        }
        if let Some(txn) = local.txn {
            let last = self.numbers.local_held + local.writes;
            db.conn.execute(
                "UPDATE cairn_transactions SET last = ?1 WHERE txn = ?2",
                params![write_number_to_i64(last)?, txn],
            )?;
            db.store_digest(txn, db.local.dev, last)?;
            self.numbers.local_held = last;
        }
        set_meta(&db.conn, "clockWall", self.clock.0)?;
        set_meta(&db.conn, "clockCount", self.clock.1)?;
        self.sealed_writes += shared.writes + local.writes;
        self.shared = Lane::default();
        self.local = Lane::default();
        Ok(())
    }

    /// Remembers the first failed write, so the transaction cannot commit after it.
    pub(crate) fn guard<T>(&mut self, result: Result<T>) -> Result<T> {
        if let Err(e) = &result {
            self.failed.get_or_insert_with(|| e.clone());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    /// A full disk is a page limit here: SQLite reports both as `SQLITE_FULL`.
    #[test]
    fn a_full_storage_rolls_the_transaction_back_and_the_database_stays_usable() {
        full_storage(crate::Location::Memory);
        let dir = std::env::temp_dir().join(format!("cairndb-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        full_storage(crate::Location::File(&dir.join("full.sqlite")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn full_storage(location: crate::Location<'_>) {
        use std::collections::BTreeMap;

        use crate::{Database, Platform, Schema, TestPlatform, Value};

        let schema = Schema::parse(
            r#"{"version": 1, "collections": {"notes": {"primaryKey": "id",
                "fields": {"id": {"type": "string"}, "text": {"type": "string"}}}}}"#,
        )
        .unwrap();
        let platform = std::sync::Arc::new(TestPlatform::new(1_000, 1));
        let mut db = Database::open(
            location,
            "full",
            &[schema],
            Box::new(std::sync::Arc::clone(&platform)),
        )
        .unwrap();
        let note = |id: &str, size: usize| {
            BTreeMap::from([
                ("id".to_owned(), Value::from(id)),
                ("text".to_owned(), Value::from("x".repeat(size))),
            ])
        };
        db.insert("notes", &note("small", 10)).unwrap();
        let pages: i64 = db
            .conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap();
        db.conn
            .pragma_update(None, "max_page_count", pages + 2)
            .unwrap();
        let vector = db.version_vector().unwrap();
        let full = db.write(|tx| {
            tx.insert("notes", &note("a", 10))?;
            tx.insert("notes", &note("big", 200_000))?;
            Ok(())
        });
        assert_eq!(full.unwrap_err().kind(), crate::ErrorKind::StorageFull);
        assert!(db.get("notes", "a").unwrap().is_none());
        assert_eq!(db.version_vector().unwrap(), vector);
        assert_eq!(
            platform.load_write_number(&db.device_id()).unwrap(),
            Some(1)
        );
        db.check_derived_tables().unwrap();
        // Small writes still fit, and with room again, so does the big one.
        db.insert("notes", &note("a", 10)).unwrap();
        db.conn
            .pragma_update(None, "max_page_count", 1_000_000)
            .unwrap();
        db.insert("notes", &note("big", 200_000)).unwrap();
        db.check_derived_tables().unwrap();
        assert_eq!(db.version_vector().unwrap()[&db.device_id()], 3);
    }
}
