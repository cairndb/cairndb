//! Quarantine (`spec/storage.md` section 5.7): received transactions that a move to a schema
//! version finds bad, set aside with every transaction that depends on them.
//!
//! A transaction made under a version this device did not hold yet passes the schema check on
//! receipt, and changes to fields it did not know pass only the encoding check. When the device
//! moves to the version that knows them, those that fail are moved to `cairn_quarantine`, out of
//! the log, in the same SQLite transaction as the move.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::{OptionalExtension, params};

use crate::database::Database;
use crate::encoding::cbor;
use crate::error::{Error, ErrorKind, Result};
use crate::merge::exchange::{check_change, count_log_move, encode_transaction};
use crate::merge::record_log::{device_numbers, read_vector};
use crate::schema::chain::{CollectionId, FieldId};
use crate::storage::of_transaction;

/// What a move to a schema version set aside. The app gets one for each move that quarantined
/// transactions; their writes no longer show in reads or history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuarantineReport {
    /// The schema version whose move found them.
    pub version: u32,
    /// How many transactions were quarantined.
    pub transactions: usize,
    /// Whether any of them was this device's own. The device then took a new device id.
    pub own: bool,
}

/// What [`run`] did.
pub(crate) struct Outcome {
    /// The records the quarantined transactions touched.
    pub touched: BTreeSet<(CollectionId, String)>,
    /// How many transactions were quarantined.
    pub count: usize,
    /// Whether one of them was this device's own.
    pub own: bool,
}

/// Finds and quarantines the transactions a move from version `before` to `version` finds bad
/// (steps 1 to 3 of `spec/storage.md` section 5.7). The caller computes the touched records
/// again and takes a new device id if `own`.
pub(crate) fn run(db: &Database, version: u32, before: u32) -> Result<Outcome> {
    let bad = find_bad(db, version, before)?;
    if bad.is_empty() {
        return Ok(Outcome {
            touched: BTreeSet::new(),
            count: 0,
            own: false,
        });
    }
    let moved = with_dependents(&db.conn, &bad)?;
    count_log_move(&db.conn)?;
    move_out(db, version, &moved)
}

/// The records written by the transactions a move from version `before` to `version` finds bad
/// itself (step 1), whose values may not fit that version's fields: nothing computes these
/// records at `version` before [`run`] sets the transactions aside.
pub(crate) fn bad_records(
    db: &Database,
    version: u32,
    before: u32,
) -> Result<BTreeSet<(CollectionId, String)>> {
    let mut statement = (db.conn).prepare(of_transaction!("SELECT collection, key"))?;
    let mut records = BTreeSet::new();
    for txn in find_bad(db, version, before)?.into_keys() {
        for record in statement.query_map([txn], |r| Ok((r.get(0)?, r.get(1)?)))? {
            records.insert(record?);
        }
    }
    Ok(records)
}

