//! Exchanging log entries between devices, in one process (`spec/storage.md` sections 5.5, 5.6
//! and 9.2).
//!
//! An [`Entry`] is one transaction in its canonical encoding: the bytes whose SHA-256 is the
//! transaction's digest. A device tells another what it holds with its version vector
//! ([`Database::version_vector`]); the other answers with the entries it lacks
//! ([`Database::entries_since`]); the first applies them ([`Database::apply`]). Applying is
//! idempotent and does not depend on the order the entries come in. This is the interface sync
//! will use; framing, signing and sending them is the wire format's job (phase 2).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use crate::cbor::{self, Encoder, Item};
use crate::chain::CollectionId;
use crate::database::{Database, set_meta};
use crate::derive;
use crate::error::{Error, ErrorKind, Result, err};
use crate::platform::DeviceId;
use crate::schema::{FieldDef, FieldType, ItemType};
use crate::storage::{kind, op};
use crate::typed::{MAX_VALUE_BYTES, check_key};

/// One transaction of the change log, in its canonical encoding (`spec/storage.md` section 5.6).
///
/// **Unstable**, as [`Database::entries_since`] and [`Database::apply`] are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    bytes: Vec<u8>,
}

impl Entry {
    /// An entry from its bytes, as another device sent them. Nothing is checked until it is
    /// applied.
    #[must_use]
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }

    /// The entry's bytes: the transaction's canonical encoding.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The entry's bytes, taken out.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// What applying a list of entries did.
///
/// **Unstable**, as [`Database::apply`] is.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct ApplyReport {
    /// Entries taken in.
    pub applied: usize,
    /// Entries this device already held: sent again, and ignored.
    pub already_held: usize,
    /// Entries not taken in yet, because this device lacks a transaction before them or one
    /// they saw. They are not stored; send them again later.
    pub held_back: usize,
    /// Entries refused, by their place in the list, with the reason: `invalidEncoding`,
    /// `schemaMismatch`, `invalidValue` or `writeIdReused`. Nothing of them is stored.
    pub refused: Vec<(usize, Error)>,
}

/// One received write.
struct Write {
    wall: i64,
    count: i64,
    kind: i64,
    collection: CollectionId,
    key: String,
    on_delete: i64,
    changes: Vec<Change>,
}

/// One received change.
struct Change {
    field: i64,
    op: i64,
    rule: Option<String>,
    /// The value's bytes, as they arrived.
    value: Vec<u8>,
    item: Item,
}

/// A received transaction, decoded.
struct Received {
    device: DeviceId,
    first: i64,
    last: i64,
    saw: Vec<(DeviceId, i64)>,
    saw_bytes: Vec<u8>,
    schema: u32,
    hash: [u8; 32],
    digest: [u8; 32],
    writes: Vec<Write>,
}

/// The entries of one `apply` call and what they wait for.
struct Queue {
    /// This device's `held`, by device, as read or as taken in during the call.
    held: HashMap<DeviceId, i64>,
    /// Whether this device refuses each sender, as read.
    refused: HashMap<DeviceId, bool>,
    /// Each entry's needs: its sender's write before it, then what its `saw` names.
    needs: Vec<Vec<(DeviceId, i64)>>,
    /// The first need of each entry not yet known to be held.
    next: Vec<usize>,
    /// Whether each entry is in, or has been through, `ready`.
    queued: Vec<bool>,
    /// By device, then by write number: the entries waiting for that write.
    waiting: HashMap<DeviceId, BTreeMap<i64, Vec<usize>>>,
    /// By sender: its entries not ready, which a refusal of the sender makes ready.
    unready: HashMap<DeviceId, Vec<usize>>,
    /// The entries to try, in order.
    ready: VecDeque<usize>,
}

impl Queue {
    fn new(entries: usize) -> Self {
        Self {
            held: HashMap::new(),
            refused: HashMap::new(),
            needs: vec![Vec::new(); entries],
            next: vec![0; entries],
            queued: vec![false; entries],
            waiting: HashMap::new(),
            unready: HashMap::new(),
            ready: VecDeque::new(),
        }
    }

    /// The order entry `index` is tried in among others ready at once: by sender, then by
    /// `first`, then by its place in the list, which decides only between two entries of one
    /// sender with the same `first` (a fork: the first one taken in stays, `spec/storage.md`
    /// section 5.5). Its first need is its sender's write before it.
    fn order(&self, index: usize) -> (DeviceId, i64, usize) {
        let (device, before) = self.needs[index][0];
        (device, before, index)
    }

