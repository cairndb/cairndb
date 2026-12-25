//! Starting over (`spec/storage.md` section 15.1): the records stay, everything the old
//! database's sync kept goes, and every device id of the log is replaced by a new one, all in
//! one SQLite transaction with the first rows of the new database's sync.
//!
//! **Unstable**, as the other calls for sync are.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};

use super::Database;
use super::meta::to_u64;
use super::settings::Durability;
use super::sync_record::{ALL_META, SyncChange, fixed};
use super::take_id::{TAKING, encode_saw, saw_of};
use crate::error::{ErrorKind, Result, err};
use crate::live::Touched;
use crate::log::LogLevel;
use crate::merge::exchange::{
    Partly, SetAsideWork, TouchedRecords, count_log_move, encode_transaction,
};
use crate::platform::DeviceId;

/// What [`Database::start_over`] does with the work sync set aside, for the person to know
/// before ([`Database::start_over_preview`]) and after.
///
/// **Unstable**: for the sync host. It may change or go in any version, without notice.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct StartOverWork {
    /// What is set aside, by the device id that made it, as the old database names it.
    pub set_aside: BTreeMap<DeviceId, SetAsideWork>,
    /// How many files the records show afterwards whose content this device does not hold whole.
    pub missing_contents: u64,
    /// The device ids that each need a new one ([`Database::ids_to_start_over`]), in increasing
    /// order: those that wrote what the log holds afterwards, and this device's, but not the
    /// local one.
    pub writers: Vec<DeviceId>,
}

impl StartOverWork {
    fn stay_out(&self) -> u64 {
        self.set_aside.values().map(|work| work.stays_out).sum()
    }
}

impl Database {
    /// What [`Database::start_over`] would do now. Changes nothing.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// As [`Database::start_over`].
    pub fn start_over_preview(&mut self, leave_out: &[(DeviceId, u64)]) -> Result<StartOverWork> {
        self.check_leave_out(leave_out)?;
        self.undone(|db, touched| db.take_back_told(leave_out, touched))
    }

    /// A new random id for each of [`StartOverWork::writers`]: `(old, new)`, both in increasing
    /// order, so that whatever the ids' order decides is decided as before.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` when SQLite or the platform fails.
    pub fn ids_to_start_over(&self, work: &StartOverWork) -> Result<Vec<(DeviceId, DeviceId)>> {
        let old = &work.writers;
        let mut new = BTreeSet::new();
        while new.len() < old.len() {
            let mut id = [0; 16];
            self.platform.fill_random(&mut id)?;
            // No id the log knows, and no id twice, even from a source that repeats itself.
            if old.contains(&id) || !new.insert(id) {
                return err(
                    ErrorKind::Storage,
                    "the platform's random bytes gave a device id twice",
                );
            }
        }
        Ok(old.iter().copied().zip(new).collect())
    }

