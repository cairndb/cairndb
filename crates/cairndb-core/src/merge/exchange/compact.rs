//! Compaction: removing from the change log the writes that stable writes replaced
//! (`spec/storage.md` section 5.8), so the log stops growing without limit.
//!
//! The rules are deliberately narrow. A write goes only if removing it changes no record, no
//! conflict, no history read and no merge of a write still to come: it is an update whose every
//! change is replaced by one later write that everything after it saw. A transaction's writes go
//! all together or not at all; its row in `cairn_transactions` stays, so a transaction sent again
//! is still known by its digest.

use std::collections::{BTreeMap, HashMap, HashSet};

use rusqlite::{OptionalExtension, params};

use super::apply::Partly;
use super::entry::decode;
use super::set_aside::{read_map, write_map};
use crate::database::{Database, set_meta};
use crate::encoding::cbor::Encoder;
use crate::error::{Error, ErrorKind, Result};
use crate::merge::clock::WALL_CEILING;
use crate::merge::history::kept;
use crate::merge::quarantine::may_be_quarantined;
use crate::merge::record_log::{LogWrite, RecordLog, device_numbers};
use crate::platform::DeviceId;
use crate::schema::chain::{CollectionId, FieldId};
use crate::sort::sort;
use crate::storage::{kind, op};

/// What [`Database::compact_to`] removed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CompactReport {
    /// Transactions whose writes were removed. Their rows stay, as a compact range.
    pub transactions: u64,
    /// Writes removed, with their changes.
    pub writes: u64,
    /// Whether the call stopped at its bound on the transactions it looks at: call again to go
    /// on from there.
    pub more: bool,
}

/// The most writes a record may have for the general, quadratic check; a larger record whose
/// writes do not form one chain keeps them all.
const MAX_GENERAL_RECORD: usize = 2_000;

/// The most candidate transactions one call looks at; the next call goes on from there.
const MAX_CANDIDATES: usize = if cfg!(test) { 1_000 } else { 10_000 };

/// What `Database::candidates` finds: the candidates by local transaction number, the
/// transactions that may hold a replacing write, and where the next call goes on.
type Candidates = (BTreeMap<i64, Candidate>, HashSet<i64>, Option<i64>);

/// A record, by collection id and key.
type RecordKey = (CollectionId, String);

/// A transaction whose writes may all go, as far as the transaction alone can tell.
struct Candidate {
    dev: i64,
    first: i64,
    last: i64,
    records: Vec<RecordKey>,
}

impl Database {
    /// Removes from the log the writes at or below `frontier` that later writes, also at or
    /// below it, replaced (`spec/storage.md` section 5.8). `frontier` gives, for each device id,
    /// the last write number of a frontier every device holds and every write still to come
    /// saw: a snapshot frontier that counts (`spec/sync.md` sections 8.3 and 8.4). Records,
    /// conflicts and history reads stay as they were. Afterwards [`Database::entries_page`]
    /// refuses a vector below what was removed, since those entries can no longer be given.
    ///
    /// The frontier is lowered first to what every quarantined transaction saw, so a
    /// transaction taken back later never needs a removed write. While a schema move is part
    /// way, nothing is removed. A transaction that arrives later without having seen what was
    /// removed is excluded as late.
    ///
    /// One call looks at a bounded number of transactions; [`CompactReport::more`] says to call
    /// again.
    ///
    /// **Unstable**, as [`Database::cutoff`] is.
    ///
    /// # Errors
    ///
    /// `storage` or `storageFull` if SQLite or the platform fails: then nothing is removed.
    pub fn compact_to(&mut self, frontier: &BTreeMap<DeviceId, u64>) -> Result<CompactReport> {
        self.in_received_transaction(Partly::Undone, |db, _| db.compact_in_transaction(frontier))
    }

    /// For each device id, the highest limit a compaction that removed anything used: a device
    /// that lacks a write up to there needs a snapshot (`spec/sync.md` section 8.4), and a
    /// cut-off or late frontier never moves a transaction up to there to the quarantine.
    ///
    /// **Unstable**, as [`Database::cutoff`] is.
    ///
    /// # Errors
    ///
    /// `storage` if SQLite fails or the stored value does not read.
    pub fn compacted(&self) -> Result<BTreeMap<DeviceId, u64>> {
        let bytes: Option<Vec<u8>> = self
            .conn
            .query_row(
                "SELECT value FROM cairn_meta WHERE name = 'compacted'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        bytes.map_or_else(
            || Ok(BTreeMap::new()),
            |b| read_map(&b, "`compacted` in cairn_meta"),
        )
    }

