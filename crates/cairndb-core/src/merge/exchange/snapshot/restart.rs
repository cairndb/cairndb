//! Starting again from a snapshot's content on a device that holds a log (`spec/storage.md`
//! section 5.9, "Starting again"). The content's transactions the device lacks are taken in,
//! those it holds must be the same, and its own transactions above the frontier, which never
//! left it, are made again on top of the content: same write numbers, a `saw` that now holds
//! the frontier. All of it runs in the load's one SQLite transaction.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::super::entry::{count_log_move, encode_transaction, positive};
use super::super::invalid;
use super::{Header, row_parts, write_numbers};
use crate::database::{Database, WRITE_TABLES, set_meta, write_number_to_i64};
use crate::encoding::cbor::{self, Item};
use crate::error::{Error, ErrorKind, Result};
use crate::platform::DeviceId;
use crate::schema::chain::CollectionId;
use crate::storage::{derived, of_transaction};

impl Database {
    /// For a transaction of the content (`device`'s, from write `first`, with `digest`) at
    /// the write ids of a transaction the quarantine holds: the same one is taken in and its
    /// row goes; another is refused (`writeIdReused`), and the whole load with it, so the row
    /// stays as the evidence (`spec/storage.md` section 5.9).
    pub(super) fn settle_quarantined(
        &self,
        device: &DeviceId,
        first: i64,
        digest: &[u8],
    ) -> Result<()> {
        let row: Option<(i64, Vec<u8>)> = self
            .conn
            .query_row(
                "SELECT q.dev, q.body FROM cairn_quarantine q JOIN cairn_devices d ON d.dev = q.dev
                 WHERE d.id = ?1 AND q.first = ?2",
                params![device.to_vec(), first],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((dev, body)) = row else {
            return Ok(());
        };
        if Sha256::digest(&body).as_slice() != digest {
            return Err(Error::new(
                ErrorKind::WriteIdReused,
                "the snapshot gives another transaction at the write ids of a quarantined one",
            ));
        }
        self.conn.execute(
            "DELETE FROM cairn_quarantine WHERE dev = ?1 AND first = ?2",
            params![dev, first],
        )?;
        Ok(())
    }

    /// After the content: a quarantined transaction of another device that the frontier
    /// covers is one the content did not give as it is, at its write ids (`writeIdReused`).
    pub(super) fn quarantine_given(&self, frontier: &BTreeMap<DeviceId, u64>) -> Result<()> {
        let mut statement = self.conn.prepare(
            "SELECT d.id, min(q.first) FROM cairn_quarantine q
             JOIN cairn_devices d ON d.dev = q.dev WHERE d.own = 0 AND d.local = 0 GROUP BY d.id",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let id: Vec<u8> = row.get(0)?;
            let first: i64 = row.get(1)?;
            let covered = DeviceId::try_from(id.as_slice())
                .ok()
                .and_then(|id| frontier.get(&id))
                .is_some_and(|&at| u64::try_from(first).is_ok_and(|first| first <= at));
            if covered {
                return Err(Error::new(
                    ErrorKind::WriteIdReused,
                    "the snapshot does not give a quarantined transaction its frontier covers",
                ));
            }
        }
        Ok(())
    }

    /// Whether this device already holds the compacted transaction `bytes`, as the same
    /// transaction: same first and last write and digest. `writeIdReused` if it holds another
    /// under those write ids. A row not in the form is `false`: taking it in refuses it.
    pub(super) fn holds_compacted(&self, bytes: &[u8]) -> Result<bool> {
        let parts = row_parts(bytes)?;
        let [
            Item::Bytes(device),
            first,
            last,
            _,
            _,
            _,
            Item::Bytes(digest),
        ] = parts.as_slice()
        else {
            return Ok(false);
        };
        let (Some(first), Some(last)) = (positive(first), positive(last)) else {
            return Ok(false);
        };
        if let Ok(id) = DeviceId::try_from(device.as_slice()) {
            self.settle_quarantined(&id, first, digest)?;
        }
        let row: Option<(i64, Option<i64>, Option<Vec<u8>>)> = self
            .conn
            .query_row(
                "SELECT d.held, t.last, t.digest FROM cairn_devices d
                 LEFT JOIN cairn_transactions t ON t.dev = d.dev AND t.first = ?2
                 WHERE d.id = ?1",
                params![device, first],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        match row {
            None => Ok(false),
            Some((held, ..)) if first > held => Ok(false),
            Some((_, Some(held_last), Some(held_digest)))
                if held_last == last && held_digest == *digest =>
            {
                Ok(true)
            }
            Some(_) => Err(Error::new(
                ErrorKind::WriteIdReused,
                "a transaction uses write ids this device holds for a different transaction",
            )),
        }
    }

    /// Decides, before the load's SQLite transaction, what a start from the content with
    /// frontier `frontier` makes again: this device's own transactions from the first of each
    /// own id that did not see the frontier of the other ids, except those of ids left for
    /// another copy. In place when the database does not sync, they are all of the current id
    /// and none is in a batch it sealed, and the current id's record outside the file is still
    /// where the file holds it;
    /// else under a new device id, after the record of each id they leave moved (`offset`, as
    /// a take's, `spec/storage.md` section 15.1). An id whose record another copy moved is
    /// left: capped, and nothing of it is made again.
    pub(super) fn plan_restart(
        &mut self,
        frontier: &BTreeMap<DeviceId, u64>,
        offset: u64,
    ) -> Result<RestartPlan> {
        let rows = self
            .conn
            .prepare("SELECT dev, id, held, capped FROM cairn_devices WHERE own = 1 AND local = 0")?
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)? != 0,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let rows = rows
            .into_iter()
            .map(|(dev, id, held, left)| {
                let id = DeviceId::try_from(id.as_slice())
                    .map_err(|_| Error::new(ErrorKind::Storage, "a device id is not 16 bytes"))?;
                Ok((dev, id, u64::try_from(held).unwrap_or(0), left))
            })
            .collect::<Result<Vec<_>>>()?;
        // The frontier of the other devices' ids: what a transaction made again must see.
        let others: BTreeMap<DeviceId, u64> = frontier
            .iter()
            .filter(|(id, _)| !rows.iter().any(|row| row.1 == **id))
            .map(|(&id, &n)| (id, n))
            .collect();
        let mut plan = RestartPlan::default();
        let mut in_place = true;
        // A database that syncs never starts again in place: a copy that shares the record
        // could seal the originals under the id the start rewrites.
        let syncs: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM cairn_meta WHERE name = 'syncId')",
            [],
            |r| r.get(0),
        )?;
        for &(dev, id, held, left) in &rows {
            let at = frontier.get(&id).copied().unwrap_or(0);
            if held < at {
                return Err(invalid(
                    "the snapshot's frontier is beyond what this device wrote under its own id",
                ));
            }
            // An id left for another copy keeps its writes: that copy seals and sends them
            // (`spec/storage.md` sections 4.5 and 15.1), so they are never made again here.
            if held == at || left {
                continue;
            }
            // From its first transaction that did not see the frontier: those before it, and
            // those already made again by an earlier start, saw it and stay.
            let Some(first) = self.first_late(dev, at, &others)? else {
                continue;
            };
            let sealed: i64 = self.conn.query_row(
                "SELECT coalesce(max(last), 0) FROM cairn_batches WHERE dev = ?1",
                [dev],
                |r| r.get(0),
            )?;
            in_place &= dev == self.device_row && sealed < first && !syncs;
            plan.above.push((dev, id, first - 1));
        }
        if plan.above.is_empty() {
            return Ok(plan);
        }
        if in_place {
            // Another copy that holds the same transactions under this id and sealed or wrote
            // since moved the record: the id is that copy's, as at a write (section 4.5).
            let version = self.held + self.claimed_of(self.device_row)?;
            if self.platform.load_write_number(&self.device)? != Some(version) {
                self.cap_saw_of(self.device_row)?;
                plan.above.clear();
            }
            return Ok(plan);
        }
        let mut device: DeviceId = [0; 16];
        self.platform.fill_random(&mut device)?;
        plan.new_id = Some(device);
        #[cfg(feature = "sync")]
        {
            let sources: Vec<_> = plan.above.iter().map(|&(dev, id, _)| (dev, id)).collect();
            let (moved, lost) = self.move_records_for_restart(device, &sources, offset)?;
            plan.above.retain(|(dev, ..)| !lost.contains(dev));
            plan.moved = moved;
            if plan.above.is_empty() {
                plan.new_id = None;
            }
        }
        #[cfg(not(feature = "sync"))]
        let _ = offset;
        Ok(plan)
    }

    /// Ends a start from the content as `plan` says: every other device's id now holds at
    /// least the frontier (those it held beyond keep their writes), and each own id at least
    /// it. The transactions of the plan are made again on top of the content, with new clock
    /// readings, in place or under the plan's new id, which the device takes once the SQLite
    /// transaction commits (returned).
    pub(super) fn finish_restart(
        &mut self,
        header: &Header,
        plan: &RestartPlan,
    ) -> Result<Option<Moved>> {
        let not_reached = || invalid("the snapshot's transactions do not reach its frontier");
        for (id, &at) in &header.frontier {
            let held: Option<i64> = self
                .conn
                .query_row(
                    "SELECT held FROM cairn_devices WHERE id = ?1 AND local = 0",
                    [id.to_vec()],
                    |r| r.get(0),
                )
                .optional()?;
            if held.is_none_or(|held| u64::try_from(held).unwrap_or(0) < at) {
                return Err(not_reached());
            }
        }
        if plan.above.is_empty() {
            return Ok(None);
        }
        let mut moving = Vec::new();
        {
            let mut statement = self.conn.prepare(
                "SELECT txn, dev, first, last FROM cairn_transactions
                 WHERE dev = ?1 AND first > ?2",
            )?;
            for &(dev, _, after) in &plan.above {
                let rows = statement.query_map(params![dev, after], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })?;
                for row in rows {
                    moving.push(row?);
                }
            }
        }
        moving.sort_unstable_by_key(|row: &(i64, i64, i64, i64)| row.0);
        self.number_last(&mut moving)?;
        let Some(device) = plan.new_id else {
            let saw = self.saw_excluding(&self.device)?;
            for &(txn, ..) in &moving {
                self.conn.execute(
                    "UPDATE cairn_transactions SET saw = ?1 WHERE txn = ?2",
                    params![saw, txn],
                )?;
            }
            self.new_readings(&moving)?;
            self.refresh_made_again(&moving)?;
            return Ok(None);
        };
        let moved = self.move_above(device, &plan.above, &moving)?;
        self.new_readings(&moving)?;
        self.refresh_made_again(&moving)?;
        #[cfg(feature = "sync")]
        self.clear_take_mark()?;
        Ok(Some(moved))
    }

    /// Gives the transactions `moving`, in log order, local numbers after every other's: they
    /// are about to have seen all of the content, and the log's order puts each transaction
    /// after those it saw.
    fn number_last(&self, moving: &mut [(i64, i64, i64, i64)]) -> Result<()> {
        let mut next: i64 =
            self.conn
                .query_row("SELECT max(txn) FROM cairn_transactions", [], |r| r.get(0))?;
        for (txn, dev, first, last) in moving {
            next += 1;
            self.conn
                .prepare_cached(
                    "UPDATE cairn_writes SET txn = ?1
                     WHERE dev = ?2 AND number BETWEEN ?3 AND ?4",
                )?
                .execute(params![next, *dev, *first, *last])?;
            self.conn
                .prepare_cached("UPDATE cairn_transactions SET txn = ?1 WHERE txn = ?2")?
                .execute(params![next, *txn])?;
            *txn = next;
        }
        Ok(())
    }

    /// The first write number of the first transaction of `dev` above write number `at` that
    /// did not see all of `others`, the frontier of the other devices' ids. Reads one
    /// transaction at a time.
    fn first_late(
        &self,
        dev: i64,
        at: u64,
        others: &BTreeMap<DeviceId, u64>,
    ) -> Result<Option<i64>> {
        let mut statement = self.conn.prepare(
            "SELECT first, saw FROM cairn_transactions WHERE dev = ?1 AND first > ?2
             ORDER BY first",
        )?;
        let mut rows = statement.query(params![dev, write_number_to_i64(at)?])?;
        while let Some(row) = rows.next()? {
            let first: i64 = row.get(0)?;
            let saw: Vec<u8> = row.get(1)?;
            let saw = cbor::decode(&saw)
                .ok()
                .and_then(|item| write_numbers(&item, "`saw`").ok())
                .ok_or_else(|| {
                    Error::new(ErrorKind::Storage, "a transaction's `saw` is not a map")
                })?;
            if others
                .iter()
                .any(|(id, &n)| saw.get(id).copied().unwrap_or(0) < n)
            {
                return Ok(Some(first));
            }
        }
        Ok(None)
    }

    /// Gives each write of `moving`, in order, a new clock reading, after every reading the
    /// device holds, the content's included: a write that follows another always has a larger
    /// reading (`spec/merge-rules.md` section 3.2), and these now follow the content's.
    fn new_readings(&mut self, moving: &[(i64, i64, i64, i64)]) -> Result<()> {
        for &(txn, ..) in moving {
            let writes = self
                .conn
                .prepare_cached(of_transaction!("SELECT dev, number", " ORDER BY number"))?
                .query_map([txn], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (dev, number) in writes {
                self.clock = crate::merge::clock::tick(self.clock, self.platform.now())?;
                self.conn.execute(
                    "UPDATE cairn_writes SET wall = ?1, count = ?2 WHERE dev = ?3 AND number = ?4",
                    params![self.clock.0, self.clock.1, dev, number],
                )?;
            }
        }
        // The device keeps its last reading, so that its next write reads later after a reopen.
        set_meta(&self.conn, "clockWall", self.clock.0)?;
        set_meta(&self.conn, "clockCount", self.clock.1)?;
        Ok(())
    }

    /// Moves the transactions `moving` (txn, dev, first, last, in log order), those of the own
    /// ids `above` (dev, id, the last write before the first made again) after it, under the
    /// new device id `device`, numbered from 1, each with the `saw` of a transaction made now.
    fn move_above(
        &self,
        device: DeviceId,
        above: &[(i64, DeviceId, i64)],
        moving: &[(i64, i64, i64, i64)],
    ) -> Result<Moved> {
        for &(dev, _, at) in above {
            self.conn.execute(
                "UPDATE cairn_devices SET held = ?1 WHERE dev = ?2",
                params![at, dev],
            )?;
        }
        self.conn.execute(
            "INSERT INTO cairn_devices (id, held, own) VALUES (?1, 0, 1)",
            [device.to_vec()],
        )?;
        let new_dev = self.conn.last_insert_rowid();
        set_meta(&self.conn, "device", new_dev)?;
        let saw = self.saw_excluding(&device)?;
        let mut next: i64 = 0;
        for &(txn, dev, first, last) in moving {
            let new_first = next + 1;
            next += last - first + 1;
            for table in WRITE_TABLES {
                self.conn.execute(
                    &format!(
                        "UPDATE {table} SET dev = ?1, number = number - ?2 + ?3
                         WHERE dev = ?4 AND number BETWEEN ?2 AND ?5"
                    ),
                    params![new_dev, first, new_first, dev, last],
                )?;
            }
            self.conn.execute(
                "UPDATE cairn_transactions SET dev = ?1, first = ?2, last = ?3, saw = ?4
                 WHERE txn = ?5",
                params![new_dev, new_first, next, saw, txn],
            )?;
        }
        self.conn.execute(
            "UPDATE cairn_devices SET held = ?1 WHERE dev = ?2",
            params![next, new_dev],
        )?;
        let held = u64::try_from(next).unwrap_or(0);
        // Last, as a take does: a record for the new id tells a file that a take did not
        // reach that another copy took it (`spec/storage.md` section 15.1).
        self.platform.store_write_number(&device, held)?;
        Ok((device, new_dev, held))
    }

    /// After transactions were made again (`moving`, by txn first): their digests and the
    /// records they touched are computed again.
    fn refresh_made_again(&self, moving: &[(i64, i64, i64, i64)]) -> Result<()> {
        let mut records: BTreeSet<(CollectionId, String)> = BTreeSet::new();
        for &(txn, ..) in moving {
            let digest = Sha256::digest(encode_transaction(&self.conn, txn)?);
            self.conn.execute(
                "UPDATE cairn_transactions SET digest = ?1 WHERE txn = ?2",
                params![digest.to_vec(), txn],
            )?;
            let mut touched = self
                .conn
                .prepare_cached(of_transaction!("SELECT DISTINCT collection, key"))?;
            for record in touched.query_map([txn], |r| Ok((r.get(0)?, r.get(1)?)))? {
                records.insert(record?);
            }
        }
        // Conflicts, delete conflicts and counter totals follow what each write saw.
        derived::recompute(self, records)?;
        // A reader of the log by transaction number has given the old ones: it starts again.
        count_log_move(&self.conn)
    }
}

/// What a start from a snapshot makes again, decided before its SQLite transaction.
#[derive(Default)]
pub(super) struct RestartPlan {
    /// Own ids with transactions made again: `dev`, id, and the write number after which.
    above: Vec<(i64, DeviceId, i64)>,
    /// The new id they move under; `None`, in place.
    new_id: Option<DeviceId>,
    /// The records moved for the new id (id, from, to): put back if the load fails. Only a
    /// build with `sync` moves records.
    #[cfg_attr(
        not(feature = "sync"),
        allow(dead_code, reason = "only a build with `sync` moves records")
    )]
    pub moved: Vec<(DeviceId, u64, u64)>,
}

/// A new device id this device takes once a start from a snapshot commits, with its `dev` in
/// `cairn_devices` and its last write number.
pub(super) type Moved = (DeviceId, i64, u64);
