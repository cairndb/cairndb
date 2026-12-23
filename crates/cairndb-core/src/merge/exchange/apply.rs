//! Applying received entries (`spec/storage.md` section 9.2): one SQLite transaction per call,
//! a savepoint per entry, and the live queries told once at the end.

#![cfg_attr(
    not(feature = "raw-entries"),
    allow(
        dead_code,
        unused_imports,
        reason = "the calls that use it need `raw-entries`"
    )
)]

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, params};

use super::entry::{Received, ReceivedWrite, decode};
use super::queue::Queue;
use super::set_aside::{Replaces, Rules};
use super::{ApplyReport, Entry, ToCompute, encoding};
use crate::database::{Database, Durability, set_meta};
use crate::error::{Error, ErrorKind, Result, err};
use crate::merge::clock::{self, WallCache};
use crate::schema::chain::CollectionId;
use crate::sort::{sort, sort_by_key};
use crate::storage::{derived, kind};

/// The records a taken-in entry touched.
pub(super) type TouchedRecords = BTreeSet<(CollectionId, String)>;

/// What [`Database::in_received_transaction`] does with the work done before an error.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Partly {
    /// Committed: each entry had its own savepoint.
    Kept,
    /// Rolled back.
    Undone,
}

/// What became of one entry.
enum Outcome {
    Applied(TouchedRecords),
    AlreadyHeld,
    HeldBack,
    Excluded,
    Refused(Error),
}

impl Database {
    /// Applies entries from other devices. Each entry is taken in whole or not at all: the
    /// call runs in one SQLite transaction, with a savepoint per entry. Entries this device
    /// already holds are ignored; entries that must wait for others are held back and not
    /// stored; entries that fail a check are refused (`spec/storage.md` section 5.5). The order
    /// of `entries` does not matter: entries held back by others in the list are tried again
    /// once those are in.
    ///
    /// **Unstable**: for tests and experiments, until sync between devices is built in a
    /// later version. It may change or go in any version, without notice.
    ///
    /// Only with the core's `raw-entries` feature (which `sync` turns on): entries hold
    /// attachment keys and addresses, which no app-facing call gives (`spec/data-model.md`
    /// section 4.1).
    ///
    /// # Errors
    ///
    /// `invalidValue` if the database was opened with [`Durability::Normal`]: a power cut
    /// could lose received transactions while the device keeps its id, so a database that
    /// takes in other devices' transactions must be opened with [`Durability::Full`]
    /// (`spec/storage.md` section 4.5). Nothing is taken in.
    ///
    /// `storage` or `storageFull` if SQLite or the platform fails. The entries taken in before
    /// the failure stay stored, unless SQLite itself rolled the whole transaction back (as it
    /// may when the storage is full), or the records they touched could not be computed, at the
    /// end of the call or, in a call that touches many records, part way through it: then none
    /// of them is. Either way, sending the same entries again is safe: those already held are
    /// ignored. A refused entry is not an error of this call: it is listed in the report.
    ///
    /// Live queries get at most one update for the whole call, after the entries are in.
    #[cfg(feature = "raw-entries")]
    pub fn apply(&mut self, entries: &[Entry]) -> Result<ApplyReport> {
        if self.durability == Durability::Normal {
            return err(
                ErrorKind::InvalidValue,
                "a database opened with durability normal cannot take in other devices' \
                 transactions: open it with durability full",
            );
        }
        let report = self.apply_entries(entries);
        if let Ok(report) = &report {
            self.log_apply(report);
        }
        // Live queries are told once for the whole call, even if it failed part way
        // (`spec/query.md` section 11).
        let touched = std::mem::take(&mut self.live.pending);
        self.notify_live(&touched);
        report
    }

    fn log_apply(&self, report: &ApplyReport) {
        use crate::log::{LogLevel, describe_error};
        self.log(LogLevel::Debug, "applied", |_| {
            format!(
                "applied {} entries; {} held already, {} held back, {} excluded, {} refused",
                report.applied,
                report.already_held,
                report.held_back,
                report.excluded,
                report.refused.len()
            )
        });
        if !report.refused.is_empty() {
            self.log(LogLevel::Warn, "refused", |data| {
                let errors: Vec<String> = report
                    .refused
                    .iter()
                    .map(|(_, e)| describe_error(e, data))
                    .collect();
                format!("refused {} entries: {}", errors.len(), errors.join(", "))
            });
        }
    }

    /// Applies the entries in one SQLite transaction, and commits what was taken in even if an
    /// entry fails: each entry has its own savepoint (`spec/storage.md` section 9.2).
    fn apply_entries(&mut self, entries: &[Entry]) -> Result<ApplyReport> {
        if entries.is_empty() {
            return Ok(ApplyReport::default());
        }
        self.in_received_transaction(Partly::Kept, |db, touched| {
            let mut report = db.apply_in_transaction(entries, touched)?;
            // A quarantined transaction may have waited for one of these, and one held back
            // here for it in turn.
            while db.take_back_waiting(touched)? && report.held_back > 0 {
                let again = db.apply_in_transaction(entries, touched)?;
                report = ApplyReport {
                    applied: report.applied + again.applied,
                    already_held: report.already_held,
                    ..again
                };
            }
            Ok(report)
        })
    }