    /// Makes this database the start of a new one (`spec/storage.md` section 15.1), in one
    /// SQLite transaction:
    ///
    /// - what sync set aside comes back into the log, but what the ids of `leave_out` wrote
    ///   above their cut-offs, and what depends on that; what stays out stays set aside for
    ///   good. Of each id, everything up to the write given with it comes back too, whatever its
    ///   cut-off is, and so does what this device surely wrote itself under an earlier id, unless
    ///   it depends on something that stays out ([`SetAsideWork::maybe_own`] counts the rest);
    /// - every row of the old database's sync goes;
    /// - each device id takes the new one that `ids` gives it ([`Database::ids_to_start_over`]),
    ///   and all of them are this device's own from now on;
    /// - every content this device holds whole waits to be uploaded;
    /// - then `changes` are made: the first rows of the new database's sync.
    ///
    /// `agree` hears what happens to the set-aside work before anything is lasting; its error
    /// leaves everything as it was. `progress` hears how many transactions of how many have
    /// their new ids.
    ///
    /// **Unstable**: for the sync host. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `invalidValue` when `leave_out` names the id this device writes under or its local one, `ids` lacks an id of the log
    /// or gives one that is known, `changes` takes a device id, or the database was opened with
    /// [`Durability::Normal`]; `storage` or `storageFull` when SQLite or the platform fails.
    /// Nothing is changed then.
    pub fn start_over(
        &mut self,
        leave_out: &[(DeviceId, u64)],
        ids: &[(DeviceId, DeviceId)],
        changes: &[SyncChange<'_>],
        agree: impl FnOnce(&StartOverWork) -> Result<()>,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<StartOverWork> {
        self.settle_take()?;
        self.refuse_pending_claims()?;
        self.check_leave_out(leave_out)?;
        if changes
            .iter()
            .any(|change| matches!(change, SyncChange::TakeDeviceId { .. }))
        {
            return err(ErrorKind::InvalidValue, "starting over takes its own ids");
        }
        let ids: BTreeMap<DeviceId, DeviceId> = ids.iter().copied().collect();
        let device = self.device_row;
        let started = self.in_received_transaction(Partly::Undone, |db, touched| {
            let work = db.take_back_told(leave_out, touched)?;
            agree(&work)?;
            db.forget_sync()?;
            let device = db.replace_ids(&ids, device, progress)?;
            db.upload_contents_again()?;
            for change in changes {
                db.write_sync_change(change)?;
            }
            Ok((work, device))
        });
        self.live.pending = Touched::default();
        let (work, (device, held)) = started?;
        self.device = device;
        self.held = held;
        // The versions of every conflict have new ids.
        self.notify_live(&Touched::everything());
        self.log(LogLevel::Info, "startedOver", |_| {
            format!(
                "started over as a new database; {} set-aside transactions stay out",
                work.stay_out()
            )
        });
        Ok(work)
    }

    fn check_leave_out(&self, leave_out: &[(DeviceId, u64)]) -> Result<()> {
        if self.durability == Durability::Normal {
            return err(
                ErrorKind::InvalidValue,
                "a database that syncs must be opened with durability full",
            );
        }
        if leave_out
            .iter()
            .any(|(id, _)| *id == self.device || *id == self.local.id)
        {
            return err(
                ErrorKind::InvalidValue,
                "what this device writes with its keys now is never left out",
            );
        }
        Ok(())
    }

    /// Takes back what sync set aside, but for `leave_out`, inside the caller's SQLite
    /// transaction, and tells what it was and what stays out.
    fn take_back_told(
        &mut self,
        leave_out: &[(DeviceId, u64)],
        touched: &mut Vec<TouchedRecords>,
    ) -> Result<StartOverWork> {
        let mut set_aside = self.set_aside_work()?;
        let mut left_out = Vec::new();
        for (id, last) in leave_out {
            left_out.push((*id, self.last_made_here(id)?.max(*last)));
        }
        self.take_all_back(&left_out, touched)?;
        self.count_stays_out(&mut set_aside)?;
        // A conflict's base (role 1) shows nothing.
        let missing: i64 = self.conn.query_row(
            "SELECT count(DISTINCT a.address) FROM cairn_attachments a
             WHERE a.role = 2 AND a.address IS NOT NULL AND NOT EXISTS (
               SELECT 1 FROM cairn_contents c WHERE c.address = a.address AND c.stored = c.length)",
            [],
            |r| r.get(0),
        )?;
        let writers = rows(&self.conn)?
            .into_iter()
            .filter(|row| row.held > 0 || row.dev == self.device_row)
            .map(|row| row.id)
            .collect();
        Ok(StartOverWork {
            set_aside,
            missing_contents: to_u64(missing)?,
            writers,
        })
    }

    /// Forgets everything the old database's sync kept.
    fn forget_sync(&self) -> Result<()> {
        for table in [
            "cairn_device_list",
            "cairn_grants",
            "cairn_batches",
            "cairn_batch_proofs",
            "cairn_sent",
            "cairn_reports",
            "cairn_snapshots",
        ] {
            self.conn.execute(&format!("DELETE FROM {table}"), [])?;
        }
        for name in ALL_META {
            self.conn
                .execute("DELETE FROM cairn_meta WHERE name = ?1", [name.name()])?;
        }
        self.conn.execute(
            "DELETE FROM cairn_meta WHERE name IN (?1, 'cutoffs')",
            [TAKING],
        )?;
        Ok(())
    }

    /// Gives each device id of the log its new id in `ids`, and this device all of them.
    /// Transactions still set aside stay under their old ids, for good. Returns the new id of
    /// the row `current`, with its write number.
    fn replace_ids(
        &self,
        ids: &BTreeMap<DeviceId, DeviceId>,
        current: i64,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(DeviceId, u64)> {
        // A rule of the new database must not take them back: no key owns their ids.
        self.conn.execute(
            "UPDATE cairn_quarantine SET reason = 'startedOver'
             WHERE reason NOT IN ('schemaMismatch', 'invalidValue')",
            [],
        )?;
        let rows = rows(&self.conn)?;
        let known: BTreeSet<DeviceId> = rows.iter().map(|row| row.id).collect();
        let mut used: BTreeSet<DeviceId> = BTreeSet::new();
        let mut now = None;
        for row in &rows {
            if row.held == 0 && row.dev != current {
                if row.set_aside {
                    self.conn.execute(
                        "UPDATE cairn_devices SET own = 0, claimed = 0, pending = 0, capped = 0,
                           brought = 0, dropped = 0, moved = 0, refused = 0 WHERE dev = ?1",
                        [row.dev],
                    )?;
                } else {
                    self.conn
                        .execute("DELETE FROM cairn_devices WHERE dev = ?1", [row.dev])?;
                }
                continue;
            }
            let Some(&new) = ids.get(&row.id) else {
                return err(
                    ErrorKind::InvalidValue,
                    "a device id of the log was given no new one",
                );
            };
            if known.contains(&new) || !used.insert(new) {
                return err(ErrorKind::InvalidValue, "a new device id is known already");
            }
            self.conn.execute(
                "UPDATE cairn_devices SET id = ?1, own = 1, claimed = 0, pending = 0, capped = 0,
                   brought = 0, dropped = 0, moved = 0, refused = 0 WHERE dev = ?2",
                params![new.as_slice(), row.dev],
            )?;
            if row.set_aside {
                self.conn.execute(
                    "INSERT INTO cairn_devices (id, held) VALUES (?1, 0)",
                    [row.id.as_slice()],
                )?;
                self.conn.execute(
                    "UPDATE cairn_quarantine SET dev = ?1 WHERE dev = ?2",
                    params![self.conn.last_insert_rowid(), row.dev],
                )?;
            }
            // Its claims count from here (section 4.5).
            self.platform.store_write_number(&new, row.held)?;
            if row.dev == current {
                now = Some((new, row.held));
            }
        }
        self.rename_saw(ids, progress)?;
        count_log_move(&self.conn)?;
        now.map_or_else(
            || err(ErrorKind::Storage, "this device's id has no row"),
            Ok,
        )
    }

    /// Writes each transaction's `saw` with the new ids, and its digest.
    fn rename_saw(
        &self,
        ids: &BTreeMap<DeviceId, DeviceId>,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<()> {
        let total: i64 =
            self.conn
                .query_row("SELECT count(*) FROM cairn_transactions", [], |r| r.get(0))?;
        let (total, mut done) = (to_u64(total)?, 0);
        progress(done, total);
        let mut after = i64::MIN;
        loop {
            let part = self
                .conn
                .prepare_cached(
                    "SELECT txn, saw FROM cairn_transactions WHERE txn > ?1 ORDER BY txn LIMIT 1000",
                )?
                .query_map([after], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<(i64, Vec<u8>)>>>()?;
            let Some(&(last, _)) = part.last() else {
                return Ok(());
            };
            after = last;
            done += part.len() as u64;
            for (txn, saw) in part {
                // An id with no new one has no write in the log: nothing of it was seen.
                let saw: BTreeMap<DeviceId, u64> = saw_of(&saw)?
                    .into_iter()
                    .filter_map(|(id, n)| Some((*ids.get(&id)?, n)))
                    .collect();
                self.conn
                    .prepare_cached("UPDATE cairn_transactions SET saw = ?1 WHERE txn = ?2")?
                    .execute(params![encode_saw(&saw), txn])?;
                let digest = Sha256::digest(encode_transaction(&self.conn, txn)?);
                self.conn
                    .prepare_cached("UPDATE cairn_transactions SET digest = ?1 WHERE txn = ?2")?
                    .execute(params![digest.to_vec(), txn])?;
            }
            progress(done, total);
        }
    }

    /// The new database's remote store holds nothing: every content held whole goes there, one
    /// this device had downloaded too, as no other device can bring it.
    fn upload_contents_again(&self) -> Result<()> {
        self.conn.execute(
            "UPDATE cairn_contents SET remote = 0, own = max(own, stored = length)
             WHERE address IS NOT NULL",
            [],
        )?;
        self.conn
            .execute("UPDATE cairn_unused SET asked = NULL", [])?;
        Ok(())
    }
}

/// A device id's row, the local one's left out.
struct Row {
    dev: i64,
    id: DeviceId,
    held: u64,
    /// Whether anything it wrote is set aside.
    set_aside: bool,
}

fn rows(conn: &Connection) -> Result<Vec<Row>> {
    let mut statement = conn.prepare(
        "SELECT d.dev, d.id, d.held, EXISTS (SELECT 1 FROM cairn_quarantine q WHERE q.dev = d.dev)
         FROM cairn_devices d WHERE d.local = 0 ORDER BY d.id",
    )?;
    let mut rows = statement.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(Row {
            dev: row.get(0)?,
            id: fixed(row.get(1)?)?,
            held: to_u64(row.get(2)?)?,
            set_aside: row.get(3)?,
        });
    }
    Ok(out)
}

#[cfg(test)]
#[path = "start_over_tests.rs"]
mod tests;
