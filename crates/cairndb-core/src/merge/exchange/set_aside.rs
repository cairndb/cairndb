//! Quarantine and take-back for sync (`spec/storage.md` section 5.7): the transactions a
//! removed device's cut-off excludes (reason `removed`) are set aside with those that depend
//! on them, and taken back in, as received transactions, once nothing excludes them.
//!
//! The core keeps the cut-offs sync last gave (`cutoffs` in `cairn_meta`, section 4.1). After
//! each change it works out again, from the log and the quarantine together, which transactions
//! they exclude. So the result does not depend on the order the changes came in, and a change
//! given again changes nothing.
//!
//! A transaction of this device's own that no batch ever held is on no other device, so no rule
//! is needed for it: when the device takes the id of new keys, those set aside go with it
//! (`take_unsent_back`, `move_set_aside`).

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, params};

use super::Entry;
use super::apply::{Partly, Source, TouchedRecords};
#[cfg(feature = "sync")]
use super::entry::{Received, encode_as};
use super::entry::{count_log_move, decode};
use crate::database::{Database, Durability, set_meta};
use crate::encoding::cbor::{self, Encoder, Item};
use crate::error::{Error, ErrorKind, Result, err};
#[cfg(feature = "sync")]
use crate::merge::clock::WallCache;
use crate::merge::quarantine::{self, Moved};
use crate::platform::DeviceId;
use crate::storage::derived;

/// What a cut-off did.
///
/// **Unstable**, as [`Database::apply`] is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SetAsideReport {
    /// Transactions moved out of the log into quarantine.
    pub quarantined: usize,
    /// Quarantined transactions taken back into the log.
    pub taken_back: usize,
    /// Quarantined transactions that nothing excludes any more but that failed a check of
    /// `spec/storage.md` section 5.5 when taken back: they stay quarantined, under the check's
    /// reason when it is `schemaMismatch` or `invalidValue`.
    pub refused: usize,
    /// Whether this device took a new device id: one of the quarantined transactions was its
    /// own, or a cut-off names its id (it was removed, and its writes from now on would be
    /// above the cut-off). The new id is random, as after a copy (`spec/storage.md` section
    /// 4.5). The id is owned by no keys: the sync host makes new keys and moves the core to the
    /// id derived from them ([`Database::take_device_id`](crate::Database::take_device_id),
    /// `spec/sync.md` section 7.9).
    pub own: bool,
    /// Transactions [`Database::quarantine_received`] was given that do not decode: left out.
    pub unreadable: usize,
}

/// A transaction a take moved: from the id `from`, where its first write was `first`, to the id
/// `to`, where its last write is `last`.
#[cfg(feature = "sync")]
pub(crate) struct MovedWrites {
    pub(crate) from: DeviceId,
    pub(crate) first: u64,
    pub(crate) to: DeviceId,
    pub(crate) last: u64,
    /// Its `saw` after the move.
    pub(crate) saw: BTreeMap<DeviceId, u64>,
}

/// The cut-offs sync gave last.
#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Rules {
    /// For each device id with a cut-off, the last write number it accepts.
    pub(super) cutoffs: BTreeMap<DeviceId, u64>,
}

/// One transaction, in the log or quarantined.
struct Txn {
    device: DeviceId,
    first: i64,
    last: i64,
    saw: BTreeMap<DeviceId, i64>,
    place: Place,
}

/// Where a transaction is.
enum Place {
    /// In the log, under this local number.
    Log { txn: i64, dev: i64 },
    /// Quarantined, for this reason. Its body is read again only to take it back.
    Quarantined { dev: i64, reason: String },
}

/// The most bytes of quarantined bodies taken back in one part: the bodies are read and
/// decoded a part at a time, so memory stays bounded however much is quarantined.
const TAKE_BACK_BYTES: usize = 16 << 20;

/// The reasons that sync's changes never take a transaction back from (`spec/storage.md` section
/// 5.7): a schema move quarantined the transaction itself, or it stayed out when the person
/// started over.
pub(super) const LASTING_REASONS: [&str; 3] = ["schemaMismatch", "invalidValue", "startedOver"];

impl Database {
    /// Carries out a cut-off of another device's id (`spec/sync.md` section 6.6): quarantines,
    /// with reason `removed`, every transaction of `device` with a write above `last_write`, and
    /// those that depend on them; and takes back in, as received transactions, those quarantined
    /// for a cut-off or as dependent that nothing excludes any more. `None`: the id has no
    /// cut-off any more. Giving the same value again changes nothing.
    ///
    /// **Unstable**: for the sync host, until sync is built in. It may change or go in any
    /// version, without notice.
    ///
    /// # Errors
    ///
    /// `invalidValue` if the database was opened with [`Durability::Normal`], as for
    /// [`Database::apply`]. `storage` or `storageFull` if SQLite or the platform fails.
    pub fn cutoff(&mut self, device: DeviceId, last_write: Option<u64>) -> Result<SetAsideReport> {
        self.change_rules(|rules| match last_write {
            Some(last) => {
                rules.cutoffs.insert(device, last);
            }
            None => {
                rules.cutoffs.remove(&device);
            }
        })
    }

    /// The device ids with a cut-off, as [`Database::cutoff`] gave them, and those with
    /// transactions quarantined for one or as dependent.
    ///
    /// **Unstable**, as [`Database::cutoff`] is.
    ///
    /// # Errors
    ///
    /// `storage` when SQLite fails.
    #[cfg(feature = "sync")]
    pub fn excluded_ids(&self) -> Result<BTreeSet<DeviceId>> {
        let rules = Rules::read(&self.conn)?;
        let set_aside = self.set_aside_from()?;
        Ok(rules
            .cutoffs
            .into_keys()
            .chain(set_aside.into_keys())
            .collect())
    }

    /// Keeps transactions sync set aside before handing them to the core (`spec/storage.md`
    /// section 5.7): received ones a cut-off excludes (reason `removed`). They go to
    /// `cairn_quarantine` as they are, and [`Database::cutoff`] takes them back in once nothing
    /// excludes them. One the log holds already is left out, and so is one that does not decode,
    /// counted in [`SetAsideReport::unreadable`]. One that uses write ids the log holds for
    /// other transactions (checked by digest, as [`Database::apply`] checks them), or that a
    /// different quarantined transaction of its device uses (the same first write, or ranges
    /// that overlap), is counted in [`SetAsideReport::refused`], and its device marked as one
    /// that reused write ids; so is one under this device's own id or its local id, but for
    /// the mark, and one not kept yet of a device already marked. Returns how many were kept, in
    /// [`SetAsideReport::quarantined`].
    ///
    /// **Unstable**, as [`Database::cutoff`] is.
    ///
    /// # Errors
    ///
    /// As [`Database::cutoff`].
    #[cfg(feature = "sync")]
    pub fn quarantine_received(&mut self, entries: &[Entry]) -> Result<SetAsideReport> {
        if self.durability == Durability::Normal {
            return err(
                ErrorKind::InvalidValue,
                "a database opened with durability normal cannot take in other devices' \
                 transactions: open it with durability full",
            );
        }
        self.in_received_transaction(Partly::Undone, |db, _| {
            let mut report = SetAsideReport::default();
            for entry in entries {
                let Ok(received) = decode(entry.as_bytes()) else {
                    report.unreadable += 1;
                    continue;
                };
                if received.device == db.local.id {
                    // The local id never leaves this device (`spec/storage.md` section 4.7):
                    // refused, as `apply` refuses it, and no device row is made for it.
                    report.refused += 1;
                    continue;
                }
                db.conn.execute(
                    "INSERT OR IGNORE INTO cairn_devices (id, held) VALUES (?1, 0)",
                    [received.device.as_slice()],
                )?;
                let (dev, held, marked): (i64, i64, bool) = db.conn.query_row(
                    "SELECT dev, held, refused FROM cairn_devices WHERE id = ?1",
                    [received.device.as_slice()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
                if received.first <= held {
                    // As `apply`: the same transaction the log holds is left out; any other
                    // reuses write ids the log holds (`spec/storage.md` section 5.5). Kept, it
                    // would stop the move out of the log of the one it overlaps when a cut-off
                    // excludes it.
                    let same = db
                        .conn
                        .query_row(
                            "SELECT last, digest FROM cairn_transactions
                             WHERE dev = ?1 AND first = ?2",
                            params![dev, received.first],
                            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)),
                        )
                        .optional()?
                        .is_some_and(|(last, digest)| {
                            last == received.last && digest == received.digest.as_slice()
                        });
                    if same {
                        continue;
                    }
                    // This device's own row is never marked: its writes are its own log.
                    if dev != db.device_row {
                        db.conn.execute(
                            "UPDATE cairn_devices SET refused = 1 WHERE dev = ?1",
                            [dev],
                        )?;
                    }
                    report.refused += 1;
                    continue;
                }
                if received.device == db.device {
                    // Only a copy of this database can have made it (`spec/storage.md` section
                    // 5.5): refused, and this device's own row is never marked.
                    report.refused += 1;
                    continue;
                }
                let kept: Option<Vec<u8>> = db
                    .conn
                    .query_row(
                        "SELECT body FROM cairn_quarantine WHERE dev = ?1 AND first = ?2",
                        params![dev, received.first],
                        |r| r.get(0),
                    )
                    .optional()?;
                if marked && kept.is_none() {
                    // As `apply`: nothing more of a device that reused write ids. What is kept
                    // of it came before, and may come back.
                    report.refused += 1;
                    continue;
                }
                let reused = match &kept {
                    Some(body) => body.as_slice() != entry.as_bytes(),
                    None => overlaps_quarantined(&db.conn, dev, received.first, received.last)?,
                };
                match kept {
                    Some(_) if !reused => {}
                    _ if reused => {
                        // Write ids reused, as `apply` finds them.
                        db.conn.execute(
                            "UPDATE cairn_devices SET refused = 1 WHERE dev = ?1",
                            [dev],
                        )?;
                        report.refused += 1;
                    }
                    _ => {
                        db.conn.execute(
                            "INSERT INTO cairn_quarantine (dev, first, reason, version, body)
                             VALUES (?1, ?2, 'removed', ?3, ?4)",
                            params![dev, received.first, db.version, entry.as_bytes()],
                        )?;
                        report.quarantined += 1;
                    }
                }
            }
            Ok(report)
        })
    }