/// Step 1: the transactions made under `version` with another hash; those with a change to a
/// field the move from `before` makes known that does not fit it, or a write to a local-only
/// collection it makes known; and those that write to a collection or field the version they
/// state does not have ([`find_foreign`]).
fn find_bad(db: &Database, version: u32, before: u32) -> Result<BTreeMap<i64, &'static str>> {
    let conn = &db.conn;
    let mut bad: BTreeMap<i64, &'static str> = BTreeMap::new();
    let mut statement =
        conn.prepare("SELECT txn FROM cairn_transactions WHERE schema = ?1 AND hash != ?2")?;
    for txn in statement.query_map(params![version, db.chain.hash(version).to_vec()], |r| {
        r.get::<_, i64>(0)
    })? {
        bad.insert(txn?, "schemaMismatch");
    }
    drop(statement);
    find_foreign(db, version, before, &mut bad)?;
    let ids = db.chain.version_ids(version);
    let old = (before > 0).then(|| db.chain.version_ids(before));
    let schema = db.chain.schema(version);
    for (name, &collection) in &ids.collections {
        // A local-only collection the move makes known: its writes are never sent, so a
        // received write to it, taken in before this device knew the collection, is refused
        // now (`spec/storage.md` section 5.7).
        let newly_known = old.is_none_or(|o| !o.collections.values().any(|&c| c == collection));
        if newly_known {
            // So is one that states a version before the one that adds the collection. No
            // device takes it in: only a log from before that was checked holds one.
            let mut statement = conn.prepare_cached(
                "SELECT w.txn FROM cairn_writes w JOIN cairn_devices d ON d.dev = w.dev
                 JOIN cairn_transactions t ON t.txn = w.txn
                 WHERE w.collection = ?1 AND d.local = 0 AND (?2 OR t.schema < ?3)",
            )?;
            let local = schema.collections[name].local;
            for txn in
                statement.query_map(params![collection, local, version], |r| r.get::<_, i64>(0))?
            {
                bad.entry(txn?).or_insert("invalidValue");
            }
        }
        let known_before: BTreeSet<FieldId> = old
            .and_then(|o| o.fields.get(&collection))
            .map(|f| f.values().copied().collect())
            .unwrap_or_default();
        for (path, &field) in &ids.fields[&collection] {
            if known_before.contains(&field) {
                continue;
            }
            let def = &schema.collections[name].fields[path];
            let mut statement = conn.prepare_cached(
                "SELECT w.txn, w.kind, c.op, r.name, c.value, t.schema < ?3 FROM cairn_changes c
                 JOIN cairn_writes w ON w.dev = c.dev AND w.number = c.number
                 JOIN cairn_transactions t ON t.txn = w.txn
                 LEFT JOIN cairn_rules r ON r.rule = c.rule
                 WHERE w.collection = ?1 AND c.field = ?2",
            )?;
            let rows = statement
                .query_map(params![collection, field, version], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Vec<u8>>(4)?,
                        r.get::<_, bool>(5)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (txn, write_kind, change_op, rule, value, too_old) in rows {
                let fits = !too_old
                    && cbor::decode(&value).is_ok_and(|item| {
                        check_change(def, write_kind, change_op, rule.as_deref(), &item).is_ok()
                    });
                if !fits {
                    bad.entry(txn).or_insert("invalidValue");
                }
            }
        }
    }
    Ok(bad)
}

/// Adds to `bad` the transactions that write to a collection or a field the schema version they
/// state does not have, as far as the move from `before` to `version` can tell: of those made
/// under `version`, any it lacks; of those made under a later one, any that a version before it
/// had and it lacks, since an id is never used again.
fn find_foreign(
    db: &Database,
    version: u32,
    before: u32,
    bad: &mut BTreeMap<i64, &'static str>,
) -> Result<()> {
    let ids = db.chain.version_ids(version);
    let foreign = |stated: i64, collection: CollectionId, field: Option<FieldId>| {
        let under_it = stated == i64::from(version);
        let Some(fields) = ids.fields.get(&collection) else {
            return under_it || db.chain.knows_collection(before, collection);
        };
        field.is_some_and(|field| {
            !fields.values().any(|&id| id == field)
                && (under_it || db.chain.knows_field(before, collection, field))
        })
    };
    // Each kind of write once: the ids a transaction names repeat.
    let mut looked: HashMap<(i64, CollectionId, Option<FieldId>), bool> = HashMap::new();
    let mut statement = db.conn.prepare(
        "SELECT t.txn, t.schema, w.collection, c.field FROM cairn_transactions t
         JOIN cairn_writes w ON w.dev = t.dev AND w.number BETWEEN t.first AND t.last
         LEFT JOIN cairn_changes c ON c.dev = w.dev AND c.number = w.number
         WHERE t.schema >= ?1",
    )?;
    let mut rows = statement.query([version])?;
    while let Some(row) = rows.next()? {
        let (stated, collection, field) = (row.get(1)?, row.get(2)?, row.get(3)?);
        let is_foreign = *(looked.entry((stated, collection, field)))
            .or_insert_with(|| foreign(stated, collection, field));
        if is_foreign {
            bad.entry(row.get(0)?).or_insert("invalidValue");
        }
    }
    Ok(())
}

