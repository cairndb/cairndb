//! The records that the received transactions taken in under one SQLite transaction leave to be
//! computed from their whole log, each once, before that transaction commits
//! (`spec/storage.md` section 9.2).
//!
//! A received write that did not see every write of its record this device holds cannot take
//! the shortcut of a local edit. Computing its record from the whole log at once, for each such
//! transaction, would make a long run of them grow with the square of its length; so the record
//! is noted here and computed once, at the end.
//!
//! A snapshot into an empty database notes nothing ([`ToCompute::all`]): every record of the
//! log is computed at the end, read from the log page by page. Any other call lists the records.
//! So that the list stays small however many a call takes in, it is also computed and emptied
//! whenever it holds [`ToCompute::BOUND`] bytes; a record's run then costs its log at most once
//! for each such list of other records.

use std::collections::BTreeSet;

use rusqlite::params;

use crate::database::Database;
use crate::error::Result;
use crate::schema::chain::CollectionId;
use crate::storage::derived;

/// What [`Database::in_received_transaction`] still has to do before it commits.
#[derive(Debug, Default)]
pub(crate) struct ToCompute {
    /// The records to compute from their log, `(collection id, key)`.
    pub(super) records: BTreeSet<(CollectionId, String)>,
    /// The attachment addresses the taken-in writes name: once the records are computed, those
    /// no record shows go into `cairn_unused`.
    pub(super) named: BTreeSet<[u8; 32]>,
    /// About how many bytes the two lists take.
    bytes: usize,
    /// Whether every record of the log is computed at the end, and nothing is listed: for a
    /// call that takes in a whole log.
    pub(super) all: bool,
    /// Whether a computation failed part way: the SQLite transaction must then be rolled back
    /// whole, whatever its callers keep on other errors.
    pub(super) failed: bool,
}

impl ToCompute {
    /// The bytes at which the list is computed and emptied before the end: some 100,000 records.
    #[cfg(not(test))]
    const BOUND: usize = 16 << 20;
    /// Small in the crate's unit tests, so that they reach a computation part way with
    /// [`ToCompute::FEW`] records. The tests in `tests/` are built with the bound above, and do
    /// not reach it.
    #[cfg(test)]
    const BOUND: usize = Self::FEW * Self::ENTRY;
    #[cfg(test)]
    pub(crate) const FEW: usize = 16;

    /// About what one record or address takes in its list, without the key.
    const ENTRY: usize = 128;

    /// Notes a record to compute.
    pub(super) fn record(&mut self, collection: CollectionId, key: String) {
        let bytes = Self::ENTRY + key.len();
        if !self.all && self.records.insert((collection, key)) {
            self.bytes += bytes;
        }
    }

    /// Notes an attachment address a taken-in write names.
    pub(super) fn name(&mut self, address: [u8; 32]) {
        if !self.all && self.named.insert(address) {
            self.bytes += Self::ENTRY;
        }
    }

    /// Whether the list reached [`ToCompute::BOUND`].
    pub(super) fn is_full(&self) -> bool {
        self.bytes >= Self::BOUND
    }

    /// Whether the record waits to be computed: its derived rows do not yet show the writes
    /// taken in, so no later write of it may take a shortcut that starts from them.
    pub(super) fn holds(&self, collection: CollectionId, key: &str) -> bool {
        self.all || self.records.contains(&(collection, key.to_owned()))
    }
}

impl Database {
    /// Computes each record waiting in [`Database::to_compute`] from its log and writes it,
    /// then marks the named addresses no record shows as out of use. Leaves nothing waiting,
    /// even if it fails; then it marks the list `failed`.
    pub(super) fn compute_received(&mut self) -> Result<()> {
        let ToCompute {
            records,
            named,
            all,
            ..
        } = std::mem::take(&mut self.to_compute);
        let computed = if all {
            self.compute_whole_log()
        } else {
            self.compute_records(records, named)
        };
        self.to_compute.failed = computed.is_err();
        computed
    }

