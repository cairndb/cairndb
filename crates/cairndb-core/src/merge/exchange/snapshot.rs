//! A snapshot's content (`spec/storage.md` section 5.9): the change log at a frontier, written
//! as a stream so that a device that joins can start from it instead of from every batch.
//!
//! The content is a header, then one item per transaction at or below the frontier, in an
//! order in which they can be taken in. A transaction whose writes compaction removed is given
//! as its row only. Making one reads the log in one read transaction; loading one takes it into
//! an empty database, or into one that starts again from it (`restart`), in one SQLite
//! transaction, every check passed or nothing kept. Both hold at most one item in memory, and
//! loading a bounded list of the records still to compute (`to_compute`).

#![cfg_attr(
    not(feature = "raw-entries"),
    allow(
        dead_code,
        unused_imports,
        reason = "the calls that use it need `raw-entries`"
    )
)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{Read, Write};

use rusqlite::{OptionalExtension, params};

use super::apply::Partly;
use super::entry::{MAX_ENTRY_BYTES, decode, encode_transaction, positive};
use super::set_aside::{Replaces, Rules, read_map, write_map};
use super::{encoding, invalid};
use crate::database::{Database, Durability, set_meta};
use crate::encoding::cbor::{self, Encoder, Item};
use crate::error::{Error, ErrorKind, Result, err};
use crate::merge::clock::WallCache;
use crate::merge::quarantine;
use crate::merge::record_log::device_numbers;
use crate::platform::DeviceId;
use crate::storage::of_transaction;

/// The version of the snapshot content's form this core writes and the newest it reads.
pub const SNAPSHOT_FORMAT: u64 = 1;

/// The largest header read: 1 MiB, room for the frontier of some 20,000 device ids.
const MAX_HEADER_BYTES: usize = 1 << 20;

/// What making or loading a snapshot's content wrote or took in.
///
/// **Unstable**, as [`Database::apply`] is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SnapshotReport {
    /// Transactions in the content, those whose writes compaction removed included.
    pub transactions: u64,
    /// Of those, the transactions given as their row only, their writes removed by compaction.
    pub compacted: u64,
}

/// How [`Database::load_snapshot`] takes a content in.
///
/// **Unstable**, as [`Database::apply`] is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SnapshotLoad {
    /// Whether to take in a content made by a device that compacted: one whose header names
    /// what was compacted, or that holds transactions given as their row only. Off by default,
    /// as sync's `compaction` option is: such a content is then refused whole.
    pub compacted: bool,
    /// The device ids the content's frontier must name, exactly: those of the signed header
    /// sync judged (`spec/sync.md` section 8.4). `None` checks nothing.
    pub ids: Option<BTreeSet<DeviceId>>,
    /// Whether this device starts again from the content while it holds a log
    /// (`spec/storage.md` section 5.9, "Starting again"): it takes in what it lacks, checks
    /// what it holds, and makes its own writes above the frontier again on top. Off, only a
    /// database that holds nothing but its local id's transactions takes a content in.
    pub restart: bool,
    /// For a start that moves transactions to a new device id, the random offset the record of
    /// each id they leave moves by, as a take's (`spec/storage.md` section 15.1): in `1..2^39`,
    /// drawn from a secure source for each load. Not read otherwise.
    pub offset: u64,
}

/// The most writes one transaction can hold: a write takes at least 8 bytes of the largest
/// transaction's encoding.
const MAX_WRITES: i64 = 1 << 19;

/// The schema versions of the content's transactions, each with its chained hash.
type Schemas = BTreeSet<(u32, [u8; 32])>;

/// What a snapshot's header says.
struct Header {
    frontier: BTreeMap<DeviceId, u64>,
    compacted: BTreeMap<DeviceId, u64>,
    schemas: Schemas,
    transactions: u64,
}

/// What [`Database::snapshot_limits`] gives.
type Limits = (
    BTreeMap<DeviceId, u64>,
    HashMap<i64, i64>,
    BTreeMap<DeviceId, u64>,
);

/// One transaction of the log, as the first pass over it reads its row.
struct Row {
    txn: i64,
    dev: i64,
    first: i64,
    last: i64,
    saw: Vec<u8>,
    schema: i64,
    hash: Vec<u8>,
}

