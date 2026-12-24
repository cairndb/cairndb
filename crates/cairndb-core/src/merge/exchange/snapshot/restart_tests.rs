//! Starting again from a snapshot's content on a device that holds a log (`spec/storage.md`
//! section 5.9, "Starting again"), and a joining device with local-only writes.
//!
//! The property test's cases and seed come from `CAIRNDB_RESTART_CASES` (default 100) and
//! `CAIRNDB_RESTART_SEED`.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::{SnapshotLoad, SnapshotReport};
use crate::merge::exchange::Entry;
use crate::merge::exchange::entry::decode;
use crate::test_random::{Random, setting};
use crate::{
    Database, DeviceId, ErrorKind, Location, Result, Schema, SyncChange, SyncMeta, TestPlatform,
    Value,
};

fn schema() -> Schema {
    Schema::parse(
        r#"{"version": 1, "collections": {
            "notes": {"primaryKey": "id", "fields": {
                "id": {"type": "string"}, "text": {"type": "string"},
                "likes": {"type": "counter"}}},
            "drafts": {"primaryKey": "id", "local": true, "fields": {
                "id": {"type": "string"}, "text": {"type": "string"}}}}}"#,
    )
    .unwrap()
}

fn open(device: u8) -> Database {
    let platform = Arc::new(TestPlatform::new(1_000, u64::from(device)).with_device_byte(device));
    Database::open(Location::Memory, "test", &[schema()], Box::new(platform)).unwrap()
}

fn record(id: &str, text: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("id".to_owned(), Value::from(id)),
        ("text".to_owned(), Value::from(text)),
    ])
}

fn text(value: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([("text".to_owned(), Value::from(value))])
}

fn load(db: &mut Database, content: &[u8], restart: bool) -> Result<SnapshotReport> {
    let options = SnapshotLoad {
        restart,
        ..SnapshotLoad::default()
    };
    db.load_snapshot(&mut &content[..], &options)
}

fn export(db: &Database, frontier: &BTreeMap<DeviceId, u64>) -> Vec<u8> {
    let mut out = Vec::new();
    db.export_snapshot(frontier, &mut out).unwrap();
    out
}

/// Sends `to` every transaction of `from` it lacks.
fn sync(from: &Database, to: &mut Database) {
    let entries = from.entries_since(&to.version_vector().unwrap()).unwrap();
    let report = to.apply(&entries).unwrap();
    assert!(report.refused.is_empty(), "{:?}", report.refused);
}

const KEYS: [&str; 5] = ["k0", "k1", "k2", "a", "b"];

/// What a device shows of the synced records, conflicts included.
fn shown(db: &Database) -> Vec<String> {
    KEYS.iter()
        .map(|key| {
            format!(
                "{:?} {:?}",
                db.get("notes", key).unwrap(),
                db.conflicts("notes", key).unwrap()
            )
        })
        .collect()
}

fn drafts(db: &Database) -> Vec<String> {
    ["d0", "d1", "d2"]
        .iter()
        .map(|key| format!("{:?}", db.get("drafts", key).unwrap()))
        .collect()
}

/// Entries, version vector, notes shown and drafts.
type State = (
    Vec<Vec<u8>>,
    BTreeMap<DeviceId, u64>,
    Vec<String>,
    Vec<String>,
);

/// Everything a failed start must leave as it was.
fn state(db: &Database) -> State {
    let entries = db
        .entries_since(&BTreeMap::new())
        .unwrap()
        .into_iter()
        .map(Entry::into_bytes)
        .collect();
    (entries, db.version_vector().unwrap(), shown(db), drafts(db))
}

/// A wrote and B took it; B wrote and A took it; then both wrote apart, B also to a
/// local-only collection. Gives A, B and A's whole log as a snapshot.
fn apart() -> (Database, Database, Vec<u8>) {
    let mut a = open(b'A');
    let mut b = open(b'B');
    a.insert("notes", &record("k0", "first")).unwrap();
    sync(&a, &mut b);
    b.insert("notes", &record("k1", "from b")).unwrap();
    sync(&b, &mut a);
    b.update("notes", "k0", &text("b, unsent")).unwrap();
    b.insert("notes", &record("b", "b, unsent")).unwrap();
    b.insert("drafts", &record("d0", "draft")).unwrap();
    a.update("notes", "k0", &text("a, later")).unwrap();
    a.insert("notes", &record("a", "a, later")).unwrap();
    let content = export(&a, &a.version_vector().unwrap());
    (a, b, content)
}