    /// Changes the kept rules, quarantines what they now exclude and takes back what they no
    /// longer exclude, all in one SQLite transaction.
    fn change_rules(&mut self, change: impl FnOnce(&mut Rules)) -> Result<SetAsideReport> {
        if self.durability == Durability::Normal {
            return err(
                ErrorKind::InvalidValue,
                "a database opened with durability normal cannot take in other devices' \
                 transactions: open it with durability full",
            );
        }
        let mut new_device = None;
        let report = self.in_received_transaction(Partly::Undone, |db, touched| {
            let mut rules = Rules::read(&db.conn)?;
            change(&mut rules);
            rules.write(&db.conn)?;
            db.settle(&rules, touched, &mut new_device)
        });
        if let (Ok(_), Some((device, dev))) = (&report, new_device) {
            self.device = device;
            self.device_row = dev;
            self.held = 0;
        }
        if let Ok(report) = &report {
            self.log_set_aside(report);
        }
        let touched = std::mem::take(&mut self.live.pending);
        self.notify_live(&touched);
        report
    }

    /// Takes back every transaction sync's rules set aside, but those above the cut-offs of the
    /// ids `leave_out` and what depends on them, inside the caller's SQLite transaction, and
    /// computes the records. Keeps only the cut-offs of `leave_out`, each raised to the last write
    /// given with the id if that is higher, so nothing in the log goes out of it.
    pub(crate) fn take_all_back(
        &mut self,
        leave_out: &[(DeviceId, u64)],
        touched: &mut Vec<TouchedRecords>,
    ) -> Result<()> {
        let mut rules = Rules::read(&self.conn)?;
        let least: BTreeMap<DeviceId, u64> = leave_out.iter().copied().collect();
        rules.cutoffs.retain(|id, _| least.contains_key(id));
        for (id, last) in &mut rules.cutoffs {
            *last = (*last).max(least[id]);
        }
        rules.write(&self.conn)?;
        self.settle(&rules, touched, &mut None)?;
        self.compute_received()
    }

    /// Runs `work` in one SQLite transaction and then undoes it: nothing is ever committed.
    pub(crate) fn undone<T>(
        &mut self,
        work: impl FnOnce(&mut Self, &mut Vec<TouchedRecords>) -> Result<T>,
    ) -> Result<T> {
        let mut done = None;
        let undone: Result<()> = self.in_received_transaction(Partly::Undone, |db, touched| {
            done = Some(work(db, touched)?);
            // An error is what undoes the transaction.
            err(ErrorKind::Storage, "work done to be undone")
        });
        match (done, undone) {
            (Some(done), _) => Ok(done),
            (None, undone) => Err(undone
                .err()
                .unwrap_or_else(|| Error::new(ErrorKind::Storage, "the work was not done"))),
        }
    }

    fn log_set_aside(&self, report: &SetAsideReport) {
        use crate::log::LogLevel;
        if report.quarantined > 0 {
            self.log(LogLevel::Warn, "quarantined", |_| {
                format!(
                    "set aside {} transactions that a cut-off excludes",
                    report.quarantined
                )
            });
        }
        if report.taken_back > 0 {
            self.log(LogLevel::Info, "takenBack", |_| {
                format!("took back {} quarantined transactions", report.taken_back)
            });
        }
        if report.refused > 0 {
            self.log(LogLevel::Warn, "refused", |_| {
                format!(
                    "{} quarantined transactions failed a check when taken back and stay quarantined",
                    report.refused
                )
            });
        }
    }

    /// When this device takes the id of new keys, takes back into the log the transactions of
    /// `sources` it never sent (by `dev`: the id and its last write that stays) that sync's
    /// rules set aside, as they are, inside the take's SQLite transaction. The take then moves
    /// them with the others (`spec/storage.md` section 15.1, "Taking a device id"). Left under
    /// an id no key seals for, they would show on no device or, taken back later, on this one
    /// only, and hold back every device that got a write that saw them.
    ///
    /// One that depends on a transaction that stays set aside stays with it, and so does one a
    /// schema move set aside.
    #[cfg(feature = "sync")]
    pub(crate) fn take_unsent_back(
        &mut self,
        sources: &BTreeMap<i64, (DeviceId, u64)>,
        touched: &mut Vec<TouchedRecords>,
    ) -> Result<()> {
        for (dev, received) in self.unsent_set_aside(sources)? {
            self.conn.execute(
                "DELETE FROM cairn_quarantine WHERE dev = ?1 AND first = ?2",
                params![dev, received.first],
            )?;
            touched.push(self.take_in(&received)?);
        }
        Ok(())
    }

    /// The last write of the device row `dev` that the quarantine holds; 0 without one.
    #[cfg(feature = "sync")]
    pub(crate) fn last_set_aside(&self, dev: i64) -> Result<u64> {
        let body: Option<Vec<u8>> = self
            .conn
            .prepare_cached(
                "SELECT body FROM cairn_quarantine WHERE dev = ?1 ORDER BY first DESC LIMIT 1",
            )?
            .query_row([dev], |r| r.get(0))
            .optional()?;
        let last = body.map(|body| decode(&body)).transpose()?;
        Ok(last.map_or(0, |last| u64::try_from(last.last).unwrap_or(0)))
    }