    /// Runs `work` in one SQLite transaction that takes in received transactions. If `work`
    /// fails, what it did before is kept or undone as `partly` says; if computing the records
    /// it left ([`Database::to_compute`]) fails, all of it is undone whatever `partly` says.
    /// The records `work` lists as touched are given to the live queries once it commits.
    pub(super) fn in_received_transaction<T>(
        &mut self,
        partly: Partly,
        work: impl FnOnce(&mut Self, &mut Vec<TouchedRecords>) -> Result<T>,
    ) -> Result<T> {
        let clock = self.clock;
        let reports = self.report_counts();
        let mut touched = Vec::new();
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        self.to_compute = ToCompute::default();
        let mut result = work(self, &mut touched);
        // A computation of the waiting records that failed part way left derived rows that do
        // not match the log: nothing of the call may be kept.
        let mut undone = result.is_err() && (partly == Partly::Undone || self.to_compute.failed);
        // The records the taken-in transactions left are computed once each, before the commit
        // (`spec/storage.md` section 9.2). Without them the derived rows would not match the
        // log: if that fails, nothing of the call is stored.
        if !undone
            && !self.conn.is_autocommit()
            && let Err(error) = self.compute_received()
        {
            undone = true;
            result = result.and(Err(error));
        }
        self.to_compute = ToCompute::default();
        // Once it is to be undone, it is never committed, even if the rollback fails: SQLite
        // then rolls it back when the connection closes, or the file is opened again.
        if undone && !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
        // SQLite may also have rolled the whole transaction back itself after an error (a full
        // storage, an I/O error): nothing of the call is stored then either.
        let ended = if undone || self.conn.is_autocommit() {
            err(
                ErrorKind::Storage,
                "the transaction of the entries was rolled back",
            )
        } else {
            self.conn.execute_batch("COMMIT").map_err(|error| {
                if !self.conn.is_autocommit() {
                    let _ = self.conn.execute_batch("ROLLBACK");
                }
                Error::from(error)
            })
        };
        match ended {
            Ok(()) => {
                // A received write can change anything in its record, even bring it back.
                for (collection, key) in touched.iter().flatten() {
                    self.live.pending.whole(*collection, key);
                }
                result
            }
            Err(error) => {
                self.clock = clock;
                self.drop_reports_since(reports);
                // The first error says what went wrong; a failed commit is the error of a call
                // that otherwise went well.
                result.and(Err(error))
            }
        }
    }

    /// How many migration and custom rule failures are waiting for the app.
    fn report_counts(&self) -> (usize, usize) {
        (
            self.migrations.failures.borrow().len(),
            self.rule_failures.borrow().len(),
        )
    }

    /// Drops the failure reports added since [`Database::report_counts`] gave `counts`: their
    /// rows were rolled back, and the entries will be sent and reported again.
    fn drop_reports_since(&self, (migration, rule): (usize, usize)) {
        self.migrations.failures.borrow_mut().truncate(migration);
        self.rule_failures.borrow_mut().truncate(rule);
    }

