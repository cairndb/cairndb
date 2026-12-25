//! What sync records outside the database file (`spec/storage.md` section 15.1, "The record
//! outside the file"): each own id's record holds its write number plus the batch numbers
//! claimed under it, so a write and a claim each move it by one with a compare-and-set, and a
//! copy or a restore is found at its first step that differs from the other holder's. The
//! database's last report sequence is kept under an id derived from the sync id, so every
//! platform keeps it as it keeps write numbers.
//!
//! **Unstable**, as the other calls for sync are.

use rusqlite::OptionalExtension;
use sha2::{Digest, Sha256};

use super::meta::to_u64;
use super::sync_record::SyncChange;
use super::{Database, SqlTransaction};
use crate::error::{ErrorKind, Result, err};
use crate::log::LogLevel;
use crate::platform::DeviceId;

/// The record id under which `label` of `of` is kept: the first 16 bytes of
/// SHA-256(`label` || `of`), never a device id the core draws.
fn record_id(label: &[u8], of: &[u8]) -> DeviceId {
    let digest = Sha256::new()
        .chain_update(label)
        .chain_update(of)
        .finalize();
    let mut id = [0; 16];
    id.copy_from_slice(&digest[..16]);
    id
}

/// Why a claimed id is left.
#[derive(Clone, Copy)]
enum Left {
    /// Another copy moved the record.
    Copied,
    /// The record is at the claim, which this claim's failed compare-and-set or another
    /// copy's claim of the same number may have made.
    Unconfirmed,
}