    fn compact_in_transaction(
        &mut self,
        frontier: &BTreeMap<DeviceId, u64>,
    ) -> Result<CompactReport> {
        let pending_move: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM cairn_meta WHERE name = 'migrating'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if pending_move.is_some() {
            return Ok(CompactReport::default());
        }
        let limit = self.effective_frontier(frontier)?;
        let (mut candidates, eligible, next) = self.candidates(&limit)?;
        match next {
            Some(txn) => set_meta(&self.conn, "compactCursor", txn)?,
            None => {
                self.conn
                    .execute("DELETE FROM cairn_meta WHERE name = 'compactCursor'", [])?;
            }
        }
        let mut by_record: HashMap<RecordKey, Vec<i64>> = HashMap::new();
        for (txn, candidate) in &candidates {
            for record in &candidate.records {
                by_record.entry(record.clone()).or_default().push(*txn);
            }
        }
        // Each record's removable writes, assuming every candidate transaction goes. A
        // transaction with a write that must stay is dropped, and its records are looked at
        // again, until nothing changes.
        let mut removed: HashMap<RecordKey, HashSet<(i64, i64)>> = HashMap::new();
        let mut dirty: Vec<RecordKey> = by_record.keys().cloned().collect();
        loop {
            sort(&mut dirty);
            dirty.dedup();
            for record in dirty.drain(..) {
                let going = self.removable_in_record(&record, &candidates, &eligible)?;
                removed.insert(record, going);
            }
            let staying: Vec<i64> = candidates
                .iter()
                .filter(|(_, c)| {
                    c.records.iter().zip(c.first..).any(|(record, number)| {
                        !removed
                            .get(record)
                            .is_some_and(|going| going.contains(&(c.dev, number)))
                    })
                })
                .map(|(txn, _)| *txn)
                .collect();
            if staying.is_empty() {
                break;
            }
            for txn in staying {
                if let Some(c) = candidates.remove(&txn) {
                    dirty.extend(c.records);
                }
            }
        }
        let mut report = CompactReport {
            more: next.is_some(),
            ..CompactReport::default()
        };
        let devs: HashMap<i64, DeviceId> = device_numbers(&self.conn)?
            .into_iter()
            .map(|(id, dev)| (dev, id))
            .collect();
        let mut compacted = self.compacted()?;
        for (txn, c) in &candidates {
            self.conn.execute(
                "DELETE FROM cairn_changes WHERE dev = ?1 AND number BETWEEN ?2 AND ?3",
                params![c.dev, c.first, c.last],
            )?;
            let writes = self
                .conn
                .execute("DELETE FROM cairn_writes WHERE txn = ?1", [txn])?;
            report.transactions += 1;
            report.writes += u64::try_from(writes).unwrap_or(0);
        }
        if report.transactions > 0 {
            // The limit used, not only what went: a replacing write at or below it must stay in
            // the log as well, so a cut-off or late frontier never moves it out (section 5.7).
            for (dev, n) in &limit {
                let id = devs
                    .get(dev)
                    .ok_or_else(|| Error::new(ErrorKind::Storage, "an unknown device"))?;
                let entry = compacted.entry(*id).or_insert(0);
                *entry = (*entry).max(u64::try_from(*n).unwrap_or(0));
            }
            let mut e = Encoder::new();
            write_map(&mut e, &compacted);
            set_meta(&self.conn, "compacted", e.into_bytes())?;
            crate::database::give_back_free_pages(&self.conn)?;
        }
        Ok(report)
    }

