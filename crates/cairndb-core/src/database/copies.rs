//! Copies of one database file open on one machine (`spec/storage.md` section 4.5).
//!
//! Before each local transaction commits, the core records its last write number with a
//! compare-and-set of the platform's record. If another copy has used write numbers of this
//! device id in the meantime, the transaction moves to a new device id before it commits.

use rusqlite::params;

use super::meta::{set_meta, write_number_to_i64};
use super::{Database, SqlTransaction};
use crate::error::{ErrorKind, Result, err};
use crate::log::LogLevel;
use crate::platform::DeviceId;
use crate::storage::derived;

impl Database {
    /// Moves the transaction `txn`, with `writes` writes made under the device id whose `dev`
    /// is `old_dev` after its write number `held`, to a new device id, inside the caller's
    /// SQLite transaction. Its writes get the numbers 1 to `writes`, its `saw` gains the old id
    /// with `held`, and the records it touched are computed again. Returns the new id and its
    /// `dev`, which the caller takes once the transaction commits.
    pub(crate) fn move_transaction(
        &self,
        txn: i64,
        writes: u64,
        old_dev: i64,
        held: u64,
    ) -> Result<(DeviceId, i64)> {
        let offset = write_number_to_i64(held)?;
        let (device, dev) = self.new_device_row()?;
        // The old id's row still holds `held` as it was before the transaction, so the vector
        // without the new id is what the transaction saw plus the old id.
        let saw = self.saw_excluding(&device)?;
        for table in ["cairn_changes", "cairn_writes"] {
            self.conn.execute(
                &format!(
                    "UPDATE {table} SET dev = ?1, number = number - ?2 WHERE dev = ?3 AND number > ?2"
                ),
                params![dev, offset, old_dev],
            )?;
        }
        self.conn.execute(
            "UPDATE cairn_transactions SET dev = ?1, first = 1, last = ?2, saw = ?3 WHERE txn = ?4",
            params![dev, write_number_to_i64(writes)?, saw, txn],
        )?;
        let records = self
            .conn
            .prepare("SELECT DISTINCT collection, key FROM cairn_writes WHERE txn = ?1")?
            .query_map([txn], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // Counter totals and conflicts name writes by device: compute them again.
        derived::recompute(self, records)?;
        if !self
            .platform
            .compare_and_set_write_number(&device, 0, writes)?
        {
            return err(
                ErrorKind::Storage,
                "the write-number record of a new device id changed under it",
            );
        }
        Ok((device, dev))
    }
}

impl Database {
    /// Adds a new device id for this device, with write number 0 recorded, inside the caller's
    /// SQLite transaction (`spec/storage.md` section 4.5). The caller switches to it once the
    /// transaction commits.
    pub(crate) fn new_device_row(&self) -> Result<(DeviceId, i64)> {
        let mut device: DeviceId = [0; 16];
        self.platform.fill_random(&mut device)?;
        self.conn.execute(
            "INSERT INTO cairn_devices (id, held) VALUES (?1, 0)",
            [device.to_vec()],
        )?;
        let dev = self.conn.last_insert_rowid();
        set_meta(&self.conn, "device", dev)?;
        self.platform.store_write_number(&device, 0)?;
        Ok((device, dev))
    }

    /// Takes a new device id if the database was copied or restored (`spec/storage.md`
    /// section 4.5).
    pub(super) fn check_copied(&mut self) -> Result<()> {
        let recorded = self.platform.load_write_number(&self.device)?;
        if recorded.is_some_and(|n| n <= self.held) {
            return Ok(());
        }
        let tx = SqlTransaction::begin(&self.conn)?;
        let (device, dev) = self.new_device_row()?;
        tx.commit()?;
        self.device = device;
        self.device_row = dev;
        self.held = 0;
        self.log(LogLevel::Warn, "copied", |_| {
            "the database was copied or restored: it took a new device id".to_owned()
        });
        Ok(())
    }
}
