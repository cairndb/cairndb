//! Copies of one database file open on one machine (`spec/storage.md` section 4.5).
//!
//! Before each local transaction commits, the core records its last write number with a
//! compare-and-set of the platform's record. If another copy has used write numbers of this
//! device id in the meantime, the transaction moves to a new device id before it commits.

use rusqlite::params;

use crate::database::{Database, write_number_to_i64};
use crate::derive;
use crate::error::{ErrorKind, Result, err};
use crate::platform::DeviceId;

impl Database {
    /// Moves the transaction `txn`, with `writes` writes made under this device's id, to a new
    /// device id, inside the caller's SQLite transaction. Its writes get the numbers 1 to
    /// `writes`, its `saw` gains the old id with the `held` the device had under it, and the
    /// records it touched are computed again. Returns the new id and its `dev`, which the
    /// caller takes once the transaction commits.
    pub(crate) fn move_transaction(&self, txn: i64, writes: u64) -> Result<(DeviceId, i64)> {
        let old_dev = self.dev;
        let offset = write_number_to_i64(self.held)?;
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
        derive::recompute(self, records)?;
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