    /// `frontier` by local device number, lowered to what this device holds and to what every
    /// quarantined transaction saw.
    fn effective_frontier(&self, frontier: &BTreeMap<DeviceId, u64>) -> Result<HashMap<i64, i64>> {
        let devs = device_numbers(&self.conn)?;
        // What this device holds of each device id, the local id left out: never more than that.
        let mut statement = self
            .conn
            .prepare_cached("SELECT dev, held FROM cairn_devices WHERE local = 0")?;
        let held: HashMap<i64, i64> = statement
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut limit: HashMap<i64, i64> = frontier
            .iter()
            .filter_map(|(id, n)| {
                let dev = *devs.get(id)?;
                let n = i64::try_from(*n).unwrap_or(i64::MAX);
                Some((dev, n.min(*held.get(&dev)?)))
            })
            .collect();
        let mut statement = self
            .conn
            .prepare("SELECT dev, first, body FROM cairn_quarantine")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let (dev, first, body): (i64, i64, Vec<u8>) = (row.get(0)?, row.get(1)?, row.get(2)?);
            let received = decode(&body).map_err(|e| {
                Error::new(
                    ErrorKind::Storage,
                    format!("a quarantined transaction does not decode: {e}"),
                )
            })?;
            let saw: HashMap<i64, i64> = received
                .saw
                .iter()
                .filter_map(|(id, n)| Some((*devs.get(id)?, *n)))
                .collect();
            for (d, n) in &mut limit {
                let seen = if *d == dev {
                    first - 1
                } else {
                    saw.get(d).copied().unwrap_or(0)
                };
                *n = (*n).min(seen);
            }
        }
        Ok(limit)
    }

    /// Where the last compaction that stopped at its bound got to, or 0. A cursor that does not
    /// read is taken as absent: the call sets or removes it anyway.
    fn compact_cursor(&self) -> Result<i64> {
        Ok(
            match self
                .conn
                .query_row(
                    "SELECT value FROM cairn_meta WHERE name = 'compactCursor'",
                    [],
                    |r| r.get::<_, rusqlite::types::Value>(0),
                )
                .optional()?
            {
                Some(rusqlite::types::Value::Integer(n)) => n,
                _ => 0,
            },
        )
    }

    /// The transactions at or below `limit` whose writes are all updates that only set
    /// values, made under a version this device holds, and that do not depend on a transaction
    /// made under a newer one: by local transaction number.
    ///
    /// Also gives every transaction at or below `limit` that meets the schema conditions,
    /// whatever its writes: only those may hold a replacing write, since a later schema move
    /// never quarantines them.
    ///
    /// At most [`MAX_CANDIDATES`] transactions are looked at, from after `compactCursor`; the
    /// third value is where the next call goes on, or `None` once the scan reached the end.
    fn candidates(&self, limit: &HashMap<i64, i64>) -> Result<Candidates> {
        let cursor = self.compact_cursor()?;
        let newer = may_be_quarantined(self)?;
        // Streamed, a row at a time; transactions compacted before have no writes and are
        // left out.
        let mut statement = self.conn.prepare(
            "SELECT t.txn, t.dev, t.first, t.last FROM cairn_transactions t
             WHERE t.schema <= ?1 AND EXISTS (SELECT 1 FROM cairn_writes w WHERE w.txn = t.txn)
             ORDER BY t.txn",
        )?;
        let mut rows = statement.query([self.version])?;
        let mut writes = self.conn.prepare_cached(
            "SELECT number, kind, wall, collection, key FROM cairn_writes WHERE txn = ?1
             ORDER BY number",
        )?;
        let mut other_ops = self.conn.prepare_cached(
            "SELECT 1 FROM cairn_changes WHERE dev = ?1 AND number BETWEEN ?2 AND ?3 AND op != ?4",
        )?;
        // A transaction with an attachment change is never a candidate (`spec/storage.md`
        // section 15.2): its puts and removals stay in the log.
        let mut attachment_changes = self.conn.prepare_cached(
            "SELECT 1 FROM cairn_attachment_changes WHERE dev = ?1 AND number BETWEEN ?2 AND ?3",
        )?;
        let mut out = BTreeMap::new();
        let mut eligible = HashSet::new();
        let (mut examined, mut next) = (0_usize, None);
        while let Some(row) = rows.next()? {
            let (txn, dev, first, last): (i64, i64, i64, i64) =
                (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?);
            if limit.get(&dev).is_none_or(|&n| last > n) {
                continue;
            }
            if newer.contains(&txn) {
                continue;
            }
            eligible.insert(txn);
            if txn <= cursor || next.is_some() {
                continue;
            }
            if examined == MAX_CANDIDATES {
                next = Some(txn - 1);
                continue;
            }
            examined += 1;
            let rows = writes
                .query_map([txn], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, CollectionId>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            // A transaction compacted before has no writes left.
            let whole = !rows.is_empty()
                && rows
                    .iter()
                    .zip(first..)
                    .all(|((number, k, wall, _, _), expected)| {
                        *number == expected && *k == kind::UPDATE && *wall < WALL_CEILING
                    })
                && rows.len() == usize::try_from(last - first + 1).unwrap_or(0);
            if !whole
                || other_ops.exists(params![dev, first, last, op::SET])?
                || attachment_changes.exists(params![dev, first, last])?
            {
                continue;
            }
            out.insert(
                txn,
                Candidate {
                    dev,
                    first,
                    last,
                    records: rows.into_iter().map(|(_, _, _, c, k)| (c, k)).collect(),
                },
            );
        }
        Ok((out, eligible, next))
    }

    /// The writes of one record that may go, as (device row, write number), if every
    /// transaction in `candidates` goes.
    fn removable_in_record(
        &self,
        (collection, key): &RecordKey,
        candidates: &BTreeMap<i64, Candidate>,
        eligible: &HashSet<i64>,
    ) -> Result<HashSet<(i64, i64)>> {
        let mut going = HashSet::new();
        let Some(view) = self.view_by_id(*collection) else {
            return Ok(going);
        };
        // A translated write's shape depends on the writes it saw: a record with translations
        // keeps every write.
        let translated = self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM cairn_migrated m JOIN cairn_writes w
                 ON w.dev = m.dev AND w.number = m.number WHERE w.collection = ?1 AND w.key = ?2)
             OR EXISTS (SELECT 1 FROM cairn_migration_failures f JOIN cairn_writes w
                 ON w.dev = f.dev AND w.number = f.number WHERE w.collection = ?1 AND w.key = ?2)",
            params![collection, key],
            |r| r.get::<_, bool>(0),
        )?;
        if translated {
            return Ok(going);
        }
        let mut statement = self.conn.prepare_cached(
            "SELECT dev, number FROM cairn_conflicts
             WHERE collection = ?1 AND key = ?2 AND dev IS NOT NULL
             UNION SELECT dev, number FROM cairn_delete_conflicts WHERE collection = ?1 AND key = ?2",
        )?;
        let referenced: HashSet<(i64, i64)> = statement
            .query_map(params![collection, key], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let log = RecordLog::load(&self.conn, *collection, key)?;
        let writes = &log.writes;
        let times: Vec<i64> = writes.iter().map(|w| w.wall).collect();
        let shown = kept(view.def.history, &times, self.platform.now());
        let removable = |e: usize| {
            let write = &writes[e];
            !shown[e]
                && candidates.contains_key(&write.txn)
                && !referenced.contains(&(write.dev, write.number))
        };
        // Each write saw every one before it in write order: one pass from the latest down,
        // keeping the nearest later writer of each field, finds every replacing write in
        // linear time.
        if log.is_chain() {
            let first_delete = writes
                .iter()
                .position(|w| matches!(w.stored_kind, kind::DELETE | kind::KEEP))
                .unwrap_or(writes.len());
            let mut next_writer: HashMap<FieldId, usize> = HashMap::new();
            let mut next_structural: Option<usize> = None;
            for e in (0..writes.len()).rev() {
                let write = &writes[e];
                // Every delete and keep must have seen `e`: in a chain, come after it. And `e`
                // must have seen a write: in a chain, not be the first.
                if (1..first_delete).contains(&e) && removable(e) {
                    let w = write
                        .changes
                        .keys()
                        .filter_map(|f| next_writer.get(f).copied())
                        .chain(next_structural)
                        .min();
                    if w.is_some_and(|w| replaces(write, &writes[w], eligible)) {
                        going.insert((write.dev, write.number));
                        continue;
                    }
                }
                for field in write.changes.keys() {
                    next_writer.insert(*field, e);
                }
                if matches!(write.stored_kind, kind::INSERT | kind::DELETE | kind::KEEP) {
                    next_structural = Some(e);
                }
            }
            return Ok(going);
        }
        // Otherwise the general check, which is quadratic: only for records of a bounded size.
        if writes.len() > MAX_GENERAL_RECORD {
            return Ok(going);
        }
        let mut present = vec![true; writes.len()];
        // From the latest down, so that a run of updates to the same fields goes in one pass:
        // each is replaced by the latest, once those between are gone.
        for e in (0..writes.len()).rev() {
            let write = &writes[e];
            if !removable(e) {
                continue;
            }
            if replacer(&log, &present, e, eligible).is_some() {
                present[e] = false;
                going.insert((write.dev, write.number));
            }
        }
        Ok(going)
    }
}

