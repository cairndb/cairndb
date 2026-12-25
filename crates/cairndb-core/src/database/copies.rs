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
use crate::storage::{derived, of_transaction};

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
        // The old id's writes this file holds may be another copy's to send: what the moved
        // transaction saw of them is capped at what is known sealed (section 4.5).
        self.cap_saw_of(old_dev)?;
        let (device, dev) = self.new_device_row()?;
        // The old id's row still holds `held` as it was before the transaction, so the vector
        // without the new id is what the transaction saw plus the old id.
        let saw = self.saw_excluding(&device)?;
        for table in ["cairn_changes", "cairn_attachment_changes", "cairn_writes"] {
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
        // Counter totals and conflicts name writes by device: compute them again.
        self.recompute_transaction(txn)?;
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
            "INSERT INTO cairn_devices (id, held, own) VALUES (?1, 0, 1)",
            [device.to_vec()],
        )?;
        let dev = self.conn.last_insert_rowid();
        set_meta(&self.conn, "device", dev)?;
        self.platform.store_write_number(&device, 0)?;
        Ok((device, dev))
    }

    /// Takes a new device id if the database was copied or restored (`spec/storage.md`
    /// section 4.5): the record must not be ahead of the file's write number and batch
    /// numbers claimed under its id. A batch number claimed in the file but not yet in the
    /// record (the process stopped between the two) is claimed now, or, when another copy
    /// moved the record, forgotten.
    pub(super) fn check_copied(&mut self) -> Result<()> {
        #[cfg(feature = "sync")]
        self.finish_pending_take()?;
        let left = self.finish_pending_claims()?;
        let recorded = self.platform.load_write_number(&self.device)?;
        let version = self.held + self.claimed_of(self.device_row)?;
        let copied = recorded.is_none_or(|n| n > version);
        if !left && !copied {
            return Ok(());
        }
        let tx = SqlTransaction::begin(&self.conn)?;
        self.cap_saw_of(self.device_row)?;
        let (device, dev) = self.new_device_row()?;
        tx.commit()?;
        self.device = device;
        self.device_row = dev;
        self.held = 0;
        // A claim given up was logged on its own: the record may be ahead of it only because
        // the process stopped right after the claim.
        if !left {
            self.log(LogLevel::Warn, "copied", |_| {
                "the database was copied or restored: it took a new device id".to_owned()
            });
        }
        Ok(())
    }
}

