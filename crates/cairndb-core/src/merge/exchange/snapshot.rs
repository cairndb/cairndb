//! A snapshot's content (`spec/storage.md` section 5.9): the change log at a frontier, written
//! as a stream so that a device that joins can start from it instead of from every batch.
//!
//! The content is a header, then one item per transaction at or below the frontier, in an
//! order in which they can be taken in. Making one reads the log in one read transaction; loading one takes it into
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
use super::set_aside::{Rules, read_map, write_map};
use super::{encoding, invalid};
use crate::database::{Database, Durability};
use crate::encoding::cbor::{self, Encoder, Item};
use crate::error::{Error, ErrorKind, Result, err};
use crate::merge::clock::WallCache;
use crate::merge::record_log::device_numbers;
use crate::platform::DeviceId;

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
    /// Transactions in the content.
    pub transactions: u64,
}

/// How [`Database::load_snapshot`] takes a content in.
///
/// **Unstable**, as [`Database::apply`] is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SnapshotLoad {
    /// The device ids the content's frontier must name, exactly: those of the signed header
    /// sync judged (`spec/sync.md` section 8.4). `None` checks nothing.
    pub ids: Option<BTreeSet<DeviceId>>,
    /// Whether this device starts again from the content while it holds a log
    /// (`spec/storage.md` section 5.9, "Starting again"): it takes in what it lacks and checks
    /// what it holds, and its own writes above the frontier stay as they are. Off, only a
    /// database that holds nothing but its local id's transactions takes a content in.
    pub restart: bool,
}

/// The schema versions of the content's transactions, each with its chained hash.
type Schemas = BTreeSet<(u32, [u8; 32])>;