    /// Whether the quarantine holds transactions of the device row `dev` above its write `after`
    /// that go with a take ([`Database::move_set_aside`]). One a schema move set aside keeps
    /// those of its id where they are.
    #[cfg(feature = "sync")]
    pub(crate) fn has_unsent_set_aside(&self, dev: i64, after: i64) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT count(*) > 0 AND
                   count(*) FILTER (WHERE reason IN ('schemaMismatch', 'invalidValue')) = 0
                 FROM cairn_quarantine WHERE dev = ?1 AND first > ?2",
            )?
            .query_row([dev, after], |r| r.get(0))?)
    }

    /// Moves the transactions this device never sent that stay set aside when it takes a
    /// new id: those of each id of `sources` (by `dev`: the id and its last write that stays),
    /// each id's to an id of their own, numbered from 1, inside the take's SQLite transaction.
    /// Under the old id their write numbers would come after ones that `moved`, and a
    /// removal of the earlier keys would exclude them for good. Under an id that no keys own and
    /// no rule names they come back once nothing they saw is excluded, and go with the next
    /// keys. Their clock readings stay, and their `saw` follows the moves: `stays` has, for
    /// each id, the last write it may name.
    #[cfg(feature = "sync")]
    pub(crate) fn move_set_aside(
        &self,
        sources: &BTreeMap<i64, (DeviceId, u64)>,
        stays: &BTreeMap<DeviceId, u64>,
        mut moved: Vec<MovedWrites>,
    ) -> Result<()> {
        let mut rows = Vec::new();
        for (&dev, &(_, after)) in sources {
            if !self.has_unsent_set_aside(dev, number(after))? {
                continue;
            }
            let mut own: DeviceId = [0; 16];
            self.platform.fill_random(&mut own)?;
            self.conn.execute(
                "INSERT INTO cairn_devices (id, held, own) VALUES (?1, 0, 1)",
                [own.as_slice()],
            )?;
            let own_dev = self.conn.last_insert_rowid();
            let bodies = self
                .conn
                .prepare_cached(
                    "SELECT body FROM cairn_quarantine WHERE dev = ?1 AND first > ?2
                     ORDER BY first",
                )?
                .query_map(params![dev, number(after)], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<Vec<u8>>>>()?;
            let mut next = 0;
            for body in bodies {
                let received = decode(&body)?;
                let to = next + 1;
                next += u64::try_from(received.last - received.first).unwrap_or(0) + 1;
                rows.push((dev, own_dev, own, to, received));
            }
            self.platform.store_write_number(&own, next)?;
        }
        // Each after those it saw, whose `saw` it takes over.
        rows.sort_by_key(|(.., received)| made_at(received));
        for (dev, own_dev, own, to, received) in rows {
            let first = u64::try_from(received.first).unwrap_or(0);
            let mut before: BTreeMap<DeviceId, u64> = received
                .saw
                .iter()
                .map(|&(id, n)| (id, u64::try_from(n).unwrap_or(0)))
                .collect();
            before.insert(received.device, first - 1);
            let mut saw = before.clone();
            for m in &moved {
                if m.to == own || before.get(&m.from).is_some_and(|&n| m.first <= n) {
                    raise(&mut saw, &m.saw);
                    raise(&mut saw, &BTreeMap::from([(m.to, m.last)]));
                }
            }
            cap(&mut saw, stays);
            saw.remove(&own);
            let body = encode_as(&received, &own, to, &saw);
            self.conn.execute(
                "UPDATE cairn_quarantine SET dev = ?1, first = ?2, body = ?3
                 WHERE dev = ?4 AND first = ?5",
                params![own_dev, number(to), body, dev, received.first],
            )?;
            moved.push(MovedWrites {
                from: received.device,
                first,
                to: own,
                last: to + u64::try_from(received.last - received.first).unwrap_or(0),
                saw,
            });
        }
        Ok(())
    }

    /// The own ids under which this device sealed writes that sync's rules set aside, or that
    /// have a cut-off (those of its earlier keys), each with the last write before those. Not
    /// those above the write number that `sources` gives (by `dev`): they were never sealed.
    #[cfg(feature = "sync")]
    pub(crate) fn own_not_set_aside(
        &self,
        sources: &BTreeMap<i64, (DeviceId, u64)>,
    ) -> Result<BTreeMap<DeviceId, u64>> {
        let cutoffs = Rules::read(&self.conn)?.cutoffs;
        let mut last = BTreeMap::new();
        let mut statement = self.conn.prepare_cached(
            "SELECT d.dev, d.id, (SELECT min(q.first) FROM cairn_quarantine q WHERE q.dev = d.dev
                                  AND q.reason NOT IN ('schemaMismatch', 'invalidValue'))
             FROM cairn_devices d WHERE d.own = 1",
        )?;
        let rows = statement.query_map([], |r| {
            let first: Option<i64> = r.get(2)?;
            Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?, first))
        })?;
        for row in rows {
            let (dev, id, first) = row?;
            let id = device_id(&id)?;
            let sealed = sources.get(&dev).map_or(u64::MAX, |&(_, after)| after);
            let before = first.map(|first| u64::try_from(first - 1).unwrap_or(0));
            let before = before.filter(|before| *before < sealed);
            if let Some(least) = before.into_iter().chain(cutoffs.get(&id).copied()).min() {
                last.insert(id, least);
            }
        }
        Ok(last)
    }

    /// The transactions [`Database::take_unsent_back`] takes back, each with its device row, in
    /// the order they were made.
    #[cfg(feature = "sync")]
    fn unsent_set_aside(
        &self,
        sources: &BTreeMap<i64, (DeviceId, u64)>,
    ) -> Result<Vec<(i64, Received)>> {
        let any: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM cairn_quarantine q JOIN cairn_devices d ON d.dev = q.dev
                            WHERE d.own = 1 AND d.local = 0)",
            [],
            |r| r.get(0),
        )?;
        if !any {
            return Ok(Vec::new());
        }
        let txns = self.all_transactions()?;
        let mut chosen = Vec::new();
        let mut walls = WallCache::default();
        for (index, txn) in txns.iter().enumerate() {
            let Place::Quarantined { dev, reason } = &txn.place else {
                continue;
            };
            if sources
                .get(dev)
                .is_none_or(|&(_, after)| txn.first <= number(after))
                || LASTING_REASONS.contains(&reason.as_str())
            {
                continue;
            }
            let body: Vec<u8> = self.conn.query_row(
                "SELECT body FROM cairn_quarantine WHERE dev = ?1 AND first = ?2",
                params![dev, txn.first],
                |r| r.get(0),
            )?;
            let received = decode(&body)?;
            if received.schema <= self.version
                && received.hash == self.chain.hash(received.schema)
                && self.check_values(&received, &mut walls).is_ok()
            {
                chosen.push((index, *dev, received));
            }
        }
        // What stays set aside, by the first write of each id, as in [`excluded`]; but a cut-off
        // of an id says nothing of its writes that no other device can hold. Nor do writes that
        // this device sealed and that stay set aside hold back what it made after them: that no
        // longer names them once it moved. What they depend on themselves it names too.
        let own = self.own_not_set_aside(sources)?;
        let is_sealed = |txn: &Txn, reason: &str| {
            let last = own.get(&txn.device);
            last.is_some_and(|&last| txn.first > number(last))
                && !LASTING_REASONS.contains(&reason)
                && !sources
                    .values()
                    .any(|&(id, after)| id == txn.device && txn.first > number(after))
        };
        let mut lowest: BTreeMap<DeviceId, i64> = Rules::read(&self.conn)?
            .cutoffs
            .iter()
            .filter(|(id, _)| {
                !own.contains_key(*id) && !sources.values().any(|(source, _)| source == *id)
            })
            .map(|(id, &last)| (*id, number(last).saturating_add(1)))
            .collect();
        let is_chosen: BTreeSet<usize> = chosen.iter().map(|(index, ..)| *index).collect();
        for (index, txn) in txns.iter().enumerate() {
            if let Place::Quarantined { reason, .. } = &txn.place
                && !is_chosen.contains(&index)
                && !is_sealed(txn, reason)
            {
                lower(&mut lowest, txn);
            }
        }
        loop {
            let before = chosen.len();
            chosen.retain(|(index, ..)| {
                let txn = &txns[*index];
                let stays = depends(txn, &lowest);
                if stays {
                    lower(&mut lowest, txn);
                }
                !stays
            });
            if chosen.len() == before {
                break;
            }
        }
        chosen.sort_by_key(|(.., received)| made_at(received));
        Ok(chosen
            .into_iter()
            .map(|(_, dev, received)| (dev, received))
            .collect())
    }

    /// Brings the log and the quarantine to what `rules` give.
    fn settle(
        &mut self,
        rules: &Rules,
        touched: &mut Vec<TouchedRecords>,
        new_device: &mut Option<(DeviceId, i64)>,
    ) -> Result<SetAsideReport> {
        let txns = self.all_transactions()?;
        let reasons = excluded(&txns, rules);
        let mut moved = Vec::new();
        let mut back = Vec::new();
        for (txn, reason) in txns.iter().zip(&reasons) {
            match (&txn.place, reason) {
                (&Place::Log { txn: local, dev }, Some(reason)) => moved.push(Moved {
                    txn: local,
                    dev,
                    first: txn.first,
                    reason,
                }),
                (
                    Place::Quarantined {
                        dev, reason: was, ..
                    },
                    Some(reason),
                ) if was.as_str() != *reason => {
                    self.conn.execute(
                        "UPDATE cairn_quarantine SET reason = ?1 WHERE dev = ?2 AND first = ?3",
                        params![reason, dev, txn.first],
                    )?;
                }
                (Place::Quarantined { dev, .. }, None) => back.push((*dev, txn)),
                _ => {}
            }
        }
        let mut report = SetAsideReport::default();
        if !moved.is_empty() {
            let outcome = quarantine::move_out(self, self.version, &moved)?;
            // The rows of the moved writes' translations go with them (section 5.7, step 4).
            for table in [
                "cairn_migrated",
                "cairn_migrated_changes",
                "cairn_migration_failures",
            ] {
                self.conn.execute(
                    &format!(
                        "DELETE FROM {table} WHERE NOT EXISTS (SELECT 1 FROM cairn_writes w
                         WHERE w.dev = {table}.dev AND w.number = {table}.number)"
                    ),
                    [],
                )?;
            }
            derived::recompute(self, outcome.touched.iter().cloned())?;
            report.quarantined = outcome.count;
            report.own = outcome.own;
            if outcome.own {
                // Other devices may hold the write numbers this device gave back: it never uses
                // them again (`spec/storage.md` section 5.7, step 3).
                *new_device = Some(self.new_device_row()?);
            }
            touched.push(outcome.touched);
        }
        if new_device.is_none() && rules.cutoffs.contains_key(&self.device) {
            // A cut-off names this device's own id: it was removed, so writes it makes under
            // that id from now on would be above the cut-off. It goes on under a new id at once.
            *new_device = Some(self.new_device_row()?);
            report.own = true;
        }
        self.take_back(causal_order(&back), touched, &mut report)?;
        if report.quarantined > 0 || report.taken_back > 0 {
            count_log_move(&self.conn)?;
        }
        Ok(report)
    }

    /// Takes back the quarantined transactions `back`, by device and first write number,
    /// in an order in which each comes after what it needs, reading their bodies a part of at
    /// most [`TAKE_BACK_BYTES`] at a time. So one pass takes back all it can; the loop goes
    /// through what is left again only while any goes in.
    fn take_back(
        &mut self,
        mut back: Vec<(i64, i64)>,
        touched: &mut Vec<TouchedRecords>,
        report: &mut SetAsideReport,
    ) -> Result<()> {
        loop {
            let mut left = Vec::new();
            let mut refused = Vec::new();
            let mut taken = 0;
            let mut rest = back.as_slice();
            while !rest.is_empty() {
                let mut part = Vec::new();
                let mut bytes = 0_usize;
                while let Some((&(dev, first), tail)) = rest.split_first() {
                    if !part.is_empty() && bytes >= TAKE_BACK_BYTES {
                        break;
                    }
                    let body: Vec<u8> = self.conn.query_row(
                        "SELECT body FROM cairn_quarantine WHERE dev = ?1 AND first = ?2",
                        params![dev, first],
                        |r| r.get(0),
                    )?;
                    bytes = bytes.saturating_add(body.len());
                    part.push(((dev, first), Entry::from_bytes(body)));
                    rest = tail;
                }
                let (ids, entries): (Vec<(i64, i64)>, Vec<Entry>) = part.into_iter().unzip();
                let applied = self.apply_in_transaction(&entries, Source::Quarantine, touched)?;
                drop(entries);
                let errors: BTreeMap<usize, &Error> =
                    applied.refused.iter().map(|(i, e)| (*i, e)).collect();
                for (index, (dev, first)) in ids.into_iter().enumerate() {
                    if let Some(error) = errors.get(&index) {
                        refused.push((dev, first, error.kind()));
                    } else if self.holds(dev, first)? {
                        self.conn.execute(
                            "DELETE FROM cairn_quarantine WHERE dev = ?1 AND first = ?2",
                            params![dev, first],
                        )?;
                        taken += 1;
                    } else {
                        left.push((dev, first));
                    }
                }
            }
            report.taken_back += taken;
            for (dev, first, kind) in refused {
                // A check the transaction now fails keeps it quarantined, under the check's
                // reason when a schema move would have given it that reason.
                let reason = match kind {
                    ErrorKind::SchemaMismatch => Some("schemaMismatch"),
                    ErrorKind::InvalidValue => Some("invalidValue"),
                    _ => None,
                };
                if let Some(reason) = reason {
                    self.conn.execute(
                        "UPDATE cairn_quarantine SET reason = ?1, version = ?2
                         WHERE dev = ?3 AND first = ?4",
                        params![reason, self.version, dev, first],
                    )?;
                }
                report.refused += 1;
            }
            if taken == 0 || left.is_empty() {
                // What is left waits for a transaction no part holds; it stays quarantined
                // until that one comes ([`Database::take_back_waiting`]).
                for (dev, first) in left {
                    self.conn.execute(
                        "UPDATE cairn_quarantine SET reason = 'waiting'
                         WHERE dev = ?1 AND first = ?2 AND reason != 'waiting'",
                        params![dev, first],
                    )?;
                }
                return Ok(());
            }
            back = left;
        }
    }

    /// Takes back the quarantined transactions that no rule excludes and that waited for one
    /// this device now holds. Whether any went in.
    pub(super) fn take_back_waiting(&mut self, touched: &mut Vec<TouchedRecords>) -> Result<bool> {
        let waiting = self
            .conn
            .prepare_cached(
                "SELECT dev, first FROM cairn_quarantine WHERE reason = 'waiting'
                 ORDER BY dev, first",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(i64, i64)>>>()?;
        if waiting.is_empty() {
            return Ok(false);
        }
        let mut report = SetAsideReport::default();
        self.take_back(waiting, touched, &mut report)?;
        if report.taken_back > 0 {
            count_log_move(&self.conn)?;
        }
        Ok(report.taken_back > 0)
    }

    /// Whether the log holds the transaction of `dev` from write `first`.
    fn holds(&self, dev: i64, first: i64) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM cairn_transactions WHERE dev = ?1 AND first = ?2",
                params![dev, first],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .is_some())
    }

    /// Every transaction of the log and of the quarantine, the log's in the order of their
    /// local numbers. Those of the local id are left out: they are never sent, and no cut-off
    /// names it.
    fn all_transactions(&self) -> Result<Vec<Txn>> {
        let mut out = Vec::new();
        let mut statement = self.conn.prepare(
            "SELECT t.txn, t.dev, d.id, t.first, t.last, t.saw FROM cairn_transactions t
             JOIN cairn_devices d ON d.dev = t.dev WHERE d.local = 0 ORDER BY t.txn",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            out.push(Txn {
                device: device_id(&row.get::<_, Vec<u8>>(2)?)?,
                first: row.get(3)?,
                last: row.get(4)?,
                saw: read_saw(&row.get::<_, Vec<u8>>(5)?)?,
                place: Place::Log {
                    txn: row.get(0)?,
                    dev: row.get(1)?,
                },
            });
        }
        drop(rows);
        drop(statement);
        // One body at a time is read and decoded, for its `saw` and last write. A schema
        // move's own reasons stay whatever the rules say, so their bodies are not read.
        let mut statement = self.conn.prepare(
            "SELECT q.dev, d.id, q.first, q.reason,
               CASE WHEN q.reason IN ('schemaMismatch', 'invalidValue', 'startedOver') THEN NULL ELSE q.body END
             FROM cairn_quarantine q
             JOIN cairn_devices d ON d.dev = q.dev WHERE d.local = 0 ORDER BY q.dev, q.first",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let first: i64 = row.get(2)?;
            let (last, saw) = match row.get::<_, Option<Vec<u8>>>(4)? {
                Some(body) => {
                    let received = decode(&body).map_err(|e| {
                        Error::new(
                            ErrorKind::Storage,
                            format!("a quarantined transaction does not decode: {e}"),
                        )
                    })?;
                    (received.last, received.saw.into_iter().collect())
                }
                None => (first, BTreeMap::new()),
            };
            out.push(Txn {
                device: device_id(&row.get::<_, Vec<u8>>(1)?)?,
                first,
                last,
                saw,
                place: Place::Quarantined {
                    dev: row.get(0)?,
                    reason: row.get(3)?,
                },
            });
        }
        Ok(out)
    }
}