impl Database {
    /// Computes again the records the transaction `txn` wrote, from the log.
    pub(crate) fn recompute_transaction(&self, txn: i64) -> Result<()> {
        let records = self
            .conn
            .prepare(of_transaction!("SELECT DISTINCT collection, key"))?
            .query_map([txn], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        derived::recompute(self, records)
    }

    /// The batch numbers claimed under the id whose `dev` is `dev` (`spec/storage.md` section
    /// 15.1): its record outside the file holds its write number plus these.
    pub(crate) fn claimed_of(&self, dev: i64) -> Result<u64> {
        let claimed: i64 = self
            .conn
            .prepare_cached("SELECT claimed FROM cairn_devices WHERE dev = ?1")?
            .query_row([dev], |r| r.get(0))?;
        u64::try_from(claimed).map_err(|_| {
            crate::error::Error::new(ErrorKind::Storage, "a claimed count is negative")
        })
    }

    /// What the record outside the file holds for the id whose `dev` is `dev`, as this file
    /// knows it: its write number, or that of the last write set aside, plus the batch numbers
    /// claimed under it. Setting writes aside lowers `held` and leaves the record. Once a take
    /// moved the record of the id, it holds what that take gave it: nothing is written under the
    /// id again.
    #[cfg(feature = "sync")]
    pub(crate) fn version_of(&self, dev: i64) -> Result<u64> {
        let (held, moved): (i64, i64) = self
            .conn
            .prepare_cached("SELECT held, moved FROM cairn_devices WHERE dev = ?1")?
            .query_row([dev], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let number = |n: i64| {
            u64::try_from(n).map_err(|_| {
                crate::error::Error::new(ErrorKind::Storage, "a write number is negative")
            })
        };
        if moved != 0 {
            return number(moved);
        }
        let held = number(held)?;
        Ok(held.max(self.last_set_aside(dev)?) + self.claimed_of(dev)?)
    }

    /// From now on, what new writes saw of the id `dev` is capped at the last write of a batch
    /// the file holds for it, or at the last write a snapshot brought of it: its other writes
    /// may be another copy's, which that copy sends, or a restored file's, which no device
    /// sends (`spec/storage.md` section 4.5).
    /// Only a database that syncs caps: without sync no other device takes its writes in.
    pub(crate) fn cap_saw_of(&self, dev: i64) -> Result<()> {
        if super::meta::meta(&self.conn, "syncId")?.is_none() {
            return Ok(());
        }
        self.conn.execute(
            "UPDATE cairn_devices SET capped = 1 WHERE dev = ?1 AND own = 1",
            [dev],
        )?;
        Ok(())
    }

    /// The ids whose `saw` is capped and the cap, where it is below what the file holds.
    pub(crate) fn saw_caps(&self) -> Result<Vec<(DeviceId, u64)>> {
        let rows = self
            .conn
            .prepare_cached(
                "SELECT d.id, d.held,
                   max(d.brought, (SELECT coalesce(max(b.last), 0) FROM cairn_batches b
                                   WHERE b.dev = d.dev AND b.quarantined = 0))
                 FROM cairn_devices d WHERE d.capped = 1",
            )?
            .query_map([], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut caps = Vec::new();
        for (id, held, known) in rows {
            if known < held {
                let id: DeviceId = id.try_into().map_err(|_| {
                    crate::error::Error::new(ErrorKind::Storage, "a device id is not 16 bytes")
                })?;
                caps.push((id, u64::try_from(known).unwrap_or(0)));
            }
        }
        Ok(caps)
    }

    /// Finishes the batch claims the file holds as pending (`spec/storage.md` section 15.1):
    /// each is claimed in the record now if the record is just below it, else forgotten, with
    /// its batch rows, and the id is left. Returns whether the current id was left.
    fn finish_pending_claims(&mut self) -> Result<bool> {
        let rows = self
            .conn
            .prepare("SELECT dev, id, held, claimed FROM cairn_devices WHERE pending = 1")?
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut left = false;
        for (dev, id, held, claimed) in rows {
            let id: DeviceId = id.try_into().map_err(|_| {
                crate::error::Error::new(ErrorKind::Storage, "a device id is not 16 bytes")
            })?;
            let version = u64::try_from(held + claimed).unwrap_or(0);
            let done = version > 0
                && self.platform.load_write_number(&id)? == Some(version - 1)
                && self
                    .platform
                    .compare_and_set_write_number(&id, version - 1, version)?;
            if done {
                self.conn
                    .execute("UPDATE cairn_devices SET pending = 0 WHERE dev = ?1", [dev])?;
            } else {
                let tx = SqlTransaction::begin(&self.conn)?;
                self.undo_claim(dev, u64::try_from(claimed).unwrap_or(0))?;
                self.cap_saw_of(dev)?;
                tx.commit()?;
                left |= dev == self.device_row;
                // Either another copy moved the record, or this process stopped after the
                // claim moved it and before the file knew: the two cannot be told apart, so
                // the batch is never sent and the writes in it stay on this device.
                self.log(LogLevel::Warn, "claimUnconfirmed", |_| {
                    "a batch claim the file kept as pending was not confirmed when the \
                     database opened: the batch is forgotten, its writes stay on this device, \
                     and the device id is left"
                        .to_owned()
                });
            }
        }
        Ok(left)
    }

    /// Forgets the claim of batch `number` of the id `dev` inside the caller's SQLite
    /// transaction: the batch and its sealed bytes go, and the claim goes back one.
    pub(crate) fn undo_claim(&self, dev: i64, number: u64) -> Result<()> {
        let number = write_number_to_i64(number)?;
        self.conn.execute(
            "DELETE FROM cairn_batches WHERE dev = ?1 AND number >= ?2",
            params![dev, number],
        )?;
        self.conn.execute(
            "DELETE FROM cairn_sent WHERE dev = ?1 AND number >= ?2",
            params![dev, number],
        )?;
        self.conn.execute(
            "UPDATE cairn_devices SET claimed = max(?2 - 1, 0), pending = 0 WHERE dev = ?1",
            params![dev, number],
        )?;
        Ok(())
    }
}
