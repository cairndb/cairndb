//! Quarantine and take-back for sync (`spec/storage.md` section 5.7): the transactions a
//! removed device's cut-off excludes (reason `removed`), or a snapshot's frontier makes late
//! (reason `late`), are set aside with those that depend on them, and taken back in, as
//! received transactions, once nothing excludes them.
//!
//! The core keeps the cut-offs and frontiers sync last gave (`cutoffs` and `lateFrontiers` in
//! `cairn_meta`, section 4.1). After each change it works out again, from the log and the
//! quarantine together, which transactions they exclude. So the result does not depend on the
//! order the changes came in, and a change given again changes nothing.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, params};

use super::Entry;
use super::apply::{Partly, TouchedRecords};
use super::entry::{count_log_move, decode};
use crate::database::{Database, Durability, set_meta};
use crate::encoding::cbor::{self, Encoder, Item};
use crate::error::{Error, ErrorKind, Result, err};
use crate::merge::quarantine::{self, Moved};
use crate::platform::DeviceId;
use crate::storage::derived;

/// What a cut-off, or a change of the late frontiers, did.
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
    /// Transactions the rules exclude that stay in the log because they are at or below what
    /// compaction removed (`spec/storage.md` section 5.8): moving them out would need writes
    /// that are gone. The device now differs from those that did not compact; the host must
    /// keep the rule, not send these on, and advise a reset (`spec/sync.md` section 8.3).
    pub pinned: usize,
    /// Transactions [`Database::quarantine_received`] was given that do not decode: left out.
    pub unreadable: usize,
}

/// The cut-offs and frontiers sync gave last.
#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Rules {
    /// For each device id with a cut-off, the last write number it accepts.
    pub(super) cutoffs: BTreeMap<DeviceId, u64>,
    /// The frontiers that make transactions late, each the last write number of every device
    /// id it names; in order, none twice.
    pub(super) frontiers: Vec<BTreeMap<DeviceId, u64>>,
    /// What compaction removed (`compacted`, `spec/storage.md` section 5.8): a standing late
    /// frontier, so a transaction above it that did not see it is never taken in. Not stored
    /// with the rules.
    compacted: BTreeMap<DeviceId, u64>,
    /// For each device id, the lowest `first` of its transactions pinned in the log by the
    /// last change of the rules (`pinned`, `spec/storage.md` section 5.8): a transaction not
    /// yet in the log that is a later one of that device, or saw that write, is excluded as
    /// `dependent`, as it would be on a device that moved the pinned ones out. Stored apart from
    /// the rules, and worked out again at every change of them.
    pinned: BTreeMap<DeviceId, u64>,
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

/// What a change of the rules sets in full.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Replaces {
    /// Nothing: it changes one cut-off, or only reads the rules.
    Nothing,
    /// The late frontiers.
    Frontiers,
}

/// The stored late frontiers, or `None` if they do not read.
fn read_frontiers(bytes: &[u8]) -> Option<Vec<BTreeMap<DeviceId, u64>>> {
    let Ok(Item::Array(items)) = cbor::decode(bytes) else {
        return None;
    };
    items
        .iter()
        .map(|item| match item {
            Item::Map(pairs) => map_of(pairs),
            _ => None,
        })
        .collect()
}

/// The most bytes of quarantined bodies taken back in one part: the bodies are read and
/// decoded a part at a time, so memory stays bounded however much is quarantined.
const TAKE_BACK_BYTES: usize = 16 << 20;