#[test]
fn a_device_behind_starts_again_and_keeps_its_unsent_writes() {
    let (mut a, mut b, content) = apart();
    let own = b.device_id();
    let held = b.version_vector().unwrap()[&own];
    let drafts_before = drafts(&b);
    let own_before = b
        .entries_since(&BTreeMap::from([(a.device_id(), u64::MAX >> 2)]))
        .unwrap();
    load(&mut b, &content, true).unwrap();
    b.check_derived_tables().unwrap();
    let vector = b.version_vector().unwrap();
    assert_eq!(vector[&own], held, "its writes keep their numbers");
    assert_eq!(
        vector[&a.device_id()],
        a.version_vector().unwrap()[&a.device_id()]
    );
    assert_eq!(drafts(&b), drafts_before, "local-only writes stay");
    // Its own transactions are the same ones, digests included.
    for entry in &own_before {
        assert!(b.entries_since(&BTreeMap::new()).unwrap().contains(entry));
    }
    // Neither update saw the other: both are versions of a conflict.
    let conflicts = b.conflicts("notes", "k0").unwrap().unwrap();
    assert_eq!(conflicts.fields.len(), 1, "{conflicts:?}");
    assert!(b.get("notes", "a").unwrap().is_some());
    // A device that started from the snapshot and then took B's writes computes the same, and
    // so does A once it takes them.
    let frontier = a.version_vector().unwrap();
    let mut c = open(b'C');
    load(&mut c, &content, false).unwrap();
    let report = c.apply(&b.entries_since(&frontier).unwrap()).unwrap();
    assert!(
        report.refused.is_empty() && report.held_back == 0,
        "{report:?}"
    );
    assert_eq!(shown(&c), shown(&b));
    sync(&b, &mut a);
    assert_eq!(shown(&a), shown(&b));
}

/// Seals everything B wrote in one batch.
fn seal_all(db: &Database) {
    db.conn
        .execute(
            "INSERT INTO cairn_batches (dev, number, first, last, previous, hash)
             VALUES (?1, 1, 1, ?2, x'00', x'00')",
            rusqlite::params![db.device_row, i64::try_from(db.held).unwrap()],
        )
        .unwrap();
}

/// Loads a snapshot of all `db` holds into an empty database, which must show the same.
fn check_snapshot(db: &Database, case: &str) {
    let content = export(db, &db.version_vector().unwrap());
    let mut empty = open(b'Z');
    load(&mut empty, &content, false).unwrap_or_else(|e| panic!("{case}: {e}"));
    assert_eq!(shown(&empty), shown(db), "{case}");
}

/// Gives the log's transactions the local numbers `order` makes of theirs.
pub(super) fn renumber(db: &Database, order: impl Fn(i64) -> i64) {
    let txns: Vec<i64> = db
        .conn
        .prepare("SELECT txn FROM cairn_transactions")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    for table in ["cairn_transactions", "cairn_writes"] {
        // Negative first, so that no two meet.
        for txn in &txns {
            db.conn
                .execute(
                    &format!("UPDATE {table} SET txn = -?1 WHERE txn = ?2"),
                    [order(*txn), *txn],
                )
                .unwrap();
        }
        db.conn
            .execute(&format!("UPDATE {table} SET txn = -txn"), [])
            .unwrap();
    }
}

/// A snapshot of the log of a device that started again gives each transaction after those it
/// saw.
#[test]
fn a_device_that_started_again_gives_a_snapshot_others_can_load() {
    let (_, mut b, content) = apart();
    load(&mut b, &content, true).unwrap();
    check_snapshot(&b, "started again");
    // The local order is one in which the transactions can be taken in.
    let mut all = open(b'Z');
    for entry in b.entries_since(&BTreeMap::new()).unwrap() {
        let report = all.apply(&[entry]).unwrap();
        assert_eq!(report.applied, 1, "{report:?}");
    }
}