    pub(super) fn apply_in_transaction(
        &mut self,
        entries: &[Entry],
        touched: &mut Vec<TouchedRecords>,
    ) -> Result<ApplyReport> {
        let mut report = ApplyReport::default();
        // Each entry needs the writes before it: its sender's earlier writes and those its
        // `saw` names. An entry is tried once, when this device holds all of them, and each
        // sender's entries in the order of their write numbers. An entry waits for one need
        // at a time, and is looked at again only when that need is met, where it goes on from
        // the next need; so the work and the memory grow with the size of the list, whatever
        // order it comes in. Only the needs are kept from this first decoding; an entry is
        // decoded again when it is tried, so that at most one decoded entry is held at a time.
        //
        // An entry refused whatever else this device holds (a transaction it holds already
        // or under ids it holds, one of a refused sender, under this device's own or local
        // id, or whose `saw` names the local id) is tried at once, so that it is refused, not
        // held back, in the order of the checks of `spec/storage.md` section 5.5.
        let mut queue = Queue::new(entries.len());
        let mut undecodable = 0;
        let mut first_ready = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            let received = match decode(&entry.bytes) {
                Ok(received) => received,
                Err(error) => {
                    report.refused.push((index, error));
                    undecodable += 1;
                    continue;
                }
            };
            let refused_anyway = received.first
                <= self.held_number(&mut queue.held, received.device)?
                || received.device == self.local.id
                || received.device == self.device
                || received.saw.iter().any(|(id, _)| *id == self.local.id)
                || self.sender_refused(&mut queue.refused, received.device)?;
            queue.needs[index] = std::iter::once((received.device, received.first - 1))
                .chain(received.saw.iter().copied())
                .collect();
            if refused_anyway || self.next_need(&mut queue, index)? {
                queue.queued[index] = true;
                first_ready.push((received.device, received.first, index));
            } else {
                queue
                    .unready
                    .entry(received.device)
                    .or_default()
                    .push(index);
            }
        }
        sort(&mut first_ready);
        queue
            .ready
            .extend(first_ready.into_iter().map(|(_, _, index)| index));
        let rules = Rules::read(&self.conn, Replaces::Nothing, &std::cell::Cell::new(false))?;
        let mut walls = WallCache::default();
        let mut tried = 0;
        while let Some(index) = queue.ready.pop_front() {
            tried += 1;
            queue.needs[index] = Vec::new();
            #[cfg(test)]
            self.apply_tries.set(self.apply_tries.get() + 1);
            let reports = self.report_counts();
            // It decoded in the first pass, so this cannot fail.
            let received = decode(&entries[index].bytes)?;
            let outcome = self
                .apply_one(&received, &rules, &mut walls)
                .inspect_err(|_| {
                    // The entry's savepoint was rolled back, and with it what it reported.
                    self.drop_reports_since(reports);
                })?;
            match outcome {
                Outcome::Applied(records) => {
                    touched.push(records);
                    report.applied += 1;
                    walls.taken_in(
                        received.device,
                        received.first,
                        received.writes.iter().map(|w| w.wall),
                    );
                    queue.held.insert(received.device, received.last);
                    // The entries waiting for these writes go on to their next need.
                    let met = queue.met(received.device, received.last);
                    let mut woken = Vec::new();
                    for waiter in met {
                        if !queue.queued[waiter] && self.next_need(&mut queue, waiter)? {
                            queue.queued[waiter] = true;
                            woken.push(waiter);
                        }
                    }
                    // In write-number order, as in the first pass: an entry that reuses write
                    // ids is refused before a later one of the same sender is tried, wherever
                    // each is in the list.
                    sort_by_key(&mut woken, |i| queue.order(*i));
                    queue.ready.extend(woken);
                }
                Outcome::AlreadyHeld => report.already_held += 1,
                // Its needs met, it is still held back if an entry of the list overlapped its
                // writes without being taken in; it waits for a later call.
                Outcome::HeldBack => report.held_back += 1,
                Outcome::Excluded => report.excluded += 1,
                Outcome::Refused(error) => {
                    // A sender that reused write ids is refused for good, and so are its
                    // entries that still wait: they are tried now, to be refused too.
                    if error.kind() == ErrorKind::WriteIdReused
                        && let Some(later) = queue.unready.remove(&received.device)
                    {
                        let mut woken: Vec<usize> =
                            later.into_iter().filter(|i| !queue.queued[*i]).collect();
                        for waiter in &woken {
                            queue.queued[*waiter] = true;
                        }
                        sort_by_key(&mut woken, |i| queue.order(*i));
                        queue.ready.extend(woken);
                    }
                    report.refused.push((index, error));
                }
            }
        }
        // The entries never tried still wait for writes this device lacks.
        report.held_back += entries.len() - tried - undecodable;
        sort_by_key(&mut report.refused, |(index, _)| *index);
        Ok(report)
    }

    /// Takes in one received transaction as [`Database::apply`] would, for a caller that needs
    /// it taken in now: any other outcome is an error, `invalidValue` unless a check of
    /// `spec/storage.md` section 5.5 refused it. A transaction this device already holds, the
    /// same one, passes only when `held_ok`.
    pub(super) fn take_in_now(
        &mut self,
        received: &Received,
        rules: &Rules,
        walls: &mut WallCache,
        held_ok: bool,
    ) -> Result<()> {
        let not_now = |why: &str| Err(Error::new(ErrorKind::InvalidValue, why.to_owned()));
        match self.apply_one(received, rules, walls)? {
            Outcome::Applied(_) => {
                walls.taken_in(
                    received.device,
                    received.first,
                    received.writes.iter().map(|w| w.wall),
                );
                Ok(())
            }
            Outcome::AlreadyHeld if held_ok => Ok(()),
            Outcome::AlreadyHeld => not_now("a transaction given twice"),
            Outcome::HeldBack => not_now(
                "a transaction before the writes it follows: the transactions are out of order or \
                 one is missing",
            ),
            Outcome::Excluded => not_now("a transaction the cut-offs or late frontiers exclude"),
            Outcome::Refused(error) => Err(error),
        }
    }

    fn apply_one(
        &mut self,
        received: &Received,
        rules: &Rules,
        walls: &mut WallCache,
    ) -> Result<Outcome> {
        let sender: Option<(i64, i64, bool)> = self
            .conn
            .prepare_cached("SELECT dev, held, refused FROM cairn_devices WHERE id = ?1")?
            .query_row([received.device.to_vec()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0))
            })
            .optional()?;
        let (sender_dev, held, refused) =
            sender.map_or((None, 0, false), |(d, h, r)| (Some(d), h, r));
        // The local id never leaves this device (`spec/storage.md` section 4.7): a transaction
        // under it, or one that saw it, was not made by a device with this database.
        if received.device == self.local.id {
            return Ok(Outcome::Refused(Error::new(
                ErrorKind::WriteIdReused,
                "a transaction under this device's local id",
            )));
        }
        if received.saw.iter().any(|(id, _)| *id == self.local.id) {
            return Ok(Outcome::Refused(encoding(
                "`saw` holds this device's local id",
            )));
        }
        if received.first <= held {
            let same: Option<(i64, Vec<u8>)> = self
                .conn
                .prepare_cached(
                    "SELECT last, digest FROM cairn_transactions WHERE dev = ?1 AND first = ?2",
                )?
                .query_row(params![sender_dev, received.first], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()?;
            if same.is_some_and(|(last, digest)| {
                last == received.last && digest == received.digest.as_slice()
            }) {
                // A copy of a transaction held before any refusal is ignored, not refused
                // (`spec/storage.md` section 5.5).
                return Ok(Outcome::AlreadyHeld);
            }
            // This device never refuses its own id: its writes are its own log.
            if sender_dev != Some(self.device_row) {
                self.conn.execute(
                    "UPDATE cairn_devices SET refused = 1 WHERE dev = ?1",
                    [sender_dev],
                )?;
            }
            return Ok(Outcome::Refused(Error::new(
                ErrorKind::WriteIdReused,
                "a transaction uses write ids this device holds for a different transaction",
            )));
        }
        if refused {
            return Ok(Outcome::Refused(Error::new(
                ErrorKind::WriteIdReused,
                "an earlier transaction of this device reused write ids; its writes are refused",
            )));
        }
        if received.device == self.device {
            // Only this device writes under its id: a transaction it does not hold was made
            // by a copy of this database.
            return Ok(Outcome::Refused(Error::new(
                ErrorKind::WriteIdReused,
                "a transaction under this device's own id that it did not make",
            )));
        }
        if received.first != held + 1 {
            return Ok(Outcome::HeldBack);
        }
        if let Some(outcome) = self.set_aside_outcome(sender_dev, received, rules)? {
            return Ok(outcome);
        }
        for (device, number) in &received.saw {
            let held: i64 = self
                .conn
                .prepare_cached("SELECT held FROM cairn_devices WHERE id = ?1")?
                .query_row([device.to_vec()], |r| r.get(0))
                .optional()?
                .unwrap_or(0);
            if held < *number {
                return Ok(Outcome::HeldBack);
            }
        }
        if received.schema <= self.version && received.hash != self.chain.hash(received.schema) {
            return Ok(Outcome::Refused(Error::new(
                ErrorKind::SchemaMismatch,
                format!(
                    "the transaction was made under another schema version {}",
                    received.schema
                ),
            )));
        }
        if let Err(error) = self.check_values(received, walls) {
            return Ok(Outcome::Refused(error));
        }
        let touched = self.take_in(received)?;
        Ok(Outcome::Applied(touched))
    }

    /// What becomes of a transaction at `held + 1` that sync's quarantine concerns: refused if
    /// it reuses the write ids of a different quarantined one, excluded if the kept rules
    /// exclude it (`spec/storage.md` sections 5.5 and 5.7). `None` if neither.
    fn set_aside_outcome(
        &self,
        sender_dev: Option<i64>,
        received: &Received,
        rules: &Rules,
    ) -> Result<Option<Outcome>> {
        // `held` stops below a device's lowest quarantined transaction: another transaction
        // under those write ids reuses them, as with a transaction held already.
        if let Some(dev) = sender_dev
            && self.quarantined_differs(dev, received)?
        {
            self.conn
                .execute("UPDATE cairn_devices SET refused = 1 WHERE dev = ?1", [dev])?;
            return Ok(Some(Outcome::Refused(Error::new(
                ErrorKind::WriteIdReused,
                "a transaction uses write ids of a different, quarantined transaction",
            ))));
        }
        // A transaction sync's cut-offs or late frontiers exclude is not taken in until they
        // no longer do (`spec/storage.md` section 5.7); those that depend on it wait for it.
        // Nor is one that did not see what compaction removed (section 5.8): its merge could
        // need a removed write.
        if rules
            .excludes(
                received.device,
                received.first,
                received.last,
                &received.saw.iter().copied().collect(),
                true,
            )
            .is_some()
        {
            return Ok(Some(Outcome::Excluded));
        }
        Ok(None)
    }

    /// Whether `cairn_quarantine` holds, for device row `dev`, a transaction from the same
    /// first write number as `received` with another digest.
    fn quarantined_differs(&self, dev: i64, received: &Received) -> Result<bool> {
        let body: Option<Vec<u8>> = self
            .conn
            .prepare_cached("SELECT body FROM cairn_quarantine WHERE dev = ?1 AND first = ?2")?
            .query_row(params![dev, received.first], |r| r.get(0))
            .optional()?;
        Ok(body.is_some_and(|body| {
            <sha2::Sha256 as sha2::Digest>::digest(&body).as_slice() != received.digest.as_slice()
        }))
    }

    /// Stores a received transaction and updates the records it touched by the shortcut where
    /// it covers them (`spec/storage.md` section 9.2), inside a savepoint of the SQLite
    /// transaction [`Database::in_received_transaction`] holds. The other records wait in
    /// [`Database::to_compute`], which that call computes before it commits. Returns the
    /// records it touched.
    fn take_in(&mut self, received: &Received) -> Result<TouchedRecords> {
        let savepoint = Savepoint::begin(&self.conn)?;
        let mut add_device = self
            .conn
            .prepare_cached("INSERT OR IGNORE INTO cairn_devices (id, held) VALUES (?1, 0)")?;
        add_device.execute([received.device.to_vec()])?;
        for (device, _) in &received.saw {
            add_device.execute([device.to_vec()])?;
        }
        drop(add_device);
        let dev: i64 = self.conn.query_row(
            "SELECT dev FROM cairn_devices WHERE id = ?1",
            [received.device.to_vec()],
            |r| r.get(0),
        )?;
        self.conn.execute(
            "INSERT INTO cairn_transactions (dev, first, last, saw, schema, hash, digest)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                dev,
                received.first,
                received.last,
                received.saw_bytes,
                received.schema,
                received.hash.to_vec(),
                received.digest.to_vec()
            ],
        )?;
        let txn = self.conn.last_insert_rowid();
        let mut clock = self.clock;
        let mut touched = BTreeSet::new();
        // Each record's write and its number, while the record has one write in the transaction.
        let mut only_writes: BTreeMap<(CollectionId, &str), Option<(i64, &ReceivedWrite)>> =
            BTreeMap::new();
        for (number, write) in (received.first..).zip(&received.writes) {
            only_writes
                .entry((write.collection, write.key.as_str()))
                .and_modify(|only| *only = None)
                .or_insert(Some((number, write)));
            self.conn
                .prepare_cached(
                    "INSERT INTO cairn_writes (dev, number, txn, wall, count, kind, collection, key, onDelete)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                )?
                .execute(params![
                    dev,
                    number,
                    txn,
                    write.wall,
                    write.count,
                    write.kind,
                    write.collection,
                    write.key,
                    write.on_delete
                ])?;
            self.store_changes(dev, number, write)?;
            // The clock on receiving a write (`spec/merge-rules.md` section 3.2).
            clock = clock::follow(clock, (write.wall, write.count));
            touched.insert((write.collection, write.key.clone()));
        }
        self.conn.execute(
            "UPDATE cairn_devices SET held = ?1 WHERE dev = ?2",
            params![received.last, dev],
        )?;
        set_meta(&self.conn, "clockWall", clock.0)?;
        set_meta(&self.conn, "clockCount", clock.1)?;
        // A record the shortcut does not cover is computed from its whole log once, at the end
        // of the SQLite transaction; until then a later write of it cannot take the shortcut
        // either, since its derived rows do not show this one.
        let saw = SawMap::of(received);
        let mut to_compute = Vec::new();
        for (&(collection, key), only) in &only_writes {
            let edited = match only {
                Some((number, write)) if !self.to_compute.holds(collection, key) => {
                    self.received_edit(&saw, dev, *number, write)?
                }
                _ => false,
            };
            if !edited {
                to_compute.push((collection, key.to_owned()));
            }
        }
        let named = received
            .writes
            .iter()
            .flat_map(|w| &w.attachments)
            .map(|a| crate::attachment::address_of(&a.value))
            .collect::<Result<Vec<_>>>()?;
        savepoint.release()?;
        for (collection, key) in to_compute {
            self.to_compute.record(collection, key);
        }
        for address in named.into_iter().flatten() {
            self.to_compute.name(address);
        }
        self.clock = clock;
        if self.to_compute.is_full() {
            self.compute_received()?;
        }
        Ok(touched)
    }

    /// Stores a received write's changes and attachment changes, under its device row `dev`
    /// and write number.
    fn store_changes(&self, dev: i64, number: i64, write: &ReceivedWrite) -> Result<()> {
        for change in &write.changes {
            let rule = change
                .rule
                .as_deref()
                .map(|name| self.rule_number_by_name(name))
                .transpose()?;
            self.conn
                .prepare_cached(
                    "INSERT INTO cairn_changes (dev, number, field, op, rule, value)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?
                .execute(params![
                    dev,
                    number,
                    change.field,
                    change.op,
                    rule,
                    change.value
                ])?;
        }
        for attachment in &write.attachments {
            let rule = self.rule_number_by_name(&attachment.rule)?;
            self.conn
                .prepare_cached(
                    "INSERT INTO cairn_attachment_changes (dev, number, id, rule, value, address)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?
                .execute(params![
                    dev,
                    number,
                    attachment.id,
                    rule,
                    attachment.value,
                    crate::attachment::address_of(&attachment.value)?.map(|a| a.to_vec())
                ])?;
        }
        Ok(())
    }

    /// Updates the derived rows of the record of `write`, number `number` of `received` and
    /// its only write to that record, by the shortcut of `spec/storage.md` section 9.1 if it
    /// covers the write ([`derived::received_edit`]): the write was made under the running
    /// schema version, and saw every write of its record this device holds. Returns `false`,
    /// having changed nothing, if not.
    fn received_edit(
        &self,
        saw: &SawMap<'_>,
        dev: i64,
        number: i64,
        write: &ReceivedWrite,
    ) -> Result<bool> {
        if write.kind != kind::UPDATE
            || saw.received.schema != self.version
            || !write.attachments.is_empty()
        {
            return Ok(false);
        }
        let Some(view) = self.view_by_id(write.collection) else {
            return Ok(false);
        };
        if !self.saw_every_write(saw, dev, number, write)? {
            return Ok(false);
        }
        let changes = write
            .changes
            .iter()
            .map(|c| (c.field, c.op, c.value.as_slice()));
        derived::received_edit(self, &view, &write.key, write.kind, changes, dev)
    }

    /// Whether `write`, number `number` of `received` from device row `dev`, saw every write of
    /// its record this device holds (`spec/storage.md` section 5.4). Reads the highest write
    /// number of each device that wrote to the record: two index lookups per device, however
    /// many writes the record has.
    fn saw_every_write(
        &self,
        saw: &SawMap<'_>,
        dev: i64,
        number: i64,
        write: &ReceivedWrite,
    ) -> Result<bool> {
        let mut after = i64::MIN;
        loop {
            let writer: Option<i64> = self
                .conn
                .prepare_cached(NEXT_WRITER_OF_RECORD)?
                .query_row(params![write.collection, write.key, after], |r| r.get(0))?;
            let Some(writer) = writer else {
                return Ok(true);
            };
            let highest: i64 = self
                .conn
                .prepare_cached(HIGHEST_WRITE_OF_RECORD)?
                .query_row(params![write.collection, write.key, writer], |r| r.get(0))?;
            // A write saw the earlier writes of its own device, and those `saw` names.
            let seen = if writer == dev {
                number
            } else {
                let id: Vec<u8> = self
                    .conn
                    .prepare_cached("SELECT id FROM cairn_devices WHERE dev = ?1")?
                    .query_row([writer], |r| r.get(0))?;
                saw.seen_of(&id)
            };
            if highest > seen {
                return Ok(false);
            }
            after = writer;
        }
    }
}

/// A received transaction's `saw`, by device id, for [`Database::saw_every_write`]. That check
/// reads it as the full computation does ([`crate::merge::record_log`]), and relies on what
/// `decode` and the checks of `spec/storage.md` section 5.5 make sure of before an entry is taken
/// in: `saw` names each device at most once, never names the sender (whose earlier writes the
/// write saw by their numbers), and names no write this device lacks (each number is at most
/// the device's `held`). So a writer `saw` does not name saw none of that writer's writes.
struct SawMap<'r> {
    received: &'r Received,
    by_id: BTreeMap<&'r [u8], i64>,
}