    /// Takes out the entries waiting for writes of `device` up to `last`, now held.
    fn met(&mut self, device: DeviceId, last: i64) -> Vec<usize> {
        let Some(by_number) = self.waiting.get_mut(&device) else {
            return Vec::new();
        };
        let later = by_number.split_off(&last.saturating_add(1));
        let met = std::mem::replace(by_number, later);
        met.into_values().flatten().collect()
    }
}

/// The walls at or above the clock ceiling of the writes this device holds, by device, as
/// the running largest up to each write number: read once per device in an `apply` call,
/// and only for a reading beyond the ceiling, so that its check costs a lookup, not a scan
/// of the log, per entry.
///
/// Walls below the ceiling are left out: a reading beyond the ceiling is refused unless what
/// it follows is at least the ceiling, so below it the largest wall decides nothing. So the
/// cache holds only the few writes a clock at its end made, not a device's whole log.
#[derive(Default)]
struct WallCache(HashMap<DeviceId, Vec<(i64, i64)>>);

impl WallCache {
    /// The largest wall of the writes `received` follows: those its `saw` names, and the
    /// sender's earlier writes. A transaction is taken in only once all of them are held
    /// (`spec/storage.md` section 5.5), so every device computes the same.
    fn causal_wall(&mut self, conn: &Connection, received: &Received) -> Result<i64> {
        let mut wall = self.largest(conn, received.device, received.first - 1)?;
        for (device, number) in &received.saw {
            wall = wall.max(self.largest(conn, *device, *number)?);
        }
        Ok(wall)
    }

    /// The largest wall at or above the ceiling of `device`'s writes numbered up to `up_to`,
    /// or 0 if there is none.
    fn largest(&mut self, conn: &Connection, device: DeviceId, up_to: i64) -> Result<i64> {
        let running = match self.0.entry(device) {
            std::collections::hash_map::Entry::Occupied(found) => found.into_mut(),
            std::collections::hash_map::Entry::Vacant(slot) => {
                let mut statement = conn.prepare_cached(
                    "SELECT w.number, w.wall FROM cairn_writes w
                     JOIN cairn_devices d ON d.dev = w.dev
                     WHERE d.id = ?1 AND w.wall >= ?2 ORDER BY w.number",
                )?;
                let mut running = Vec::new();
                let mut largest = 0;
                let rows = statement
                    .query_map(params![device.to_vec(), crate::write::WALL_CEILING], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?;
                for row in rows {
                    let (number, wall): (i64, i64) = row?;
                    largest = largest.max(wall);
                    running.push((number, largest));
                }
                slot.insert(running)
            }
        };
        let at = running.partition_point(|(number, _)| *number <= up_to);
        Ok(if at == 0 { 0 } else { running[at - 1].1 })
    }

    /// Adds the writes of a transaction just taken in, for a device already read.
    fn taken_in(&mut self, received: &Received) {
        if let Some(running) = self.0.get_mut(&received.device) {
            let mut largest = running.last().map_or(0, |(_, wall)| *wall);
            for (number, write) in (received.first..).zip(&received.writes) {
                if write.wall >= crate::write::WALL_CEILING {
                    largest = largest.max(write.wall);
                    running.push((number, largest));
                }
            }
        }
    }
}

/// The records a taken-in entry touched.
type Touched = BTreeSet<(CollectionId, String)>;

/// What became of one entry.
enum Outcome {
    Applied(Touched),
    AlreadyHeld,
    HeldBack,
    Refused(Error),
}

fn encoding(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidEncoding, message)
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidValue, message)
}

/// A transaction's writes, in order. The index `cairn_writes_txn` serves it: no scan, no sort.
const WRITES_OF_TRANSACTION: &str = "SELECT number, wall, count, kind, collection, key, onDelete
     FROM cairn_writes WHERE txn = ?1 ORDER BY number";