/// The write that replaces write `e` of the record, if there is one: the first write after it
/// that saw it and changes one of its fields, provided that
///
/// - it is an update of an `eligible` transaction (at or below the limit, made under a version
///   this device holds, depending on no transaction made under a newer one) that sets every
///   field `e` sets, under the same delete rule and a schema version at least as new;
/// - every other write of the record that changes one of those fields, or is an insert, a
///   delete or a keep, saw it or was seen by it;
/// - so did every other such write that saw `e`, so wherever `e` is in the past of a write to
///   its fields, so is the replacing write, and `e` is never a current version or a base;
/// - every delete and keep of the record saw `e`, and every insert saw `e` or was seen by it,
///   so `e` decides no record life and is never an edit a delete did not see;
/// - `e` saw a write of the record that is still there, and if some write saw `e` but not the
///   replacing one, every write that saw `e` saw all that `e` saw.
///
/// The last is for the base of a conflict in another field, which also asks whether the record
/// existed before the conflict's versions: `e` may be all they saw of it where a faulty
/// device's `saw` leaves out what `e` had seen. An honest device's never does.
fn replacer(log: &RecordLog, present: &[bool], e: usize, eligible: &HashSet<i64>) -> Option<usize> {
    let writes = &log.writes;
    let old = &writes[e];
    let relevant = |x: usize| {
        let write = &writes[x];
        matches!(write.stored_kind, kind::INSERT | kind::DELETE | kind::KEEP)
            || old.changes.keys().any(|f| write.changes.contains_key(f))
    };
    let w = (e + 1..writes.len()).find(|&w| present[w] && relevant(w) && log.saw(w, e))?;
    if !replaces(old, &writes[w], eligible) {
        return None;
    }
    if !(0..writes.len()).any(|y| present[y] && log.saw(e, y)) {
        return None;
    }
    let past = log.past(e);
    let saw_all = |x: usize| (past.last().iter()).all(|&(dev, n)| log.seen_of(x, dev) >= n);
    // Whether a write saw `e` but not `w`, and whether one that saw `e` lacks some of its past.
    let mut without = false;
    let mut lacking = !saw_all(w);
    for x in (0..writes.len()).filter(|&x| present[x] && x != w && x != e) {
        if log.saw(x, e) {
            without |= !log.saw(x, w);
            lacking |= !saw_all(x);
            if without && lacking {
                return None;
            }
        }
        if !relevant(x) {
            continue;
        }
        if !(log.saw(x, w) || log.saw(w, x)) || (log.saw(x, e) && !log.saw(x, w)) {
            return None;
        }
        let structural = writes[x].stored_kind;
        if (structural == kind::DELETE || structural == kind::KEEP) && !log.saw(x, e) {
            return None;
        }
        if structural == kind::INSERT && !(log.saw(x, e) || log.saw(e, x)) {
            return None;
        }
    }
    Some(w)
}