/// The reasons for which a schema move quarantined a transaction itself. Sync's changes never
/// take those back (`spec/storage.md` section 5.7).
const SCHEMA_REASONS: [&str; 2] = ["schemaMismatch", "invalidValue"];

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
    ///
    /// A transaction at or below [`Database::compacted`] that the change excludes is not an
    /// error: it stays in the log and [`SetAsideReport::pinned`] counts it.
    pub fn cutoff(&mut self, device: DeviceId, last_write: Option<u64>) -> Result<SetAsideReport> {
        self.change_rules(Replaces::Nothing, |rules| match last_write {
            Some(last) => {
                rules.cutoffs.insert(device, last);
            }
            None => {
                rules.cutoffs.remove(&device);
            }
        })
    }

    /// The device ids with a cut-off, as [`Database::cutoff`] gave them, and those with
    /// transactions quarantined for one, for a late frontier or as dependent.
    ///
    /// **Unstable**, as [`Database::cutoff`] is.
    ///
    /// # Errors
    ///
    /// `storage` when SQLite fails.
    #[cfg(feature = "sync")]
    pub fn excluded_ids(&self) -> Result<BTreeSet<DeviceId>> {
        let rules = Rules::read(&self.conn, Replaces::Nothing, &std::cell::Cell::new(false))?;
        let set_aside = self.set_aside_from()?;
        Ok(rules
            .cutoffs
            .into_keys()
            .chain(set_aside.into_keys())
            .collect())
    }

    /// Carries out a change of the snapshots that count (`spec/sync.md` section 8.4, "Late
    /// transactions"): `frontiers` are their frontiers, each the last write number of every
    /// device id it names. Quarantines, with reason `late`, every transaction late under one of
    /// them, and those that depend on it; and takes back in, as received transactions, those
    /// quarantined as late or as dependent that nothing excludes any more. A transaction is late
    /// under a frontier when its first write is above the frontier's number for its own device
    /// id (0 if not named), and its `saw` is below the frontier's number for another id the
    /// frontier names. Giving the same frontiers again changes nothing.
    ///
    /// Transactions sync set aside before handing them to the core are taken back too, once
    /// kept with [`Database::quarantine_received`].
    ///
    /// **Unstable**, as [`Database::cutoff`] is.
    ///
    /// # Errors
    ///
    /// As [`Database::cutoff`].
    pub fn late(&mut self, frontiers: &[BTreeMap<DeviceId, u64>]) -> Result<SetAsideReport> {
        let set: BTreeSet<&BTreeMap<DeviceId, u64>> = frontiers.iter().collect();
        self.change_rules(Replaces::Frontiers, |rules| {
            rules.frontiers = set.into_iter().cloned().collect();
        })
    }

    /// Keeps transactions sync set aside before handing them to the core (`spec/storage.md`
    /// section 5.7): received ones a cut-off (`late` false, reason `removed`) or a snapshot
    /// (`late` true, reason `late`) excludes. They go to `cairn_quarantine` as they are, and
    /// [`Database::cutoff`] or [`Database::late`] takes them back in once nothing excludes
    /// them. One the log holds already is left out, and so is one that does not decode,
    /// counted in [`SetAsideReport::unreadable`]. One that uses write ids the log holds for
    /// other transactions (checked by digest, as [`Database::apply`] checks them), or that a
    /// different quarantined transaction of its device uses (the same first write, or ranges
    /// that overlap), is counted in [`SetAsideReport::refused`], and its device marked as one
    /// that reused write ids; so is one under this device's own id or its local id, but for
    /// the mark. Returns how many were kept, in [`SetAsideReport::quarantined`].
    ///
    /// **Unstable**, as [`Database::cutoff`] is.
    ///
    /// # Errors
    ///
    /// As [`Database::cutoff`].
    #[cfg(feature = "sync")]
    pub fn quarantine_received(&mut self, entries: &[Entry], late: bool) -> Result<SetAsideReport> {
        if self.durability == Durability::Normal {
            return err(
                ErrorKind::InvalidValue,
                "a database opened with durability normal cannot take in other devices' \
                 transactions: open it with durability full",
            );
        }
        let reason = if late { "late" } else { "removed" };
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
                let (dev, held): (i64, i64) = db.conn.query_row(
                    "SELECT dev, held FROM cairn_devices WHERE id = ?1",
                    [received.device.as_slice()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                if received.first <= held {
                    // As `apply`: the same transaction the log holds is left out; any other
                    // reuses write ids the log holds (`spec/storage.md` section 5.5). Kept, it
                    // would stop the move out of the log of the one it overlaps when a cut-off
                    // or a late frontier excludes it.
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
                             VALUES (?1, ?2, ?3, ?4, ?5)",
                            params![dev, received.first, reason, db.version, entry.as_bytes()],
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
    ///
    /// `replaces`: the change sets the late frontiers in full, so a stored value that does not
    /// read is replaced, with a warning, rather than failing.
    fn change_rules(
        &mut self,
        replaces: Replaces,
        change: impl FnOnce(&mut Rules),
    ) -> Result<SetAsideReport> {
        if self.durability == Durability::Normal {
            return err(
                ErrorKind::InvalidValue,
                "a database opened with durability normal cannot take in other devices' \
                 transactions: open it with durability full",
            );
        }
        let mut new_device = None;
        let replaced_bad = std::cell::Cell::new(false);
        let report = self.in_received_transaction(Partly::Undone, |db, touched| {
            let mut rules = Rules::read(&db.conn, replaces, &replaced_bad)?;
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
        if replaced_bad.get() {
            self.log(crate::log::LogLevel::Warn, "repaired", |_| {
                "`lateFrontiers` in cairn_meta did not read; the frontiers given replaced it"
                    .to_owned()
            });
        }
        let touched = std::mem::take(&mut self.live.pending);
        self.notify_live(&touched);
        report
    }

    fn log_set_aside(&self, report: &SetAsideReport) {
        use crate::log::LogLevel;
        if report.quarantined > 0 {
            self.log(LogLevel::Warn, "quarantined", |_| {
                format!(
                    "set aside {} transactions that a cut-off or a snapshot excludes",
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

    /// Keeps in `moved` only what may leave the log: the transactions at or below `compacted`
    /// stay, with the moved ones they saw, and `pinned` is stored for them. They are the lowest
    /// of their device's excluded ones, so the device still holds a contiguous run.
    fn pin(
        &self,
        txns: &[Txn],
        moved: &mut Vec<Moved>,
        compacted: &BTreeMap<DeviceId, u64>,
    ) -> Result<()> {
        let by_txn: BTreeMap<i64, &Txn> = txns
            .iter()
            .filter_map(|t| match t.place {
                Place::Log { txn, .. } => Some((txn, t)),
                Place::Quarantined { .. } => None,
            })
            .collect();
        let pinned_at = |t: &Txn| {
            compacted
                .get(&t.device)
                .is_some_and(|&limit| t.first <= number(limit))
        };
        let mut kept: BTreeSet<i64> = moved
            .iter()
            .filter(|m| by_txn.get(&m.txn).is_some_and(|t| pinned_at(t)))
            .map(|m| m.txn)
            .collect();
        // What a pinned transaction depends on stays too, so the log still holds everything
        // each write in it saw. For each device id, the highest write number a kept transaction
        // saw: a transaction from at most it is needed. So each pass costs one look per moved
        // transaction, however many are kept.
        let mut seen: BTreeMap<DeviceId, i64> = BTreeMap::new();
        for t in kept.iter().filter_map(|k| by_txn.get(k)) {
            raise_seen(&mut seen, t);
        }
        loop {
            let needed: Vec<(i64, &Txn)> = moved
                .iter()
                .filter(|m| !kept.contains(&m.txn))
                .filter_map(|m| Some((m.txn, *by_txn.get(&m.txn)?)))
                .filter(|(_, t)| seen.get(&t.device).is_some_and(|&n| t.first <= n))
                .collect();
            if needed.is_empty() {
                break;
            }
            for (txn, t) in needed {
                raise_seen(&mut seen, t);
                kept.insert(txn);
            }
        }
        moved.retain(|m| !kept.contains(&m.txn));
        let mut lowest_pinned: BTreeMap<DeviceId, u64> = BTreeMap::new();
        for t in kept.iter().filter_map(|k| by_txn.get(k)) {
            let first = u64::try_from(t.first).unwrap_or(0);
            let entry = lowest_pinned.entry(t.device).or_insert(first);
            *entry = (*entry).min(first);
        }
        if lowest_pinned.is_empty() {
            self.conn
                .execute("DELETE FROM cairn_meta WHERE name = 'pinned'", [])?;
        } else {
            let mut e = Encoder::new();
            write_map(&mut e, &lowest_pinned);
            set_meta(&self.conn, "pinned", e.into_bytes())?;
        }
        Ok(())
    }

    /// Brings the log and the quarantine to what `rules` give.
    fn settle(
        &mut self,
        rules: &Rules,
        touched: &mut Vec<TouchedRecords>,
        new_device: &mut Option<(DeviceId, i64)>,
    ) -> Result<SetAsideReport> {
        // What is pinned is worked out again here: the pinned transactions are themselves
        // excluded below, and so are those that depend on them.
        let mut rules = rules.clone();
        rules.pinned.clear();
        let rules = &rules;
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
        // Compaction removed writes that transactions up to its limit replaced or needed: those
        // stay in the log, pinned (`spec/storage.md` section 5.8).
        let before = moved.len();
        self.pin(&txns, &mut moved, &rules.compacted)?;
        let mut report = SetAsideReport {
            pinned: before - moved.len(),
            ..SetAsideReport::default()
        };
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
                let applied = self.apply_in_transaction(&entries, touched)?;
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
    /// or frontier names it.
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
               CASE WHEN q.reason IN ('schemaMismatch', 'invalidValue') THEN NULL ELSE q.body END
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
/// log: a schema move's own reason stays; then `removed` above a cut-off, `late` under a
/// frontier, and `dependent` for a transaction that saw one of them (section 5.7, step 2).
fn excluded(txns: &[Txn], rules: &Rules) -> Vec<Option<&'static str>> {
    let mut reasons: Vec<Option<&'static str>> = txns
        .iter()
        .map(|txn| {
            if let Place::Quarantined { reason, .. } = &txn.place
                && let Some(&kept) = SCHEMA_REASONS.iter().find(|r| *r == reason)
            {
                return Some(kept);
            }
            // What compaction removed stands as a frontier only for transactions not yet in
            // the log: those in it were taken in, and compaction kept what they need.
            let standing = !matches!(txn.place, Place::Log { .. });
            rules.excludes(txn.device, txn.first, txn.last, &txn.saw, standing)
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
            let depends = lowest.get(&txn.device).is_some_and(|&f| txn.first > f)
                || txn
                    .saw
                    .iter()
                    .any(|(device, &n)| lowest.get(device).is_some_and(|&f| n >= f));
            if depends {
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

/// Raises `seen` to the writes transaction `t` saw: the earlier writes of its own device, and
/// those its `saw` names. A transaction `b` with `b.first` at most `seen[b.device]` is one that
/// `t`, or another transaction `seen` was raised for, depends on.
fn raise_seen(seen: &mut BTreeMap<DeviceId, i64>, t: &Txn) {
    let own = std::iter::once((&t.device, t.first - 1));
    for (device, n) in own.chain(t.saw.iter().map(|(d, &n)| (d, n))) {
        let entry = seen.entry(*device).or_insert(n);
        *entry = (*entry).max(n);
    }
}

fn lower(lowest: &mut BTreeMap<DeviceId, i64>, txn: &Txn) {
    let entry = lowest.entry(txn.device).or_insert(txn.first);
    *entry = (*entry).min(txn.first);
}

/// Whether a transaction of `device` from write `first`, with `saw`, is late under `frontier`
/// (`spec/sync.md` section 8.4).
fn is_late(
    device: DeviceId,
    first: i64,
    saw: &BTreeMap<DeviceId, i64>,
    frontier: &BTreeMap<DeviceId, u64>,
) -> bool {
    let own = frontier.get(&device).copied().map_or(0, number);
    first > own
        && frontier
            .iter()
            .any(|(id, &last)| *id != device && saw.get(id).copied().unwrap_or(0) < number(last))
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

fn device_id(bytes: &[u8]) -> Result<DeviceId> {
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
    /// Why the rules exclude a transaction of `device` from write `first` to `last`, with
    /// `saw`, by itself: `removed` above a cut-off, `late` under a frontier, or, if `standing`,
    /// under what compaction removed.
    pub(super) fn excludes(
        &self,
        device: DeviceId,
        first: i64,
        last: i64,
        saw: &BTreeMap<DeviceId, i64>,
        standing: bool,
    ) -> Option<&'static str> {
        if self
            .cutoffs
            .get(&device)
            .is_some_and(|&cut| last > number(cut))
        {
            return Some("removed");
        }
        if self
            .frontiers
            .iter()
            .chain(standing.then_some(&self.compacted))
            .any(|frontier| is_late(device, first, saw, frontier))
        {
            return Some("late");
        }
        let reaches = |id: &DeviceId, f: u64| {
            let f = number(f);
            if *id == device {
                first > f
            } else {
                saw.get(id).is_some_and(|&n| n >= f)
            }
        };
        if standing && self.pinned.iter().any(|(id, &f)| reaches(id, f)) {
            return Some("dependent");
        }
        None
    }

    /// The rules kept. A stored value that does not read fails, unless the change replaces it
    /// in full (`replaces`): then it reads as empty and `replaced_bad` is set.
    pub(super) fn read(
        conn: &Connection,
        replaces: Replaces,
        replaced_bad: &std::cell::Cell<bool>,
    ) -> Result<Self> {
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
        if let Some(bytes) = blob("compacted")? {
            rules.compacted = read_map(&bytes, "`compacted` in cairn_meta")?;
        }
        if let Some(bytes) = blob("pinned")? {
            rules.pinned = read_map(&bytes, "`pinned` in cairn_meta")?;
        }
        if let Some(bytes) = blob("cutoffs")? {
            rules.cutoffs = read_map(&bytes, "`cutoffs` in cairn_meta")?;
        }
        if let Some(bytes) = blob("lateFrontiers")? {
            let bad = || {
                Error::new(
                    ErrorKind::Storage,
                    "`lateFrontiers` in cairn_meta is not a list of maps of device ids",
                )
            };
            match read_frontiers(&bytes) {
                Some(frontiers) => rules.frontiers = frontiers,
                None if replaces == Replaces::Frontiers => replaced_bad.set(true),
                None => return Err(bad()),
            }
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
        if self.frontiers.is_empty() {
            conn.execute("DELETE FROM cairn_meta WHERE name = 'lateFrontiers'", [])?;
        } else {
            let mut e = Encoder::new();
            e.array(self.frontiers.len());
            for frontier in &self.frontiers {
                write_map(&mut e, frontier);
            }
            set_meta(conn, "lateFrontiers", e.into_bytes())?;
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
        let report = a.quarantine_received(&entries, false).unwrap();
        assert_eq!((report.quarantined, report.refused), (1, 0));
        assert_eq!(reasons(&a), ["removed"]);
        assert_eq!(a.quarantine_counts().unwrap().0, 1);
        // Given again, nothing changes.
        assert_eq!(
            a.quarantine_received(&entries, false).unwrap().quarantined,
            0
        );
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
        a.quarantine_received(&[b1.clone(), b2.clone()], false)
            .unwrap();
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
        d.quarantine_received(&[b1.clone(), b2.clone()], false)
            .unwrap();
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
        let report = a.quarantine_received(&own_entries(&b), false).unwrap();
        assert_eq!((report.quarantined, report.refused), (1, 0));
        // c2's write id 2 is inside b's range 1 to 2: reused, though no first write is the same.
        let report = a
            .quarantine_received(&own_entries(&copy)[1..], false)
            .unwrap();
        assert_eq!((report.quarantined, report.refused), (0, 1));
        assert_eq!(a.quarantine_counts().unwrap().2, [b.device_id()]);
        // One that does not decode is counted, not kept.
        let report = a
            .quarantine_received(&[Entry::from_bytes(vec![1, 2, 3])], false)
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
        let report = a.quarantine_received(&own_entries(&copy), false).unwrap();
        assert_eq!((report.quarantined, report.refused), (0, 1));
        assert_eq!(a.quarantine_counts().unwrap().2, [b.device_id()]);
        // The cut-off moves b1 out.
        let report = a.cutoff(b.device_id(), Some(0)).unwrap();
        assert_eq!(report.quarantined, 1);
        assert!(!has(&a, "b1"));
        // One under A's own id, which only a copy of A can have made, is refused too.
        let mut own_copy = open(b'A');
        own_copy.insert("notes", &note("a1")).unwrap();
        let report = a
            .quarantine_received(&own_entries(&own_copy), false)
            .unwrap();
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
        let report = a.quarantine_received(&own_entries(&b), false).unwrap();
        assert_eq!((report.quarantined, report.refused), (0, 0));
        assert_eq!(
            a.quarantine_counts().unwrap().2,
            Vec::<crate::DeviceId>::new()
        );
        let report = a.quarantine_received(&own_entries(&copy), false).unwrap();
        assert_eq!((report.quarantined, report.refused), (0, 1));
        assert_eq!(a.quarantine_counts().unwrap().2, [b.device_id()]);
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
        let report = a.quarantine_received(&own_entries(&b), false).unwrap();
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
            a.quarantine_counts().unwrap().2,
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
        assert_eq!(a.quarantine_counts().unwrap().2, [b.device_id()]);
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
        assert_eq!(a.late(&[]).unwrap().quarantined, 0);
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
    fn late_frontiers_that_do_not_read_are_replaced_by_the_next_late() {
        let mut a = open(b'A');
        crate::database::set_meta(&a.conn, "lateFrontiers", vec![0xff_u8]).unwrap();
        let error = a.cutoff([7; 16], Some(0)).unwrap_err();
        assert_eq!(error.kind(), crate::ErrorKind::Storage);
        a.late(&[]).unwrap();
        a.cutoff([7; 16], Some(0)).unwrap();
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

    #[test]
    fn late_transactions_go_and_come_back_and_own_ones_move_to_a_new_id() {
        let mut b = open(b'B');
        b.insert("notes", &note("b1")).unwrap();
        let mut c = open(b'C');
        c.insert("notes", &note("c1")).unwrap();
        let mut a = open(b'A');
        a.insert("notes", &note("a1")).unwrap();
        let old_id = a.device_id();
        a.apply(&own_entries(&b)).unwrap();
        a.apply(&own_entries(&c)).unwrap();

        // Neither A's nor C's write saw B's, which a frontier names.
        let frontier = BTreeMap::from([(b.device_id(), 1)]);
        let report = a.late(std::slice::from_ref(&frontier)).unwrap();
        assert_eq!((report.quarantined, report.own), (2, true));
        assert_ne!(a.device_id(), old_id);
        assert!(has(&a, "b1") && !has(&a, "a1") && !has(&a, "c1"));
        assert_eq!(reasons(&a), ["late", "late"]);
        // A frontier that names A's old id at its write leaves A's write in place.
        let with_a = BTreeMap::from([(b.device_id(), 1), (old_id, 1)]);
        let report = a.late(&[with_a]).unwrap();
        assert_eq!((report.quarantined, report.taken_back), (0, 1));
        assert!(has(&a, "a1") && !has(&a, "c1"));

        let report = a.late(&[]).unwrap();
        assert_eq!((report.quarantined, report.taken_back), (0, 1));
        assert!(has(&a, "a1") && has(&a, "c1"));
        a.check_derived_tables().unwrap();
        // A writes on under its new id.
        a.insert("notes", &note("a2")).unwrap();
        a.check_derived_tables().unwrap();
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
        a.late(&[BTreeMap::from([(b.device_id(), 1)])]).unwrap();
        assert!(!has(&a, "b1") && !has(&a, "c1"));
        a.close().unwrap();

        let mut a = open_at(Location::File(Path::new(&path)), &platform);
        assert!(!has(&a, "b1") && !has(&a, "c1"));
        // The cut-off still excludes B's write, and C's saw nothing of it: lifting the frontier
        // brings C's back only.
        let report = a.late(&[]).unwrap();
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
