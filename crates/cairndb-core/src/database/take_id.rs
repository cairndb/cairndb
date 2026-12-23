//! A device id sync gives this device (`spec/storage.md` section 15.1, "Taking a device id"):
//! the id derived from its keys, taken with the transactions it never sent moved under it.
//!
//! **Unstable**, as the other calls for sync are.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::meta::{set_meta, to_u64, write_number_to_i64};
use super::{Database, SqlTransaction, WRITE_TABLES};
use crate::encoding::cbor::{self, Encoder, Item};
use crate::error::{Error, ErrorKind, Result, err};
use crate::log::LogLevel;
use crate::merge::exchange::encode_transaction;
use crate::platform::DeviceId;
use crate::schema::chain::CollectionId;
use crate::storage::{derived, of_transaction};

/// What taking an id leaves for the database to switch to once the SQLite transaction commits.
pub(super) struct Taken {
    pub device: DeviceId,
    pub dev: i64,
    pub held: u64,
}

/// The `cairn_meta` row naming the ids a take is moving the records of, each with the value
/// it moves from, while the take is not yet in the file (`spec/storage.md` section 15.1).
const TAKING: &str = "syncTaking";

/// How far a take moves the record of an id it moves from, at least: past any value the writes
/// and claims of a copy could reach from where the file holds it (2^40 of them). Each take adds
/// its own random offset below [`OFFSETS`], so that the value tells this take's move apart from
/// a copy's writes and from another copy's take of the same id (`spec/storage.md` section 15.1).
pub(super) const JUMP: u64 = 1 << 40;

/// The bound of a take's random offset: it is in `1..OFFSETS`.
pub(super) const OFFSETS: u64 = 1 << 39;

/// A record a take moved: the id, the value it moved from and the one it moved to.
pub(crate) type MovedRecord = (DeviceId, u64, u64);

/// A take checked, and its records moved, before its SQLite transaction.
pub(super) struct TakePlan {
    id: DeviceId,
    /// By `dev`: the id and the write number after which its transactions move.
    sources: BTreeMap<i64, (DeviceId, u64)>,
    /// The ids whose record this take moved, each with the value it moved from and the one it
    /// moved to.
    pub moved: Vec<(DeviceId, u64, u64)>,
}