impl<'r> SawMap<'r> {
    fn of(received: &'r Received) -> Self {
        let by_id: BTreeMap<&[u8], i64> = received
            .saw
            .iter()
            .map(|(id, number)| (id.as_slice(), *number))
            .collect();
        debug_assert_eq!(
            by_id.len(),
            received.saw.len(),
            "`saw` names a device twice"
        );
        debug_assert!(
            !by_id.contains_key(received.device.as_slice()),
            "`saw` names the sender"
        );
        Self { received, by_id }
    }

    /// The highest write number of device `id` the transaction saw, or 0.
    fn seen_of(&self, id: &[u8]) -> i64 {
        self.by_id.get(id).copied().unwrap_or(0)
    }
}

/// The lowest device row above `?3` with a write to the record (`?1`, `?2`). The index
/// `cairn_writes_record` holds `dev` and `number` after the record, as the key of
/// `cairn_writes`: one lookup.
const NEXT_WRITER_OF_RECORD: &str =
    "SELECT min(dev) FROM cairn_writes WHERE collection = ?1 AND key = ?2 AND dev > ?3";

/// The highest write number of device row `?3` to the record (`?1`, `?2`): one lookup in
/// `cairn_writes_record`.
const HIGHEST_WRITE_OF_RECORD: &str =
    "SELECT max(number) FROM cairn_writes WHERE collection = ?1 AND key = ?2 AND dev = ?3";