/// What a snapshot's header says.
struct Header {
    frontier: BTreeMap<DeviceId, u64>,
    schemas: Schemas,
    transactions: u64,
}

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
    /// it (an id not named counts as 0). The host encrypts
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
    /// or a transaction within it saw a write beyond it. `storage` if SQLite fails or `out`
    /// cannot be written: then what was written is not a content and must be thrown away.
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

    /// The frontier without its zeros, and its write number by device row; or `invalidValue`
    /// if this device cannot give a snapshot at it.
    fn snapshot_limits(
        &self,
        frontier: &BTreeMap<DeviceId, u64>,
    ) -> Result<(BTreeMap<DeviceId, u64>, HashMap<i64, i64>)> {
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
        Ok((frontier, limits))
    }

    fn write_snapshot(
        &self,
        frontier: &BTreeMap<DeviceId, u64>,
        out: &mut dyn Write,
    ) -> Result<SnapshotReport> {
        let (frontier, limits) = self.snapshot_limits(frontier)?;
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
            schemas,
            transactions,
        };
        write_item(out, &header.encode())?;
        // Second pass: the transactions, in an order in which they can be taken in. Local order
        // mostly is one, and reads the log fastest. If a transaction is missing, neither is: the
        // walk stops at the gap.
        let mut written = 0u64;
        let mut write = |txn: i64| {
            written += 1;
            write_item(out, &encode_transaction(&self.conn, txn)?)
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
        Ok(SnapshotReport { transactions })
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
    /// again": a transaction it holds must be the same and is skipped, and its own writes above
    /// the frontier stay as they are). Every transaction is checked as a received one is
    /// (`spec/storage.md` section 5.5), and the content as a whole: its form, that its transactions are exactly those up to its frontier, and that
    /// its schema versions are this device's. If any check fails, nothing is kept and the
    /// database stays as it was. The content is read one transaction at a time; a size it
    /// declares is never set aside before its bytes come.
    ///
    /// `options` says which device ids its frontier must name ([`SnapshotLoad`]).
    ///
    /// Afterwards the version vector ([`Database::version_vector`]) is the content's frontier,
    /// with a restart also the own writes above it, and the writes of other ids it held beyond
    /// the frontier, which stay.
    ///
    /// **Unstable**, as [`Database::apply`] is.
    ///
    /// Only with the core's `raw-entries` feature (which `sync` turns on): a snapshot's
    /// transactions hold attachment keys and addresses, which no app-facing call gives
    /// (`spec/data-model.md` section 4.1).
    ///
    /// # Errors
    ///
    /// The database is kept as it was on any error.
    ///
    /// - `invalidValue` if the database is not empty (without `restart`) or was opened with
    ///   [`Durability::Normal`], or if the content's frontier names other ids than `options` gives, or
    ///   its transactions do not reach its frontier, go beyond it, come out of order, or fail
    ///   a check of a value;
    /// - `invalidEncoding` if the content is not in the form, is cut short, has bytes after its
    ///   end, or holds an item larger than the largest transaction;
    /// - `formatTooNew` if it was written in a newer form;
    /// - `schemaMismatch` if a schema version it names has another hash here;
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
            crate::database::set_meta(&db.conn, crate::database::SyncMeta::State.name(), state)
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
        if options
            .ids
            .as_ref()
            .is_some_and(|ids| !ids.iter().eq(header.frontier.keys()))
        {
            return Err(invalid(
                "the snapshot's frontier names other device ids than its signed header",
            ));
        }
        if options.restart {
            self.check_own_writes(&header.frontier)?;
        }
        // Every live query may change: they are told so once, and no list of the records taken
        // in is kept.
        let loaded = self.in_received_transaction(Partly::Undone, |db, touched| {
            let loaded = db.load_in_transaction(input, &header, options)?;
            if options.restart {
                // What waited in the quarantine for one of the content's transactions.
                db.take_back_waiting(touched)?;
            }
            keep(db, &header.frontier)?;
            Ok(loaded)
        });
        let report = loaded?;
        self.notify_live(&crate::live::Touched::everything());
        Ok(report)
    }

    fn load_in_transaction(
        &mut self,
        input: &mut dyn Read,
        header: &Header,
        options: &SnapshotLoad,
    ) -> Result<SnapshotReport> {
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
        let mut rules = Rules::read(&self.conn)?;
        // The cut-offs sync gave are of the batches it held, and none that the content covers
        // may be among them: the content goes in whole, and sync then gives them again.
        rules.cutoffs.clear();
        let mut walls = WallCache::default();
        let mut report = SnapshotReport::default();
        while report.transactions < header.transactions {
            let bytes = read_item(input, MAX_ENTRY_BYTES)?.ok_or_else(|| {
                encoding(format!(
                    "the snapshot ends after {} of its {} transactions",
                    report.transactions, header.transactions
                ))
            })?;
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
                self.settle_quarantined(&received.device, received.first, &received.digest)?;
            }
            self.take_in_now(&received, &rules, &mut walls, options.restart)?;
            report.transactions += 1;
        }
        if !at_end(input)? {
            return Err(encoding("bytes after the snapshot's last transaction"));
        }
        if options.restart {
            self.quarantine_given(&header.frontier)?;
            self.check_frontier_reached(&header.frontier)?;
            self.keep_brought(&header.frontier)?;
        } else if self.version_vector()? != header.frontier {
            return Err(invalid(
                "the snapshot's transactions do not reach its frontier",
            ));
        }
        Ok(report)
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
        if *compacted != Item::Map(Vec::new()) {
            return Err(encoding(
                "a snapshot in form 1 holds every write: its third part is an empty map",
            ));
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
            schemas,
            transactions: *transactions,
        })
    }
}

impl Header {
    fn encode(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        e.array(5);
        e.unsigned(SNAPSHOT_FORMAT);
        write_map(&mut e, &self.frontier);
        // A later form names here what compaction removed (section 5.8).
        e.map(0);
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

#[cfg(feature = "sync")]
mod compare;
mod order;
mod restart;

#[cfg(test)]
mod restart_tests;
#[cfg(test)]
mod tests;