/// The transactions to take back, as (device row, first write number), in an order in which
/// each comes after those of them it needs: its device's earlier ones and those its `saw`
/// names. Taken back in that order, a part never waits for a later part.
fn causal_order(back: &[(i64, &Txn)]) -> Vec<(i64, i64)> {
    // For each device id, its transactions to take back by first write number.
    let mut by_device: BTreeMap<DeviceId, BTreeMap<i64, usize>> = BTreeMap::new();
    for (index, (_, txn)) in back.iter().enumerate() {
        by_device
            .entry(txn.device)
            .or_default()
            .insert(txn.first, index);
    }
    let mut waiting = vec![0_usize; back.len()];
    let mut needed_by: Vec<Vec<usize>> = vec![Vec::new(); back.len()];
    for (index, (_, txn)) in back.iter().enumerate() {
        let mut needs = BTreeSet::new();
        if let Some((_, &before)) = by_device[&txn.device].range(..txn.first).next_back() {
            needs.insert(before);
        }
        for (device, &n) in &txn.saw {
            if let Some((_, &seen)) = by_device
                .get(device)
                .and_then(|m| m.range(..=n).next_back())
            {
                needs.insert(seen);
            }
        }
        waiting[index] = needs.len();
        for need in needs {
            needed_by[need].push(index);
        }
    }
    let mut ready: Vec<usize> = (0..back.len()).filter(|&i| waiting[i] == 0).collect();
    let mut order = Vec::with_capacity(back.len());
    while let Some(index) = ready.pop() {
        order.push(index);
        for &next in &needed_by[index] {
            waiting[next] -= 1;
            if waiting[next] == 0 {
                ready.push(next);
            }
        }
    }
    // A cycle cannot happen (each need is an earlier write); any left go last.
    let placed: BTreeSet<usize> = order.iter().copied().collect();
    order.extend((0..back.len()).filter(|i| !placed.contains(i)));
    order
        .into_iter()
        .map(|i| (back[i].0, back[i].1.first))
        .collect()
}