/// Whatever the order of the local numbers, a snapshot loads.
#[test]
fn a_log_out_of_order_gives_a_snapshot_others_can_load() {
    let (_, mut b, content) = apart();
    load(&mut b, &content, true).unwrap();
    let in_order = export(&b, &b.version_vector().unwrap());
    renumber(&b, |txn| 1_000 - txn);
    check_snapshot(&b, "reversed");
    renumber(&b, |txn| 1_000 - txn);
    assert_eq!(export(&b, &b.version_vector().unwrap()), in_order);
}

#[test]
fn starting_again_twice_changes_nothing_more() {
    let (_, mut b, content) = apart();
    load(&mut b, &content, true).unwrap();
    let once = state(&b);
    let moves = crate::merge::exchange::entry::log_moves(&b.conn).unwrap();
    load(&mut b, &content, true).unwrap();
    assert_eq!(state(&b), once);
    assert_eq!(
        crate::merge::exchange::entry::log_moves(&b.conn).unwrap(),
        moves,
        "nothing moved"
    );
}

/// What B sealed may be with others, and what it left to another copy is that copy's: a start
/// changes none of it, and the record outside the file stays.
#[test]
fn a_start_leaves_sealed_writes_and_ids_left_for_a_copy_as_they_are() {
    for sealed in [false, true] {
        let (_, mut b, content) = apart();
        if sealed {
            seal_all(&b);
        } else {
            b.conn
                .execute(
                    "UPDATE cairn_devices SET capped = 1 WHERE dev = ?1",
                    [b.device_row],
                )
                .unwrap();
        }
        let own = b.device_id();
        let record = b.platform.load_write_number(&own).unwrap();
        let before = b.entries_since(&BTreeMap::new()).unwrap();
        load(&mut b, &content, true).unwrap();
        assert_eq!(b.device_id(), own);
        assert_eq!(b.platform.load_write_number(&own).unwrap(), record);
        let after = b.entries_since(&BTreeMap::new()).unwrap();
        assert!(before.iter().all(|entry| after.contains(entry)));
    }
}

#[test]
fn a_start_that_fails_keeps_nothing() {
    let (_, mut b, content) = apart();
    let before = state(&b);
    for len in (0..content.len()).step_by(7) {
        assert!(load(&mut b, &content[..len], true).is_err());
        assert_eq!(state(&b), before, "cut at {len}");
    }
    // A content whose frontier is beyond what B wrote under its own id.
    let mut a = open(b'A');
    a.insert("notes", &record("k0", "first")).unwrap();
    let mut b2 = open(b'B');
    sync(&a, &mut b2);
    b2.insert("notes", &record("b", "b")).unwrap();
    let mut frontier = a.version_vector().unwrap();
    frontier.insert(b2.device_id(), 5);
    let before = state(&b2);
    let error = b2.check_own_writes(&frontier).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue, "{error}");
    assert_eq!(state(&b2), before);
}

/// A backup put back lacks what the device wrote after it, under the id it then left: the
/// content brings that, as another device's.
#[test]
fn a_start_brings_what_a_backup_lacks_of_an_earlier_own_id() {
    let mut original = open(b'B');
    let mut b = open(b'B');
    for db in [&mut original, &mut b] {
        db.write_sync(&[SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16]))])
            .unwrap();
        db.insert("notes", &record("k0", "first")).unwrap();
    }
    original.insert("notes", &record("k2", "later")).unwrap();
    let content = export(&original, &original.version_vector().unwrap());
    // The record outside the file is where the original left it: B's next write finds that.
    let left = b.device_id();
    assert!(
        b.platform
            .compare_and_set_write_number(&left, 1, 2)
            .unwrap()
    );
    b.insert("notes", &record("b", "after the restore"))
        .unwrap();
    let new = b.device_id();
    assert_ne!(new, left);
    load(&mut b, &content, true).unwrap();
    b.check_derived_tables().unwrap();
    assert_eq!(b.device_id(), new);
    let vector = BTreeMap::from([(left, 2), (new, 1)]);
    assert_eq!(b.version_vector().unwrap(), vector);
    sync(&b, &mut original);
    assert_eq!(shown(&b), shown(&original));
    // It shows them, so what it writes now follows them, on every device.
    b.update("notes", "k2", &text("edited")).unwrap();
    b.delete("notes", "k0").unwrap();
    sync(&b, &mut original);
    for db in [&b, &original] {
        db.check_derived_tables().unwrap();
        let edited = db.get("notes", "k2").unwrap().unwrap();
        assert_eq!(edited.values["text"], Value::from("edited"));
        assert!(!edited.in_conflict);
        assert_eq!(db.get("notes", "k0").unwrap(), None);
    }
}