impl Database {
    /// Checks a take of `id` with the transactions of `from` (see [`Database::take_id_in`])
    /// and moves the record of each id it moves from [`JUMP`] + `offset` past what the file
    /// holds of it, so that another copy that still holds the id is found when it opens or at its next write
    /// or claim (`spec/storage.md` section 15.1). The ids and their values are kept in the file
    /// first, in a SQLite transaction of their own, so that a take that does not reach the
    /// file can put the records back, now or when the database next opens. An id with nothing
    /// above its write number in `from` moves nothing and is left out. An id whose record
    /// another copy moved first stays: that copy sends or moves its transactions, and what
    /// new writes saw of it is capped. `None` when `id` is already the device's and nothing
    /// moves.
    pub(super) fn prepare_take(
        &mut self,
        id: DeviceId,
        from: &[(DeviceId, u64)],
        offset: u64,
    ) -> Result<Option<TakePlan>> {
        if id == self.device && from.is_empty() {
            return Ok(None);
        }
        let known: Option<i64> = self
            .conn
            .query_row(
                "SELECT dev FROM cairn_devices WHERE id = ?1",
                [id.to_vec()],
                |r| r.get(0),
            )
            .optional()?;
        if known.is_some() {
            return err(
                ErrorKind::InvalidValue,
                "the log already knows this device id: its write numbers may have been used",
            );
        }
        let mut sources = BTreeMap::new();
        for &(old, after) in from {
            let dev: Option<(i64, i64, i64)> = self
                .conn
                .query_row(
                    "SELECT dev, own, held FROM cairn_devices WHERE id = ?1 AND local = 0",
                    [old.to_vec()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let after_i64 = write_number_to_i64(after).unwrap_or(i64::MAX);
            match dev {
                Some((dev, 1, held)) => {
                    // What it sealed stays: the others may hold it.
                    let sealed: Option<i64> = self.conn.query_row(
                        "SELECT max(last) FROM cairn_batches WHERE dev = ?1",
                        [dev],
                        |r| r.get(0),
                    )?;
                    if sealed.is_some_and(|last| last > after_i64) {
                        return err(
                            ErrorKind::InvalidValue,
                            "transactions of a batch this device sealed do not move",
                        );
                    }
                    // Nothing above `after`: nothing moves, and the record stays.
                    if held > after_i64 {
                        sources.insert(dev, (old, after));
                    }
                }
                _ => {
                    return err(
                        ErrorKind::InvalidValue,
                        "only this device's own ids move their transactions",
                    );
                }
            }
        }
        let mut versions = Vec::new();
        for (&dev, &(old, _)) in &sources {
            let version = self.version_of(dev)?;
            // Records hold numbers up to i64::MAX on every platform.
            if version > i64::MAX.unsigned_abs() - JUMP - OFFSETS {
                return err(
                    ErrorKind::InvalidValue,
                    "an id's write number is too high for its transactions to move",
                );
            }
            versions.push((dev, old, version, version + JUMP + offset));
        }
        if !versions.is_empty() {
            if !(1..OFFSETS).contains(&offset) {
                return err(ErrorKind::InvalidValue, "a take's offset is not in 1..2^39");
            }
            let tx = SqlTransaction::begin(&self.conn)?;
            let marked: Vec<_> = versions.iter().map(|&(_, old, v, t)| (old, v, t)).collect();
            self.keep_take_mark(id, &marked)?;
            tx.commit()?;
        }
        let mut moved = Vec::new();
        let mut lost = Vec::new();
        let step = self.move_records(id, versions, &mut moved, &mut lost);
        if let Err(error) = step {
            // Records already moved go back now, or at the next write, claim or opening.
            if !matches!(self.back_out_take(&moved), Ok(true)) {
                self.take_unsettled = true;
            }
            return Err(error);
        }
        for dev in &lost {
            sources.remove(dev);
        }
        if !lost.is_empty() {
            self.log(LogLevel::Warn, "copied", |_| {
                "another copy of the database uses an id this device moves from: its \
                 transactions stay under it"
                    .to_owned()
            });
        }
        Ok(Some(TakePlan { id, sources, moved }))
    }

    /// For a start from a snapshot that moves the transactions of `sources` (each `dev` and
    /// id) under the new id `new` (`spec/storage.md` section 5.9): marks the take of `new` and
    /// moves the record of each id [`JUMP`] + `offset` past what the file holds of it, as
    /// [`Database::prepare_take`] does, so that another copy that holds the same transactions
    /// under the id never makes them again or seals them. Returns the records moved (id, from,
    /// to) and the `dev` of each id another copy moved first: that id is left and capped, and
    /// its transactions stay as they are.
    pub(crate) fn move_records_for_restart(
        &mut self,
        new: DeviceId,
        sources: &[(i64, DeviceId)],
        offset: u64,
    ) -> Result<(Vec<MovedRecord>, Vec<i64>)> {
        if !(1..OFFSETS).contains(&offset) {
            return err(ErrorKind::InvalidValue, "a take's offset is not in 1..2^39");
        }
        let mut versions = Vec::new();
        for &(dev, old) in sources {
            let version = self.version_of(dev)?;
            if version > i64::MAX.unsigned_abs() - JUMP - OFFSETS {
                return err(
                    ErrorKind::InvalidValue,
                    "an id's write number is too high for its transactions to move",
                );
            }
            versions.push((dev, old, version, version + JUMP + offset));
        }
        let tx = SqlTransaction::begin(&self.conn)?;
        let marked: Vec<_> = versions.iter().map(|&(_, old, v, t)| (old, v, t)).collect();
        self.keep_take_mark(new, &marked)?;
        tx.commit()?;
        let mut moved = Vec::new();
        let mut lost = Vec::new();
        if let Err(error) = self.move_records(new, versions, &mut moved, &mut lost) {
            if !matches!(self.back_out_take(&moved), Ok(true)) {
                self.take_unsettled = true;
            }
            return Err(error);
        }
        Ok((moved, lost))
    }

    /// Clears the mark of a take, inside the caller's SQLite transaction: the take reached the
    /// file.
    pub(crate) fn clear_take_mark(&self) -> Result<()> {
        self.conn
            .execute("DELETE FROM cairn_meta WHERE name = ?1", [TAKING])?;
        Ok(())
    }

    /// Moves each record of `versions` (`dev`, id, value, target) to its target, into `moved`;
    /// the `dev` of each another copy moved first goes into `lost`, and once all are tried the
    /// mark is written again without them, and they are capped, in a SQLite transaction of
    /// their own, before anything else.
    fn move_records(
        &self,
        new: DeviceId,
        versions: Vec<(i64, DeviceId, u64, u64)>,
        moved: &mut Vec<(DeviceId, u64, u64)>,
        lost: &mut Vec<i64>,
    ) -> Result<()> {
        for (dev, old, version, target) in versions {
            if self
                .platform
                .compare_and_set_write_number(&old, version, target)?
            {
                moved.push((old, version, target));
            } else {
                lost.push(dev);
            }
        }
        if !lost.is_empty() {
            let tx = SqlTransaction::begin(&self.conn)?;
            self.keep_take_mark(new, moved)?;
            for dev in lost.iter() {
                self.cap_saw_of(*dev)?;
            }
            tx.commit()?;
        }
        Ok(())
    }

    /// Adds the plan's id as this device's id and moves under it, in order, the transactions of
    /// each own id it moves from above its write number there, inside the caller's SQLite
    /// transaction, and clears the mark of [`Database::prepare_take`]. Returns what the
    /// database switches to once it commits.
    pub(super) fn take_id_in(&self, plan: &TakePlan) -> Result<Taken> {
        let id = plan.id;
        self.conn.execute(
            "INSERT INTO cairn_devices (id, held, own) VALUES (?1, 0, 1)",
            [id.to_vec()],
        )?;
        let dev = self.conn.last_insert_rowid();
        set_meta(&self.conn, "device", dev)?;
        let held = self.move_unsent(dev, &plan.sources)?;
        self.conn
            .execute("DELETE FROM cairn_meta WHERE name = ?1", [TAKING])?;
        self.platform.store_write_number(&id, held)?;
        Ok(Taken {
            device: id,
            dev,
            held,
        })
    }

    /// Keeps `marked` (each id with the value its record moves from and the one it moves to)
    /// as the mark of a take of `new` under way, inside the caller's SQLite transaction; none,
    /// no mark.
    fn keep_take_mark(&self, new: DeviceId, marked: &[(DeviceId, u64, u64)]) -> Result<()> {
        if marked.is_empty() {
            self.conn
                .execute("DELETE FROM cairn_meta WHERE name = ?1", [TAKING])?;
            return Ok(());
        }
        let mut mark = Vec::with_capacity(16 + marked.len() * 32);
        mark.extend_from_slice(&new);
        for &(id, version, target) in marked {
            mark.extend_from_slice(&id);
            mark.extend_from_slice(&version.to_be_bytes());
            mark.extend_from_slice(&target.to_be_bytes());
        }
        set_meta(&self.conn, TAKING, mark)
    }

    /// Puts back the records a take moved (`moved`, each from exactly its target to the value
    /// it moved from) when the take did not reach the file, and clears its mark. No copy's
    /// write or claim reaches the target, no other take draws it, and none moves the record
    /// from there while this file holds the id where it was. Returns whether every record went
    /// back; when one did not, the mark stays for the next opening.
    pub(crate) fn back_out_take(&self, moved: &[(DeviceId, u64, u64)]) -> Result<bool> {
        let mut back = true;
        for &(id, version, target) in moved {
            back &= self
                .platform
                .compare_and_set_write_number(&id, target, version)?;
        }
        if back {
            self.conn
                .execute("DELETE FROM cairn_meta WHERE name = ?1", [TAKING])?;
        }
        Ok(back)
    }

    /// Before a write or a claim: puts back the records a failed take could not put back
    /// (`take_unsettled`), so that the current id is not left only because of the take.
    ///
    /// # Errors
    ///
    /// `storage` while they still cannot go back: reopen the database.
    pub(crate) fn settle_take(&mut self) -> Result<()> {
        if !self.take_unsettled {
            return Ok(());
        }
        self.finish_pending_take().map_err(|error| {
            Error::new(
                error.kind(),
                format!(
                    "a take of a device id did not settle; reopen the database: {}",
                    error.message()
                ),
            )
        })?;
        self.take_unsettled = false;
        Ok(())
    }

    /// Finishes a take the file marks as under way (`spec/storage.md` section 15.1): it did not
    /// reach this file, since the mark goes in the take's own transaction. When the take's new
    /// id has a record, the take reached another file, of which this one is a copy made while
    /// it ran: each id whose record holds this take's target is that file's to move, so it is
    /// left and capped, and nothing goes back. Otherwise each record that holds exactly this
    /// take's target, while this file still holds its id at the value the take found, goes
    /// back; any other value means this take's compare-and-set never landed or lost, and the
    /// record stays for the copy check. Then the mark goes.
    pub(super) fn finish_pending_take(&self) -> Result<()> {
        let Some(rusqlite::types::Value::Blob(mark)) = super::meta::meta(&self.conn, TAKING)?
        else {
            return Ok(());
        };
        let bad = || {
            Error::new(
                ErrorKind::Storage,
                "`syncTaking` is not an id and a list of ids and write numbers",
            )
        };
        let Some((new, entries)) = mark.split_first_chunk::<16>() else {
            return Err(bad());
        };
        let (entries, rest) = entries.as_chunks::<32>();
        if !rest.is_empty() {
            return Err(bad());
        }
        let taken_elsewhere = self.platform.load_write_number(new)?.is_some();
        let tx = SqlTransaction::begin(&self.conn)?;
        for entry in entries {
            let (id, numbers) = entry.split_at(16);
            let (version, target) = numbers.split_at(8);
            let number = |bytes: &[u8]| bytes.try_into().map(u64::from_be_bytes).map_err(|_| bad());
            let (version, target) = (number(version)?, number(target)?);
            let id: DeviceId = id.try_into().map_err(|_| bad())?;
            let dev: Option<i64> = self
                .conn
                .query_row(
                    "SELECT dev FROM cairn_devices WHERE id = ?1",
                    [id.to_vec()],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(dev) = dev else { continue };
            if self.platform.load_write_number(&id)? != Some(target) {
                continue;
            }
            if taken_elsewhere {
                self.cap_saw_of(dev)?;
            } else if self.version_of(dev)? == version {
                self.platform
                    .compare_and_set_write_number(&id, target, version)?;
            }
        }
        self.conn
            .execute("DELETE FROM cairn_meta WHERE name = ?1", [TAKING])?;
        tx.commit()?;
        Ok(())
    }

    /// Moves the transactions of `sources` (by `dev`: the id and the write number after which
    /// they move) under `dev`, numbered from 1 in the log's order. Each moved transaction's
    /// `saw` names its old id where it saw writes that stay, and no moved write, since those
    /// are now earlier writes of its own id. Returns the last write number used.
    fn move_unsent(&self, dev: i64, sources: &BTreeMap<i64, (DeviceId, u64)>) -> Result<u64> {
        let mut moving = Vec::new();
        {
            let mut statement = self.conn.prepare(
                "SELECT txn, dev, first, last, saw FROM cairn_transactions
                 WHERE dev = ?1 AND first > ?2 ORDER BY txn",
            )?;
            for (&old, &(_, after)) in sources {
                let rows = statement.query_map(params![old, write_number_to_i64(after)?], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, Vec<u8>>(4)?,
                    ))
                })?;
                for row in rows {
                    moving.push(row?);
                }
            }
        }
        moving.sort_unstable_by_key(|row| row.0);
        let stays: BTreeMap<DeviceId, u64> = sources.values().copied().collect();
        let mut next = 0;
        let mut records: BTreeSet<(CollectionId, String)> = BTreeSet::new();
        for (txn, old, first, last, saw) in &moving {
            let count = to_u64(last - first)? + 1;
            let new_first = next + 1;
            next += count;
            let old_id = sources[old].0;
            let saw = moved_saw(&saw_of(saw)?, old_id, to_u64(*first)? - 1, &stays);
            for table in WRITE_TABLES {
                self.conn.execute(
                    &format!(
                        "UPDATE {table} SET dev = ?1, number = number - ?2 + ?3
                         WHERE dev = ?4 AND number BETWEEN ?2 AND ?5"
                    ),
                    params![dev, first, write_number_to_i64(new_first)?, old, last],
                )?;
            }
            self.conn.execute(
                "UPDATE cairn_transactions SET dev = ?1, first = ?2, last = ?3, saw = ?4
                 WHERE txn = ?5",
                params![
                    dev,
                    write_number_to_i64(new_first)?,
                    write_number_to_i64(next)?,
                    saw,
                    txn
                ],
            )?;
            let mut touched = self
                .conn
                .prepare_cached(of_transaction!("SELECT DISTINCT collection, key"))?;
            for record in touched.query_map([txn], |r| Ok((r.get(0)?, r.get(1)?)))? {
                records.insert(record?);
            }
        }
        for (&old, &(_, after)) in sources {
            self.conn.execute(
                "UPDATE cairn_devices SET held = min(held, ?1) WHERE dev = ?2",
                params![write_number_to_i64(after)?, old],
            )?;
        }
        self.conn.execute(
            "UPDATE cairn_devices SET held = ?1 WHERE dev = ?2",
            params![write_number_to_i64(next)?, dev],
        )?;
        for (txn, ..) in &moving {
            let digest = Sha256::digest(encode_transaction(&self.conn, *txn)?);
            self.conn.execute(
                "UPDATE cairn_transactions SET digest = ?1 WHERE txn = ?2",
                params![digest.to_vec(), txn],
            )?;
        }
        // Conflicts, delete conflicts and counter totals name writes by device: computed again.
        derived::recompute(self, records)?;
        Ok(next)
    }
}