/// For each transaction, the reason it is to be quarantined, or `None` if it is to be in the
/// log: a schema move's own reason stays; then `removed` above a cut-off, and `dependent` for a
/// transaction that saw one of them (section 5.7, step 2).
fn excluded(txns: &[Txn], rules: &Rules) -> Vec<Option<&'static str>> {
    let mut reasons: Vec<Option<&'static str>> = txns
        .iter()
        .map(|txn| {
            if let Place::Quarantined { reason, .. } = &txn.place
                && let Some(&kept) = LASTING_REASONS.iter().find(|r| *r == reason)
            {
                return Some(kept);
            }
            rules.excludes(txn.device, txn.last)
        })
        .collect();
    // For each device id, the lowest first write number set aside: a transaction depends on a
    // set-aside one if it is a later one of the same device, or it saw that write. A write above
    // a cut-off counts whether this device holds it or not: it never goes in.
    let mut lowest: BTreeMap<DeviceId, i64> = rules
        .cutoffs
        .iter()
        .map(|(device, &last)| (*device, number(last).saturating_add(1)))
        .collect();
    for (txn, reason) in txns.iter().zip(&reasons) {
        if reason.is_some() {
            lower(&mut lowest, txn);
        }
    }
    // The log is in causal order, so one pass mostly finds every dependent; more passes run
    // until none is added.
    loop {
        let mut grew = false;
        for (txn, reason) in txns.iter().zip(reasons.iter_mut()) {
            if reason.is_some() {
                continue;
            }
            if depends(txn, &lowest) {
                *reason = Some("dependent");
                lower(&mut lowest, txn);
                grew = true;
            }
        }
        if !grew {
            return reasons;
        }
    }
}

/// Whether `txn` depends on a write set aside: `lowest` has the first of each device id.
fn depends(txn: &Txn, lowest: &BTreeMap<DeviceId, i64>) -> bool {
    lowest.get(&txn.device).is_some_and(|&f| txn.first > f)
        || txn
            .saw
            .iter()
            .any(|(device, &n)| lowest.get(device).is_some_and(|&f| n >= f))
}

fn lower(lowest: &mut BTreeMap<DeviceId, i64>, txn: &Txn) {
    let entry = lowest.entry(txn.device).or_insert(txn.first);
    *entry = (*entry).min(txn.first);
}

/// Where a transaction of this device stands among its own: the clock reading of its first
/// write, then its device id and first write number. A device's clock only goes forward, so
/// each comes after those it saw, whatever ids they were made under.
#[cfg(feature = "sync")]
fn made_at(received: &Received) -> (i64, i64, DeviceId, i64) {
    let (wall, count) = received
        .writes
        .first()
        .map_or((0, 0), |w| (w.wall, w.count));
    (wall, count, received.device, received.first)
}

/// Raises each number of `saw` to `by`'s.
#[cfg(feature = "sync")]
pub(crate) fn raise(saw: &mut BTreeMap<DeviceId, u64>, by: &BTreeMap<DeviceId, u64>) {
    for (id, &n) in by {
        let at = saw.entry(*id).or_insert(0);
        *at = (*at).max(n);
    }
}

/// Lowers each number of `saw` to `most`'s, for the ids `most` names; an id at 0 is left out.
#[cfg(feature = "sync")]
pub(crate) fn cap(saw: &mut BTreeMap<DeviceId, u64>, most: &BTreeMap<DeviceId, u64>) {
    for (id, &n) in most {
        if let Some(at) = saw.get_mut(id) {
            *at = (*at).min(n);
        }
    }
    saw.retain(|_, n| *n > 0);
}

/// Whether a quarantined transaction of `dev` uses one of the write numbers `first` to `last`
/// other than from the same first write: one that starts inside them, or the one that starts
/// last before them if it reaches `first`.
#[cfg(feature = "sync")]
fn overlaps_quarantined(conn: &Connection, dev: i64, first: i64, last: i64) -> Result<bool> {
    let inside: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM cairn_quarantine WHERE dev = ?1 AND first > ?2 AND first <= ?3)",
        params![dev, first, last],
        |r| r.get(0),
    )?;
    if inside {
        return Ok(true);
    }
    let before: Option<Vec<u8>> = conn
        .query_row(
            "SELECT body FROM cairn_quarantine WHERE dev = ?1 AND first < ?2
             ORDER BY first DESC LIMIT 1",
            params![dev, first],
            |r| r.get(0),
        )
        .optional()?;
    // A kept body that does not decode names no range: it reuses nothing known.
    Ok(before
        .and_then(|body| decode(&body).ok())
        .is_some_and(|kept| kept.last >= first))
}