/// Builds the canonical encoding of the transaction with local number `txn` from the log.
pub(crate) fn encode_transaction(conn: &Connection, txn: i64) -> Result<Vec<u8>> {
    let (dev, first, saw, schema, hash, device): (i64, i64, Vec<u8>, i64, Vec<u8>, Vec<u8>) = conn
        .prepare_cached(
            "SELECT t.dev, t.first, t.saw, t.schema, t.hash, d.id
             FROM cairn_transactions t JOIN cairn_devices d ON d.dev = t.dev WHERE t.txn = ?1",
        )?
        .query_row([txn], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?;
    let mut writes = conn.prepare_cached(WRITES_OF_TRANSACTION)?;
    let writes = writes
        .query_map([txn], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut changes = conn.prepare_cached(
        "SELECT c.field, c.op, r.name, c.value FROM cairn_changes c
         LEFT JOIN cairn_rules r ON r.rule = c.rule
         WHERE c.dev = ?1 AND c.number = ?2 ORDER BY c.field",
    )?;
    let mut e = Encoder::new();
    e.array(6);
    e.bytes(&device);
    e.integer(first);
    e.raw(&saw);
    e.integer(schema);
    e.bytes(&hash);
    e.array(writes.len());
    for (number, wall, count, write_kind, collection, key, on_delete) in writes {
        let rows = changes
            .query_map(params![dev, number], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        e.array(7);
        e.integer(wall);
        e.integer(count);
        e.integer(write_kind);
        e.integer(collection);
        e.text(&key);
        e.integer(on_delete);
        e.array(rows.len());
        for (field, change_op, rule, value) in rows {
            e.array(4);
            e.integer(field);
            e.integer(change_op);
            match rule {
                Some(name) => e.text(&name),
                None => e.null(),
            }
            e.raw(&value);
        }
    }
    Ok(e.into_bytes())
}

impl Database {
    /// The log entries this device holds that a device with `vector` lacks, in an order in which
    /// they can be applied (each after every entry it saw).
    ///
    /// **Unstable**: for tests and experiments, until sync between devices is built in a
    /// later version. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` if SQLite fails or the log does not match its stored digests.
    pub fn entries_since(&self, vector: &BTreeMap<DeviceId, u64>) -> Result<Vec<Entry>> {
        let mut statement = self.conn.prepare_cached(
            "SELECT t.txn, t.last, t.digest, d.id FROM cairn_transactions t
             JOIN cairn_devices d ON d.dev = t.dev WHERE d.local = 0 ORDER BY t.txn",
        )?;
        let rows = statement
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut out = Vec::new();
        for (txn, last, digest, device) in rows {
            let held = DeviceId::try_from(device.as_slice())
                .ok()
                .and_then(|id| vector.get(&id).copied())
                .unwrap_or(0);
            if u64::try_from(last).is_ok_and(|last| last <= held) {
                continue;
            }
            let bytes = encode_transaction(&self.conn, txn)?;
            if Sha256::digest(&bytes).as_slice() != digest.as_slice() {
                return err(
                    ErrorKind::Storage,
                    format!("transaction {txn} does not match its stored digest"),
                );
            }
            out.push(Entry { bytes });
        }
        Ok(out)
    }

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
    /// # Errors
    ///
    /// `storage` or `storageFull` if SQLite or the platform fails. The entries taken in before
    /// the failure stay stored, unless SQLite itself rolled the whole transaction back (as it
    /// may when the storage is full): then none of them is. Either way, sending the same
    /// entries again is safe: those already held are ignored. A refused entry is not an error
    /// of this call: it is listed in the report.
    ///
    /// Live queries get at most one update for the whole call, after the entries are in.
    pub fn apply(&mut self, entries: &[Entry]) -> Result<ApplyReport> {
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
                "applied {} entries; {} held already, {} held back, {} refused",
                report.applied,
                report.already_held,
                report.held_back,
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
        let clock = self.clock;
        let reports = self.report_counts();
        let mut touched = Vec::new();
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        let result = self.apply_in_transaction(entries, &mut touched);
        // SQLite may have rolled the whole transaction back after an error (a full storage, an
        // I/O error): nothing of the call is stored then.
        let ended = if self.conn.is_autocommit() {
            err(
                ErrorKind::Storage,
                "SQLite rolled back the transaction of the entries",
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

    fn apply_in_transaction(
        &mut self,
        entries: &[Entry],
        touched: &mut Vec<Touched>,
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
        first_ready.sort_unstable();
        queue
            .ready
            .extend(first_ready.into_iter().map(|(_, _, index)| index));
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
            let outcome = self.apply_one(&received, &mut walls).inspect_err(|_| {
                // The entry's savepoint was rolled back, and with it what it reported.
                self.drop_reports_since(reports);
            })?;
            match outcome {
                Outcome::Applied(records) => {
                    touched.push(records);
                    report.applied += 1;
                    walls.taken_in(&received);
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
                    woken.sort_unstable_by_key(|i| queue.order(*i));
                    queue.ready.extend(woken);
                }
                Outcome::AlreadyHeld => report.already_held += 1,
                // Its needs met, it is still held back if an entry of the list overlapped its
                // writes without being taken in; it waits for a later call.
                Outcome::HeldBack => report.held_back += 1,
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
                        woken.sort_unstable_by_key(|i| queue.order(*i));
                        queue.ready.extend(woken);
                    }
                    report.refused.push((index, error));
                }
            }
        }
        // The entries never tried still wait for writes this device lacks.
        report.held_back += entries.len() - tried - undecodable;
        report.refused.sort_by_key(|(index, _)| *index);
        Ok(report)
    }

    /// Moves entry `index` past the needs this device holds. Returns whether it has none
    /// left; otherwise it waits for the first it lacks.
    fn next_need(&self, queue: &mut Queue, index: usize) -> Result<bool> {
        while let Some(&(device, number)) = queue.needs[index].get(queue.next[index]) {
            if self.held_number(&mut queue.held, device)? < number {
                queue
                    .waiting
                    .entry(device)
                    .or_default()
                    .entry(number)
                    .or_default()
                    .push(index);
                return Ok(false);
            }
            queue.next[index] += 1;
        }
        Ok(true)
    }

    /// Whether this device refuses every transaction of `device`, which reused write ids.
    fn sender_refused(
        &self,
        refused: &mut HashMap<DeviceId, bool>,
        device: DeviceId,
    ) -> Result<bool> {
        if let Some(known) = refused.get(&device) {
            return Ok(*known);
        }
        let flag: bool = self
            .conn
            .prepare_cached("SELECT refused FROM cairn_devices WHERE id = ?1")?
            .query_row([device.to_vec()], |r| r.get::<_, i64>(0))
            .optional()?
            .is_some_and(|f| f != 0);
        refused.insert(device, flag);
        Ok(flag)
    }

    /// This device's `held` for `device`: the highest of its write numbers held, or 0.
    fn held_number(&self, held: &mut HashMap<DeviceId, i64>, device: DeviceId) -> Result<i64> {
        if let Some(number) = held.get(&device) {
            return Ok(*number);
        }
        let number: i64 = self
            .conn
            .prepare_cached("SELECT held FROM cairn_devices WHERE id = ?1")?
            .query_row([device.to_vec()], |r| r.get(0))
            .optional()?
            .unwrap_or(0);
        held.insert(device, number);
        Ok(number)
    }

    fn apply_one(&mut self, received: &Received, walls: &mut WallCache) -> Result<Outcome> {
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
            if sender_dev != Some(self.dev) {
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

    /// Check 3 of `spec/storage.md` section 5.5, on the fields this device's schema knows.
    fn check_values(&self, received: &Received, walls: &mut WallCache) -> Result<()> {
        // The largest wall each write follows: of the writes the transaction saw and the
        // sender's earlier writes (read only when a write is beyond the ceiling, which an
        // honest device's writes never are), and of the transaction's earlier writes
        // (`spec/merge-rules.md` section 3.2).
        let mut before: Option<i64> = None;
        let mut earlier = 0;
        for write in &received.writes {
            if !(kind::INSERT..=kind::KEEP).contains(&write.kind) {
                return Err(invalid(format!("unknown write kind {}", write.kind)));
            }
            if !(1..=3).contains(&write.on_delete) {
                return Err(invalid(format!("unknown delete rule {}", write.on_delete)));
            }
            // A clock reading is milliseconds since 1970 and a count below 2^32
            // (`spec/merge-rules.md` section 3.2), so a received reading cannot push this
            // device's clock out of range.
            if write.wall < 0 || !(0..crate::write::MAX_CLOCK_COUNT).contains(&write.count) {
                return Err(invalid("a clock reading out of range"));
            }
            // Above the ceiling, a reading must be at most one past the largest wall the
            // transaction follows. That depends only on writes every device taking the
            // transaction in holds, so every device decides the same.
            if write.wall > crate::write::WALL_CEILING {
                let causal = match before {
                    Some(wall) => wall,
                    None => *before.insert(walls.causal_wall(&self.conn, received)?),
                };
                if write.wall > causal.max(earlier).saturating_add(1) {
                    return Err(invalid(
                        "a clock reading beyond the ceiling more than one past the readings it follows",
                    ));
                }
            }
            earlier = earlier.max(write.wall);
            check_kind(write)?;
            check_key(&write.key)?;
            let Some(view) = self.view_by_id(write.collection) else {
                continue;
            };
            if view.def.local {
                // Writes to a local-only collection never leave their device
                // (`spec/storage.md` section 4.7).
                return Err(invalid(format!(
                    "a write to the local-only collection `{}`",
                    view.name
                )));
            }
            for change in &write.changes {
                let def = view
                    .ids
                    .iter()
                    .find_map(|(path, &id)| (id == change.field).then(|| &view.def.fields[path]));
                if let Some(def) = def {
                    check_change(
                        def,
                        write.kind,
                        change.op,
                        change.rule.as_deref(),
                        &change.item,
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Stores a received transaction and computes the records it touched
    /// (`spec/storage.md` section 9.2), inside a savepoint of the SQLite transaction
    /// [`Database::apply`] holds. Returns the records it touched.
    fn take_in(&mut self, received: &Received) -> Result<Touched> {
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
        for (number, write) in (received.first..).zip(&received.writes) {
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
            // The clock on receiving a write (`spec/merge-rules.md` section 3.2).
            if write.wall > clock.0 {
                clock = (write.wall, write.count);
            } else if write.wall == clock.0 {
                clock.1 = clock.1.max(write.count);
            }
            touched.insert((write.collection, write.key.clone()));
        }
        self.conn.execute(
            "UPDATE cairn_devices SET held = ?1 WHERE dev = ?2",
            params![received.last, dev],
        )?;
        set_meta(&self.conn, "clockWall", clock.0)?;
        set_meta(&self.conn, "clockCount", clock.1)?;
        derive::recompute(self, touched.iter().cloned())?;
        savepoint.release()?;
        self.clock = clock;
        Ok(touched)
    }
}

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

/// The largest entry taken in: 4 MiB, the largest canonical transaction there may be
/// (`spec/sync.md` section 14). A larger one is refused before it is decoded, so that its
/// decoded form, some 32 bytes for each byte of a flat array, is never built.
pub(crate) const MAX_ENTRY_BYTES: usize = 4 << 20;

/// Decodes an entry and checks its encoding (check 1 of `spec/storage.md` section 5.5).
#[expect(
    clippy::too_many_lines,
    reason = "one pass over the canonical encoding, part by part"
)]
fn decode(bytes: &[u8]) -> Result<Received> {
    if bytes.len() > MAX_ENTRY_BYTES {
        return Err(encoding(format!(
            "an entry of {} bytes, larger than the largest transaction ({MAX_ENTRY_BYTES} bytes)",
            bytes.len()
        )));
    }
    let item = cbor::decode(bytes).map_err(|e| encoding(format!("not deterministic CBOR: {e}")))?;
    let Item::Array(parts) = item else {
        return Err(encoding("a transaction is a CBOR array"));
    };
    let [device, first, saw, schema, hash, writes] = parts.as_slice() else {
        return Err(encoding("a transaction has six parts"));
    };
    let device: DeviceId = match device {
        Item::Bytes(b) => b.as_slice().try_into().ok(),
        _ => None,
    }
    .ok_or_else(|| encoding("the device id is 16 bytes"))?;
    let first = positive(first).ok_or_else(|| encoding("`first` is a write number from 1"))?;
    let Item::Map(pairs) = saw else {
        return Err(encoding("`saw` is a CBOR map"));
    };
    let mut seen = Vec::with_capacity(pairs.len());
    for (key, number) in pairs {
        let id: DeviceId = match key {
            Item::Bytes(b) => b.as_slice().try_into().ok(),
            _ => None,
        }
        .ok_or_else(|| encoding("`saw` maps 16-byte device ids"))?;
        let number =
            positive(number).ok_or_else(|| encoding("`saw` maps to write numbers from 1"))?;
        if id == device {
            return Err(encoding("`saw` holds the sending device's own id"));
        }
        seen.push((id, number));
    }
    let schema = positive(schema)
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(|| encoding("`schema` is a version from 1"))?;
    let hash: [u8; 32] = match hash {
        Item::Bytes(b) => b.as_slice().try_into().ok(),
        _ => None,
    }
    .ok_or_else(|| encoding("`hash` is 32 bytes"))?;
    let Item::Array(write_items) = writes else {
        return Err(encoding("`writes` is a CBOR array"));
    };
    if write_items.is_empty() {
        return Err(encoding("a transaction has at least one write"));
    }
    let count = i64::try_from(write_items.len()).map_err(|_| encoding("too many writes"))?;
    let last = first
        .checked_add(count - 1)
        .ok_or_else(|| encoding("write numbers beyond 64 bits"))?;
    // The raw bytes of `saw` and of every value, as they arrived.
    let mut walker = Walker { bytes, at: 0 };
    walker.head()?;
    walker.skip()?;
    walker.skip()?;
    let saw_bytes = walker.span()?.to_vec();
    walker.skip()?;
    walker.skip()?;
    walker.head()?;
    let mut out = Vec::with_capacity(write_items.len());
    for write in write_items {
        let Item::Array(fields) = write else {
            return Err(encoding("a write is a CBOR array"));
        };
        let [wall, count, write_kind, collection, key, on_delete, changes] = fields.as_slice()
        else {
            return Err(encoding("a write has seven parts"));
        };
        let int = |item: &Item, what: &str| {
            item.as_i64()
                .ok_or_else(|| encoding(format!("a write's {what} is a 64-bit integer")))
        };
        let Item::Text(key) = key else {
            return Err(encoding("a write's key is a text string"));
        };
        let Item::Array(change_items) = changes else {
            return Err(encoding("a write's changes are a CBOR array"));
        };
        walker.head()?;
        for _ in 0..6 {
            walker.skip()?;
        }
        walker.head()?;
        let mut parsed = Vec::with_capacity(change_items.len());
        for change in change_items {
            let Item::Array(parts) = change else {
                return Err(encoding("a change is a CBOR array"));
            };
            let [field, change_op, rule, value] = parts.as_slice() else {
                return Err(encoding("a change has four parts"));
            };
            let field = int(field, "field id")?;
            if parsed.last().is_some_and(|c: &Change| c.field >= field) {
                return Err(encoding("changes are in order of field id, one per field"));
            }
            let rule = match rule {
                Item::Null => None,
                Item::Text(name) => Some(name.clone()),
                _ => return Err(encoding("a change's rule is a name or null")),
            };
            walker.head()?;
            for _ in 0..3 {
                walker.skip()?;
            }
            parsed.push(Change {
                field,
                op: int(change_op, "operation")?,
                rule,
                value: walker.span()?.to_vec(),
                item: value.clone(),
            });
        }
        out.push(Write {
            wall: int(wall, "clock reading")?,
            count: int(count, "clock count")?,
            kind: int(write_kind, "kind")?,
            collection: int(collection, "collection id")?,
            key: key.clone(),
            on_delete: int(on_delete, "delete rule")?,
            changes: parsed,
        });
    }
    Ok(Received {
        device,
        first,
        last,
        saw: seen,
        saw_bytes,
        schema,
        hash,
        digest: Sha256::digest(bytes).into(),
        writes: out,
    })
}

/// A whole number from 1 that fits a signed 64-bit integer.
fn positive(item: &Item) -> Option<i64> {
    match item {
        Item::Unsigned(n) if *n >= 1 => i64::try_from(*n).ok(),
        _ => None,
    }
}

/// Walks bytes already checked to be deterministic CBOR, to cut out the raw bytes of items.
struct Walker<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl Walker<'_> {
    fn byte(&mut self) -> Result<u8> {
        let b = *self
            .bytes
            .get(self.at)
            .ok_or_else(|| encoding("data item cut short"))?;
        self.at += 1;
        Ok(b)
    }

    /// Reads one head: the major type and its argument.
    fn head(&mut self) -> Result<(u8, u64)> {
        let initial = self.byte()?;
        let (major, info) = (initial >> 5, initial & 0x1f);
        let size = match info {
            0..=23 => return Ok((major, u64::from(info))),
            24 => 1,
            25 => 2,
            26 => 4,
            27 => 8,
            _ => return Err(encoding("indefinite or reserved length")),
        };
        let mut n: u64 = 0;
        for _ in 0..size {
            n = (n << 8) | u64::from(self.byte()?);
        }
        Ok((major, n))
    }

    /// Skips one whole data item.
    fn skip(&mut self) -> Result<()> {
        let (major, n) = self.head()?;
        match major {
            // Only a string's argument is a length in bytes. Other arguments, such as a date or a
            // clock reading, may not fit a 32-bit usize and must not be converted.
            2 | 3 => {
                let n_usize = usize::try_from(n).map_err(|_| encoding("length too large"))?;
                self.at = self
                    .at
                    .checked_add(n_usize)
                    .filter(|&end| end <= self.bytes.len())
                    .ok_or_else(|| encoding("data item cut short"))?;
            }
            4 => {
                for _ in 0..n {
                    self.skip()?;
                }
            }
            5 => {
                for _ in 0..n {
                    self.skip()?;
                    self.skip()?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The raw bytes of the next data item.
    fn span(&mut self) -> Result<&[u8]> {
        let start = self.at;
        self.skip()?;
        Ok(&self.bytes[start..self.at])
    }
}

/// Whether a value fits a field's type and range (`spec/data-model.md` section 6.2).
pub(crate) fn value_fits(item: &Item, ty: ItemType) -> bool {
    match (ty, item) {
        (ItemType::String, Item::Text(s)) => s.len() <= MAX_VALUE_BYTES && !s.contains('\0'),
        (ItemType::Number, Item::Float(f)) => f.is_finite(),
        (ItemType::Integer | ItemType::Date, _) => item.as_i64().is_some(),
        (ItemType::Boolean, Item::Bool(_)) => true,
        (ItemType::Bytes, Item::Bytes(b)) => b.len() <= MAX_VALUE_BYTES,
        _ => false,
    }
}

/// The changes each kind of write has (`spec/storage.md` section 5.3), whatever the fields.
fn check_kind(write: &Write) -> Result<()> {
    let ops = |allowed: &[i64]| write.changes.iter().all(|c| allowed.contains(&c.op));
    let fits = match write.kind {
        kind::INSERT => ops(&[op::SET, op::ADD]),
        kind::UPDATE => {
            !write.changes.is_empty() && ops(&[op::SET, op::ADD, op::SET_ADD, op::SET_REMOVE])
        }
        kind::RESOLVE => write.changes.len() == 1 && ops(&[op::SET]),
        _ => write.changes.is_empty(),
    };
    if fits {
        Ok(())
    } else {
        Err(invalid(format!(
            "a write of kind {} with changes it cannot have",
            write.kind
        )))
    }
}

/// Check 3 of `spec/storage.md` section 5.5 for one change to a known field.
pub(crate) fn check_change(
    def: &FieldDef,
    write_kind: i64,
    change_op: i64,
    rule: Option<&str>,
    item: &Item,
) -> Result<()> {
    let wrong = |what: &str| Err(invalid(format!("a change does not fit its field: {what}")));
    if !def.has_value() {
        return wrong("the primary key and object fields have no changes");
    }
    let item_type = def.items.unwrap_or(ItemType::String);
    match change_op {
        op::ADD => {
            if def.ty != FieldType::Counter || rule.is_some() || item.as_i64().is_none() {
                return wrong("a counter addition");
            }
        }
        op::SET_ADD | op::SET_REMOVE => {
            if !def.is_set() || rule.is_some() || !value_fits(item, item_type) {
                return wrong("a set addition or removal");
            }
        }
        op::SET if def.is_set() => {
            let Item::Array(items) = item else {
                return wrong("a set's starting values");
            };
            if write_kind != kind::INSERT || rule.is_some() {
                return wrong("a set's values are set only by an insert");
            }
            if items.is_empty() {
                return wrong("an empty set's starting values are left out");
            }
            if !items.iter().all(|i| value_fits(i, item_type)) {
                return wrong("a set value");
            }
            let encoded: Vec<Vec<u8>> = items
                .iter()
                .map(|i| match i {
                    Item::Text(s) => s.as_bytes().to_vec(),
                    _ => Vec::new(),
                })
                .collect();
            let in_order = items
                .windows(2)
                .zip(encoded.windows(2))
                .all(|(pair, bytes)| match (&pair[0], &pair[1]) {
                    (Item::Text(_), Item::Text(_)) => bytes[0] < bytes[1],
                    (a, b) => a.as_i64().zip(b.as_i64()).is_some_and(|(a, b)| a < b),
                });
            if !in_order {
                return wrong("a set's starting values in set order, each once");
            }
        }
        op::SET => {
            if def.ty == FieldType::Counter {
                return wrong("a counter changes only by additions");
            }
            let rule_ok = matches!(rule, Some("keepBoth" | "lastWins"))
                || rule
                    .and_then(|r| r.strip_prefix("custom:"))
                    .is_some_and(|name| {
                        !name.is_empty()
                            && name
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
                    });
            if !rule_ok {
                return wrong("a value change records keepBoth, lastWins or a custom rule");
            }
            let fits = match item {
                Item::Null => true,
                Item::Array(items) if def.ty == FieldType::Array => {
                    items.iter().all(|i| value_fits(i, item_type))
                }
                _ => def.ty.scalar().is_some_and(|ty| value_fits(item, ty)),
            };
            if !fits {
                return wrong("a value of another type");
            }
        }
        _ => return wrong("an unknown operation"),
    }
    Ok(())
}

#[cfg(test)]
mod walker_tests {
    use super::Walker;

    #[test]
    fn skips_integers_beyond_32_bits() {
        // 0x1b: an unsigned integer with an 8-byte argument (2^40), then a 1-byte text "a".
        let bytes = [0x1b, 0, 0, 1, 0, 0, 0, 0, 0, 0x61, b'a'];
        let mut w = Walker {
            bytes: &bytes,
            at: 0,
        };
        w.skip().unwrap();
        assert_eq!(w.at, 9);
        w.skip().unwrap();
        assert_eq!(w.at, bytes.len());
    }

    #[test]
    fn refuses_a_string_longer_than_the_bytes() {
        let bytes = [0x7b, 0, 0, 1, 0, 0, 0, 0, 0];
        let mut w = Walker {
            bytes: &bytes,
            at: 0,
        };
        assert!(w.skip().is_err());
    }
}

#[cfg(test)]
mod apply_tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use super::{Entry, WRITES_OF_TRANSACTION};
    use crate::{Database, DeviceId, ErrorKind, Location, Schema, TestPlatform, Value};

    fn schema() -> Schema {
        Schema::parse(
            r#"{"version": 1, "collections": {"notes": {"primaryKey": "id",
                "fields": {"id": {"type": "string"}, "text": {"type": "string"}}}}}"#,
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

    #[test]
    fn the_writes_of_a_transaction_are_found_by_index() {
        let (db, _) = open(b'A');
        let plan: Vec<String> = db
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {WRITES_OF_TRANSACTION}"))
            .unwrap()
            .query_map([1], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            plan,
            ["SEARCH cairn_writes USING INDEX cairn_writes_txn (txn=?)"],
            "{plan:?}"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::database::{Database, Location};
    use crate::merge::exchange::Entry;
    use crate::schema::Schema;
    use crate::test_platform::TestPlatform;
    use crate::value::Value;

    fn open(letter: u8) -> Database {
        let schema = Schema::parse(
            r#"{"version": 1, "collections": {"items": {"primaryKey": "id",
                "fields": {"id": {"type": "string"}}}}}"#,
        )
        .expect("schema");
        let platform = TestPlatform::new(1000, u64::from(letter)).with_device_byte(letter);
        Database::open(Location::Memory, "test", &[schema], Box::new(platform)).expect("opens")
    }

    #[test]
    fn a_chain_of_devices_sent_backwards_is_taken_in_with_one_try_per_entry() {
        // Each device takes in everything before it, then writes: each entry saw all the
        // devices before it, and the last saw them all. Their ids fall as the chain grows, so
        // that neither the list's order nor the ids' order is the order they need.
        const DEVICES: u8 = 12;
        let mut entries: Vec<Entry> = Vec::new();
        let mut previous: Option<Database> = None;
        for letter in 0..DEVICES {
            let mut device = open(b'z' - letter);
            if let Some(before) = &previous {
                let held = before.entries_since(&BTreeMap::new()).expect("entries");
                device.apply(&held).expect("applies");
            }
            let id = format!("r{letter}");
            device
                .insert(
                    "items",
                    &BTreeMap::from([("id".to_owned(), Value::from(id))]),
                )
                .expect("insert");
            entries = device.entries_since(&BTreeMap::new()).expect("entries");
            previous = Some(device);
        }
        assert_eq!(entries.len(), usize::from(DEVICES));
        entries.reverse();
        let mut receiver = open(b'a');
        let report = receiver.apply(&entries).expect("applies");
        assert_eq!(report.applied, usize::from(DEVICES), "{report:?}");
        assert_eq!(receiver.apply_tries.get(), usize::from(DEVICES));
        // Without the entry they all follow from, none is tried.
        let mut other = open(b'b');
        let report = other.apply(&entries[..entries.len() - 1]).expect("applies");
        assert_eq!(report.held_back, usize::from(DEVICES) - 1, "{report:?}");
        assert_eq!(other.apply_tries.get(), 0);
    }

    #[test]
    fn a_lane_whose_walls_go_down_is_taken_in_with_one_try_per_entry() {
        const WRITES: u8 = 20;
        let mut sender = open(b'A');
        for n in 0..WRITES {
            let id = format!("r{n}");
            sender
                .insert(
                    "items",
                    &BTreeMap::from([("id".to_owned(), Value::from(id))]),
                )
                .expect("insert");
        }
        // Write n of the lane is read at (1000, n); give it wall 2000 - n instead, so that
        // the lane's walls go down as its write numbers go up.
        let mut entries: Vec<Entry> = sender
            .entries_since(&BTreeMap::new())
            .expect("entries")
            .into_iter()
            .zip(0..WRITES)
            .map(|(entry, n)| {
                let mut bytes = entry.into_bytes();
                let from = [0x19, 0x03, 0xe8, n, 0x01];
                let wall = (2000 - u16::from(n)).to_be_bytes();
                let to = [0x19, wall[0], wall[1], 0x00, 0x01];
                let at = bytes
                    .windows(from.len())
                    .position(|w| w == from)
                    .expect("the reading is in the entry");
                bytes[at..at + from.len()].copy_from_slice(&to);
                Entry::from_bytes(bytes)
            })
            .collect();
        entries.reverse();
        let mut receiver = open(b'B');
        let report = receiver.apply(&entries).expect("applies");
        assert_eq!(report.applied, usize::from(WRITES), "{report:?}");
        assert_eq!(receiver.apply_tries.get(), usize::from(WRITES));
    }
}