/// A savepoint for one received entry, inside the SQLite transaction of an `apply` call: rolled
/// back unless released, so the entry is stored whole or not at all.
struct Savepoint<'c> {
    conn: &'c Connection,
    done: bool,
}

impl<'c> Savepoint<'c> {
    fn begin(conn: &'c Connection) -> Result<Self> {
        conn.execute_batch("SAVEPOINT entry")?;
        Ok(Self { conn, done: false })
    }

    fn release(mut self) -> Result<()> {
        self.conn.execute_batch("RELEASE entry")?;
        self.done = true;
        Ok(())
    }
}

impl Drop for Savepoint<'_> {
    fn drop(&mut self) {
        // If SQLite already rolled the whole transaction back, there is no savepoint left, and
        // `apply` finds the connection out of its transaction.
        if !self.done && !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK TO entry; RELEASE entry");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use crate::merge::exchange::Entry;
    use crate::merge::exchange::entry::WRITES_OF_TRANSACTION;
    use crate::{Database, DeviceId, ErrorKind, Location, Schema, TestPlatform, Value};

    fn schema() -> Schema {
        Schema::parse(
            r#"{"version": 1, "collections": {"notes": {"primaryKey": "id",
                "fields": {"id": {"type": "string"}, "text": {"type": "string"},
                    "likes": {"type": "counter"}}}}}"#,
        )
        .unwrap()
    }

    fn open(device: u8) -> (Database, Arc<TestPlatform>) {
        let platform =
            Arc::new(TestPlatform::new(1_000, u64::from(device)).with_device_byte(device));
        let db = Database::open(
            Location::Memory,
            "test",
            &[schema()],
            Box::new(Arc::clone(&platform)),
        )
        .unwrap();
        (db, platform)
    }

    fn note(id: &str) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("id".to_owned(), Value::from(id)),
            ("text".to_owned(), Value::from(id)),
        ])
    }

    fn text_of(text: &str) -> BTreeMap<String, Value> {
        BTreeMap::from([("text".to_owned(), Value::from(text))])
    }

    /// Device A's three inserts, `first`, `bad` and `last`, one per transaction, made at times
    /// 2,000, 3,000 and 4,000; device B, whose own clock stands at 500; and A's device id.
    fn three_entries() -> (Vec<Entry>, Database, DeviceId) {
        let (mut a, a_platform) = open(b'A');
        for (key, time) in [("first", 2_000), ("bad", 3_000), ("last", 4_000)] {
            a_platform.set_time(time);
            a.insert("notes", &note(key)).unwrap();
        }
        let entries = a.entries_since(&BTreeMap::new()).unwrap();
        assert_eq!(entries.len(), 3);
        let (b, b_platform) = open(b'B');
        b_platform.set_time(500);
        (entries, b, a.device_id())
    }

    /// The time B gives its own next write: its clock, or 500 if it saw nothing later.
    fn next_write_time(b: &mut Database) -> i64 {
        b.insert("notes", &note("mine")).unwrap();
        let time = b.history("notes", "mine").unwrap().last().unwrap().time;
        b.delete("notes", "mine").unwrap();
        time
    }

    fn held_of(b: &Database, a: DeviceId) -> u64 {
        b.version_vector().unwrap().get(&a).copied().unwrap_or(0)
    }

    #[test]
    fn a_failing_entry_keeps_the_entries_before_it() {
        let (entries, mut b, a_device) = three_entries();
        // The second entry fails part way, after its write row is in: SQLite undoes the
        // statement, and the savepoint undoes the rest of the entry.
        b.conn
            .execute_batch(
                "CREATE TEMP TRIGGER fail BEFORE INSERT ON cairn_changes
                 WHEN NEW.value = x'63626164' BEGIN SELECT RAISE(ABORT, 'refused here'); END",
            )
            .unwrap();
        let error = b.apply(&entries).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Storage);
        assert!(error.message().contains("refused here"), "{error}");
        assert!(b.get("notes", "first").unwrap().is_some());
        assert!(b.get("notes", "bad").unwrap().is_none());
        assert!(b.get("notes", "last").unwrap().is_none());
        let writes: i64 = b
            .conn
            .query_row(
                "SELECT count(*) FROM cairn_writes WHERE key = 'bad'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(writes, 0, "nothing of the failed entry is stored");
        assert!(b.conn.is_autocommit());
        assert_eq!(held_of(&b, a_device), 1);
        b.check_derived_tables().unwrap();
        // The clock moved for the first entry only.
        assert_eq!(next_write_time(&mut b), 2_000);

        // Sent again once the fault is gone, the rest goes in.
        b.conn.execute_batch("DROP TRIGGER fail").unwrap();
        let report = b.apply(&entries).unwrap();
        assert_eq!((report.applied, report.already_held), (2, 1));
        assert!(b.get("notes", "last").unwrap().is_some());
        b.check_derived_tables().unwrap();
        assert_eq!(next_write_time(&mut b), 4_000);
    }

    #[test]
    fn a_failure_that_rolls_back_the_whole_transaction_keeps_nothing() {
        let (entries, mut b, a_device) = three_entries();
        // As SQLite may do itself when the storage is full.
        b.conn
            .execute_batch(
                "CREATE TEMP TRIGGER fail BEFORE INSERT ON cairn_changes
                 WHEN NEW.value = x'63626164' BEGIN SELECT RAISE(ROLLBACK, 'rolled back'); END",
            )
            .unwrap();
        let error = b.apply(&entries).unwrap_err();
        assert!(error.message().contains("rolled back"), "{error}");
        assert!(b.conn.is_autocommit());
        assert!(b.get("notes", "first").unwrap().is_none());
        assert_eq!(held_of(&b, a_device), 0);
        b.check_derived_tables().unwrap();
        assert_eq!(
            next_write_time(&mut b),
            500,
            "the clock is as before the call"
        );

        b.conn.execute_batch("DROP TRIGGER fail").unwrap();
        let report = b.apply(&entries).unwrap();
        assert_eq!(report.applied, 3);
        assert_eq!(held_of(&b, a_device), 3);
        b.check_derived_tables().unwrap();
    }

    #[test]
    fn a_full_storage_during_apply_leaves_the_database_consistent() {
        let (mut a, _) = open(b'A');
        a.insert("notes", &note("small")).unwrap();
        let mut big = note("big");
        big.insert("text".to_owned(), Value::from("x".repeat(200_000)));
        a.insert("notes", &big).unwrap();
        let entries = a.entries_since(&BTreeMap::new()).unwrap();
        let (mut b, _) = open(b'B');
        let pages: i64 = b
            .conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap();
        b.conn
            .pragma_update(None, "max_page_count", pages + 4)
            .unwrap();
        let error = b.apply(&entries).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::StorageFull);
        assert!(b.conn.is_autocommit());
        assert!(b.get("notes", "big").unwrap().is_none());
        // Whether SQLite kept the call's transaction or rolled it back, what is stored agrees.
        let small = b.get("notes", "small").unwrap().is_some();
        assert_eq!(held_of(&b, a.device_id()), u64::from(small));
        b.check_derived_tables().unwrap();
        b.conn
            .pragma_update(None, "max_page_count", 1_000_000)
            .unwrap();
        b.apply(&entries).unwrap();
        assert!(b.get("notes", "big").unwrap().is_some());
        b.check_derived_tables().unwrap();
    }

    /// Parts of `max_bytes` give the same entries as all at once, in the same order; a part
    /// holds one entry even when it is larger; entries written between parts come later; a
    /// version vector leaves out what it holds in every part.
    #[test]
    fn entries_come_in_parts_of_at_most_max_bytes() {
        let (mut a, _) = open(b'A');
        for key in ["k1", "k2", "k3", "k4", "k5"] {
            a.insert("notes", &note(key)).unwrap();
        }
        let all = a.entries_since(&BTreeMap::new()).unwrap();
        let size = all[0].as_bytes().len();
        let pages = |a: &Database, vector: &BTreeMap<DeviceId, u64>, max_bytes| {
            let mut parts = Vec::new();
            let mut after = None;
            loop {
                let page = a.entries_page(vector, after, max_bytes).unwrap();
                parts.push(page.entries);
                match page.next {
                    Some(next) => after = Some(next),
                    None => return parts,
                }
            }
        };
        let parts = pages(&a, &BTreeMap::new(), 2 * size + 1);
        assert_eq!(parts.iter().map(Vec::len).collect::<Vec<_>>(), [2, 2, 1]);
        assert_eq!(parts.concat(), all);
        let parts = pages(&a, &BTreeMap::new(), 1);
        assert_eq!(parts.len(), 5);
        assert_eq!(parts.concat(), all);
        assert_eq!(
            pages(&a, &BTreeMap::new(), usize::MAX),
            std::slice::from_ref(&all)
        );

        let first = a.entries_page(&BTreeMap::new(), None, size).unwrap();
        a.insert("notes", &note("k6")).unwrap();
        let mut got = first.entries;
        let mut after = first.next;
        while let Some(cursor) = after {
            let page = a
                .entries_page(&BTreeMap::new(), Some(cursor), size)
                .unwrap();
            got.extend(page.entries);
            after = page.next;
        }
        assert_eq!(got, a.entries_since(&BTreeMap::new()).unwrap());
        assert_eq!(got.len(), 6);

        // The log loses its last rows between parts, as a quarantine removes them: the next
        // write takes a transaction number already given, and still comes, once.
        let first = a.entries_page(&BTreeMap::new(), None, 2 * size).unwrap();
        for txn in 2..=6 {
            a.conn
                .execute(crate::storage::of_transaction!("DELETE"), [txn])
                .unwrap();
            a.conn
                .execute("DELETE FROM cairn_transactions WHERE txn = ?1", [txn])
                .unwrap();
        }
        a.insert("notes", &note("k7")).unwrap();
        let mut got = first.entries;
        let mut after = first.next;
        while let Some(cursor) = after {
            let page = a
                .entries_page(&BTreeMap::new(), Some(cursor), size)
                .unwrap();
            got.extend(page.entries);
            after = page.next;
        }
        let held = a.entries_since(&BTreeMap::new()).unwrap();
        assert_eq!(held.len(), 2, "k1, and k7 under a number given before");
        assert_eq!(got.len(), 3, "k1 and k2 given, then k7");
        assert_eq!(got.last(), held.last());

        let vector = BTreeMap::from([(a.device_id(), 3)]);
        let parts = pages(&a, &vector, size);
        assert_eq!(parts.concat(), a.entries_since(&vector).unwrap());
        assert_eq!(parts.concat().len(), 1, "only k7 is above 3");
        let none = a
            .entries_page(&a.version_vector().unwrap(), None, size)
            .unwrap();
        assert_eq!((none.entries.len(), none.next), (0, None));
    }

    /// A received update that saw every write of its record takes the shortcut of a local
    /// edit, for value fields and counters; one concurrent with a write this device holds, an
    /// insert, or a transaction with two writes to the record take the full computation.
    #[test]
    fn received_updates_that_saw_every_write_take_the_shortcut() {
        let (mut a, _) = open(b'A');
        let (mut b, _) = open(b'B');
        let sync = |from: &Database, to: &mut Database| {
            let vector = to.version_vector().unwrap();
            to.apply(&from.entries_since(&vector).unwrap()).unwrap();
            to.check_derived_tables().unwrap();
        };
        a.insert("notes", &note("k")).unwrap();
        sync(&a, &mut b);
        assert_eq!(b.received_edits.get(), 0, "an insert is computed in full");
        for text in ["one", "two", "three"] {
            a.update("notes", "k", &text_of(text)).unwrap();
        }
        a.add("notes", "k", "likes", &Value::Integer(2)).unwrap();
        sync(&a, &mut b);
        assert_eq!(b.received_edits.get(), 4);
        assert_eq!(b.get("notes", "k").unwrap(), a.get("notes", "k").unwrap());

        // B's own write, which A has not seen: A's next update is concurrent with it.
        b.update("notes", "k", &text_of("b")).unwrap();
        a.update("notes", "k", &text_of("a")).unwrap();
        sync(&a, &mut b);
        assert_eq!(
            b.received_edits.get(),
            4,
            "a concurrent write is computed in full"
        );
        assert!(b.get("notes", "k").unwrap().unwrap().in_conflict);

        // Once A saw B's write, its updates take the shortcut again, and close the conflict.
        sync(&b, &mut a);
        a.update("notes", "k", &text_of("both")).unwrap();
        sync(&a, &mut b);
        assert_eq!(b.received_edits.get(), 5);
        assert!(!b.get("notes", "k").unwrap().unwrap().in_conflict);

        a.write(|tx| {
            tx.update("notes", "k", &text_of("first"))?;
            tx.update("notes", "k", &text_of("second"))
        })
        .unwrap();
        sync(&a, &mut b);
        assert_eq!(
            b.received_edits.get(),
            5,
            "two writes to the record are computed in full"
        );
        assert_eq!(b.get("notes", "k").unwrap(), a.get("notes", "k").unwrap());

        // A third device's write that A saw: B finds it in the `saw` of A's update.
        let (mut c, _) = open(b'C');
        sync(&a, &mut c);
        c.update("notes", "k", &text_of("c")).unwrap();
        sync(&c, &mut a);
        a.update("notes", "k", &text_of("after c")).unwrap();
        let before = b.received_edits.get();
        sync(&c, &mut b);
        sync(&a, &mut b);
        assert_eq!(
            b.received_edits.get(),
            before + 2,
            "C's update and A's after it"
        );
        assert_eq!(b.get("notes", "k").unwrap(), a.get("notes", "k").unwrap());
    }

    /// While what this device's writes saw of an id is capped, its edit does not see all it
    /// holds: the edit closes no conflict, and takes no shortcut (`spec/storage.md` section 4.5).
    #[test]
    fn a_local_edit_takes_no_shortcut_while_what_it_saw_is_capped() {
        let (mut a, _) = open(b'A');
        let (mut b, _) = open(b'B');
        a.insert("notes", &note("k")).unwrap();
        b.apply(&a.entries_since(&BTreeMap::new()).unwrap())
            .unwrap();
        a.update("notes", "k", &text_of("a")).unwrap();
        b.update("notes", "k", &text_of("b")).unwrap();
        b.apply(&a.entries_since(&b.version_vector().unwrap()).unwrap())
            .unwrap();
        b.conn
            .execute(
                "UPDATE cairn_devices SET capped = 1 WHERE id = ?1",
                [a.device_id().to_vec()],
            )
            .unwrap();
        b.update("notes", "k", &text_of("after")).unwrap();
        assert!(b.get("notes", "k").unwrap().unwrap().in_conflict);
        b.check_derived_tables().unwrap();
    }

    /// A `saw` may name writes the sender never held, as long as the receiver holds them. B
    /// holds C's five writes of a record; A, which never held any of C's writes, sends an update
    /// whose `saw` claims all five: B takes the shortcut, and gets what its log gives.
    #[test]
    fn a_saw_naming_writes_the_sender_never_held_gives_what_the_log_gives() {
        let (mut a, _) = open(b'A');
        let (mut b, _) = open(b'B');
        let (mut c, _) = open(b'C');
        c.insert("notes", &note("k")).unwrap();
        for text in ["2", "3", "4", "5"] {
            c.update("notes", "k", &text_of(text)).unwrap();
        }
        b.apply(&c.entries_since(&BTreeMap::new()).unwrap())
            .unwrap();
        b.insert("notes", &note("other")).unwrap();
        a.insert("notes", &note("k")).unwrap();
        a.update("notes", "k", &text_of("from a")).unwrap();
        let mut entries = a.entries_since(&BTreeMap::new()).unwrap();
        let saw = BTreeMap::from([(b.device_id(), 1), (c.device_id(), 5)]);
        entries[1] = Entry::from_bytes(crate::merge::exchange::with_saw(
            entries[1].as_bytes(),
            &saw,
        ));
        // The insert first: a record a call computes in full takes no shortcut in that call.
        assert_eq!(b.apply(&entries[..1]).unwrap().applied, 1);
        let before = b.received_edits.get();
        let report = b.apply(&entries[1..]).unwrap();
        assert_eq!(report.applied, 1, "{report:?}");
        assert_eq!(
            b.received_edits.get(),
            before + 1,
            "the forged update took the shortcut"
        );
        b.check_derived_tables().unwrap();
        let record = b.get("notes", "k").unwrap().unwrap();
        assert_eq!(record.values["text"], Value::from("from a"));
    }

    #[test]
    fn a_records_writers_are_found_by_index() {
        let (db, _) = open(b'A');
        for sql in [super::NEXT_WRITER_OF_RECORD, super::HIGHEST_WRITE_OF_RECORD] {
            let plan: Vec<String> = db
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map(rusqlite::params![1, "k", 1], |r| r.get(3))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(plan.len(), 1, "{plan:?}");
            assert!(
                plan[0].starts_with("SEARCH cairn_writes USING COVERING INDEX cairn_writes_record"),
                "{plan:?}"
            );
        }
    }

    /// Every statement that finds writes by their transaction reads its writes alone, by the
    /// primary key.
    #[test]
    fn the_writes_of_a_transaction_are_found_by_their_numbers() {
        use crate::storage::of_transaction;
        let (db, _) = open(b'A');
        let of_one = "SEARCH cairn_writes USING PRIMARY KEY (dev=? AND number>? AND number<?)";
        let transaction = "SEARCH t USING INTEGER PRIMARY KEY (rowid=?)";
        let of_each = "SEARCH w USING PRIMARY KEY (dev=? AND number>? AND number<?)";
        for (statement, expected) in [
            (WRITES_OF_TRANSACTION, of_one),
            (of_transaction!("DELETE"), of_one),
            (of_transaction!("SELECT EXISTS (SELECT 1", ")"), of_one),
            (of_transaction!("SELECT DISTINCT collection, key"), of_one),
            (of_transaction!("SELECT collection, key"), of_one),
            (
                crate::merge::exchange::compact::WITH_WRITES,
                "SEARCH w EXISTS USING PRIMARY KEY (dev=? AND number>? AND number<?)",
            ),
            (crate::merge::quarantine::HAS_ALL_WRITES, of_each),
            // From a record's or a collection's writes to their transactions.
            (crate::merge::record_log::WRITES_OF_RECORD, transaction),
            (crate::migrate::moving::RECORDS_BELOW, transaction),
            (crate::database::WRITES_NEWER_THAN, of_each),
        ] {
            let mut statement = db
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {statement}"))
                .unwrap();
            let parameters = vec![1; statement.parameter_count()];
            let plan: Vec<String> = statement
                .query_map(rusqlite::params_from_iter(parameters), |r| r.get(3))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert!(plan.iter().any(|step| step == expected), "{plan:?}");
            assert!(
                !plan
                    .iter()
                    .any(|step| step.starts_with("SCAN w") || step.starts_with("SCAN cairn_writes")),
                "{plan:?}"
            );
        }
    }
}