/// Whether `new` can replace `old`, by itself: an update of an eligible transaction that sets
/// every field `old` sets, with the same delete rule and a schema version at least as new.
fn replaces(old: &LogWrite, new: &LogWrite, eligible: &HashSet<i64>) -> bool {
    new.stored_kind == kind::UPDATE
        && eligible.contains(&new.txn)
        && new.on_delete == old.on_delete
        && new.schema >= old.schema
        && old.changes.iter().all(|(field, change)| {
            change.op == op::SET && new.changes.get(field).is_some_and(|c| c.op == op::SET)
        })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use crate::encoding::typed::FieldValue;
    use crate::merge::exchange::Entry;
    use crate::merge::made::Made;
    use crate::storage::kind;
    use crate::{Database, ErrorKind, Location, Schema, TestPlatform, Value};

    fn schema(history: &str) -> Schema {
        Schema::parse(&format!(
            r#"{{"version": 1, "collections": {{"notes": {{"primaryKey": "id", "history": {history},
                "fields": {{"id": {{"type": "string"}}, "text": {{"type": "string"}},
                    "likes": {{"type": "counter"}}}}}}}}}}"#
        ))
        .unwrap()
    }

    fn open(device: u8, history: &str) -> Database {
        let platform =
            Arc::new(TestPlatform::new(1_000, u64::from(device)).with_device_byte(device));
        Database::open(
            Location::Memory,
            "test",
            &[schema(history)],
            Box::new(platform),
        )
        .unwrap()
    }

    fn text(value: &str) -> BTreeMap<String, Value> {
        BTreeMap::from([("text".to_owned(), Value::from(value))])
    }

    fn note(id: &str) -> BTreeMap<String, Value> {
        let mut values = text(id);
        values.insert("id".to_owned(), Value::from(id));
        values
    }

    fn writes(db: &Database) -> i64 {
        db.conn
            .query_row("SELECT COUNT(*) FROM cairn_writes", [], |r| r.get(0))
            .unwrap()
    }

    fn all(db: &Database) -> Vec<Entry> {
        db.entries_since(&BTreeMap::new()).unwrap()
    }

    /// A run of updates on one device, taken in by another: the other removes all but the last,
    /// shows the same, refuses a vector below them and ignores them sent again.
    #[test]
    fn a_run_of_updates_leaves_the_last() {
        let mut a = open(b'A', r#"{"changes": 1}"#);
        a.insert("notes", &note("n")).unwrap();
        for value in ["one", "two", "three"] {
            a.update("notes", "n", &text(value)).unwrap();
        }
        a.add("notes", "n", "likes", &Value::Integer(2)).unwrap();
        let mut b = open(b'B', r#"{"changes": 1}"#);
        b.apply(&all(&a)).unwrap();
        let before = (
            b.get("notes", "n").unwrap(),
            b.history("notes", "n").unwrap(),
        );
        let frontier = a.version_vector().unwrap();
        let report = b.compact_to(&frontier).unwrap();
        assert_eq!((report.transactions, report.writes), (2, 2));
        assert_eq!(writes(&b), 3);
        assert_eq!(
            (
                b.get("notes", "n").unwrap(),
                b.history("notes", "n").unwrap()
            ),
            before
        );
        b.check_derived_tables().unwrap();
        assert_eq!(b.compacted().unwrap(), BTreeMap::from([(a.device_id(), 5)]));
        let refused = b.entries_since(&BTreeMap::new()).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::InvalidValue);
        assert!(refused.message().starts_with("snapshotRequired"));
        assert_eq!(b.entries_since(&frontier).unwrap(), Vec::new());
        // Sent again, they are held already, by their kept transaction rows.
        let report = b.apply(&all(&a)).unwrap();
        assert!(
            report.refused.is_empty() && report.applied == 0,
            "{report:?}"
        );
        // Compacting again removes nothing more.
        assert_eq!(b.compact_to(&frontier).unwrap().transactions, 0);
    }

    /// C's write saw B's, but not the insert B's write saw, as no honest device's would: B's
    /// write hides the insert's value, so it stays.
    #[test]
    fn a_write_that_leaves_out_what_it_follows_replaces_nothing() {
        let write = |device, kind, saw, text: &str| Made {
            device,
            number: 1,
            saw,
            wall: i64::from(device),
            kind,
            on_delete: 1,
            set: vec![("text".to_owned(), FieldValue::Str(text.to_owned()))],
        };
        let mut db = open(b'D', r#""off""#);
        let entries: Vec<Entry> = [
            write(1, kind::INSERT, vec![], "a"),
            write(2, kind::UPDATE, vec![(1, 1)], "b"),
            write(3, kind::UPDATE, vec![(2, 1)], "c"),
        ]
        .iter()
        .map(|made| made.entry(&db, "notes", 1))
        .collect();
        assert_eq!(db.apply(&entries).unwrap().applied, 3);
        db.compact_to(&db.version_vector().unwrap()).unwrap();
        db.check_derived_tables().unwrap();
        assert_eq!(writes(&db), 3);
    }

    /// B's writes are updates that saw a write of C, which saw one made under a version this
    /// device does not hold; B's do not say so, as no honest device's would. A move to that
    /// version may quarantine them all, so none of their writes goes.
    #[test]
    fn a_write_that_depends_on_a_newer_version_unsaid_stays() {
        let write = |device, number, kind, saw, text: &str| Made {
            device,
            number,
            saw,
            wall: i64::from(device) * 10 + number,
            kind,
            on_delete: 1,
            set: vec![("text".to_owned(), FieldValue::Str(text.to_owned()))],
        };
        let first = schema(r#""off""#);
        let mut second = first.clone();
        second.version = 2;
        let platform = Box::new(TestPlatform::new(1_000, 9));
        let ahead = Database::open(Location::Memory, "test", &[first, second], platform).unwrap();
        let mut db = open(b'D', r#""off""#);
        let entries: Vec<Entry> = [
            (write(1, 1, kind::INSERT, vec![], "a"), 1),
            (write(2, 1, kind::UPDATE, vec![(1, 1)], "b"), 2),
            (write(3, 1, kind::UPDATE, vec![(1, 1), (2, 1)], "c"), 1),
            (write(4, 1, kind::UPDATE, vec![(1, 1), (3, 1)], "d"), 1),
            (write(4, 2, kind::UPDATE, vec![(1, 1), (3, 1)], "e"), 1),
        ]
        .iter()
        .map(|(made, schema)| made.entry(&ahead, "notes", *schema))
        .collect();
        assert_eq!(db.apply(&entries).unwrap().applied, 5);
        db.compact_to(&db.version_vector().unwrap()).unwrap();
        assert_eq!(writes(&db), 5);
    }

    /// C's write sets a field no version B holds knows, and D's saw it. A later version may
    /// find that value bad, and quarantine both: neither's writes go, and the move works.
    #[test]
    fn a_write_that_depends_on_an_unknown_field_stays() {
        let version = |version: u32, more: &str| {
            Schema::parse(&format!(
                r#"{{"version": {version}, "collections": {{"notes": {{"primaryKey": "id",
                    "history": "off", "fields": {{"id": {{"type": "string"}},
                        "text": {{"type": "string"}}{more}}}}}}}}}"#
            ))
            .unwrap()
        };
        let first = version(1, "");
        // As the sender has it, the field holds strings; this device's next version has numbers.
        let strings = version(1, r#", "wider": {"type": "string"}"#);
        let numbers = version(2, r#", "wider": {"type": "integer"}"#);
        let open = |schemas: &[Schema]| {
            let platform = Box::new(TestPlatform::new(1_000, 9));
            Database::open(Location::Memory, "test", schemas, platform).unwrap()
        };
        let sender = open(std::slice::from_ref(&strings));
        let mut db = open(std::slice::from_ref(&first));
        let hash = |db: &Database| db.chain.hash(1);
        let made = |device, number, kind, saw, field: &str, text: &str| Made {
            device,
            number,
            saw,
            wall: i64::from(device) * 10 + number,
            kind,
            on_delete: 1,
            set: vec![(field.to_owned(), FieldValue::Str(text.to_owned()))],
        };
        let entries: Vec<Entry> = [
            made(1, 1, kind::INSERT, vec![], "text", "a"),
            made(2, 1, kind::UPDATE, vec![(1, 1)], "wider", "x"),
            made(3, 1, kind::UPDATE, vec![(1, 1), (2, 1)], "text", "c"),
            made(3, 2, kind::UPDATE, vec![(1, 1), (2, 1)], "text", "d"),
        ]
        .iter()
        .map(|made| {
            // Under the hash of this device's version 1.
            let bytes = made.entry(&sender, "notes", 1).as_bytes().to_vec();
            let (old, new) = (hash(&sender), hash(&db));
            let at = bytes.windows(32).position(|part| part == old).unwrap();
            let mut entry = bytes;
            entry[at..at + 32].copy_from_slice(&new);
            Entry::from_bytes(entry)
        })
        .collect();
        assert_eq!(db.apply(&entries).unwrap().applied, 4);
        db.compact_to(&db.version_vector().unwrap()).unwrap();
        assert_eq!(writes(&db), 4);
        db.migrate(&[first, numbers]).unwrap();
        assert_eq!(writes(&db), 1);
    }

    /// B's write is all D and E saw of the record, as no honest devices' would be: it shows
    /// that the record existed before their conflict, whose base is then the field's default.
    #[test]
    fn a_write_that_shows_the_record_existed_stays() {
        let schema = Schema::parse(
            r#"{"version": 1, "collections": {"notes": {"primaryKey": "id", "history": "off",
                "fields": {"id": {"type": "string"}, "text": {"type": "string"},
                    "level": {"type": "string", "default": "low"}}}}}"#,
        )
        .unwrap();
        let platform = Box::new(TestPlatform::new(1_000, 9));
        let mut db = Database::open(Location::Memory, "test", &[schema], platform).unwrap();
        let made = |device, kind, saw, field: &str, text: &str| Made {
            device,
            number: 1,
            saw,
            wall: i64::from(device),
            kind,
            on_delete: 1,
            set: vec![(field.to_owned(), FieldValue::Str(text.to_owned()))],
        };
        let entries: Vec<Entry> = [
            made(1, kind::INSERT, vec![], "text", "a"),
            made(2, kind::UPDATE, vec![(1, 1)], "text", "b"),
            made(3, kind::UPDATE, vec![(1, 1), (2, 1)], "text", "c"),
            made(4, kind::UPDATE, vec![(2, 1)], "level", "d"),
            made(5, kind::UPDATE, vec![(2, 1)], "level", "e"),
        ]
        .iter()
        .map(|made| made.entry(&db, "notes", 1))
        .collect();
        assert_eq!(db.apply(&entries).unwrap().applied, 5);
        let before = db.conflicts("notes", "k").unwrap();
        db.compact_to(&db.version_vector().unwrap()).unwrap();
        db.check_derived_tables().unwrap();
        assert_eq!(db.conflicts("notes", "k").unwrap(), before);
        assert_eq!(writes(&db), 5);
    }

    /// One pair of writes made at the same time, then a long run by one device that updates two
    /// fields in turn: each write between two updates of a field saw the first and not the
    /// second, and the run still goes, but for the last of each field.
    #[test]
    fn a_run_after_one_concurrent_pair_compacts() {
        let schema = Schema::parse(
            r#"{"version": 1, "collections": {"notes": {"primaryKey": "id", "history": "off",
                "fields": {"id": {"type": "string"}, "text": {"type": "string"},
                    "level": {"type": "string"}}}}}"#,
        )
        .unwrap();
        let platform = Box::new(TestPlatform::new(1_000, 9));
        let mut db = Database::open(Location::Memory, "test", &[schema], platform).unwrap();
        let made = |device, number, kind, saw, field: &str| Made {
            device,
            number,
            saw,
            wall: number * 10 + i64::from(device),
            kind,
            on_delete: 1,
            set: vec![(field.to_owned(), FieldValue::Str(format!("{number}")))],
        };
        let mut all = vec![
            made(1, 1, kind::INSERT, vec![], "text"),
            made(2, 1, kind::UPDATE, vec![(1, 1)], "text"),
            made(1, 2, kind::UPDATE, vec![], "text"),
        ];
        all.extend((3..103).map(|n| {
            let field = if n % 2 == 0 { "text" } else { "level" };
            made(1, n, kind::UPDATE, vec![(2, 1)], field)
        }));
        let entries: Vec<Entry> = all.iter().map(|m| m.entry(&db, "notes", 1)).collect();
        assert_eq!(db.apply(&entries).unwrap().applied, 103);
        let before = db.get("notes", "k").unwrap();
        db.compact_to(&db.version_vector().unwrap()).unwrap();
        db.check_derived_tables().unwrap();
        assert_eq!(db.get("notes", "k").unwrap(), before);
        // The insert and the last write of each field, and no more than the pair with them.
        assert!(writes(&db) <= 5, "{} writes left", writes(&db));
    }

    /// Nothing goes while the history setting still shows it, or above the frontier.
    #[test]
    fn history_and_the_frontier_keep_writes() {
        let mut a = open(b'A', r#""forever""#);
        a.insert("notes", &note("n")).unwrap();
        a.update("notes", "n", &text("one")).unwrap();
        a.update("notes", "n", &text("two")).unwrap();
        let frontier = a.version_vector().unwrap();
        assert_eq!(a.compact_to(&frontier).unwrap().writes, 0);
        let mut b = open(b'B', r#""off""#);
        b.apply(&all(&a)).unwrap();
        // The replacing update (write 3) is above the frontier.
        let low = BTreeMap::from([(a.device_id(), 2)]);
        assert_eq!(b.compact_to(&low).unwrap().writes, 0);
        assert_eq!(b.compact_to(&frontier).unwrap().writes, 1);
    }

    /// Two updates made at the same time on top of one: the one below stays, as their base.
    #[test]
    fn the_base_of_a_conflict_stays() {
        let mut a = open(b'A', r#""off""#);
        a.insert("notes", &note("n")).unwrap();
        a.update("notes", "n", &text("base")).unwrap();
        let mut b = open(b'B', r#""off""#);
        let mut c = open(b'C', r#""off""#);
        b.apply(&all(&a)).unwrap();
        c.apply(&all(&a)).unwrap();
        b.update("notes", "n", &text("from b")).unwrap();
        c.update("notes", "n", &text("from c")).unwrap();
        a.apply(&all(&b)).unwrap();
        a.apply(&all(&c)).unwrap();
        let conflicts = a.conflicts("notes", "n").unwrap();
        let frontier = a.version_vector().unwrap();
        assert_eq!(a.compact_to(&frontier).unwrap().writes, 0);
        assert_eq!(a.conflicts("notes", "n").unwrap(), conflicts);
    }

    /// A quarantined transaction saw only the insert: the updates after it stay, so taking it
    /// back still finds them.
    #[test]
    fn what_a_quarantined_transaction_saw_stays() {
        let mut a = open(b'A', r#""off""#);
        a.insert("notes", &note("n")).unwrap();
        let mut c = open(b'C', r#""off""#);
        c.apply(&all(&a)).unwrap();
        c.update("notes", "n", &text("from c")).unwrap();
        a.update("notes", "n", &text("one")).unwrap();
        a.update("notes", "n", &text("two")).unwrap();
        let mut b = open(b'B', r#""off""#);
        b.apply(&all(&a)).unwrap();
        b.apply(&all(&c)).unwrap();
        assert_eq!(b.cutoff(c.device_id(), Some(0)).unwrap().quarantined, 1);
        let frontier = BTreeMap::from([(a.device_id(), 3), (c.device_id(), 1)]);
        assert_eq!(b.compact_to(&frontier).unwrap().writes, 0);
        assert_eq!(b.cutoff(c.device_id(), None).unwrap().taken_back, 1);
        assert_eq!(b.conflicts("notes", "n").unwrap(), {
            let mut d = open(b'D', r#""off""#);
            d.apply(&all(&a)).unwrap();
            d.apply(&all(&c)).unwrap();
            d.conflicts("notes", "n").unwrap()
        });
        // Taken back, C's update competes with both: they still stay.
        assert_eq!(b.compact_to(&frontier).unwrap().writes, 0);
    }

    /// A cut-off or late frontier keeps in the log, pinned, the transactions at or below the
    /// compacted limit, and moves out the rest as usual; the rule is kept.
    #[test]
    fn transactions_at_or_below_the_compacted_limit_are_pinned() {
        let mut a = open(b'A', r#""off""#);
        a.insert("notes", &note("n")).unwrap();
        a.update("notes", "n", &text("one")).unwrap();
        a.update("notes", "n", &text("two")).unwrap();
        let mut b = open(b'B', r#""off""#);
        b.apply(&all(&a)).unwrap();
        let frontier = a.version_vector().unwrap();
        assert_eq!(b.compact_to(&frontier).unwrap().writes, 1);
        // Two writes above the limit.
        a.update("notes", "n", &text("three")).unwrap();
        a.update("notes", "n", &text("four")).unwrap();
        b.apply(&all(&a)).unwrap();
        let report = b.cutoff(a.device_id(), Some(1)).unwrap();
        assert_eq!((report.pinned, report.quarantined), (2, 2));
        assert_eq!(
            b.get("notes", "n").unwrap().unwrap().values["text"],
            Value::from("two")
        );
        b.check_derived_tables().unwrap();
        // The rule is kept: A's next write is not taken in, and the same cut-off again pins
        // the same and moves nothing.
        a.update("notes", "n", &text("five")).unwrap();
        assert_eq!(b.apply(&all(&a)).unwrap().excluded, 1);
        let again = b.cutoff(a.device_id(), Some(1)).unwrap();
        assert_eq!((again.pinned, again.quarantined), (2, 0));
    }

    /// A transaction that saw a pinned one is not taken in, as on a device that moved the
    /// pinned one out: the outcome does not depend on whether a device compacted.
    #[test]
    fn a_write_that_saw_a_pinned_transaction_waits() {
        let mut a = open(b'A', r#""off""#);
        a.insert("notes", &note("n")).unwrap();
        a.update("notes", "n", &text("one")).unwrap();
        a.update("notes", "n", &text("two")).unwrap();
        let mut c = open(b'C', r#""off""#);
        c.apply(&all(&a)).unwrap();
        c.insert("notes", &note("c after A")).unwrap();
        let from_c = c
            .entries_since(&BTreeMap::from([(a.device_id(), 3)]))
            .unwrap();
        let (mut b, mut d) = (open(b'B', r#""off""#), open(b'D', r#""off""#));
        for device in [&mut b, &mut d] {
            device.apply(&all(&a)).unwrap();
        }
        assert_eq!(
            b.compact_to(&a.version_vector().unwrap()).unwrap().writes,
            1
        );
        assert_eq!(b.cutoff(a.device_id(), Some(1)).unwrap().pinned, 2);
        assert_eq!(d.cutoff(a.device_id(), Some(1)).unwrap().quarantined, 2);
        for device in [&mut b, &mut d] {
            assert_eq!(device.apply(&from_c).unwrap().applied, 0);
            assert!(device.get("notes", "c after A").unwrap().is_none());
        }
        let again = b.cutoff(a.device_id(), Some(1)).unwrap();
        assert_eq!((again.pinned, again.quarantined), (2, 0));
    }

    /// The review's probe: a write that did not see the compacted limit is never taken in,
    /// since its merge could need a removed write (here, as the base of a conflict).
    #[test]
    fn a_write_that_did_not_see_the_compacted_limit_is_excluded() {
        let mut a = open(b'A', r#""off""#);
        a.insert("notes", &note("zero")).unwrap();
        a.update("notes", "zero", &text("one")).unwrap();
        let mut c = open(b'C', r#""off""#);
        c.apply(&all(&a)).unwrap();
        c.update("notes", "zero", &text("from c")).unwrap();
        a.update("notes", "zero", &text("two")).unwrap();
        let mut b = open(b'B', r#""off""#);
        b.apply(&all(&a)).unwrap();
        let frontier = BTreeMap::from([(a.device_id(), 3)]);
        assert_eq!(b.compact_to(&frontier).unwrap().writes, 1);
        let from_c: Vec<Entry> = c
            .entries_since(&BTreeMap::from([(a.device_id(), 3)]))
            .unwrap();
        let report = b.apply(&from_c).unwrap();
        assert_eq!((report.applied, report.excluded), (0, 1));
        assert_eq!(
            b.get("notes", "zero").unwrap().unwrap().values["text"],
            Value::from("two")
        );
    }

    /// A long run of updates to one record compacts in linear time.
    #[test]
    fn a_long_run_of_updates_compacts_quickly() {
        let mut a = open(b'A', r#""off""#);
        a.insert("notes", &note("n")).unwrap();
        for i in 0..4_000 {
            a.update("notes", "n", &text(&i.to_string())).unwrap();
        }
        let frontier = a.version_vector().unwrap();
        let started = std::time::Instant::now();
        let (mut removed, mut calls) = (0, 0);
        loop {
            let report = a.compact_to(&frontier).unwrap();
            removed += report.writes;
            calls += 1;
            if !report.more {
                break;
            }
        }
        // Bounded calls: the scan stops at MAX_CANDIDATES transactions and goes on next time.
        assert_eq!((removed, calls), (3_999, 5));
        // About 30 ms in a debug build; the quadratic check took minutes at this size.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
    }

    /// A frontier above what this device holds is lowered to it: a write still to arrive that
    /// did not see the replacing write could need the replaced one.
    #[test]
    fn the_frontier_is_lowered_to_what_the_device_holds() {
        let mut a = open(b'A', r#""off""#);
        a.insert("notes", &note("n")).unwrap();
        a.update("notes", "n", &text("one")).unwrap();
        a.update("notes", "n", &text("two")).unwrap();
        let mut b = open(b'B', r#""off""#);
        b.apply(&all(&a)).unwrap();
        a.update("notes", "n", &text("three")).unwrap();
        a.update("notes", "n", &text("four")).unwrap();
        // B holds A up to 3; the frontier says 5.
        let frontier = a.version_vector().unwrap();
        assert_eq!(b.compact_to(&frontier).unwrap().writes, 1);
        assert_eq!(b.compacted().unwrap(), BTreeMap::from([(a.device_id(), 3)]));
        let held = BTreeMap::from([(a.device_id(), 3)]);
        assert_eq!(b.entries_since(&held).unwrap(), Vec::new());
    }

    #[test]
    fn the_file_shrinks_after_a_checkpoint() {
        let dir = std::env::temp_dir().join(format!("cairndb-compact-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.sqlite");
        let platform = Arc::new(TestPlatform::new(1_000, 1).with_device_byte(b'A'));
        let mut db = Database::open(
            Location::File(&path),
            "test",
            &[schema(r#""off""#)],
            Box::new(platform),
        )
        .unwrap();
        db.insert("notes", &note("n")).unwrap();
        let long = "x".repeat(4_000);
        for i in 0..300 {
            db.update("notes", "n", &text(&format!("{i}{long}")))
                .unwrap();
        }
        let checkpoint = |db: &Database| {
            db.conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
                .unwrap();
            std::fs::metadata(&path).unwrap().len()
        };
        let before = checkpoint(&db);
        let frontier = db.version_vector().unwrap();
        assert_eq!(db.compact_to(&frontier).unwrap().writes, 299);
        let after = checkpoint(&db);
        assert!(after * 4 < before, "{before} bytes, then {after}");
        db.close().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