    /// Computes `records`, then marks those of the addresses `named` no record shows as out of
    /// use.
    fn compute_records(
        &self,
        records: impl IntoIterator<Item = (CollectionId, String)>,
        named: impl IntoIterator<Item = [u8; 32]>,
    ) -> Result<()> {
        let records = records.into_iter();
        #[cfg(test)]
        let records = records.inspect(|_| {
            self.received_computes.set(self.received_computes.get() + 1);
        });
        derived::recompute(self, records)?;
        // A put no record shows once the transactions are in, such as one a later write of it
        // removed, never came into use: its address is out of use from the start.
        crate::attachment::named_out_of_use(self, named)
    }

    /// Computes every record of the log that other devices can hold, once, then marks the
    /// addresses it names that no record shows as out of use. Reads the keys and the addresses
    /// a page at a time.
    fn compute_whole_log(&self) -> Result<()> {
        /// The rows of a page.
        const PAGE: i64 = if cfg!(test) { 16 } else { 1_024 };
        let mut after = (i64::MIN, String::new());
        loop {
            let page = self
                .conn
                .prepare_cached(
                    "SELECT DISTINCT collection, key FROM cairn_writes
                     WHERE (collection, key) > (?1, ?2) ORDER BY collection, key LIMIT ?3",
                )?
                .query_map(params![after.0, after.1, PAGE], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?
                .collect::<rusqlite::Result<Vec<(CollectionId, String)>>>()?;
            let Some(last) = page.last() else { break };
            after = last.clone();
            // A local-only collection's records are not of the log taken in.
            let shared = page.into_iter().filter(|(collection, _)| {
                (self.view_by_id(*collection)).is_some_and(|view| !view.def.local)
            });
            self.compute_records(shared, [])?;
        }
        let mut after = Vec::new();
        loop {
            let page = self
                .conn
                .prepare_cached(
                    "SELECT DISTINCT address FROM cairn_attachment_changes
                     WHERE address IS NOT NULL AND address > ?1 ORDER BY address LIMIT ?2",
                )?
                .query_map(params![after, PAGE], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<[u8; 32]>>>()?;
            let Some(last) = page.last() else {
                return Ok(());
            };
            after = last.to_vec();
            self.compute_records([], page)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use crate::merge::exchange::{Entry, SnapshotLoad};
    use crate::{Database, DeviceId, ErrorKind, Location, Schema, TestPlatform, Value};

    const RUN: usize = 200;

    fn open(device: u8) -> Database {
        let schema = Schema::parse(
            r#"{"version": 1, "collections": {"notes": {"primaryKey": "id",
                "fields": {"id": {"type": "string"}, "text": {"type": "string"},
                    "likes": {"type": "counter"}}}}}"#,
        )
        .unwrap();
        let platform =
            Arc::new(TestPlatform::new(1_000, u64::from(device)).with_device_byte(device));
        Database::open(Location::Memory, "test", &[schema], Box::new(platform)).unwrap()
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

    fn held_of(db: &Database, device: DeviceId) -> u64 {
        db.version_vector()
            .unwrap()
            .get(&device)
            .copied()
            .unwrap_or(0)
    }

    /// B holds A's insert of `k` and its own update of it, which A never sees; A then makes
    /// `RUN` updates of `k` and adds to its counter, one per transaction. Gives A, B and A's
    /// entries B lacks: each of them is concurrent with B's update.
    fn concurrent_run() -> (Database, Database, Vec<Entry>) {
        let mut a = open(b'A');
        let mut b = open(b'B');
        a.insert("notes", &note("k")).unwrap();
        b.apply(&a.entries_since(&BTreeMap::new()).unwrap())
            .unwrap();
        b.update("notes", "k", &text_of("b")).unwrap();
        let vector = b.version_vector().unwrap();
        for i in 0..RUN {
            a.update("notes", "k", &text_of(&format!("a{i}"))).unwrap();
            a.add("notes", "k", "likes", &Value::Integer(1)).unwrap();
        }
        let entries = a.entries_since(&vector).unwrap();
        assert_eq!(entries.len(), 2 * RUN);
        (a, b, entries)
    }

    /// What `db` holds of `k`, and that its derived rows are what its log gives.
    fn checked_k(db: &Database) -> crate::Record {
        db.check_derived_tables().unwrap();
        db.get("notes", "k").unwrap().unwrap()
    }

    #[test]
    fn a_long_run_of_concurrent_updates_computes_its_record_once() {
        let (a, mut b, entries) = concurrent_run();
        let (computes, edits) = (b.received_computes.get(), b.received_edits.get());
        let report = b.apply(&entries).unwrap();
        assert_eq!(report.applied, 2 * RUN);
        assert_eq!(b.received_computes.get(), computes + 1);
        assert_eq!(b.received_edits.get(), edits, "no shortcut from stale rows");
        let k = checked_k(&b);
        assert!(k.in_conflict);
        let likes = &a.get("notes", "k").unwrap().unwrap().values["likes"];
        assert_eq!(&k.values["likes"], likes, "every add of the run counts");
    }

    #[test]
    fn a_long_run_taken_back_computes_its_record_once() {
        let (a, mut b, entries) = concurrent_run();
        b.cutoff(a.device_id(), Some(1)).unwrap();
        let report = b.quarantine_received(&entries, false).unwrap();
        assert_eq!(report.quarantined, 2 * RUN);
        let computes = b.received_computes.get();
        assert_eq!(b.cutoff(a.device_id(), None).unwrap().taken_back, 2 * RUN);
        assert_eq!(b.received_computes.get(), computes + 1);
        assert!(checked_k(&b).in_conflict);
    }

    /// A snapshot of B, which holds its own update and A's run concurrent with it.
    #[test]
    fn a_snapshot_with_a_long_run_computes_its_record_once() {
        let (_, mut b, entries) = concurrent_run();
        b.apply(&entries).unwrap();
        let mut content = Vec::new();
        b.export_snapshot(&b.version_vector().unwrap(), &mut content)
            .unwrap();
        let mut c = open(b'C');
        c.load_snapshot(&mut content.as_slice(), &SnapshotLoad::default())
            .unwrap();
        assert_eq!(c.received_computes.get(), 1);
        assert_eq!(checked_k(&c), checked_k(&b));
    }

    /// A snapshot whose writes go round many records in turn: each is computed once, however
    /// many others came between its writes.
    #[test]
    fn a_snapshot_that_goes_round_many_records_computes_each_once() {
        let mut a = open(b'A');
        let count = 3 * super::ToCompute::FEW + 1;
        let key = |i: usize| format!("n{i:03}");
        for i in 0..count {
            a.insert("notes", &note(&key(i))).unwrap();
        }
        for round in 0..3 {
            for i in 0..count {
                a.update("notes", &key(i), &text_of(&format!("{round}")))
                    .unwrap();
            }
        }
        let mut content = Vec::new();
        a.export_snapshot(&a.version_vector().unwrap(), &mut content)
            .unwrap();
        let mut b = open(b'B');
        b.load_snapshot(&mut content.as_slice(), &SnapshotLoad::default())
            .unwrap();
        assert_eq!(b.received_computes.get(), u64::try_from(count).unwrap());
        assert_eq!(b.received_edits.get(), 0);
        b.check_derived_tables().unwrap();
        assert_eq!(
            b.get("notes", "n007").unwrap(),
            a.get("notes", "n007").unwrap()
        );
        assert_eq!(
            b.get("notes", "n048").unwrap(),
            a.get("notes", "n048").unwrap()
        );
    }

    /// In one call: A's run, which waits to be computed, then C's update of `k`, which saw
    /// every write of it. C's update takes no shortcut from B's rows, which do not show the run.
    #[test]
    fn a_record_waiting_to_be_computed_takes_no_shortcut() {
        let (a, mut b, _) = concurrent_run();
        let mut c = open(b'C');
        c.apply(&a.entries_since(&BTreeMap::new()).unwrap())
            .unwrap();
        c.apply(&b.entries_since(&BTreeMap::new()).unwrap())
            .unwrap();
        c.update("notes", "k", &text_of("c")).unwrap();
        let (computes, edits) = (b.received_computes.get(), b.received_edits.get());
        let entries = c.entries_since(&b.version_vector().unwrap()).unwrap();
        assert_eq!(b.apply(&entries).unwrap().applied, 2 * RUN + 1);
        assert_eq!(b.received_edits.get(), edits);
        assert_eq!(b.received_computes.get(), computes + 1);
        assert_eq!(checked_k(&b), checked_k(&c));
    }

    /// More records than the bound in one call: they are computed part way, each once.
    #[test]
    fn many_records_are_computed_part_way_each_once() {
        let mut a = open(b'A');
        let count = 3 * super::ToCompute::FEW + 1;
        for i in 0..count {
            a.insert("notes", &note(&format!("n{i:03}"))).unwrap();
        }
        let mut b = open(b'B');
        assert_eq!(
            b.apply(&a.entries_since(&BTreeMap::new()).unwrap())
                .unwrap()
                .applied,
            count
        );
        assert_eq!(b.received_computes.get(), u64::try_from(count).unwrap());
        b.check_derived_tables().unwrap();
    }

    /// In one call, a record waits, is computed part way because the list is full, and is then
    /// written again: by an update that saw every write of it, which takes the shortcut, and by
    /// one that did not, which makes it wait again. The result is that of one call per entry.
    #[test]
    fn a_record_computed_part_way_can_be_written_again() {
        // Entries ready at the same time go in by device id: C's update before A's last one.
        let (mut a, mut b, mut c) = (open(b'Z'), open(b'B'), open(b'C'));
        a.insert("notes", &note("k")).unwrap();
        let first = a.entries_since(&BTreeMap::new()).unwrap();
        b.apply(&first).unwrap();
        b.update("notes", "k", &text_of("b")).unwrap();
        let of_b = b.entries_since(&a.version_vector().unwrap()).unwrap();
        let mut one_each = open(b'D');
        one_each.apply(&first).unwrap();
        one_each.apply(&of_b).unwrap();

        a.update("notes", "k", &text_of("a1")).unwrap();
        for i in 0..super::ToCompute::FEW {
            a.insert("notes", &note(&format!("n{i:03}"))).unwrap();
        }
        c.apply(&a.entries_since(&BTreeMap::new()).unwrap())
            .unwrap();
        c.apply(&of_b).unwrap();
        c.update("notes", "k", &text_of("c")).unwrap();
        let mut entries = c.entries_since(&b.version_vector().unwrap()).unwrap();
        let held = a.version_vector().unwrap();
        a.update("notes", "k", &text_of("a2")).unwrap();
        entries.extend(a.entries_since(&held).unwrap());
        assert_eq!(entries.len(), super::ToCompute::FEW + 3);

        let (computes, edits) = (b.received_computes.get(), b.received_edits.get());
        assert_eq!(b.apply(&entries).unwrap().applied, entries.len());
        assert_eq!(b.received_edits.get(), edits + 1, "C's update");
        // `k` twice, before C's update and after A's last one, and each other record once.
        let expected = u64::try_from(super::ToCompute::FEW + 2).unwrap();
        assert_eq!(b.received_computes.get(), computes + expected);
        for entry in &entries {
            let report = one_each.apply(std::slice::from_ref(entry)).unwrap();
            assert_eq!(report.applied, 1);
        }
        let k = checked_k(&b);
        assert!(k.in_conflict);
        assert_eq!(k, checked_k(&one_each));
        assert_eq!(
            b.conflicts("notes", "k").unwrap(),
            one_each.conflicts("notes", "k").unwrap()
        );
    }

    /// A computation part way that fails stores nothing of the call, though `apply` keeps the
    /// entries before an entry that fails.
    #[test]
    fn a_failure_computing_part_way_stores_nothing() {
        let mut a = open(b'A');
        for i in 0..2 * super::ToCompute::FEW {
            a.insert("notes", &note(&format!("n{i:03}"))).unwrap();
        }
        let entries = a.entries_since(&BTreeMap::new()).unwrap();
        let mut b = open(b'B');
        let table = crate::storage::table(b.view("notes").unwrap().id);
        b.conn
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER fail BEFORE INSERT ON {table}
                 WHEN NEW.key = 'n003' BEGIN SELECT RAISE(ABORT, 'refused here'); END"
            ))
            .unwrap();
        let error = b.apply(&entries).unwrap_err();
        assert!(error.message().contains("refused here"), "{error}");
        assert!(b.conn.is_autocommit());
        assert_eq!(held_of(&b, a.device_id()), 0);
        b.check_derived_tables().unwrap();
        b.conn.execute_batch("DROP TRIGGER fail").unwrap();
        assert_eq!(b.apply(&entries).unwrap().applied, entries.len());
        b.check_derived_tables().unwrap();
    }

