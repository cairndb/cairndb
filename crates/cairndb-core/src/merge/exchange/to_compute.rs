//! The records that the received transactions taken in under one SQLite transaction leave to be
//! computed from their whole log, each once, before that transaction commits
//! (`spec/storage.md` section 9.2).
//!
//! A received write that did not see every write of its record this device holds cannot take
//! the shortcut of a local edit. Computing its record from the whole log at once, for each such
//! transaction, would make a long run of them grow with the square of its length; so the record
//! is noted here and computed once, at the end. So that the list stays small however many
//! records a call takes in (a snapshot's, say), it is also computed and emptied whenever it
//! reaches [`ToCompute::BOUND`] records or addresses; a record's run then costs its log at most
//! once per [`ToCompute::BOUND`] other records.

use std::collections::BTreeSet;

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
    /// Whether a computation failed part way: the SQLite transaction must then be rolled back
    /// whole, whatever its callers keep on other errors.
    pub(super) failed: bool,
}

impl ToCompute {
    /// The records, or addresses, at which the list is computed and emptied before the end.
    #[cfg(not(test))]
    pub(super) const BOUND: usize = 4_096;
    /// Small in the crate's unit tests, so that they reach a computation part way with few
    /// records. The tests in `tests/` are built with the bound above, and do not reach it.
    #[cfg(test)]
    pub(crate) const BOUND: usize = 16;

    /// Whether the list reached [`ToCompute::BOUND`].
    pub(super) fn is_full(&self) -> bool {
        self.records.len() >= Self::BOUND || self.named.len() >= Self::BOUND
    }

    /// Whether the record waits to be computed: its derived rows do not yet show the writes
    /// taken in, so no later write of it may take a shortcut that starts from them.
    pub(super) fn holds(&self, collection: CollectionId, key: &str) -> bool {
        self.records.contains(&(collection, key.to_owned()))
    }
}

impl Database {
    /// Computes each record waiting in [`Database::to_compute`] from its log and writes it,
    /// then marks the named addresses no record shows as out of use. Leaves nothing waiting,
    /// even if it fails; then it marks the list `failed`.
    pub(super) fn compute_received(&mut self) -> Result<()> {
        let ToCompute { records, named, .. } = std::mem::take(&mut self.to_compute);
        #[cfg(test)]
        self.received_computes
            .set(self.received_computes.get() + u64::try_from(records.len()).unwrap_or(u64::MAX));
        let computed = derived::recompute(self, records).and_then(|()| {
            // A put no record shows once the transactions are in, such as one a later write of
            // it removed, never came into use: its address is out of use from the start.
            crate::attachment::named_out_of_use(self, named)
        });
        self.to_compute.failed = computed.is_err();
        computed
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
        let count = 3 * super::ToCompute::BOUND + 1;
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
        for i in 0..super::ToCompute::BOUND {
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
        assert_eq!(entries.len(), super::ToCompute::BOUND + 3);

        let (computes, edits) = (b.received_computes.get(), b.received_edits.get());
        assert_eq!(b.apply(&entries).unwrap().applied, entries.len());
        assert_eq!(b.received_edits.get(), edits + 1, "C's update");
        // `k` twice, before C's update and after A's last one, and each other record once.
        let expected = u64::try_from(super::ToCompute::BOUND + 2).unwrap();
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
        for i in 0..2 * super::ToCompute::BOUND {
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
                db.to_compute.records.insert((notes, "k".to_owned()));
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