/// A write number from sync, as the log stores it: one beyond 2^63 - 1 is above every write.
fn number(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

pub(super) fn device_id(bytes: &[u8]) -> Result<DeviceId> {
    DeviceId::try_from(bytes)
        .map_err(|_| Error::new(ErrorKind::Storage, "a device id that is not 16 bytes"))
}

/// A stored `saw`, by device id.
fn read_saw(bytes: &[u8]) -> Result<BTreeMap<DeviceId, i64>> {
    let mut out = BTreeMap::new();
    for (id, n) in read_map(bytes, "a transaction's `saw`")? {
        out.insert(id, number(n));
    }
    Ok(out)
}

/// A CBOR map from 16-byte device ids to whole numbers.
pub(super) fn read_map(bytes: &[u8], what: &str) -> Result<BTreeMap<DeviceId, u64>> {
    let bad = || {
        Error::new(
            ErrorKind::Storage,
            format!("{what} is not a map of device ids"),
        )
    };
    let Ok(Item::Map(pairs)) = cbor::decode(bytes) else {
        return Err(bad());
    };
    map_of(&pairs).ok_or_else(bad)
}

fn map_of(pairs: &[(Item, Item)]) -> Option<BTreeMap<DeviceId, u64>> {
    let mut out = BTreeMap::new();
    for (key, value) in pairs {
        let (Item::Bytes(id), Item::Unsigned(n)) = (key, value) else {
            return None;
        };
        out.insert(DeviceId::try_from(id.as_slice()).ok()?, *n);
    }
    Some(out)
}

pub(super) fn write_map(e: &mut Encoder, map: &BTreeMap<DeviceId, u64>) {
    e.map(map.len());
    for (id, n) in map {
        e.bytes(id);
        e.unsigned(*n);
    }
}

impl Rules {
    /// Why the rules exclude a transaction of `device` up to write `last` by itself: `removed`
    /// above a cut-off.
    pub(super) fn excludes(&self, device: DeviceId, last: i64) -> Option<&'static str> {
        self.cutoffs
            .get(&device)
            .is_some_and(|&cut| last > number(cut))
            .then_some("removed")
    }

    /// The rules kept.
    pub(super) fn read(conn: &Connection) -> Result<Self> {
        let blob = |name: &str| -> Result<Option<Vec<u8>>> {
            Ok(conn
                .query_row(
                    "SELECT value FROM cairn_meta WHERE name = ?1",
                    [name],
                    |r| r.get(0),
                )
                .optional()?)
        };
        let mut rules = Self::default();
        if let Some(bytes) = blob("cutoffs")? {
            rules.cutoffs = read_map(&bytes, "`cutoffs` in cairn_meta")?;
        }
        Ok(rules)
    }

    /// Stores the rules; one that is empty is left out.
    fn write(&self, conn: &Connection) -> Result<()> {
        if self.cutoffs.is_empty() {
            conn.execute("DELETE FROM cairn_meta WHERE name = 'cutoffs'", [])?;
        } else {
            let mut e = Encoder::new();
            write_map(&mut e, &self.cutoffs);
            set_meta(conn, "cutoffs", e.into_bytes())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Arc;

    use crate::merge::exchange::Entry;
    use crate::{Database, Location, Schema, TestPlatform, Value};

    fn schema() -> Schema {
        Schema::parse(
            r#"{"version": 1, "collections": {"notes": {"primaryKey": "id",
                "fields": {"id": {"type": "string"}, "text": {"type": "string"}}}}}"#,
        )
        .unwrap()
    }

    fn open_at(location: Location<'_>, platform: &Arc<TestPlatform>) -> Database {
        Database::open(
            location,
            "test",
            &[schema()],
            Box::new(Arc::clone(platform)),
        )
        .unwrap()
    }

    fn open(device: u8) -> Database {
        let platform =
            Arc::new(TestPlatform::new(1_000, u64::from(device)).with_device_byte(device));
        open_at(Location::Memory, &platform)
    }

    fn note(id: &str) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("id".to_owned(), Value::from(id)),
            ("text".to_owned(), Value::from(id)),
        ])
    }

    /// The entries `db` holds of its own device.
    fn own_entries(db: &Database) -> Vec<Entry> {
        let mut vector = db.version_vector().unwrap();
        vector.remove(&db.device_id());
        db.entries_since(&vector).unwrap()
    }

    fn has(db: &Database, key: &str) -> bool {
        db.get("notes", key).unwrap().is_some()
    }

    fn reasons(db: &Database) -> Vec<String> {
        let mut statement = db
            .conn
            .prepare("SELECT reason FROM cairn_quarantine ORDER BY dev, first")
            .unwrap();
        statement
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn a_cursor_given_before_a_take_back_still_gives_the_writes_made_in_between() {
        // The log of A: txn 1 is C's, txns 2 and 3 are B's.
        let mut c = open(b'C');
        c.insert("notes", &note("c1")).unwrap();
        let mut b = open(b'B');
        b.insert("notes", &note("b1")).unwrap();
        b.insert("notes", &note("b2")).unwrap();
        let (c_entries, b_entries) = (own_entries(&c), own_entries(&b));
        let mut a = open(b'A');
        a.apply(&c_entries).unwrap();
        a.apply(&b_entries).unwrap();
        // A part ends at txn 2.
        let size = c_entries[0].as_bytes().len() + b_entries[0].as_bytes().len();
        let page = a.entries_page(&BTreeMap::new(), None, size).unwrap();
        assert_eq!(
            page.entries,
            vec![c_entries[0].clone(), b_entries[0].clone()]
        );
        let cursor = page.next.unwrap();
        // Txns 2 and 3 go, then txn 1; a new write takes txn 1; B's come back as txns 2 and 3,
        // txn 2 with the digest the cursor holds.
        assert_eq!(a.cutoff(b.device_id(), Some(0)).unwrap().quarantined, 2);
        assert_eq!(a.cutoff(c.device_id(), Some(0)).unwrap().quarantined, 1);
        a.insert("notes", &note("a1")).unwrap();
        assert_eq!(a.cutoff(b.device_id(), None).unwrap().taken_back, 2);
        let txn: i64 = a
            .conn
            .query_row(
                "SELECT t.txn FROM cairn_transactions t JOIN cairn_devices d ON d.dev = t.dev
                 WHERE d.id = ?1 AND t.first = 1",
                [b.device_id().to_vec()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(txn, 2);
        let rest = a
            .entries_page(&BTreeMap::new(), Some(cursor), usize::MAX)
            .unwrap();
        assert_eq!(
            rest.entries,
            vec![own_entries(&a)[0].clone(), b_entries[1].clone()]
        );
        assert!(rest.next.is_none());
    }

    #[test]
    fn a_cutoff_sets_aside_the_writes_above_it_and_their_dependents_and_takes_them_back() {
        let mut b = open(b'B');
        b.insert("notes", &note("b1")).unwrap();
        b.insert("notes", &note("b2")).unwrap();
        let mut c = open(b'C');
        c.apply(&own_entries(&b)[..1]).unwrap();
        c.insert("notes", &note("c1")).unwrap();
        let mut a = open(b'A');
        a.apply(&own_entries(&b)).unwrap();
        a.apply(&own_entries(&c)).unwrap();

        // C's write saw B's first: both go with a cut-off that accepts nothing of B.
        let report = a.cutoff(b.device_id(), Some(1)).unwrap();
        assert_eq!(
            (report.quarantined, report.taken_back, report.own),
            (1, 0, false)
        );
        assert!(has(&a, "b1") && !has(&a, "b2") && has(&a, "c1"));
        let above = BTreeMap::from([(b.device_id(), 2)]);
        assert_eq!(a.set_aside_from().unwrap(), above);
        let report = a.cutoff(b.device_id(), Some(0)).unwrap();
        assert_eq!((report.quarantined, report.taken_back), (2, 0));
        assert!(!has(&a, "b1") && !has(&a, "c1"));
        assert_eq!(reasons(&a), ["removed", "removed", "dependent"]);
        let all = BTreeMap::from([(b.device_id(), 1), (c.device_id(), 1)]);
        assert_eq!(a.set_aside_from().unwrap(), all);
        let ids = std::collections::BTreeSet::from([b.device_id(), c.device_id()]);
        assert_eq!(a.excluded_ids().unwrap(), ids);
        a.check_derived_tables().unwrap();
        // Sent again while the cut-off holds, they are held back, not taken in.
        let report = a.apply(&own_entries(&b)).unwrap();
        assert_eq!(
            (report.applied, report.excluded, report.held_back),
            (0, 1, 1)
        );
        assert_eq!(a.apply(&own_entries(&c)).unwrap().held_back, 1);
        assert!(!has(&a, "b1") && !has(&a, "c1"));
        // The same value again changes nothing.
        assert_eq!(
            a.cutoff(b.device_id(), Some(0)).unwrap(),
            super::SetAsideReport::default()
        );

        let report = a.cutoff(b.device_id(), None).unwrap();
        assert_eq!((report.quarantined, report.taken_back), (0, 3));
        assert!(has(&a, "b1") && has(&a, "b2") && has(&a, "c1"));
        assert_eq!(reasons(&a), Vec::<String>::new());
        assert_eq!(a.excluded_ids().unwrap(), std::collections::BTreeSet::new());
        a.check_derived_tables().unwrap();
        // The log is whole again: a fresh device takes it all in.
        let mut fresh = open(b'D');
        let report = fresh
            .apply(&a.entries_since(&BTreeMap::new()).unwrap())
            .unwrap();
        assert_eq!((report.applied, report.held_back), (3, 0));
    }

    #[cfg(feature = "sync")]
    #[test]
    fn transactions_sync_set_aside_before_the_core_are_kept_and_taken_back() {
        let mut b = open(b'B');
        b.insert("notes", &note("b1")).unwrap();
        b.insert("notes", &note("b2")).unwrap();
        let entries = own_entries(&b);
        let mut a = open(b'A');
        a.apply(&entries[..1]).unwrap();
        a.cutoff(b.device_id(), Some(1)).unwrap();
        // Sync sets b2 aside before the core sees it; b1, held already, is left out.
        let report = a.quarantine_received(&entries).unwrap();
        assert_eq!((report.quarantined, report.refused), (1, 0));
        assert_eq!(reasons(&a), ["removed"]);
        assert_eq!(a.quarantine_counts().unwrap().0, 1);
        // Given again, nothing changes.
        assert_eq!(a.quarantine_received(&entries).unwrap().quarantined, 0);
        assert!(!has(&a, "b2"));
        // The cut-off goes: the core takes it back in.
        let report = a.cutoff(b.device_id(), None).unwrap();
        assert_eq!(report.taken_back, 1);
        assert!(has(&a, "b1") && has(&a, "b2"));
        assert_eq!(reasons(&a), Vec::<String>::new());
        a.check_derived_tables().unwrap();
    }

    #[test]
    #[cfg(feature = "sync")]
    fn a_transaction_taken_back_before_one_it_saw_waits_and_then_goes_in() {
        let mut c = open(b'C');
        c.insert("notes", &note("c1")).unwrap();
        let mut b = open(b'B');
        b.insert("notes", &note("b1")).unwrap();
        b.apply(&own_entries(&c)).unwrap();
        b.insert("notes", &note("b2")).unwrap();
        b.insert("notes", &note("b3")).unwrap();
        let [b1, b2, b3] = &own_entries(&b)[..] else {
            panic!("three writes")
        };
        let mut a = open(b'A');
        a.cutoff(b.device_id(), Some(0)).unwrap();
        a.quarantine_received(&[b1.clone(), b2.clone()]).unwrap();
        // B's writes are accepted after all, before C's came.
        let report = a.cutoff(b.device_id(), Some(9)).unwrap();
        assert_eq!(report.taken_back, 1);
        assert_eq!(reasons(&a), ["waiting"]);
        assert_eq!(a.set_aside_from().unwrap(), BTreeMap::new());
        let mut entries = vec![b3.clone()];
        entries.extend(own_entries(&c));
        let report = a.apply(&entries).unwrap();
        assert_eq!((report.applied, report.held_back), (2, 0));
        assert!(has(&a, "b2") && has(&a, "b3"));
        assert_eq!(reasons(&a), Vec::<String>::new());
        a.check_derived_tables().unwrap();

        // One that saw a write above a cut-off this device never held is set aside, not waiting.
        let mut d = open(b'D');
        d.cutoff(c.device_id(), Some(0)).unwrap();
        d.quarantine_received(&[b1.clone(), b2.clone()]).unwrap();
        assert_eq!(d.cutoff(b.device_id(), Some(9)).unwrap().taken_back, 1);
        assert_eq!(reasons(&d), ["dependent"]);
    }

    #[cfg(feature = "sync")]
    #[test]
    fn a_set_aside_transaction_over_quarantined_write_ids_is_refused() {
        // B writes b1 and b2 in one transaction; a copy of it writes c2 alone as its second.
        let mut b = open(b'B');
        b.write(|tx| {
            tx.insert("notes", &note("b1"))?;
            tx.insert("notes", &note("b2")).map(|_| ())
        })
        .unwrap();
        let mut copy = open(b'B');
        copy.insert("notes", &note("c1")).unwrap();
        copy.insert("notes", &note("c2")).unwrap();
        let mut a = open(b'A');
        a.cutoff(b.device_id(), Some(0)).unwrap();
        let report = a.quarantine_received(&own_entries(&b)).unwrap();
        assert_eq!((report.quarantined, report.refused), (1, 0));
        // c2's write id 2 is inside b's range 1 to 2: reused, though no first write is the same.
        let report = a.quarantine_received(&own_entries(&copy)[1..]).unwrap();
        assert_eq!((report.quarantined, report.refused), (0, 1));
        assert_eq!(a.quarantine_counts().unwrap().1, [b.device_id()]);
        // One that does not decode is counted, not kept.
        let report = a
            .quarantine_received(&[Entry::from_bytes(vec![1, 2, 3])])
            .unwrap();
        assert_eq!((report.quarantined, report.unreadable), (0, 1));
    }

    /// B's b1 is in A's log. A copy of B's database writes c1 and c2 in one transaction, over
    /// b1's write id and past it: sync must not keep it, or the cut-off that then moves b1 out
    /// would meet a different transaction under b1's write ids.
    #[cfg(feature = "sync")]
    #[test]
    fn a_set_aside_transaction_over_write_ids_the_log_holds_is_refused() {
        let mut b = open(b'B');
        b.insert("notes", &note("b1")).unwrap();
        let mut copy = open(b'B');
        copy.write(|tx| {
            tx.insert("notes", &note("c1"))?;
            tx.insert("notes", &note("c2")).map(|_| ())
        })
        .unwrap();
        let mut a = open(b'A');
        a.apply(&own_entries(&b)).unwrap();
        a.cutoff(b.device_id(), Some(1)).unwrap();
        let report = a.quarantine_received(&own_entries(&copy)).unwrap();
        assert_eq!((report.quarantined, report.refused), (0, 1));
        assert_eq!(a.quarantine_counts().unwrap().1, [b.device_id()]);
        // The cut-off moves b1 out.
        let report = a.cutoff(b.device_id(), Some(0)).unwrap();
        assert_eq!(report.quarantined, 1);
        assert!(!has(&a, "b1"));
        // One under A's own id, which only a copy of A can have made, is refused too.
        let mut own_copy = open(b'A');
        own_copy.insert("notes", &note("a1")).unwrap();
        let report = a.quarantine_received(&own_entries(&own_copy)).unwrap();
        assert_eq!((report.quarantined, report.refused), (0, 1));
        a.check_derived_tables().unwrap();
    }

    /// B's b1 (write 1 alone) is in A's log, and a copy of B's database writes c1, also write 1
    /// alone. Its range is no higher than what A holds, but it is a different transaction: sync
    /// refuses it, as `apply` does, and marks B. B's own b1 given again is left out.
    #[cfg(feature = "sync")]
    #[test]
    fn a_set_aside_single_write_over_a_held_one_is_refused_by_digest() {
        let mut b = open(b'B');
        b.insert("notes", &note("b1")).unwrap();
        let mut copy = open(b'B');
        copy.insert("notes", &note("c1")).unwrap();
        let mut a = open(b'A');
        a.apply(&own_entries(&b)).unwrap();
        a.cutoff(b.device_id(), Some(1)).unwrap();
        let report = a.quarantine_received(&own_entries(&b)).unwrap();
        assert_eq!((report.quarantined, report.refused), (0, 0));
        assert_eq!(
            a.quarantine_counts().unwrap().1,
            Vec::<crate::DeviceId>::new()
        );
        let report = a.quarantine_received(&own_entries(&copy)).unwrap();
        assert_eq!((report.quarantined, report.refused), (0, 1));
        assert_eq!(a.quarantine_counts().unwrap().1, [b.device_id()]);
        assert!(has(&a, "b1") && !has(&a, "c1"));
        a.check_derived_tables().unwrap();
    }

    /// A transaction under A's local id, which never leaves A: refused, as `apply` refuses it,
    /// and no device row is made for the id.
    #[cfg(feature = "sync")]
    #[test]
    fn a_set_aside_transaction_under_the_local_id_is_refused() {
        let mut b = open(b'B');
        b.insert("notes", &note("b1")).unwrap();
        let mut a = open(b'A');
        // Stands for a transaction made under A's local id: B's id is taken as A's local one.
        a.local.id = b.device_id();
        let report = a.quarantine_received(&own_entries(&b)).unwrap();
        assert_eq!((report.quarantined, report.refused), (0, 1));
        let rows: i64 = a
            .conn
            .query_row(
                "SELECT count(*) FROM cairn_devices WHERE id = ?1",
                [b.device_id().to_vec()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rows, 0);
        assert_eq!(
            a.quarantine_counts().unwrap().1,
            Vec::<crate::DeviceId>::new()
        );
    }

    /// A different transaction already quarantined under the write ids of one the cut-off moves
    /// out of the log (kept before sync refused such ones): both are evidence of reused ids.
    /// The quarantined one stays, the device is marked, and the cut-off still applies.
    #[test]
    fn a_cutoff_meeting_a_different_quarantined_transaction_still_applies() {
        let mut b = open(b'B');
        b.insert("notes", &note("b1")).unwrap();
        let mut copy = open(b'B');
        copy.insert("notes", &note("c1")).unwrap();
        let mut a = open(b'A');
        a.apply(&own_entries(&b)).unwrap();
        let dev: i64 = a
            .conn
            .query_row(
                "SELECT dev FROM cairn_devices WHERE id = ?1",
                [b.device_id().to_vec()],
                |r| r.get(0),
            )
            .unwrap();
        let other = own_entries(&copy)[0].as_bytes().to_vec();
        a.conn
            .execute(
                "INSERT INTO cairn_quarantine (dev, first, reason, version, body)
                 VALUES (?1, 1, 'removed', 1, ?2)",
                rusqlite::params![dev, other],
            )
            .unwrap();
        let report = a.cutoff(b.device_id(), Some(0)).unwrap();
        assert_eq!(report.quarantined, 1);
        assert!(!has(&a, "b1"));
        let kept: Vec<u8> = a
            .conn
            .query_row(
                "SELECT body FROM cairn_quarantine WHERE dev = ?1 AND first = 1",
                [dev],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, other);
        assert_eq!(a.quarantine_counts().unwrap().1, [b.device_id()]);
        a.check_derived_tables().unwrap();
    }

    #[test]
    fn a_cutoff_on_this_devices_own_id_moves_it_to_a_new_id_at_once() {
        let mut a = open(b'A');
        a.insert("notes", &note("a1")).unwrap();
        let old_id = a.device_id();
        let report = a.cutoff(old_id, Some(1)).unwrap();
        assert_eq!((report.quarantined, report.own), (0, true));
        assert_ne!(a.device_id(), old_id);
        // Writes made now are under the new id: no later change sets them aside.
        a.insert("notes", &note("a2")).unwrap();
        let report = a.cutoff(old_id, Some(1)).unwrap();
        assert_eq!((report.quarantined, report.own), (0, false));
        assert!(has(&a, "a1") && has(&a, "a2"));
        a.check_derived_tables().unwrap();
    }

    #[test]
    fn another_transaction_under_quarantined_write_ids_is_refused() {
        let mut b = open(b'B');
        b.insert("notes", &note("b1")).unwrap();
        // A copy of B's database writes another transaction under the same write ids.
        let mut copy = open(b'B');
        copy.insert("notes", &note("other")).unwrap();
        assert_eq!(copy.device_id(), b.device_id());
        let mut a = open(b'A');
        a.apply(&own_entries(&b)).unwrap();
        a.cutoff(b.device_id(), Some(0)).unwrap();
        let report = a.apply(&own_entries(&copy)).unwrap();
        assert_eq!(report.refused.len(), 1);
        assert_eq!(report.refused[0].1.kind(), crate::ErrorKind::WriteIdReused);
        assert!(!has(&a, "other"));
        // The quarantined transaction is kept as it was.
        assert_eq!(reasons(&a), ["removed"]);
    }

    #[test]
    fn a_failure_part_way_changes_nothing() {
        let mut b = open(b'B');
        b.insert("notes", &note("b1")).unwrap();
        let mut a = open(b'A');
        a.apply(&own_entries(&b)).unwrap();
        a.cutoff(b.device_id(), Some(0)).unwrap();
        // Taking B's write back fails after its row is in.
        a.conn
            .execute_batch(
                "CREATE TEMP TRIGGER fail BEFORE INSERT ON cairn_changes
                 BEGIN SELECT RAISE(ABORT, 'fails here'); END",
            )
            .unwrap();
        let error = a.cutoff(b.device_id(), None).unwrap_err();
        assert!(error.message().contains("fails here"), "{error}");
        assert!(!has(&a, "b1"));
        assert_eq!(reasons(&a), ["removed"]);
        a.conn.execute_batch("DROP TRIGGER fail").unwrap();
        // The cut-off was kept: lifting it again takes the write back.
        assert_eq!(a.cutoff(b.device_id(), None).unwrap().taken_back, 1);
        assert!(has(&a, "b1"));
        a.check_derived_tables().unwrap();
    }

    /// The earlier keys are removed with a cut-off of nothing, while a write under their id was
    /// never sent: it goes with the next id. One that saw a removed device's write above its
    /// cut-off stays set aside with it, as on every device, and comes back when that cut-off
    /// goes, whatever became of the id it was made under: the next take sends it.
    #[cfg(feature = "sync")]
    #[test]
    fn a_cutoff_of_earlier_keys_keeps_the_writes_never_sent() {
        use crate::{SyncChange, SyncMeta};
        let mut b = open(b'B');
        b.insert("notes", &note("b1")).unwrap();
        let mut a = open(b'A');
        a.write_sync(&[SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16]))])
            .unwrap();
        a.insert("notes", &note("a1")).unwrap();
        a.apply(&own_entries(&b)).unwrap();
        a.insert("notes", &note("a2")).unwrap();
        let mut ids = vec![a.device_id()];
        a.cutoff(ids[0], Some(0)).unwrap();
        a.cutoff(b.device_id(), Some(0)).unwrap();
        assert_eq!(reasons(&a), ["removed", "removed", "removed"]);
        ids.push(a.device_id());
        let from: Vec<_> = ids.iter().map(|id| (*id, 0)).collect();
        let id = [0x0b; 16];
        a.write_sync(&[SyncChange::TakeDeviceId {
            id,
            from: &from,
            offset: 7,
        }])
        .unwrap();
        assert!(has(&a, "a1") && !has(&a, "a2") && !has(&a, "b1"));
        assert_eq!(a.version_vector().unwrap(), BTreeMap::from([(id, 1)]));
        a.check_derived_tables().unwrap();
        // Once more, with nothing sent in between: what it saw moves again.
        let take = |a: &mut Database, id| {
            let from = a.sealed_own_ids().unwrap();
            let from = from.as_slice();
            let offset = 7;
            a.write_sync(&[SyncChange::TakeDeviceId { id, from, offset }])
                .unwrap();
        };
        take(&mut a, [0x0c; 16]);
        assert!(has(&a, "a1") && !has(&a, "a2"));

        assert_eq!(a.cutoff(b.device_id(), None).unwrap().taken_back, 2);
        assert_eq!(reasons(&a), Vec::<String>::new());
        assert!(has(&a, "a1") && has(&a, "a2") && has(&a, "b1"));
        let id = [0x0d; 16];
        take(&mut a, id);
        let vector = BTreeMap::from([(b.device_id(), 1), (id, 2)]);
        assert_eq!(a.version_vector().unwrap(), vector);
        a.check_derived_tables().unwrap();
        // They follow each other as they were made, and B takes both in.
        let entries = a.entries_since(&b.version_vector().unwrap()).unwrap();
        assert_eq!(b.apply(&entries).unwrap().applied, 2);
        assert!(has(&b, "a1") && has(&b, "a2"));
    }

    #[test]
    fn rules_kept_over_a_restart_still_hold_and_take_back_works_after_it() {
        let dir = std::env::temp_dir().join(format!("cairndb-takeback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.sqlite");
        let mut b = open(b'B');
        b.insert("notes", &note("b1")).unwrap();
        let mut c = open(b'C');
        c.insert("notes", &note("c1")).unwrap();
        let platform = Arc::new(TestPlatform::new(1_000, 1).with_device_byte(b'A'));
        let mut a = open_at(Location::File(Path::new(&path)), &platform);
        a.apply(&own_entries(&b)).unwrap();
        a.apply(&own_entries(&c)).unwrap();
        a.cutoff(b.device_id(), Some(0)).unwrap();
        a.cutoff(c.device_id(), Some(0)).unwrap();
        assert!(!has(&a, "b1") && !has(&a, "c1"));
        a.close().unwrap();

        let mut a = open_at(Location::File(Path::new(&path)), &platform);
        assert!(!has(&a, "b1") && !has(&a, "c1"));
        // B's cut-off still excludes its write: lifting C's brings C's back only.
        let report = a.cutoff(c.device_id(), None).unwrap();
        assert_eq!((report.quarantined, report.taken_back), (0, 1));
        assert!(!has(&a, "b1") && has(&a, "c1"));
        let report = a.cutoff(b.device_id(), None).unwrap();
        assert_eq!(report.taken_back, 1);
        assert!(has(&a, "b1"));
        a.check_derived_tables().unwrap();
        a.close().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