/// What the backup holds beyond the frontier may never be sent: no write names it, or the
/// others would wait for it for good.
#[test]
fn a_start_does_not_name_what_only_the_backup_holds() {
    let mut original = open(b'B');
    let mut b = open(b'B');
    for db in [&mut original, &mut b] {
        db.write_sync(&[SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16]))])
            .unwrap();
        db.insert("notes", &record("k0", "first")).unwrap();
    }
    let content = export(&original, &original.version_vector().unwrap());
    b.insert("notes", &record("k2", "only here")).unwrap();
    let left = b.device_id();
    assert!(
        b.platform
            .compare_and_set_write_number(&left, 2, 3)
            .unwrap()
    );
    b.insert("notes", &record("a", "a")).unwrap();
    load(&mut b, &content, true).unwrap();
    let held = b.version_vector().unwrap();
    b.insert("notes", &record("b", "b")).unwrap();
    let last = b.entries_since(&held).unwrap();
    let last = decode(last[0].as_bytes()).unwrap();
    assert_eq!(last.saw, [(left, 1)]);
}

/// A device that holds more of another device than the frontier, from batches taken in after
/// it, keeps those writes: it is behind on some id, not on every one.
#[test]
fn a_device_ahead_of_the_frontier_on_another_id_starts_again() {
    let mut a = open(b'A');
    a.insert("notes", &record("k0", "first")).unwrap();
    let early = a.version_vector().unwrap();
    a.insert("notes", &record("k2", "more")).unwrap();
    let mut b = open(b'B');
    sync(&a, &mut b);
    b.insert("notes", &record("b", "b")).unwrap();
    let before = state(&b);
    load(&mut b, &export(&a, &early), true).unwrap();
    assert_eq!(state(&b), before, "nothing lost");
}

/// A content that holds another transaction under B's own write ids: B never sealed it.
#[test]
fn a_content_with_other_writes_under_this_devices_id_is_refused() {
    let (_, mut b, _) = apart();
    let mut copy = open(b'B');
    copy.insert("notes", &record("k2", "a copy's")).unwrap();
    let content = export(&copy, &copy.version_vector().unwrap());
    let before = state(&b);
    let error = load(&mut b, &content, true).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::WriteIdReused, "{error}");
    assert_eq!(state(&b), before);
}

#[test]
fn a_joining_device_with_local_only_writes_takes_a_snapshot() {
    let (a, _, content) = apart();
    let mut c = open(b'C');
    c.insert("drafts", &record("d1", "before joining")).unwrap();
    let drafts_before = drafts(&c);
    load(&mut c, &content, false).unwrap();
    assert_eq!(drafts(&c), drafts_before);
    assert_eq!(shown(&c), shown(&a));
    c.check_derived_tables().unwrap();
    // A synced write still needs a start, not a join.
    let mut d = open(b'D');
    d.insert("notes", &record("k2", "d")).unwrap();
    let error = load(&mut d, &content, false).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue, "{error}");
}

/// One random write of a synced record, or of a local-only one.
fn write(db: &mut Database, random: &mut Random) {
    let key = *random.pick(&KEYS[..3]);
    let value = format!("v{}", random.below(100));
    // A write that does not apply (an insert of a record that exists, or none) is fine.
    let _ = match random.below(6) {
        0 => db.insert("notes", &record(key, &value)).map(|_| ()),
        1 | 2 => db.update("notes", key, &text(&value)),
        3 => db.add("notes", key, "likes", &Value::Integer(1)),
        4 => db.delete("notes", key),
        _ => db
            .insert("drafts", &record(&format!("d{}", random.below(3)), &value))
            .map(|_| ()),
    };
}