    /// The records are computed at the end: when that fails, nothing of the call is stored,
    /// and the same entries go in once the fault is gone.
    #[test]
    fn a_failure_computing_the_records_stores_nothing() {
        let mut a = open(b'A');
        a.insert("notes", &note("first")).unwrap();
        a.insert("notes", &note("second")).unwrap();
        let entries = a.entries_since(&BTreeMap::new()).unwrap();
        let mut b = open(b'B');
        let table = crate::storage::table(b.view("notes").unwrap().id);
        b.conn
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER fail BEFORE INSERT ON {table}
                 WHEN NEW.key = 'second' BEGIN SELECT RAISE(ABORT, 'refused here'); END"
            ))
            .unwrap();
        let error = b.apply(&entries).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Storage);
        assert!(error.message().contains("refused here"), "{error}");
        assert!(b.conn.is_autocommit());
        assert!(b.to_compute.records.is_empty());
        assert_eq!(held_of(&b, a.device_id()), 0);
        assert!(b.get("notes", "first").unwrap().is_none());
        b.check_derived_tables().unwrap();

        b.conn.execute_batch("DROP TRIGGER fail").unwrap();
        assert_eq!(b.apply(&entries).unwrap().applied, 2);
        assert!(b.get("notes", "second").unwrap().is_some());
        b.check_derived_tables().unwrap();
    }

    /// Lets SQLite refuse every `ROLLBACK`, or none.
    #[allow(
        unsafe_code,
        reason = "SQLite's authorizer, which `rusqlite` offers in no feature used"
    )]
    fn refuse_rollback(db: &Database, refuse: bool) {
        use std::ffi::{CStr, c_char, c_int, c_void};

        use rusqlite::ffi;

        unsafe extern "C" fn no_rollback(
            _: *mut c_void,
            action: c_int,
            operation: *const c_char,
            _: *const c_char,
            _: *const c_char,
            _: *const c_char,
        ) -> c_int {
            // SAFETY: for `SQLITE_TRANSACTION` SQLite gives the operation as a C string.
            if action == ffi::SQLITE_TRANSACTION
                && unsafe { CStr::from_ptr(operation) } == c"ROLLBACK"
            {
                ffi::SQLITE_DENY
            } else {
                ffi::SQLITE_OK
            }
        }
        // SAFETY: the handle is the open connection's, and the callback uses no data of its own.
        let code = unsafe {
            ffi::sqlite3_set_authorizer(
                db.conn.handle(),
                refuse.then_some(no_rollback),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(code, ffi::SQLITE_OK);
    }

    /// A call to be undone is never committed, even when SQLite refuses the rollback: whether
    /// the work failed, or the computation after it.
    #[test]
    fn a_call_whose_rollback_fails_is_not_committed() {
        use crate::merge::exchange::apply::Partly;

        for in_work in [true, false] {
            let mut b = open(b'B');
            let result = b.in_received_transaction(Partly::Undone, |db, _| {
                crate::database::set_meta(&db.conn, "clockWall", 77)?;
                refuse_rollback(db, true);
                if in_work {
                    return crate::error::err(ErrorKind::Storage, "refused here");
                }
                // Without this table, computing a record fails.
                db.conn.execute_batch("DROP TABLE cairn_counters")?;
                let notes = db.view("notes")?.id;
                db.to_compute.record(notes, "k".to_owned());
                Ok(())
            });
            assert_eq!(result.unwrap_err().kind(), ErrorKind::Storage);
            assert!(!b.conn.is_autocommit(), "still open, not committed");
            refuse_rollback(&b, false);
            b.conn.execute_batch("ROLLBACK").unwrap();
            let clock: i64 = b
                .conn
                .query_row(
                    "SELECT value FROM cairn_meta WHERE name = 'clockWall'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_ne!(clock, 77);
            b.check_derived_tables().unwrap();
        }
    }
}