impl Database {
    /// Claims batch `number` of this device's own id `device`, which must be the number after
    /// the last claimed, and keeps `changes` (the batch's rows) with it (`spec/storage.md`
    /// section 15.1). The file keeps the batch and the claim first, marked pending; then the
    /// record outside the file moves by one with a compare-and-set from the id's write number
    /// plus the batches claimed before. When the record holds anything else, another copy of
    /// the file wrote or claimed under the id, or the file was restored: the batch and its
    /// rows are forgotten, so it is never sent, the core takes a new device id at once (as
    /// after a copy, section 4.5), and this returns `false`. A process that stops between the
    /// two finishes the claim, or forgets the batch, when the database next opens.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `invalidValue` when `device` is not an own id, `number` does not follow the last
    /// claimed, or `changes` takes a device id; `storage` when SQLite or the platform's record
    /// fails.
    pub fn claim_batch(
        &mut self,
        device: DeviceId,
        number: u64,
        changes: &[SyncChange<'_>],
    ) -> Result<bool> {
        self.settle_take()?;
        self.refuse_pending_claims()?;
        let row: Option<(i64, i64, i64)> = self
            .conn
            .query_row(
                "SELECT dev, held, claimed FROM cairn_devices
                 WHERE id = ?1 AND own = 1 AND local = 0",
                [device.to_vec()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((dev, held, claimed)) = row else {
            return err(
                ErrorKind::InvalidValue,
                "a batch is claimed only under an own id",
            );
        };
        let before = to_u64(held)? + to_u64(claimed)?;
        if Some(number) != to_u64(claimed)?.checked_add(1) {
            return err(
                ErrorKind::InvalidValue,
                "a batch number is claimed in order",
            );
        }
        let tx = SqlTransaction::begin(&self.conn)?;
        for change in changes {
            if matches!(change, SyncChange::TakeDeviceId { .. }) {
                return err(ErrorKind::InvalidValue, "no id is taken with a claim");
            }
            self.write_sync_change(change)?;
        }
        self.conn.execute(
            "UPDATE cairn_devices SET claimed = ?1, pending = 1 WHERE dev = ?2",
            rusqlite::params![claimed + 1, dev],
        )?;
        tx.commit()?;
        let moved = match self
            .platform
            .compare_and_set_write_number(&device, before, before + 1)
        {
            Ok(moved) => moved,
            Err(error) => return self.settle_claim(device, dev, number, before, error),
        };
        if moved {
            self.conn
                .execute("UPDATE cairn_devices SET pending = 0 WHERE dev = ?1", [dev])?;
            return Ok(true);
        }
        self.leave_claimed_id(dev, number, Left::Copied)?;
        Ok(false)
    }

    /// Settles, in this process, a claim whose compare-and-set failed with `error`
    /// (`spec/storage.md` section 15.1): the record is read again.
    ///
    /// - Still at `before`: the compare-and-set is tried once more. If it lands, the claim is
    ///   finished; if the record moved meanwhile, another copy moved it and the id is left, as
    ///   after a copy, returning `false`.
    /// - At the claim (`before + 1`): this compare-and-set may have landed before it failed, or
    ///   another copy's claim of the same number moved it; the two cannot be told apart, so
    ///   the id is left and `claimUnconfirmed` logged, returning `false`.
    /// - At any other value: another copy moved it; the id is left, returning `false`.
    ///
    /// When the record cannot be read again, or the second compare-and-set fails with an
    /// error too, the claim is undone, so its batch is never sent with the record unmoved, and
    /// `error` is returned. A record that moved anyway is then found at the next write or
    /// claim, whose compare-and-set from `before` fails, and the id is left there.
    fn settle_claim(
        &mut self,
        device: DeviceId,
        dev: i64,
        number: u64,
        before: u64,
        error: crate::error::Error,
    ) -> Result<bool> {
        let retried = match self.platform.load_write_number(&device) {
            Ok(Some(recorded)) if recorded == before + 1 => {
                self.leave_claimed_id(dev, number, Left::Unconfirmed)?;
                return Ok(false);
            }
            Ok(recorded) if recorded != Some(before) => {
                self.leave_claimed_id(dev, number, Left::Copied)?;
                return Ok(false);
            }
            Ok(_) => self
                .platform
                .compare_and_set_write_number(&device, before, before + 1)
                .map_err(drop),
            Err(_) => Err(()),
        };
        match retried {
            Ok(true) => {
                self.conn
                    .execute("UPDATE cairn_devices SET pending = 0 WHERE dev = ?1", [dev])?;
                Ok(true)
            }
            Ok(false) => {
                self.leave_claimed_id(dev, number, Left::Copied)?;
                Ok(false)
            }
            Err(()) => {
                let tx = SqlTransaction::begin(&self.conn)?;
                self.undo_claim(dev, number)?;
                tx.commit()?;
                Err(error)
            }
        }
    }

    /// Forgets the claim of batch `number` of the id `dev`, whose record another copy moved
    /// (or, for [`Left::Unconfirmed`], may have), and takes a new device id at once
    /// (`spec/storage.md` section 4.5).
    fn leave_claimed_id(&mut self, dev: i64, number: u64, why: Left) -> Result<()> {
        let tx = SqlTransaction::begin(&self.conn)?;
        self.undo_claim(dev, number)?;
        self.cap_saw_of(dev)?;
        let (new, new_dev) = self.new_device_row()?;
        tx.commit()?;
        self.device = new;
        self.device_row = new_dev;
        self.held = 0;
        match why {
            Left::Copied => self.log(LogLevel::Warn, "copied", |_| {
                "another copy of the database wrote or sealed under its device id: it took a \
                 new one"
                    .to_owned()
            }),
            Left::Unconfirmed => self.log(LogLevel::Warn, "claimUnconfirmed", |_| {
                "a batch claim was not confirmed: the batch is forgotten, its writes stay on \
                 this device, and the device id is left"
                    .to_owned()
            }),
        }
        Ok(())
    }

    /// Fails while a claim the file keeps as pending did not settle (its compare-and-set and
    /// the undo after it both failed): opening the database settles it (`check_copied`), and
    /// until then its batch must be neither sent nor followed by another claim.
    pub(crate) fn refuse_pending_claims(&self) -> Result<()> {
        let pending: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM cairn_devices WHERE pending = 1)",
            [],
            |r| r.get(0),
        )?;
        if pending {
            return err(
                ErrorKind::Storage,
                "a batch claim did not settle; reopen the database",
            );
        }
        Ok(())
    }

    /// The last report sequence recorded outside the file for the database `sync_id`, 0 if
    /// none (`spec/sync.md` section 8.1).
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` when the platform's record cannot be read.
    pub fn recorded_report_sequence(&self, sync_id: &[u8; 16]) -> Result<u64> {
        let key = record_id(b"cairndb/report-sequence", sync_id);
        Ok(self.platform.load_write_number(&key)?.unwrap_or(0))
    }

    /// Records `sequence` as the last report sequence of the database `sync_id` outside the
    /// file, before the report is sent, unless a higher one is recorded: with a
    /// compare-and-set, tried again while another copy moves the record.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` when the platform's record cannot be read or written.
    pub fn record_report_sequence(&self, sync_id: &[u8; 16], sequence: u64) -> Result<()> {
        let key = record_id(b"cairndb/report-sequence", sync_id);
        loop {
            match self.platform.load_write_number(&key)? {
                Some(kept) if kept >= sequence => return Ok(()),
                Some(kept) => {
                    if self
                        .platform
                        .compare_and_set_write_number(&key, kept, sequence)?
                    {
                        return Ok(());
                    }
                }
                // The first: started at 0 the way every record starts, then moved. Only where
                // there is still none: another copy may have started it, and moved it, since
                // the read.
                None => {
                    self.platform.create_write_number(&key, 0)?;
                }
            }
        }
    }

    /// Writes `message` to the database's log as a warning, under `event`.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    pub fn log_sync_warning(&self, event: &'static str, message: &str) {
        self.log(LogLevel::Warn, event, |_| message.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    use super::*;
    use crate::database::take_id::JUMP;
    use crate::platform::Platform;
    use crate::test_platform::TestPlatform;
    use crate::{Location, Schema};

    fn open(platform: &Arc<TestPlatform>) -> Database {
        let schema = Schema::from_json(&serde_json::json!({
            "version": 1,
            "collections": { "items": { "primaryKey": "id", "fields": { "id": { "type": "string" } } } }
        }))
        .unwrap();
        Database::open(
            Location::Memory,
            "t",
            &[schema],
            Box::new(Arc::clone(platform)),
        )
        .unwrap()
    }

    #[test]
    fn a_claim_moves_the_record_by_one_and_a_copy_behind_it_is_refused() {
        let platform = Arc::new(TestPlatform::new(1, 7));
        let mut db = open(&platform);
        let id = db.device_id();
        db.insert(
            "items",
            &std::collections::BTreeMap::from([("id".to_owned(), crate::Value::from("a"))]),
        )
        .unwrap();
        assert_eq!(platform.load_write_number(&id).unwrap(), Some(1));
        assert!(db.claim_batch(id, 1, &[]).unwrap());
        assert_eq!(platform.load_write_number(&id).unwrap(), Some(2));
        // A write moves it on from the write number plus the claim.
        db.insert(
            "items",
            &std::collections::BTreeMap::from([("id".to_owned(), crate::Value::from("b"))]),
        )
        .unwrap();
        assert_eq!(db.device_id(), id);
        assert_eq!(platform.load_write_number(&id).unwrap(), Some(3));
        // Claims go in order.
        assert_eq!(
            db.claim_batch(id, 3, &[]).unwrap_err().kind(),
            ErrorKind::InvalidValue
        );
        // Another copy moved the record: refused, and the core leaves the id.
        platform.store_write_number(&id, 4).unwrap();
        assert!(!db.claim_batch(id, 2, &[]).unwrap());
        assert_ne!(db.device_id(), id);
        let sync_id = [3; 16];
        assert_eq!(db.recorded_report_sequence(&sync_id).unwrap(), 0);
        db.record_report_sequence(&sync_id, 9).unwrap();
        db.record_report_sequence(&sync_id, 5).unwrap();
        assert_eq!(db.recorded_report_sequence(&sync_id).unwrap(), 9);
    }

    /// Another copy starts the report sequence's record, and moves it to 7, between this copy's
    /// read that finds none and its own start of it: the record is not set back.
    #[test]
    fn a_report_sequence_record_another_copy_started_is_not_set_back() {
        struct StartedMeanwhile {
            inner: Arc<TestPlatform>,
            key: DeviceId,
            read: std::sync::atomic::AtomicBool,
        }
        impl Platform for StartedMeanwhile {
            fn now(&self) -> i64 {
                self.inner.now()
            }
            fn fill_random(&self, bytes: &mut [u8]) -> Result<()> {
                self.inner.fill_random(bytes)
            }
            fn load_write_number(&self, device: &DeviceId) -> Result<Option<u64>> {
                let held = self.inner.load_write_number(device)?;
                if *device == self.key && !self.read.swap(true, AtomicOrdering::Relaxed) {
                    self.inner.store_write_number(device, 7)?;
                }
                Ok(held)
            }
            fn store_write_number(&self, device: &DeviceId, number: u64) -> Result<()> {
                self.inner.store_write_number(device, number)
            }
            fn compare_and_set_write_number(
                &self,
                device: &DeviceId,
                expected: u64,
                number: u64,
            ) -> Result<bool> {
                self.inner
                    .compare_and_set_write_number(device, expected, number)
            }
            fn create_write_number(&self, device: &DeviceId, number: u64) -> Result<bool> {
                self.inner.create_write_number(device, number)
            }
            fn remove_file(&self, path: &std::path::Path) -> Result<()> {
                self.inner.remove_file(path)
            }
            fn file_exists(&self, path: &std::path::Path) -> Result<bool> {
                self.inner.file_exists(path)
            }
        }
        let sync_id = [3; 16];
        let key = record_id(b"cairndb/report-sequence", &sync_id);
        let inner = Arc::new(TestPlatform::new(1, 7));
        let schema = Schema::from_json(&serde_json::json!({
            "version": 1,
            "collections": { "items": { "primaryKey": "id", "fields": { "id": { "type": "string" } } } }
        }))
        .unwrap();
        let platform = StartedMeanwhile {
            inner: Arc::clone(&inner),
            key,
            read: std::sync::atomic::AtomicBool::new(false),
        };
        let db = Database::open(Location::Memory, "t", &[schema], Box::new(platform)).unwrap();
        db.record_report_sequence(&sync_id, 5).unwrap();
        assert_eq!(inner.load_write_number(&key).unwrap(), Some(7));
        db.record_report_sequence(&sync_id, 9).unwrap();
        assert_eq!(inner.load_write_number(&key).unwrap(), Some(9));
    }

    /// A claim kept in the file whose record was not moved yet (the process stopped between
    /// the two): finished on opening while the record is just below it, else forgotten.
    #[test]
    fn a_claim_left_pending_is_finished_or_forgotten_on_opening() {
        let platform = Arc::new(TestPlatform::new(1, 7));
        let mut db = open(&platform);
        let id = db.device_id();
        let insert = |db: &mut Database, key: &str| {
            db.insert(
                "items",
                &std::collections::BTreeMap::from([("id".to_owned(), crate::Value::from(key))]),
            )
            .unwrap();
        };
        insert(&mut db, "a");
        let pending = |db: &Database, number: i64| {
            db.conn
                .execute(
                    "UPDATE cairn_devices SET claimed = ?1, pending = 1 WHERE dev = ?2",
                    rusqlite::params![number, db.device_row],
                )
                .unwrap();
            db.conn
                .execute(
                    "INSERT INTO cairn_sent (dev, number, sealed, transactions, stored)
                     VALUES (?1, ?2, x'00', 1, 0)",
                    rusqlite::params![db.device_row, number],
                )
                .unwrap();
        };
        pending(&db, 1);
        db.check_copied().unwrap();
        assert_eq!(db.device_id(), id, "resumed, not taken for a copy");
        assert_eq!(platform.load_write_number(&id).unwrap(), Some(2));
        assert_eq!(db.read_sync().unwrap().sent.len(), 1);
        // Another copy moved the record meanwhile: the batch is forgotten, the id left.
        pending(&db, 2);
        platform.store_write_number(&id, 5).unwrap();
        db.check_copied().unwrap();
        assert_ne!(db.device_id(), id);
        assert_eq!(db.read_sync().unwrap().sent.len(), 1, "batch 2 is gone");
    }

    /// Taking an id moves the record of each id it moves from one past what the file holds,
    /// so that another copy still holding it is found; an id another copy moved first stays.
    #[test]
    fn taking_an_id_moves_the_record_of_each_id_it_moves_from() {
        use crate::{SyncChange, SyncMeta};
        let platform = Arc::new(TestPlatform::new(1, 7));
        let mut db = open(&platform);
        db.write_sync(&[SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16]))])
            .unwrap();
        let insert = |db: &mut Database, key: &str| {
            db.insert(
                "items",
                &std::collections::BTreeMap::from([("id".to_owned(), crate::Value::from(key))]),
            )
            .unwrap();
        };
        let y = [0x0a; 16];
        db.take_device_id(y).unwrap();
        insert(&mut db, "a");
        assert_eq!(platform.load_write_number(&y).unwrap(), Some(1));
        let z = [0x0b; 16];
        db.write_sync(&[SyncChange::TakeDeviceId {
            id: z,
            from: &[(y, 0)],
            offset: 7,
        }])
        .unwrap();
        assert_eq!(platform.load_write_number(&y).unwrap(), Some(1 + JUMP + 7));
        assert_eq!(db.version_vector().unwrap().get(&z), Some(&1));
        // A copy that still writes under `y` is refused at its next step: here, the record.
        // Another copy moved the record of `w` first: its transactions stay, the id capped.
        let w = [0x0c; 16];
        db.take_device_id(w).unwrap();
        insert(&mut db, "b");
        platform.store_write_number(&w, 4).unwrap();
        let v = [0x0d; 16];
        db.write_sync(&[SyncChange::TakeDeviceId {
            id: v,
            from: &[(w, 0)],
            offset: 7,
        }])
        .unwrap();
        let vector = db.version_vector().unwrap();
        assert_eq!((vector.get(&w), vector.get(&v)), (Some(&1), None));
        assert_eq!(platform.load_write_number(&w).unwrap(), Some(4));
        let capped: i64 = db
            .conn
            .query_row(
                "SELECT capped FROM cairn_devices WHERE id = ?1",
                [w.to_vec()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(capped, 1);
    }

    /// The writes of a batch that is dropped after a take moved the later ones: a second take
    /// moves them from the same id. A file as it was before a take still moves nothing.
    #[test]
    fn a_second_take_moves_what_the_first_left_under_an_id() {
        use crate::{SyncChange, SyncMeta};
        let platform = Arc::new(TestPlatform::new(1, 7));
        let mut db = open(&platform);
        db.write_sync(&[SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16]))])
            .unwrap();
        let [y, z, v, w] = [[0x0a; 16], [0x0b; 16], [0x0c; 16], [0x0d; 16]];
        let take = |db: &mut Database, id, from: &[(DeviceId, u64)]| {
            db.write_sync(&[SyncChange::TakeDeviceId {
                id,
                from,
                offset: 7,
            }])
            .unwrap();
        };
        let vector = |db: &Database| db.version_vector().unwrap();
        db.take_device_id(y).unwrap();
        insert_key(&mut db, "a");
        let batch = crate::SyncBatch {
            device: y,
            number: 1,
            previous: [0; 32],
            hash: [0; 32],
            first: 1,
            last: 1,
            quarantined: false,
        };
        assert!(db.claim_batch(y, 1, &[SyncChange::Batch(&batch)]).unwrap());
        insert_key(&mut db, "b");
        take(&mut db, z, &[(y, 1)]);
        let first = 3 + JUMP + 7;
        assert_eq!(platform.load_write_number(&y).unwrap(), Some(first));

        let forget = SyncChange::ForgetBatches { device: y, from: 1 };
        db.write_sync(&[forget]).unwrap();
        take(&mut db, v, &[(y, 0), (z, 0)]);
        assert_eq!(vector(&db).get(&v), Some(&2), "both moved");
        assert_eq!(vector(&db).get(&y), None);
        assert_eq!(db.left_device_ids().unwrap(), Vec::<DeviceId>::new());
        let second = first + JUMP + 7;
        assert_eq!(platform.load_write_number(&y).unwrap(), Some(second));

        // Another copy that moved the record since then keeps what is left there.
        platform.store_write_number(&v, 99).unwrap();
        take(&mut db, w, &[(v, 0)]);
        assert_eq!(vector(&db).get(&v), Some(&2));
        assert_eq!(db.left_device_ids().unwrap(), [v]);
    }

    /// The log entries of `event` a platform's logger saw.
    fn logged(platform: TestPlatform, event: &'static str) -> (TestPlatform, Arc<AtomicUsize>) {
        let count = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        let logger = crate::log::Logger::new(crate::LogLevel::Debug, move |entry| {
            if entry.event == event {
                seen.fetch_add(1, AtomicOrdering::Relaxed);
            }
        });
        (platform.with_logger(logger), count)
    }

    fn insert_key(db: &mut Database, key: &str) {
        db.insert(
            "items",
            &std::collections::BTreeMap::from([("id".to_owned(), crate::Value::from(key))]),
        )
        .unwrap();
    }

    /// A take that fails after it moved the record puts the record back: the id is not taken
    /// for a copy, its writes go on under it, and taking an id again moves them all.
    #[test]
    fn a_take_that_fails_puts_the_record_back() {
        use crate::{SyncChange, SyncMeta};
        let (platform, copied) = logged(TestPlatform::new(1, 7), "copied");
        let platform = Arc::new(platform);
        let mut db = open(&platform);
        db.write_sync(&[SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16]))])
            .unwrap();
        let y = [0x0a; 16];
        db.take_device_id(y).unwrap();
        insert_key(&mut db, "a");
        // The step fails after the take: here a second take in one call; in life a later
        // row, or the commit.
        let failed = db.write_sync(&[
            SyncChange::TakeDeviceId {
                id: [0x0b; 16],
                from: &[(y, 0)],
                offset: 7,
            },
            SyncChange::TakeDeviceId {
                id: [0x0e; 16],
                from: &[],
                offset: 7,
            },
        ]);
        assert_eq!(failed.unwrap_err().kind(), ErrorKind::InvalidValue);
        assert_eq!(platform.load_write_number(&y).unwrap(), Some(1));
        assert_eq!(db.device_id(), y);
        insert_key(&mut db, "b");
        assert_eq!(
            db.device_id(),
            y,
            "the next write is not taken for a copy's"
        );
        assert_eq!(db.left_device_ids().unwrap(), Vec::<DeviceId>::new());
        let v = [0x0d; 16];
        db.write_sync(&[SyncChange::TakeDeviceId {
            id: v,
            from: &[(y, 0)],
            offset: 7,
        }])
        .unwrap();
        let vector = db.version_vector().unwrap();
        assert_eq!((vector.get(&y), vector.get(&v)), (None, Some(&2)));
        assert_eq!(copied.load(AtomicOrdering::Relaxed), 0);
    }

    /// A take whose process stops after it moved the record, before it reached the file: on
    /// opening, the record goes back, the database is not taken for a copy, and the take runs
    /// again.
    #[test]
    fn a_take_that_did_not_reach_the_file_is_put_back_on_opening() {
        use crate::{SyncChange, SyncMeta};
        let (platform, copied) = logged(TestPlatform::new(1, 7), "copied");
        let platform = Arc::new(platform);
        let mut db = open(&platform);
        db.write_sync(&[SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16]))])
            .unwrap();
        let y = [0x0a; 16];
        db.take_device_id(y).unwrap();
        insert_key(&mut db, "a");
        let z = [0x0b; 16];
        // The first half of a take, then the process stops.
        let plan = db.prepare_take(z, &[(y, 0)], 7).unwrap().unwrap();
        assert_eq!(plan.moved, [(y, 1, 1 + JUMP + 7)]);
        assert_eq!(platform.load_write_number(&y).unwrap(), Some(1 + JUMP + 7));
        db.check_copied().unwrap();
        assert_eq!(platform.load_write_number(&y).unwrap(), Some(1));
        assert_eq!(db.device_id(), y);
        assert!(
            super::super::meta::meta(&db.conn, "syncTaking")
                .unwrap()
                .is_none()
        );
        db.write_sync(&[SyncChange::TakeDeviceId {
            id: z,
            from: &[(y, 0)],
            offset: 7,
        }])
        .unwrap();
        assert_eq!(db.version_vector().unwrap().get(&z), Some(&1));
        assert_eq!(copied.load(AtomicOrdering::Relaxed), 0);
    }

    /// A take that names an id an earlier take moved from, with nothing left above its write
    /// number there, leaves that id alone: no record moves, nothing is capped, nothing logged.
    #[test]
    fn a_second_take_from_an_id_already_moved_from_leaves_it_alone() {
        use crate::{SyncChange, SyncMeta};
        let (platform, copied) = logged(TestPlatform::new(1, 7), "copied");
        let platform = Arc::new(platform);
        let mut db = open(&platform);
        db.write_sync(&[SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16]))])
            .unwrap();
        let y = [0x0a; 16];
        db.take_device_id(y).unwrap();
        insert_key(&mut db, "a");
        let z = [0x0b; 16];
        db.write_sync(&[SyncChange::TakeDeviceId {
            id: z,
            from: &[(y, 0)],
            offset: 7,
        }])
        .unwrap();
        let v = [0x0d; 16];
        db.write_sync(&[SyncChange::TakeDeviceId {
            id: v,
            from: &[(y, 0), (z, 0)],
            offset: 7,
        }])
        .unwrap();
        assert_eq!(db.left_device_ids().unwrap(), Vec::<DeviceId>::new());
        assert_eq!(platform.load_write_number(&y).unwrap(), Some(1 + JUMP + 7));
        assert_eq!(db.version_vector().unwrap().get(&v), Some(&1));
        assert_eq!(copied.load(AtomicOrdering::Relaxed), 0);
    }

    /// A, and B a copy of A's file sharing its record, both under `x` with one write ("a").
    fn two_copies(tag: &str) -> (Arc<TestPlatform>, std::path::PathBuf, Database, DeviceId) {
        use crate::{SyncChange, SyncMeta};
        let dir = std::env::temp_dir().join(format!(
            "cairndb-sealed-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let platform = Arc::new(TestPlatform::new(1, 7));
        let a_path = dir.join("a.cairn");
        let mut a = open_at(&platform, &a_path);
        a.write_sync(&[SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16]))])
            .unwrap();
        let x = [0x0a; 16];
        a.take_device_id(x).unwrap();
        insert_key(&mut a, "a");
        a.close().unwrap();
        std::fs::copy(&a_path, dir.join("b.cairn")).unwrap();
        let b = open_at(&platform, &dir.join("b.cairn"));
        assert_eq!(b.device_id(), x);
        (platform, a_path, b, x)
    }

    fn open_at(platform: &Arc<TestPlatform>, path: &std::path::Path) -> Database {
        let schema = Schema::from_json(&serde_json::json!({
            "version": 1,
            "collections": { "items": { "primaryKey": "id", "fields": { "id": { "type": "string" } } } }
        }))
        .unwrap();
        Database::open(
            Location::File(path),
            "t",
            &[schema],
            Box::new(Arc::clone(platform)),
        )
        .unwrap()
    }

    /// After A reopens: A left `x` for B and moves nothing of it, B goes on under it, and A
    /// takes in B's write once, under `x`.
    fn a_leaves_x_for_b(platform: &TestPlatform, a: &mut Database, b: &Database, x: DeviceId) {
        assert_ne!(a.device_id(), x, "A is behind the record: it leaves x");
        assert_eq!(b.device_id(), x);
        assert_eq!(platform.load_write_number(&x).unwrap(), Some(2));
        assert_eq!(
            a.left_device_ids().unwrap(),
            [x],
            "A never moves x's writes"
        );
        assert!(
            super::super::meta::meta(&a.conn, "syncTaking")
                .unwrap()
                .is_none()
        );
        let report = a
            .apply(&b.entries_since(&a.version_vector().unwrap()).unwrap())
            .unwrap();
        assert_eq!((report.applied, report.held_back), (1, 0));
        assert_eq!(a.version_vector().unwrap(), b.version_vector().unwrap());
        assert!(a.get("items", "a").unwrap().is_some() && a.get("items", "b").unwrap().is_some());
    }

    /// A keeps the mark of a take and stops before its compare-and-set; B, sharing the record,
    /// writes once, which moves the record one past A. On reopening A does not take B's move
    /// for its own: no record goes back, A leaves the id, and no write forks, is lost or is
    /// held twice.
    #[test]
    fn a_take_stopped_before_its_record_moved_leaves_a_copys_write_alone() {
        let (platform, a_path, mut b, x) = two_copies("before");
        let a = open_at(&platform, &a_path);
        let mut mark = vec![0x0b; 16];
        mark.extend_from_slice(&x);
        mark.extend_from_slice(&1u64.to_be_bytes());
        mark.extend_from_slice(&(1 + JUMP + 7).to_be_bytes());
        super::super::meta::set_meta(&a.conn, "syncTaking", mark).unwrap();
        a.close().unwrap();
        insert_key(&mut b, "b");
        let mut a = open_at(&platform, &a_path);
        a_leaves_x_for_b(&platform, &mut a, &b, x);
    }

    /// B writes before A's take; A's compare-and-set loses, and A stops before its take reaches
    /// the file. On reopening A leaves the id, and no write forks, is lost or is held twice.
    #[test]
    fn a_take_whose_compare_and_set_lost_and_stopped_leaves_a_copys_write_alone() {
        let (platform, a_path, mut b, x) = two_copies("lost");
        let mut a = open_at(&platform, &a_path);
        insert_key(&mut b, "b");
        let plan = a.prepare_take([0x0b; 16], &[(x, 0)], 7).unwrap().unwrap();
        assert!(plan.moved.is_empty(), "A's compare-and-set lost");
        a.close().unwrap();
        let mut a = open_at(&platform, &a_path);
        a_leaves_x_for_b(&platform, &mut a, &b, x);
    }

    /// A `syncTaking` row that is not whole ids and numbers is refused, not cut.
    #[test]
    fn a_take_mark_of_the_wrong_length_is_refused() {
        let platform = Arc::new(TestPlatform::new(1, 7));
        let db = open(&platform);
        super::super::meta::set_meta(&db.conn, "syncTaking", vec![0u8; 16 + 25]).unwrap();
        assert_eq!(
            db.finish_pending_take().unwrap_err().kind(),
            ErrorKind::Storage
        );
    }

    /// A takes `x` with the target it drew; after A dies, B takes `x` too, with its own.
    /// B's take is in its file: B moved x's writes under its new id.
    fn b_takes_x(b: &mut Database, x: DeviceId) -> DeviceId {
        use crate::SyncChange;
        let b_new = [0x0c; 16];
        b.write_sync(&[SyncChange::TakeDeviceId {
            id: b_new,
            from: &[(x, 0)],
            offset: 11,
        }])
        .unwrap();
        assert_eq!(b.version_vector().unwrap().get(&b_new), Some(&1));
        b_new
    }

    /// After A reopens, with B's take of `x` in B's file: A does not put B's move back, leaves
    /// `x` and never moves its writes, so B's move is the only one; A takes it in once.
    fn a_leaves_x_after_b_took_it(
        platform: &TestPlatform,
        a: &mut Database,
        b: &Database,
        x: DeviceId,
        b_new: DeviceId,
    ) {
        assert_eq!(
            platform.load_write_number(&x).unwrap(),
            Some(1 + JUMP + 11),
            "B's move stays"
        );
        assert_ne!(a.device_id(), x);
        assert_eq!(
            a.left_device_ids().unwrap(),
            [x],
            "A never moves x's writes"
        );
        assert!(
            super::super::meta::meta(&a.conn, "syncTaking")
                .unwrap()
                .is_none()
        );
        let report = a
            .apply(&b.entries_since(&a.version_vector().unwrap()).unwrap())
            .unwrap();
        assert_eq!((report.applied, report.held_back), (1, 0));
        // "a" is under x in A and under B's new id in B: the moved copy, as storage.md 15.1
        // says of a file that leaves an id; nothing of x is moved twice.
        assert_eq!(a.version_vector().unwrap().get(&b_new), Some(&1));
        assert_eq!(b.version_vector().unwrap().get(&x), None);
    }

    /// A keeps the mark of a take and dies before its compare-and-set; B, sharing the record,
    /// takes `x`. On reopening A does not put B's move back: nothing is moved twice.
    #[test]
    fn a_take_stopped_before_its_record_moved_leaves_a_copys_take_alone() {
        let (platform, a_path, mut b, x) = two_copies("take-before");
        let a = open_at(&platform, &a_path);
        let mut mark = vec![0x0b; 16];
        mark.extend_from_slice(&x);
        mark.extend_from_slice(&1u64.to_be_bytes());
        mark.extend_from_slice(&(1 + JUMP + 7).to_be_bytes());
        super::super::meta::set_meta(&a.conn, "syncTaking", mark).unwrap();
        a.close().unwrap();
        let b_new = b_takes_x(&mut b, x);
        let mut a = open_at(&platform, &a_path);
        a_leaves_x_after_b_took_it(&platform, &mut a, &b, x, b_new);
    }

    /// B takes `x` first; A's compare-and-set loses to it, and A dies before its take reaches
    /// the file. On reopening A does not put B's move back: nothing is moved twice.
    #[test]
    fn a_take_that_lost_to_a_copys_take_and_stopped_leaves_it_alone() {
        let (platform, a_path, mut b, x) = two_copies("take-lost");
        let mut a = open_at(&platform, &a_path);
        let b_new = b_takes_x(&mut b, x);
        let plan = a.prepare_take([0x0b; 16], &[(x, 0)], 7).unwrap().unwrap();
        assert!(plan.moved.is_empty(), "A's compare-and-set lost");
        assert!(
            super::super::meta::meta(&a.conn, "syncTaking")
                .unwrap()
                .is_none(),
            "the mark no longer names x"
        );
        a.close().unwrap();
        let mut a = open_at(&platform, &a_path);
        a_leaves_x_after_b_took_it(&platform, &mut a, &b, x, b_new);
    }

    /// A take that would move records gives an offset in 1..2^39.
    #[test]
    fn a_take_without_an_offset_is_refused() {
        use crate::{SyncChange, SyncMeta};
        let platform = Arc::new(TestPlatform::new(1, 7));
        let mut db = open(&platform);
        db.write_sync(&[SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16]))])
            .unwrap();
        let y = [0x0a; 16];
        db.take_device_id(y).unwrap();
        insert_key(&mut db, "a");
        for offset in [0, super::super::take_id::OFFSETS] {
            let refused = db.write_sync(&[SyncChange::TakeDeviceId {
                id: [0x0b; 16],
                from: &[(y, 0)],
                offset,
            }]);
            assert_eq!(refused.unwrap_err().kind(), ErrorKind::InvalidValue);
        }
        assert_eq!(platform.load_write_number(&y).unwrap(), Some(1));
    }

    /// A copy made while A's take ran (after its mark, before its commit) holds A's mark. A
    /// finishes its take; the copy, opened after, finds the record at A's target and A's new
    /// id recorded: it is a copy, so it leaves `x`, puts nothing back and never moves x's
    /// writes. A's move stays the only one.
    #[test]
    fn a_copy_made_during_a_take_leaves_the_id_and_puts_nothing_back() {
        use crate::SyncChange;
        let (platform, a_path, copy, x) = two_copies("mid-take");
        let z = [0x0b; 16];
        // The copy's file as A's was once A's mark committed.
        let mut mark = z.to_vec();
        mark.extend_from_slice(&x);
        mark.extend_from_slice(&1u64.to_be_bytes());
        mark.extend_from_slice(&(1 + JUMP + 7).to_be_bytes());
        super::super::meta::set_meta(&copy.conn, "syncTaking", mark).unwrap();
        copy.close().unwrap();
        let mut a = open_at(&platform, &a_path);
        a.write_sync(&[SyncChange::TakeDeviceId {
            id: z,
            from: &[(x, 0)],
            offset: 7,
        }])
        .unwrap();
        assert_eq!(a.version_vector().unwrap().get(&z), Some(&1));
        let copy_path = a_path.with_file_name("b.cairn");
        let copy = open_at(&platform, &copy_path);
        assert_eq!(
            platform.load_write_number(&x).unwrap(),
            Some(1 + JUMP + 7),
            "A's move stays"
        );
        assert_ne!(copy.device_id(), x, "the copy leaves x");
        assert_eq!(
            copy.left_device_ids().unwrap(),
            [x],
            "the copy never moves x's writes"
        );
        assert!(
            super::super::meta::meta(&copy.conn, "syncTaking")
                .unwrap()
                .is_none()
        );
        assert_eq!(a.device_id(), z);
    }

    /// A compare-and-set that fails with an error part way puts back the records already
    /// moved.
    #[test]
    fn a_take_whose_record_fails_part_way_puts_back_what_it_moved() {
        use crate::{SyncChange, SyncMeta};
        let platform = Arc::new(TestPlatform::new(1, 7));
        let failing = Arc::new(std::sync::atomic::AtomicU8::new(OFF));
        let mut db = Database::open(
            Location::Memory,
            "t",
            &[items_schema()],
            Box::new(Failing {
                inner: Arc::clone(&platform),
                id: [0x0c; 16],
                mode: Arc::clone(&failing),
            }),
        )
        .unwrap();
        db.write_sync(&[SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16]))])
            .unwrap();
        let (y, w) = ([0x0a; 16], [0x0c; 16]);
        db.take_device_id(y).unwrap();
        insert_key(&mut db, "a");
        db.take_device_id(w).unwrap();
        insert_key(&mut db, "b");
        // The second record cannot be written: the platform fails on it.
        failing.store(ALWAYS, AtomicOrdering::Relaxed);
        let failed = db.write_sync(&[SyncChange::TakeDeviceId {
            id: [0x0d; 16],
            from: &[(y, 0), (w, 0)],
            offset: 7,
        }]);
        assert!(failed.is_err());
        assert_eq!(platform.load_write_number(&y).unwrap(), Some(1), "put back");
        assert!(
            super::super::meta::meta(&db.conn, "syncTaking")
                .unwrap()
                .is_none()
        );
    }

    /// A claim whose compare-and-set fails with an error is settled at once: undone while the
    /// record has not moved, so its batch is never sent with the record behind it, and the id
    /// left when the record moved.
    #[test]
    fn a_claim_whose_record_fails_is_settled_at_once() {
        use crate::{SyncChange, SyncMeta};
        let platform = Arc::new(TestPlatform::new(1, 7));
        let failing = Arc::new(std::sync::atomic::AtomicU8::new(OFF));
        let w = [0x0c; 16];
        let mut db = Database::open(
            Location::Memory,
            "t",
            &[items_schema()],
            Box::new(Failing {
                inner: Arc::clone(&platform),
                id: w,
                mode: Arc::clone(&failing),
            }),
        )
        .unwrap();
        db.write_sync(&[SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16]))])
            .unwrap();
        db.take_device_id(w).unwrap();
        insert_key(&mut db, "a");
        let claimed = |db: &Database| -> (i64, i64) {
            db.conn
                .query_row(
                    "SELECT claimed, pending FROM cairn_devices WHERE id = ?1",
                    [w.to_vec()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap()
        };
        failing.store(ALWAYS, AtomicOrdering::Relaxed);
        let failed = db.claim_batch(w, 1, &[]);
        assert_eq!(failed.unwrap_err().kind(), ErrorKind::Storage);
        assert_eq!(claimed(&db), (0, 0), "undone");
        assert_eq!(platform.load_write_number(&w).unwrap(), Some(1));
        assert_eq!(db.read_sync().unwrap().sent.len(), 0);
        // Claimed again once the record can be written.
        failing.store(OFF, AtomicOrdering::Relaxed);
        assert!(db.claim_batch(w, 1, &[]).unwrap());
        assert_eq!(claimed(&db), (1, 0));
        assert_eq!(platform.load_write_number(&w).unwrap(), Some(2));
        // Another copy moved the record, and the compare-and-set fails: the id is left.
        platform.store_write_number(&w, 9).unwrap();
        failing.store(ALWAYS, AtomicOrdering::Relaxed);
        assert!(!db.claim_batch(w, 2, &[]).unwrap());
        assert_eq!(claimed(&db), (1, 0));
        assert_ne!(db.device_id(), w);
        // A claim left pending (here set by hand: its undo failed too) is refused until the
        // database is opened again.
        db.conn
            .execute(
                "UPDATE cairn_devices SET pending = 1 WHERE id = ?1",
                [w.to_vec()],
            )
            .unwrap();
        assert_eq!(db.read_sync().unwrap_err().kind(), ErrorKind::Storage);
        let device = db.device_id();
        assert_eq!(
            db.claim_batch(device, 1, &[]).unwrap_err().kind(),
            ErrorKind::Storage
        );
    }

    /// A database under the own id `w` that wrote one transaction, on a platform whose record
    /// of `w` fails as `mode` says, and whose logger counts `event`.
    fn failing_claimer(
        event: &'static str,
    ) -> (
        Database,
        Arc<TestPlatform>,
        Arc<std::sync::atomic::AtomicU8>,
        Arc<AtomicUsize>,
    ) {
        use crate::{SyncChange, SyncMeta};
        let (platform, seen) = logged(TestPlatform::new(1, 7), event);
        let platform = Arc::new(platform);
        let mode = Arc::new(std::sync::atomic::AtomicU8::new(OFF));
        let w = [0x0c; 16];
        let mut db = Database::open(
            Location::Memory,
            "t",
            &[items_schema()],
            Box::new(Failing {
                inner: Arc::clone(&platform),
                id: w,
                mode: Arc::clone(&mode),
            }),
        )
        .unwrap();
        db.write_sync(&[SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16]))])
            .unwrap();
        db.take_device_id(w).unwrap();
        insert_key(&mut db, "a");
        (db, platform, mode, seen)
    }

    fn claimed_and_pending(db: &Database, id: DeviceId) -> (i64, i64) {
        db.conn
            .query_row(
                "SELECT claimed, pending FROM cairn_devices WHERE id = ?1",
                [id.to_vec()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }

    /// A compare-and-set that fails once: the record has not moved, the retry lands, and the
    /// claim is finished.
    #[test]
    fn a_claim_whose_record_fails_once_lands_on_the_retry() {
        let (mut db, platform, mode, copied) = failing_claimer("copied");
        let w = [0x0c; 16];
        mode.store(ONCE, AtomicOrdering::Relaxed);
        assert!(db.claim_batch(w, 1, &[]).unwrap());
        assert_eq!(claimed_and_pending(&db, w), (1, 0));
        assert_eq!(platform.load_write_number(&w).unwrap(), Some(2));
        assert_eq!(db.device_id(), w);
        assert_eq!(copied.load(AtomicOrdering::Relaxed), 0);
    }

    /// A compare-and-set that fails, a record read again still behind, and another copy that
    /// moves it before the retry: the retry does not land, so the id is left, as after a copy.
    #[test]
    fn a_claim_whose_retry_loses_to_another_copy_leaves_the_id() {
        let (mut db, platform, mode, copied) = failing_claimer("copied");
        let w = [0x0c; 16];
        mode.store(RACED, AtomicOrdering::Relaxed);
        assert!(!db.claim_batch(w, 1, &[]).unwrap());
        assert_eq!(claimed_and_pending(&db, w), (0, 0));
        assert_eq!(platform.load_write_number(&w).unwrap(), Some(9));
        assert_ne!(db.device_id(), w);
        assert_eq!(copied.load(AtomicOrdering::Relaxed), 1);
    }

    /// A compare-and-set that lands and then fails: the record is at the claim, which another
    /// copy's claim could also have made. The id is left, `claimUnconfirmed` is logged, not
    /// `copied`, and the record stays where it is.
    #[test]
    fn a_claim_that_lands_then_fails_leaves_the_id_unconfirmed() {
        let (mut db, platform, mode, unconfirmed) = failing_claimer("claimUnconfirmed");
        let w = [0x0c; 16];
        mode.store(LANDS_THEN_FAILS, AtomicOrdering::Relaxed);
        assert!(!db.claim_batch(w, 1, &[]).unwrap());
        assert_eq!(claimed_and_pending(&db, w), (0, 0));
        assert_eq!(platform.load_write_number(&w).unwrap(), Some(2));
        assert_ne!(db.device_id(), w);
        assert_eq!(unconfirmed.load(AtomicOrdering::Relaxed), 1);
        assert_eq!(db.read_sync().unwrap().sent.len(), 0);
    }

    /// A compare-and-set that fails, and a record that cannot be read again: the claim is
    /// undone, the error returned, and the id kept; the batch can be claimed again later.
    #[test]
    fn a_claim_whose_record_cannot_be_read_again_is_undone() {
        let (mut db, platform, mode, copied) = failing_claimer("copied");
        let w = [0x0c; 16];
        mode.store(UNREADABLE, AtomicOrdering::Relaxed);
        let failed = db.claim_batch(w, 1, &[]);
        assert_eq!(failed.unwrap_err().kind(), ErrorKind::Storage);
        assert_eq!(claimed_and_pending(&db, w), (0, 0));
        assert_eq!(db.device_id(), w);
        assert_eq!(copied.load(AtomicOrdering::Relaxed), 0);
        mode.store(OFF, AtomicOrdering::Relaxed);
        assert_eq!(platform.load_write_number(&w).unwrap(), Some(1));
        assert!(db.claim_batch(w, 1, &[]).unwrap());
        assert_eq!(claimed_and_pending(&db, w), (1, 0));
    }

    fn items_schema() -> Schema {
        Schema::from_json(&serde_json::json!({
            "version": 1,
            "collections": { "items": { "primaryKey": "id", "fields": { "id": { "type": "string" } } } }
        }))
        .unwrap()
    }

    /// How [`Failing`] fails for its id.
    const OFF: u8 = 0;
    /// Every compare-and-set fails with an error.
    const ALWAYS: u8 = 1;
    /// The next compare-and-set fails with an error; the ones after it work.
    const ONCE: u8 = 2;
    /// The next compare-and-set lands, then fails with an error; the ones after it work.
    const LANDS_THEN_FAILS: u8 = 3;
    /// Every compare-and-set and every read of the record fails with an error.
    const UNREADABLE: u8 = 4;
    /// The next compare-and-set fails with an error, and another copy moves the record to 9
    /// right after the next read of it.
    const RACED: u8 = 5;
    /// [`RACED`], once its compare-and-set failed.
    const RACED_READ: u8 = 6;

    /// A platform whose record fails for `id` as `mode` says ([`OFF`], [`ALWAYS`], [`ONCE`],
    /// [`LANDS_THEN_FAILS`], [`UNREADABLE`] or [`RACED`]).
    struct Failing {
        inner: Arc<TestPlatform>,
        id: DeviceId,
        mode: Arc<std::sync::atomic::AtomicU8>,
    }

    impl Platform for Failing {
        fn now(&self) -> i64 {
            self.inner.now()
        }
        fn fill_random(&self, bytes: &mut [u8]) -> Result<()> {
            self.inner.fill_random(bytes)
        }
        fn load_write_number(&self, device: &DeviceId) -> Result<Option<u64>> {
            if *device == self.id {
                match self.mode.load(AtomicOrdering::Relaxed) {
                    UNREADABLE => return err(ErrorKind::Storage, "the record cannot be read"),
                    RACED_READ => {
                        self.mode.store(OFF, AtomicOrdering::Relaxed);
                        let read = self.inner.load_write_number(device);
                        self.inner.store_write_number(device, 9)?;
                        return read;
                    }
                    _ => {}
                }
            }
            self.inner.load_write_number(device)
        }
        fn store_write_number(&self, device: &DeviceId, number: u64) -> Result<()> {
            self.inner.store_write_number(device, number)
        }
        fn compare_and_set_write_number(
            &self,
            device: &DeviceId,
            expected: u64,
            number: u64,
        ) -> Result<bool> {
            if *device == self.id {
                match self.mode.load(AtomicOrdering::Relaxed) {
                    ALWAYS | UNREADABLE => {
                        return err(ErrorKind::Storage, "the record cannot be written");
                    }
                    ONCE => {
                        self.mode.store(OFF, AtomicOrdering::Relaxed);
                        return err(ErrorKind::Storage, "the record cannot be written");
                    }
                    RACED => {
                        self.mode.store(RACED_READ, AtomicOrdering::Relaxed);
                        return err(ErrorKind::Storage, "the record cannot be written");
                    }
                    LANDS_THEN_FAILS => {
                        self.mode.store(OFF, AtomicOrdering::Relaxed);
                        self.inner
                            .compare_and_set_write_number(device, expected, number)?;
                        return err(ErrorKind::Storage, "the answer was lost");
                    }
                    _ => {}
                }
            }
            self.inner
                .compare_and_set_write_number(device, expected, number)
        }
        /// Fails only when the record cannot be read: no mode is about starting one.
        fn create_write_number(&self, device: &DeviceId, number: u64) -> Result<bool> {
            if *device == self.id && self.mode.load(AtomicOrdering::Relaxed) == UNREADABLE {
                return err(ErrorKind::Storage, "the record cannot be read");
            }
            self.inner.create_write_number(device, number)
        }
        fn remove_file(&self, path: &std::path::Path) -> Result<()> {
            self.inner.remove_file(path)
        }
        fn file_exists(&self, path: &std::path::Path) -> Result<bool> {
            self.inner.file_exists(path)
        }
        fn logger(&self) -> Option<&crate::log::Logger> {
            self.inner.logger()
        }
    }
}