/// Two devices write and sync at random; then B, behind, starts again from A's whole log. B
/// keeps its local-only records, and its own writes as they are. A third device that took the
/// snapshot and B's writes, one that took every write one by one, and A once it takes B's,
/// compute what B does. So does one that loads a snapshot of all B holds, whatever the order of
/// B's local numbers.
#[test]
fn starting_again_keeps_what_the_device_wrote() {
    let cases = setting("RESTART", "CASES", 100);
    let seed = setting("RESTART", "SEED", 0x5eed);
    for case in 0..cases {
        let mut random = Random(seed.wrapping_add(case));
        let mut a = open(b'A');
        let mut b = open(b'B');
        for _ in 0..random.below(30) + 5 {
            match random.below(10) {
                0 => sync(&a, &mut b),
                1 => sync(&b, &mut a),
                2..=5 => write(&mut a, &mut random),
                _ => write(&mut b, &mut random),
            }
        }
        let frontier = a.version_vector().unwrap();
        let content = export(&a, &frontier);
        let own = b.device_id();
        let held = b.version_vector().unwrap().get(&own).copied();
        let unsent = b.entries_since(&frontier).unwrap();
        let drafts_before = drafts(&b);
        load(&mut b, &content, true).unwrap_or_else(|e| panic!("case {case}: {e}"));
        b.check_derived_tables().unwrap();
        let vector = b.version_vector().unwrap();
        assert_eq!(b.device_id(), own, "case {case}");
        assert_eq!(vector.get(&own).copied(), held, "case {case}");
        for (id, n) in &frontier {
            if *id != own {
                assert_eq!(vector.get(id), Some(n), "case {case}");
            }
        }
        assert_eq!(drafts(&b), drafts_before, "case {case}");
        assert_eq!(b.entries_since(&frontier).unwrap(), unsent, "case {case}");
        let mut c = open(b'C');
        load(&mut c, &content, false).unwrap();
        let report = c.apply(&unsent).unwrap();
        assert!(
            report.refused.is_empty() && report.held_back == 0,
            "case {case}: {report:?}"
        );
        assert_eq!(shown(&c), shown(&b), "case {case}");
        let mut plain = open(b'D');
        sync(&a, &mut plain);
        plain.apply(&unsent).unwrap();
        assert_eq!(shown(&plain), shown(&b), "case {case}");
        check_snapshot(&b, &format!("case {case}"));
        renumber(&b, |txn| 1_000 - txn);
        check_snapshot(&b, &format!("case {case}, reversed"));
        renumber(&b, |txn| 1_000 - txn);
        sync(&b, &mut a);
        assert_eq!(shown(&a), shown(&b), "case {case}");
    }
}

/// A quarantined transaction the content gives again as it is is taken in and leaves the
/// quarantine; another at its write ids refuses the whole start, and the row stays.
#[test]
fn a_quarantined_transaction_must_be_the_one_the_content_gives() {
    let (a, b, content) = apart();
    let mut held_of_a = a.version_vector().unwrap();
    held_of_a.insert(a.device_id(), 1);
    let given = a.entries_since(&held_of_a).unwrap();
    let a_dev: i64 = b
        .conn
        .query_row(
            "SELECT dev FROM cairn_devices WHERE id = ?1",
            [a.device_id().to_vec()],
            |r| r.get(0),
        )
        .unwrap();
    let quarantine = |db: &Database, body: Vec<u8>| {
        db.conn
            .execute(
                "INSERT INTO cairn_quarantine (dev, first, reason, version, body)
                 VALUES (?1, 2, 'removed', 1, ?2)",
                rusqlite::params![a_dev, body],
            )
            .unwrap();
    };
    let rows = |db: &Database| -> i64 {
        db.conn
            .query_row("SELECT count(*) FROM cairn_quarantine", [], |r| r.get(0))
            .unwrap()
    };
    // Another transaction at those write ids: refused, and the evidence stays.
    let mut forged = b;
    quarantine(&forged, given[1].clone().into_bytes());
    let before = state(&forged);
    let error = load(&mut forged, &content, true).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::WriteIdReused, "{error}");
    assert_eq!((state(&forged), rows(&forged)), (before, 1));
    // The same one: taken in, and out of the quarantine.
    forged
        .conn
        .execute("DELETE FROM cairn_quarantine", [])
        .unwrap();
    quarantine(&forged, given[0].clone().into_bytes());
    load(&mut forged, &content, true).unwrap();
    assert_eq!(rows(&forged), 0);
    assert_eq!(forged.version_vector().unwrap()[&a.device_id()], 3);
}