/// The transactions, by local number, that a move to a version after the running one can
/// quarantine: those made under one, and those that depend on one of them, directly or through
/// others. The others were checked whole when they came (`spec/storage.md` section 5.5).
pub(crate) fn may_be_quarantined(db: &Database) -> Result<BTreeSet<i64>> {
    let conn = &db.conn;
    let newer: BTreeMap<i64, &'static str> = conn
        .prepare("SELECT txn FROM cairn_transactions WHERE schema > ?1")?
        .query_map([db.version], |r| Ok((r.get(0)?, "newer")))?
        .collect::<rusqlite::Result<_>>()?;
    if newer.is_empty() {
        return Ok(BTreeSet::new());
    }
    let all = with_dependents(conn, &newer)?;
    Ok(all.into_iter().map(|moved| moved.txn).collect())
}

/// Whether a transaction whose writes were compacted is among [`may_be_quarantined`]: one that
/// a move could not quarantine, as its writes are gone. Compaction leaves none, so only a
/// snapshot's content can bring one (`spec/storage.md` section 5.9).
pub(crate) fn may_need_compacted(db: &Database) -> Result<bool> {
    let mut has_writes = db
        .conn
        .prepare(of_transaction!("SELECT EXISTS (SELECT 1", ")"))?;
    for txn in may_be_quarantined(db)? {
        if !has_writes.query_row([txn], |r| r.get::<_, bool>(0))? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Step 2: the bad transactions with every one that depends on them: a later one of the same
/// device, or one that saw one of its writes; by local number.
fn with_dependents(
    conn: &rusqlite::Connection,
    bad: &BTreeMap<i64, &'static str>,
) -> Result<Vec<Moved>> {
    let devs = device_numbers(conn)?;
    // For each device row, the lowest first write number of a bad transaction: a transaction
    // depends on a bad one if it is a later one of the same device, or it saw that write. So
    // each pass costs one look per device a transaction names, however many are bad, and only
    // these numbers are held.
    let mut lowest: HashMap<i64, i64> = HashMap::new();
    // The log is mostly in causal order, but not always after this device made its own
    // transactions again on top of a snapshot (section 5.9). So the first pass mostly finds
    // every dependent, and the last one finds none beyond those.
    loop {
        let mut grew = false;
        let mut found = Vec::new();
        let mut statement =
            conn.prepare("SELECT txn, dev, first, saw FROM cairn_transactions ORDER BY txn")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let (txn, dev, first): (i64, i64, i64) = (row.get(0)?, row.get(1)?, row.get(2)?);
            let reason = match bad.get(&txn) {
                Some(&reason) => reason,
                None if lowest.get(&dev).is_some_and(|&f| first > f) => "dependent",
                None => {
                    let saw = read_vector(&row.get::<_, Vec<u8>>(3)?, &devs)?;
                    if !(saw.iter()).any(|(dev, n)| lowest.get(dev).is_some_and(|f| n >= f)) {
                        continue;
                    }
                    "dependent"
                }
            };
            let entry = lowest.entry(dev).or_insert(i64::MAX);
            if first < *entry {
                *entry = first;
                grew = true;
            }
            found.push(Moved {
                txn,
                dev,
                first,
                reason,
            });
        }
        if !grew {
            return Ok(found);
        }
    }
}

/// A transaction to move out of the log.
pub(crate) struct Moved {
    /// Its local number.
    pub txn: i64,
    /// Its device's local number.
    pub dev: i64,
    /// Its first write number.
    pub first: i64,
    /// Why.
    pub reason: &'static str,
}

/// Whether transaction `?1` still has every write it was made with.
pub(crate) const HAS_ALL_WRITES: &str =
    "SELECT t.last - t.first + 1 = (SELECT COUNT(*) FROM cairn_writes w
       WHERE w.dev = t.dev AND w.number BETWEEN t.first AND t.last)
     FROM cairn_transactions t WHERE t.txn = ?1";