impl Database {
    /// Writes the content of a snapshot at `frontier` to `out` (`spec/storage.md` section
    /// 5.9): every transaction of every device id up to the write number the frontier gives
    /// it (an id not named counts as 0), with the writes compaction left. The host encrypts
    /// the stream and uploads it (`spec/sync.md` section 8.4). It is written as it is read,
    /// one transaction at a time, from one read transaction of the database.
    ///
    /// **Unstable**, as [`Database::apply`] is.
    ///
    /// Only with the core's `raw-entries` feature (which `sync` turns on): a snapshot's
    /// transactions hold attachment keys and addresses, which no app-facing call gives
    /// (`spec/data-model.md` section 4.1).
    ///
    /// # Errors
    ///
    /// `invalidValue`, with nothing written, if the frontier is not one this device can give:
    /// it names the local id, goes beyond what the device holds or ends inside a transaction,
    /// a transaction within it saw a write beyond it, or it is below what compaction removed
    /// ([`Database::compacted`]), or holds a pinned transaction. `storage` if SQLite fails or
    /// `out` cannot be written: then what was written is not a content and must be thrown
    /// away.
    #[cfg(feature = "raw-entries")]
    pub fn export_snapshot(
        &self,
        frontier: &BTreeMap<DeviceId, u64>,
        out: &mut dyn Write,
    ) -> Result<SnapshotReport> {
        self.conn.execute_batch("BEGIN")?;
        let result = self.write_snapshot(frontier, out);
        let ended = self.conn.execute_batch("COMMIT");
        if ended.is_err() && !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
        let report = result?;
        ended?;
        Ok(report)
    }

    /// The frontier without its zeros, its write number by device row, and what compaction
    /// removed; or `invalidValue` if this device cannot give a snapshot at it.
    fn snapshot_limits(&self, frontier: &BTreeMap<DeviceId, u64>) -> Result<Limits> {
        let frontier: BTreeMap<DeviceId, u64> = frontier
            .iter()
            .filter(|(_, n)| **n > 0)
            .map(|(id, n)| (*id, *n))
            .collect();
        let devs = device_numbers(&self.conn)?;
        let mut limits: HashMap<i64, i64> = HashMap::new();
        for (id, n) in &frontier {
            if *id == self.local.id {
                return Err(invalid("the frontier names this device's local id"));
            }
            let number = i64::try_from(*n).map_err(|_| invalid("a frontier beyond 2^63 - 1"))?;
            let dev = devs.get(id).copied();
            let ends: Option<i64> = self
                .conn
                .query_row(
                    "SELECT 1 FROM cairn_transactions t JOIN cairn_devices d ON d.dev = t.dev
                     WHERE t.dev = ?1 AND t.last = ?2 AND d.held >= ?2",
                    params![dev, number],
                    |r| r.get(0),
                )
                .optional()?;
            if ends.is_none() {
                return Err(invalid(
                    "the frontier goes beyond what this device holds, or ends inside a transaction",
                ));
            }
            if let Some(dev) = dev {
                limits.insert(dev, number);
            }
        }
        let compacted: BTreeMap<DeviceId, u64> = self
            .compacted()?
            .into_iter()
            .filter(|(_, n)| *n > 0)
            .collect();
        if compacted
            .iter()
            .any(|(id, n)| frontier.get(id).copied().unwrap_or(0) < *n)
        {
            return Err(invalid(
                "the frontier is below what compaction removed: its replacing writes would be \
                 left out",
            ));
        }
        // Pinned transactions are never sent on (`spec/sync.md` section 8.3).
        let pinned: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT value FROM cairn_meta WHERE name = 'pinned'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(bytes) = pinned
            && read_map(&bytes, "`pinned` in cairn_meta")?
                .iter()
                .any(|(id, first)| frontier.get(id).is_some_and(|n| n >= first))
        {
            return Err(invalid(
                "the frontier holds a pinned transaction, which is never sent on",
            ));
        }
        Ok((frontier, limits, compacted))
    }