/// The `saw` of a transaction that moves, from its old one: for each id that moves from a
/// write number on (`stays`), it names at most the writes that stay, as the transaction of
/// the old id under it saw them all (`own_before`, its writes before its first).
fn moved_saw(
    saw: &BTreeMap<DeviceId, u64>,
    old: DeviceId,
    own_before: u64,
    stays: &BTreeMap<DeviceId, u64>,
) -> Vec<u8> {
    let mut out = saw.clone();
    out.insert(old, own_before);
    for (id, &kept) in stays {
        if let Some(seen) = out.get_mut(id) {
            *seen = (*seen).min(kept);
        }
    }
    out.retain(|_, n| *n > 0);
    let mut e = Encoder::new();
    e.map(out.len());
    for (id, n) in out {
        e.bytes(&id);
        e.unsigned(n);
    }
    e.into_bytes()
}

/// A stored `saw`: a CBOR map of device ids to write numbers.
fn saw_of(bytes: &[u8]) -> Result<BTreeMap<DeviceId, u64>> {
    let bad = || Error::new(ErrorKind::Storage, "a transaction's `saw` is not a map");
    let Ok(Item::Map(pairs)) = cbor::decode(bytes) else {
        return Err(bad());
    };
    let mut out = BTreeMap::new();
    for (key, value) in pairs {
        let (Item::Bytes(id), Item::Unsigned(n)) = (key, value) else {
            return Err(bad());
        };
        out.insert(DeviceId::try_from(id.as_slice()).map_err(|_| bad())?, n);
    }
    Ok(out)
}