/// Step 3: moves the transactions to `cairn_quarantine`, found by the move to `version` (or,
/// for sync's reasons, while the device runs it), and lowers `held` for their devices.
pub(crate) fn move_out(db: &Database, version: u32, moved: &[Moved]) -> Result<Outcome> {
    let conn = &db.conn;
    let mut touched = BTreeSet::new();
    let mut lowest: BTreeMap<i64, i64> = BTreeMap::new();
    for row in moved {
        // A transaction compaction took the writes of cannot be rebuilt: never quarantine a
        // body that is not the transaction's (`spec/storage.md` section 5.8).
        let whole: bool = conn.query_row(HAS_ALL_WRITES, [row.txn], |r| r.get(0))?;
        if !whole {
            return Err(Error::new(
                ErrorKind::Storage,
                "a transaction to quarantine was compacted: its writes are gone",
            ));
        }
        let body = encode_transaction(conn, row.txn)?;
        let held: Option<Vec<u8>> = conn
            .query_row(
                "SELECT body FROM cairn_quarantine WHERE dev = ?1 AND first = ?2",
                params![row.dev, row.first],
                |r| r.get(0),
            )
            .optional()?;
        if held.as_ref().is_some_and(|held| *held != body) {
            // Two transactions under the same write ids: proof of reused ids. The quarantined
            // one stays, as the evidence, and the device is marked as one that reused write
            // ids (never this device's own row, as `apply` does); the one in the log still
            // leaves it, so the rule that excludes it applies.
            if row.dev == db.device_row {
                db.log(crate::log::LogLevel::Warn, "ownIdReused", |_| {
                    "a transaction of this device left the log for one kept under the same \
                     write ids, which only a copy of this database can have made: the kept one \
                     stays, and this device's own transaction is dropped"
                        .to_owned()
                });
            } else {
                conn.execute(
                    "UPDATE cairn_devices SET refused = 1 WHERE dev = ?1",
                    [row.dev],
                )?;
            }
        } else {
            conn.execute(
                "INSERT INTO cairn_quarantine (dev, first, reason, version, body) VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (dev, first) DO UPDATE SET reason = excluded.reason,
                   version = excluded.version",
                params![row.dev, row.first, row.reason, version, body],
            )?;
        }
        let mut statement = conn.prepare_cached(of_transaction!("SELECT collection, key"))?;
        for record in statement.query_map([row.txn], |r| Ok((r.get(0)?, r.get(1)?)))? {
            touched.insert(record?);
        }
        for table in ["cairn_changes", "cairn_attachment_changes"] {
            conn.execute(
                &format!(
                    "DELETE FROM {table} WHERE dev = ?1 AND number BETWEEN ?2 AND
                       (SELECT last FROM cairn_transactions WHERE txn = ?3)"
                ),
                params![row.dev, row.first, row.txn],
            )?;
        }
        conn.execute(of_transaction!("DELETE"), [row.txn])?;
        conn.execute("DELETE FROM cairn_transactions WHERE txn = ?1", [row.txn])?;
        let entry = lowest.entry(row.dev).or_insert(row.first);
        *entry = (*entry).min(row.first);
    }
    for (dev, first) in &lowest {
        conn.execute(
            "UPDATE cairn_devices SET held = ?1 WHERE dev = ?2",
            params![first - 1, dev],
        )?;
    }
    Ok(Outcome {
        touched,
        count: moved.len(),
        own: lowest.contains_key(&db.device_row),
    })
}