    fn write_snapshot(
        &self,
        frontier: &BTreeMap<DeviceId, u64>,
        out: &mut dyn Write,
    ) -> Result<SnapshotReport> {
        let (frontier, limits, compacted) = self.snapshot_limits(frontier)?;
        let included = |row: &Row| limits.get(&row.dev).is_some_and(|l| row.last <= *l);
        // First pass: check that the frontier is closed (every transaction within it saw only
        // writes within it), count the transactions, gather their schema versions, and see
        // whether each comes right after its device's earlier ones, and after those it saw.
        let mut schemas = Schemas::new();
        let ids: HashMap<i64, DeviceId> = device_numbers(&self.conn)?
            .into_iter()
            .map(|(id, dev)| (dev, id))
            .collect();
        let mut passed: HashMap<DeviceId, u64> = HashMap::new();
        let mut in_order = true;
        let mut transactions = 0u64;
        self.each_row(|row| {
            if !included(row) {
                return Ok(());
            }
            if row.first < 1 || row.last < row.first {
                return Err(Error::new(
                    ErrorKind::Storage,
                    "a transaction whose last write is before its first",
                ));
            }
            let saw = read_map(&row.saw, "a transaction's `saw`")?;
            if saw
                .iter()
                .any(|(id, n)| frontier.get(id).copied().unwrap_or(0) < *n)
            {
                return Err(invalid(
                    "a transaction within the frontier saw a write beyond it",
                ));
            }
            let schema = u32::try_from(row.schema)
                .map_err(|_| Error::new(ErrorKind::Storage, "a schema version out of range"))?;
            let hash: [u8; 32] = row
                .hash
                .as_slice()
                .try_into()
                .map_err(|_| Error::new(ErrorKind::Storage, "a schema hash not of 32 bytes"))?;
            schemas.insert((schema, hash));
            transactions += 1;
            in_order = in_order
                && saw
                    .iter()
                    .all(|(id, n)| passed.get(id).is_some_and(|passed| passed >= n));
            let id = ids
                .get(&row.dev)
                .ok_or_else(|| Error::new(ErrorKind::Storage, "an unknown device"))?;
            let before = passed.insert(*id, row.last.unsigned_abs()).unwrap_or(0);
            in_order = in_order && row.first.unsigned_abs() == before + 1;
            Ok(())
        })?;
        let header = Header {
            frontier,
            compacted,
            schemas,
            transactions,
        };
        write_item(out, &header.encode())?;
        // Second pass: the transactions, in an order in which they can be taken in. Local order
        // mostly is one, and reads the log fastest. If a transaction is missing, neither is: the
        // walk stops at the gap.
        let mut report = SnapshotReport {
            transactions,
            compacted: 0,
        };
        let mut written = 0u64;
        let mut write = |txn: i64| {
            written += 1;
            let has_writes: bool = self
                .conn
                .prepare_cached(of_transaction!("SELECT EXISTS (SELECT 1", ")"))?
                .query_row([txn], |r| r.get(0))?;
            if has_writes {
                return write_item(out, &encode_transaction(&self.conn, txn)?);
            }
            report.compacted += 1;
            write_item(out, &self.compacted_item(txn)?)
        };
        if in_order {
            self.each_row(|row| {
                if included(row) {
                    write(row.txn)
                } else {
                    Ok(())
                }
            })?;
        } else {
            let mut order = order::CausalOrder::new(&self.conn, &limits)?;
            while let Some(txn) = order.next()? {
                write(txn)?;
            }
        }
        if written != transactions {
            return Err(Error::new(
                ErrorKind::Storage,
                "the log lacks a transaction that one within the frontier follows",
            ));
        }
        out.flush().map_err(|e| write_error(&e))?;
        Ok(report)
    }