/// Two copies of B's file, behind with the same writes beyond the frontier, both start again:
/// both hold those writes as they were, so whichever sends them, the others take them in once.
#[cfg(feature = "sync")]
#[test]
fn two_copies_that_start_again_hold_the_same_writes() {
    for sealed in [false, true] {
        let (dir, platform) = shared_platform(if sealed { "sealed" } else { "unsealed" });
        let (mut a, content, mut b, mut b2, old) = copies(&dir, &platform, sealed);
        load(&mut b, &content, true).unwrap();
        load(&mut b2, &content, true).unwrap();
        assert_eq!((b.device_id(), b2.device_id()), (old, old));
        assert_eq!(state(&b), state(&b2));
        sync(&b, &mut a);
        let again = a.apply(&b2.entries_since(&BTreeMap::new()).unwrap());
        assert_eq!(again.unwrap().applied, 0);
        assert_eq!(shown(&a), shown(&b));
        drop((b, b2));
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(feature = "sync")]
fn shared_platform(tag: &str) -> (std::path::PathBuf, Arc<TestPlatform>) {
    let dir = std::env::temp_dir().join(format!(
        "cairndb-restart-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let platform = Arc::new(TestPlatform::new(1_000, 9).with_device_byte(b'B'));
    (dir, platform)
}

/// A and two copies of B's file (`b.cairn`, `b2.cairn`) sharing `platform`'s record, apart
/// as in [`apart`]; `sealed`, B's writes are in a batch it sealed. Gives A, A's log as a
/// snapshot, the copies and B's id.
#[cfg(feature = "sync")]
fn copies(
    dir: &std::path::Path,
    platform: &Arc<TestPlatform>,
    sealed: bool,
) -> (Database, Vec<u8>, Database, Database, DeviceId) {
    use crate::{SyncChange, SyncMeta};
    let open_at = |path: &std::path::Path| {
        Database::open(
            Location::File(path),
            "test",
            &[schema()],
            Box::new(Arc::clone(platform)),
        )
        .unwrap()
    };
    let mut a = open(b'A');
    let mut b = open_at(&dir.join("b.cairn"));
    b.write_sync(&[SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16]))])
        .unwrap();
    a.insert("notes", &record("k0", "first")).unwrap();
    sync(&a, &mut b);
    b.insert("notes", &record("k1", "from b")).unwrap();
    sync(&b, &mut a);
    b.update("notes", "k0", &text("b, unsent")).unwrap();
    a.update("notes", "k0", &text("a, later")).unwrap();
    if sealed {
        b.conn
            .execute(
                "INSERT INTO cairn_batches (dev, number, first, last, previous, hash)
                 VALUES (?1, 1, 1, ?2, x'00', x'00')",
                rusqlite::params![b.device_row, i64::try_from(b.held).unwrap()],
            )
            .unwrap();
    }
    let old = b.device_id();
    b.close().unwrap();
    std::fs::copy(dir.join("b.cairn"), dir.join("b2.cairn")).unwrap();
    let b = open_at(&dir.join("b.cairn"));
    let b2 = open_at(&dir.join("b2.cairn"));
    assert_eq!((b.device_id(), b2.device_id()), (old, old));
    let content = export(&a, &a.version_vector().unwrap());
    (a, content, b, b2, old)
}