    /// The item of transaction `txn`, whose writes compaction removed: its row only.
    fn compacted_item(&self, txn: i64) -> Result<Vec<u8>> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT d.id, t.first, t.last, t.saw, t.schema, t.hash, t.digest
                 FROM cairn_transactions t JOIN cairn_devices d ON d.dev = t.dev
                 WHERE t.txn = ?1",
            )?
            .query_row([txn], |r| {
                let mut e = Encoder::new();
                e.array(7);
                e.bytes(&r.get::<_, Vec<u8>>(0)?);
                e.integer(r.get(1)?);
                e.integer(r.get(2)?);
                e.raw(&r.get::<_, Vec<u8>>(3)?);
                e.integer(r.get(4)?);
                e.bytes(&r.get::<_, Vec<u8>>(5)?);
                e.bytes(&r.get::<_, Vec<u8>>(6)?);
                Ok(e.into_bytes())
            })?)
    }

    /// Calls `each` with every transaction row of the log, in local order.
    fn each_row(&self, mut each: impl FnMut(&Row) -> Result<()>) -> Result<()> {
        let mut statement = self.conn.prepare(
            "SELECT txn, dev, first, last, saw, schema, hash FROM cairn_transactions ORDER BY txn",
        )?;
        let mut rows = statement.query([])?;
        while let Some(r) = rows.next()? {
            each(&Row {
                txn: r.get(0)?,
                dev: r.get(1)?,
                first: r.get(2)?,
                last: r.get(3)?,
                saw: r.get(4)?,
                schema: r.get(5)?,
                hash: r.get(6)?,
            })?;
        }
        Ok(())
    }

    /// Takes in the content of a snapshot, read from `input`, as the starting log of this
    /// database, which must be empty but for its local-only collections (`spec/storage.md`
    /// section 5.9); or, with [`SnapshotLoad::restart`], on top of the log it holds ("Starting
    /// again": a transaction it holds must be the same and is skipped, and its own writes that
    /// did not see the frontier are made again on top, in place or under a new device id).
    /// Every transaction is
    /// checked as a received one is (`spec/storage.md` section 5.5), and the content as a
    /// whole: its form, that its transactions are exactly those up to its frontier, and that
    /// its schema versions are this device's. If any check fails, nothing is kept and the
    /// database stays as it was. The content is read one transaction at a time; a size it
    /// declares is never set aside before its bytes come.
    ///
    /// `options` says whether a content made by a device that compacted is taken in, and
    /// which device ids its frontier must name ([`SnapshotLoad`]).
    ///
    /// Afterwards the version vector ([`Database::version_vector`]) is the content's frontier,
    /// with a restart also the own writes above it, and the writes of other ids it held beyond
    /// the frontier, which stay.
    /// If `options` takes a compacted content, `compacted` ([`Database::compacted`]) is the
    /// header's: the limit the content's device compacted to, which covers the writes that
    /// replaced the removed ones as well, so a later cut-off pins them here as it does there.
    ///
    /// **Unstable**, as [`Database::apply`] is.
    ///
    /// Only with the core's `raw-entries` feature (which `sync` turns on): a snapshot's
    /// transactions hold attachment keys and addresses, which no app-facing call gives
    /// (`spec/data-model.md` section 4.1).
    ///
    /// # Errors
    ///
    /// The database is kept as it was on any error. Outside it, a start that moves transactions
    /// to a new id (`restart`) may leave: an id whose record another copy moved first, capped,
    /// since it is that copy's (this fails safe: the id was left already); the records it
    /// moved, if they could not be put back, until the next opening puts them back; and the
    /// record of a new id that was never taken.
    ///
    /// - `invalidValue` if the database is not empty (without `restart`) or was opened with
    ///   [`Durability::Normal`], the content was made by a device that compacted and
    ///   `options` does not accept that, its frontier names other ids than `options` gives, or
    ///   its transactions do not reach its frontier, go beyond it, come out of order, or fail
    ///   a check of a value;
    /// - `invalidEncoding` if the content is not in the form, is cut short, has bytes after its
    ///   end, or holds an item larger than the largest transaction;
    /// - `formatTooNew` if it was written in a newer form;
    /// - `schemaMismatch` if a schema version it names has another hash here, or a transaction
    ///   whose writes were compacted was made under a version this device does not hold;
    /// - `writeIdReused` if it holds a transaction under this device's local id, or under its
    ///   own id that it does not hold as the same transaction;
    /// - `storage` or `storageFull` if SQLite fails or `input` cannot be read.
    #[cfg(feature = "raw-entries")]
    pub fn load_snapshot(
        &mut self,
        input: &mut dyn Read,
        options: &SnapshotLoad,
    ) -> Result<SnapshotReport> {
        self.load_snapshot_and(input, options, |_, _| Ok(()))
    }

    /// As [`Database::load_snapshot`], and keeps sync's state in the same SQLite transaction:
    /// the bytes `state` gives for the content's frontier. So a crash leaves both or neither.
    ///
    /// **Unstable**, as [`Database::apply`] is.
    ///
    /// # Errors
    ///
    /// As [`Database::load_snapshot`].
    #[cfg(feature = "sync")]
    pub fn load_snapshot_keeping(
        &mut self,
        input: &mut dyn Read,
        options: &SnapshotLoad,
        state: impl FnOnce(BTreeMap<DeviceId, u64>) -> Vec<u8>,
    ) -> Result<SnapshotReport> {
        self.load_snapshot_and(input, options, |db, frontier| {
            let state = state(frontier.clone());
            set_meta(&db.conn, crate::database::SyncMeta::State.name(), state)
        })
    }

    #[cfg(feature = "raw-entries")]
    fn load_snapshot_and(
        &mut self,
        input: &mut dyn Read,
        options: &SnapshotLoad,
        keep: impl FnOnce(&Self, &BTreeMap<DeviceId, u64>) -> Result<()>,
    ) -> Result<SnapshotReport> {
        if self.durability == Durability::Normal {
            return err(
                ErrorKind::InvalidValue,
                "a database opened with durability normal cannot take in other devices' \
                 transactions: open it with durability full",
            );
        }
        let header =
            read_item(input, MAX_HEADER_BYTES)?.ok_or_else(|| encoding("the snapshot is empty"))?;
        let header = self.read_snapshot_header(&header)?;
        if !options.compacted && !header.compacted.is_empty() {
            return Err(invalid(
                "a snapshot made by a device that compacted, which this device does not take in \
                 while compaction is off",
            ));
        }
        if options
            .ids
            .as_ref()
            .is_some_and(|ids| !ids.iter().eq(header.frontier.keys()))
        {
            return Err(invalid(
                "the snapshot's frontier names other device ids than its signed header",
            ));
        }
        // A start decides what it makes again, and moves the records of ids it leaves, first.
        let plan = if options.restart {
            self.plan_restart(&header.frontier, options.offset)?
        } else {
            restart::RestartPlan::default()
        };
        // Every live query may change: they are told so once, and no list of the records taken
        // in is kept.
        let loaded = self.in_received_transaction(Partly::Undone, |db, touched| {
            let loaded = db.load_in_transaction(input, &header, options, &plan)?;
            if options.restart {
                // What waited in the quarantine for one of the content's transactions.
                db.take_back_waiting(touched)?;
            }
            keep(db, &header.frontier)?;
            Ok(loaded)
        });
        #[cfg(feature = "sync")]
        if loaded.is_err() && !matches!(self.back_out_take(&plan.moved), Ok(true)) {
            // The mark stays, and the next opening puts the records back.
            self.take_unsettled = true;
        }
        let (report, moved) = loaded?;
        if let Some((device, dev, held)) = moved {
            self.device = device;
            self.device_row = dev;
            self.held = held;
        }
        self.notify_live(&crate::live::Touched::everything());
        Ok(report)
    }

    fn load_in_transaction(
        &mut self,
        input: &mut dyn Read,
        header: &Header,
        options: &SnapshotLoad,
        plan: &restart::RestartPlan,
    ) -> Result<(SnapshotReport, Option<restart::Moved>)> {
        // Local-only collections' writes stay: no content holds the local id's (section 4.7).
        let used: bool = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM cairn_transactions WHERE dev != ?1)
                 OR EXISTS (SELECT 1 FROM cairn_quarantine WHERE dev != ?1)",
            [self.local.dev],
            |r| r.get(0),
        )?;
        if used && !options.restart {
            return Err(invalid(
                "a snapshot is taken in only by an empty database, or to start again",
            ));
        }
        // Every record is new: each is computed once, when the whole content is in.
        self.to_compute.all = !used && !options.restart;
        let compacted_refused = || {
            invalid(
                "a snapshot made by a device that compacted, which this device does not take in \
                 while compaction is off",
            )
        };
        let mut rules = Rules::read(&self.conn, Replaces::Nothing, &std::cell::Cell::new(false))?;
        // The cut-offs sync gave are of the batches it held, and none that the content covers
        // may be among them: the content goes in whole, and sync then gives them again.
        rules.cutoffs.clear();
        rules.frontiers.clear();
        let mut walls = WallCache::default();
        let mut report = SnapshotReport::default();
        while report.transactions < header.transactions {
            let bytes = read_item(input, MAX_ENTRY_BYTES)?.ok_or_else(|| {
                encoding(format!(
                    "the snapshot ends after {} of its {} transactions",
                    report.transactions, header.transactions
                ))
            })?;
            match bytes.first() {
                // An array of six: a transaction in its canonical encoding.
                Some(0x86) => {
                    let received = decode(&bytes)?;
                    let saw: BTreeMap<DeviceId, i64> = received.saw.iter().copied().collect();
                    header.covers(
                        received.device,
                        received.last,
                        &saw,
                        received.schema,
                        &received.hash,
                    )?;
                    if options.restart {
                        self.settle_quarantined(
                            &received.device,
                            received.first,
                            &received.digest,
                        )?;
                    }
                    self.take_in_now(&received, &rules, &mut walls, options.restart)?;
                }
                // An array of seven: a transaction whose writes were compacted.
                Some(0x87) => {
                    if !options.compacted {
                        return Err(compacted_refused());
                    }
                    if !(options.restart && self.holds_compacted(&bytes)?) {
                        self.take_in_compacted(&bytes, header, &rules)?;
                    }
                    report.compacted += 1;
                }
                _ => {
                    return Err(encoding(
                        "a snapshot's transaction is an array of six or seven",
                    ));
                }
            }
            report.transactions += 1;
        }
        if !at_end(input)? {
            return Err(encoding("bytes after the snapshot's last transaction"));
        }
        let mut moved = None;
        if options.restart {
            self.quarantine_given(&header.frontier)?;
            moved = self.finish_restart(header, plan)?;
        } else if self.version_vector()? != header.frontier {
            return Err(invalid(
                "the snapshot's transactions do not reach its frontier",
            ));
        }
        self.keep_compacted(&header.compacted, options.restart)?;
        if report.compacted > 0 && quarantine::may_need_compacted(self)? {
            return err(
                ErrorKind::SchemaMismatch,
                "a compacted transaction depends on one that this device cannot check until it \
                 has a newer schema version",
            );
        }
        Ok((report, moved))
    }

    /// Keeps the header's `compacted`, within the frontier: what this device lacks cannot tell
    /// which writes replaced the removed ones, and those must stay pinned too (`spec/storage.md`
    /// sections 5.8 and 5.9). It is empty unless the caller takes a compacted content. A
    /// device that starts again keeps what it compacted itself as well.
    fn keep_compacted(&self, header: &BTreeMap<DeviceId, u64>, restart: bool) -> Result<()> {
        if header.is_empty() {
            return Ok(());
        }
        let mut compacted = if restart {
            self.compacted()?
        } else {
            BTreeMap::new()
        };
        for (id, &n) in header {
            let at = compacted.entry(*id).or_insert(0);
            *at = (*at).max(n);
        }
        let mut e = Encoder::new();
        write_map(&mut e, &compacted);
        set_meta(&self.conn, "compacted", e.into_bytes())
    }

    fn read_snapshot_header(&self, bytes: &[u8]) -> Result<Header> {
        let item =
            cbor::decode(bytes).map_err(|e| encoding(format!("not deterministic CBOR: {e}")))?;
        let Item::Array(parts) = item else {
            return Err(encoding("a snapshot's header is an array"));
        };
        let [format, frontier, compacted, schema_items, transactions] = parts.as_slice() else {
            return Err(encoding("a snapshot's header has five parts"));
        };
        match format {
            Item::Unsigned(SNAPSHOT_FORMAT) => {}
            Item::Unsigned(n) if *n > SNAPSHOT_FORMAT => {
                return err(
                    ErrorKind::FormatTooNew,
                    format!("a snapshot in form {n}, newer than this core reads"),
                );
            }
            _ => return Err(encoding("a snapshot's form is 1")),
        }
        let frontier = write_numbers(frontier, "the frontier")?;
        let compacted = write_numbers(compacted, "what was compacted")?;
        if compacted
            .iter()
            .any(|(id, n)| frontier.get(id).copied().unwrap_or(0) < *n)
        {
            return Err(encoding("what was compacted goes beyond the frontier"));
        }
        if frontier.contains_key(&self.local.id) {
            return Err(Error::new(
                ErrorKind::WriteIdReused,
                "the snapshot's frontier names this device's local id",
            ));
        }
        let Item::Array(schema_items) = schema_items else {
            return Err(encoding("a snapshot's schema versions are an array"));
        };
        let mut schemas = Schemas::new();
        for pair in schema_items {
            let pair = match pair {
                Item::Array(pair) => match pair.as_slice() {
                    [version, Item::Bytes(hash)] => positive(version)
                        .and_then(|v| u32::try_from(v).ok())
                        .zip(<[u8; 32]>::try_from(hash.as_slice()).ok()),
                    _ => None,
                },
                _ => None,
            }
            .ok_or_else(|| encoding("a schema version is [version, 32-byte hash]"))?;
            if schemas.last().is_some_and(|last| *last >= pair) {
                return Err(encoding("schema versions are in order, none twice"));
            }
            if pair.0 <= self.version && pair.1 != self.chain.hash(pair.0) {
                return err(
                    ErrorKind::SchemaMismatch,
                    format!(
                        "the snapshot's schema version {} has another hash here",
                        pair.0
                    ),
                );
            }
            schemas.insert(pair);
        }
        let Item::Unsigned(transactions) = transactions else {
            return Err(encoding("a snapshot's transaction count is a whole number"));
        };
        Ok(Header {
            frontier,
            compacted,
            schemas,
            transactions: *transactions,
        })
    }

    /// Takes in a transaction given as its row only, its writes removed by compaction on the
    /// device that made the snapshot. It changes no record: compaction removed only writes
    /// that later writes, also in the content, replaced.
    fn take_in_compacted(&mut self, bytes: &[u8], header: &Header, rules: &Rules) -> Result<()> {
        let parts = row_parts(bytes)?;
        let [device, first, last, saw, schema, hash, digest] = parts.as_slice() else {
            return Err(encoding("a compacted transaction has seven parts"));
        };
        let bytes_of = |item: &Item, n: usize| match item {
            Item::Bytes(b) if b.len() == n => Some(b.clone()),
            _ => None,
        };
        let device: DeviceId = bytes_of(device, 16)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| encoding("the device id is 16 bytes"))?;
        let first = positive(first).ok_or_else(|| encoding("`first` is a write number from 1"))?;
        let last = positive(last)
            .filter(|l| *l >= first && *l - first < MAX_WRITES)
            .ok_or_else(|| {
                encoding(
                    "`last` is a write number from `first`, within the writes of one transaction",
                )
            })?;
        let saw_map = write_numbers(saw, "`saw`")?;
        if saw_map.contains_key(&device) {
            return Err(encoding("`saw` holds the transaction's own device id"));
        }
        let saw: BTreeMap<DeviceId, i64> = saw_map
            .iter()
            .map(|(id, n)| (*id, i64::try_from(*n).unwrap_or(i64::MAX)))
            .collect();
        let schema = positive(schema)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| encoding("`schema` is a version from 1"))?;
        let hash: [u8; 32] = bytes_of(hash, 32)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| encoding("`hash` is 32 bytes"))?;
        let digest = bytes_of(digest, 32).ok_or_else(|| encoding("`digest` is 32 bytes"))?;
        header.covers(device, last, &saw, schema, &hash)?;
        // Compaction removes writes only up to its limit: a compacted transaction beyond it
        // would later be given to other devices without its writes.
        if u64::try_from(last)
            .is_ok_and(|l| l > header.compacted.get(&device).copied().unwrap_or(0))
        {
            return Err(encoding(
                "a compacted transaction beyond what the snapshot says was compacted",
            ));
        }
        if schema > self.version || hash != self.chain.hash(schema) {
            return err(
                ErrorKind::SchemaMismatch,
                format!(
                    "a compacted transaction under schema version {schema}, which this device \
                     does not hold"
                ),
            );
        }
        if saw.contains_key(&self.local.id) {
            return Err(encoding("`saw` holds this device's local id"));
        }
        if device == self.device || device == self.local.id {
            return err(
                ErrorKind::WriteIdReused,
                "a compacted transaction under this device's own or local id",
            );
        }
        // As for a transaction with its writes (`spec/storage.md` section 5.7).
        if rules.excludes(device, first, last, &saw, true).is_some() {
            return Err(invalid(
                "a transaction the cut-offs or late frontiers exclude",
            ));
        }
        if !self.follows_held(device, first, &saw)? {
            return Err(invalid(
                "a transaction before the writes it follows: the transactions are out of order or \
                 one is missing",
            ));
        }
        let mut add_device = self
            .conn
            .prepare_cached("INSERT OR IGNORE INTO cairn_devices (id, held) VALUES (?1, 0)")?;
        add_device.execute([device.to_vec()])?;
        for id in saw.keys() {
            add_device.execute([id.to_vec()])?;
        }
        drop(add_device);
        let mut saw_bytes = Encoder::new();
        write_map(&mut saw_bytes, &saw_map);
        self.conn.execute(
            "INSERT INTO cairn_transactions (dev, first, last, saw, schema, hash, digest)
             SELECT dev, ?2, ?3, ?4, ?5, ?6, ?7 FROM cairn_devices WHERE id = ?1",
            params![
                device.to_vec(),
                first,
                last,
                saw_bytes.into_bytes(),
                schema,
                hash.to_vec(),
                digest
            ],
        )?;
        self.conn.execute(
            "UPDATE cairn_devices SET held = ?1 WHERE id = ?2",
            params![last, device.to_vec()],
        )?;
        Ok(())
    }
    /// Whether this device holds every write a transaction of `device` from `first`, with
    /// `saw`, follows, and none of its own.
    fn follows_held(
        &self,
        device: DeviceId,
        first: i64,
        saw: &BTreeMap<DeviceId, i64>,
    ) -> Result<bool> {
        let held = |id: &DeviceId| -> Result<i64> {
            Ok(self
                .conn
                .prepare_cached("SELECT held FROM cairn_devices WHERE id = ?1")?
                .query_row([id.to_vec()], |r| r.get(0))
                .optional()?
                .unwrap_or(0))
        };
        if held(&device)?.checked_add(1) != Some(first) {
            return Ok(false);
        }
        for (id, n) in saw {
            if held(id)? < *n {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl Header {
    fn encode(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        e.array(5);
        e.unsigned(SNAPSHOT_FORMAT);
        write_map(&mut e, &self.frontier);
        write_map(&mut e, &self.compacted);
        e.array(self.schemas.len());
        for (version, hash) in &self.schemas {
            e.array(2);
            e.unsigned(u64::from(*version));
            e.bytes(hash);
        }
        e.unsigned(self.transactions);
        e.into_bytes()
    }

    /// Checks that a transaction of the content lies within its frontier, with all it saw,
    /// and was made under a schema version the header names.
    fn covers(
        &self,
        device: DeviceId,
        last: i64,
        saw: &BTreeMap<DeviceId, i64>,
        schema: u32,
        hash: &[u8; 32],
    ) -> Result<()> {
        if !self.schemas.contains(&(schema, *hash)) {
            return Err(encoding(
                "a transaction under a schema version the snapshot's header does not name",
            ));
        }
        let within = |id: &DeviceId, n: i64| {
            u64::try_from(n).is_ok_and(|n| n <= self.frontier.get(id).copied().unwrap_or(0))
        };
        if !within(&device, last) || saw.iter().any(|(id, n)| !within(id, *n)) {
            return Err(invalid(
                "a transaction of the snapshot goes beyond its frontier",
            ));
        }
        Ok(())
    }
}

/// The parts of a compacted transaction's item, decoded.
fn row_parts(bytes: &[u8]) -> Result<Vec<Item>> {
    if bytes.len() > MAX_ENTRY_BYTES {
        return Err(encoding(
            "a compacted transaction larger than the largest transaction",
        ));
    }
    match cbor::decode(bytes).map_err(|e| encoding(format!("not deterministic CBOR: {e}")))? {
        Item::Array(parts) => Ok(parts),
        _ => Err(encoding("a compacted transaction is an array")),
    }
}

/// A map from device id to write number from 1, as the header and `saw` give it.
fn write_numbers(item: &Item, what: &str) -> Result<BTreeMap<DeviceId, u64>> {
    let bad = || {
        encoding(format!(
            "{what} maps 16-byte device ids to write numbers from 1"
        ))
    };
    let Item::Map(pairs) = item else {
        return Err(bad());
    };
    let mut out = BTreeMap::new();
    for (key, value) in pairs {
        let id = match key {
            Item::Bytes(b) => DeviceId::try_from(b.as_slice()).ok(),
            _ => None,
        }
        .ok_or_else(bad)?;
        let n = positive(value).ok_or_else(bad)?;
        out.insert(id, n.unsigned_abs());
    }
    Ok(out)
}

fn write_error(error: &std::io::Error) -> Error {
    Error::new(
        ErrorKind::Storage,
        format!("cannot write the snapshot: {error}"),
    )
}

/// Writes one item: its length as 4 bytes, big-endian, then its bytes.
fn write_item(out: &mut dyn Write, bytes: &[u8]) -> Result<()> {
    let len = u32::try_from(bytes.len())
        .map_err(|_| Error::new(ErrorKind::Storage, "an item larger than 4 GiB"))?;
    out.write_all(&len.to_be_bytes())
        .and_then(|()| out.write_all(bytes))
        .map_err(|e| write_error(&e))
}

fn read_error(error: &std::io::Error) -> Error {
    Error::new(
        ErrorKind::Storage,
        format!("cannot read the snapshot: {error}"),
    )
}

/// Whether `input` has no byte left.
fn at_end(input: &mut dyn Read) -> Result<bool> {
    let mut byte = [0u8; 1];
    loop {
        match input.read(&mut byte) {
            Ok(n) => return Ok(n == 0),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(read_error(&e)),
        }
    }
}

/// Reads one item of at most `max` bytes, or `None` at the end of the input. The bytes are
/// read as they come, never set aside for the length the item declares.
fn read_item(input: &mut dyn Read, max: usize) -> Result<Option<Vec<u8>>> {
    let mut head = [0u8; 4];
    let mut got = 0;
    while got < head.len() {
        match input.read(&mut head[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(read_error(&e)),
        }
    }
    match got {
        0 => return Ok(None),
        4 => {}
        _ => return Err(encoding("the snapshot is cut short")),
    }
    let len = usize::try_from(u32::from_be_bytes(head)).unwrap_or(usize::MAX);
    if len > max {
        return Err(encoding(format!(
            "an item of {len} bytes in the snapshot, larger than {max} bytes"
        )));
    }
    let mut bytes = Vec::new();
    input
        .take(u64::try_from(len).unwrap_or(u64::MAX))
        .read_to_end(&mut bytes)
        .map_err(|e| read_error(&e))?;
    if bytes.len() < len {
        return Err(encoding("the snapshot is cut short"));
    }
    Ok(Some(bytes))
}

mod order;
mod restart;

#[cfg(test)]
mod restart_tests;
#[cfg(test)]
mod tests;
