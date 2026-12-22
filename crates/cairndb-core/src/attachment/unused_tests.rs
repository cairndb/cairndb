//! Tests of content that left use (`spec/storage.md` section 15.2, `spec/sync.md` section
//! 7.10, "Deleting content"): when it is dropped, a look for it a page at a time, and what a
//! deletion or a mark for later leaves.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::api;
use super::content_tests::{note, open, open_at, prepare, put, set_syncs, unused};
use crate::{Database, Location, TestPlatform, Value};

/// The keys sync asks under, and other keys, as fingerprints.
const KEYS: [u8; 32] = [1; 32];
const NEW_KEYS: [u8; 32] = [2; 32];

/// The addresses a look for dropped content finds, a page of at most `scan` rows at a time.
fn all_dropped(
    db: &Database,
    stable: &BTreeMap<[u8; 16], u64>,
    keys: &[u8; 32],
    scan: usize,
) -> Vec<[u8; 32]> {
    let mut found = Vec::new();
    let mut after = None;
    loop {
        let page = api::dropped(db, stable, keys, after.as_ref(), scan).unwrap();
        found.extend(page.found);
        match page.next {
            Some(next) => after = Some(next),
            None => return found,
        }
    }
}

/// Content that left use is dropped only once every write of the record that named it is in
/// a stable batch, and never while a transaction is quarantined; once the remote store deleted
/// it, it leaves `cairn_unused` and the device store, unless it is in use again.
#[test]
fn content_is_dropped_once_every_write_of_its_record_is_stable() {
    let mut db = open(b'A', false);
    set_syncs(&db);
    db.insert("notes", &note("n1")).unwrap();
    db.insert("notes", &note("n2")).unwrap();
    let (_, old) = prepare(&db, 1, "one");
    let (_, new) = prepare(&db, 2, "two");
    put(&mut db, "n1", "a", &old);
    put(&mut db, "n1", "a", &new);
    // Another record's later write does not hold it back.
    db.update(
        "notes",
        "n2",
        &BTreeMap::from([("text".to_owned(), Value::from("x"))]),
    )
    .unwrap();
    let id = db.device_id();
    let last_of_n1: i64 = db
        .conn
        .query_row(
            "SELECT MAX(number) FROM cairn_writes WHERE key = 'n1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let last_of_n1 = u64::try_from(last_of_n1).unwrap();
    assert_eq!(unused(&db), BTreeSet::from([old.address]));
    let stable = |last: u64| BTreeMap::from([(id, last)]);
    let none = Vec::<[u8; 32]>::new();
    assert_eq!(all_dropped(&db, &stable(last_of_n1 - 1), &KEYS, 10), none);
    assert_eq!(all_dropped(&db, &BTreeMap::new(), &KEYS, 10), none);
    assert_eq!(
        all_dropped(&db, &stable(last_of_n1), &KEYS, 10),
        [old.address]
    );
    // Not while a transaction is quarantined.
    db.conn
        .execute(
            "INSERT INTO cairn_quarantine (dev, first, reason, version, body)
             VALUES (1, 1, 'schemaTooNew', 2, x'00')",
            [],
        )
        .unwrap();
    assert_eq!(all_dropped(&db, &stable(u64::MAX), &KEYS, 10), none);
    // Found before, it is checked again before its deletion is asked for.
    assert!(!api::still_dropped(&db, &old.address).unwrap());
    db.conn.execute("DELETE FROM cairn_quarantine", []).unwrap();
    assert!(api::still_dropped(&db, &old.address).unwrap());
    assert!(!api::still_dropped(&db, &new.address).unwrap());
    // Deleted: out of the unused list and the device store.
    assert!(api::content(&db, &old.address).unwrap().is_some());
    assert!(api::deleted(&db, &old.address).unwrap());
    assert_eq!(unused(&db), BTreeSet::new());
    assert!(!api::still_dropped(&db, &old.address).unwrap());
    assert!(api::content(&db, &old.address).unwrap().is_none());
    // Content in use is never deleted this way.
    assert!(!api::deleted(&db, &new.address).unwrap());
    assert!(api::content(&db, &new.address).unwrap().is_some());
}

/// A deletion the remote store marked for later lets the device's copy go but keeps the
/// address, with the keys it was asked under: it is not asked again under them, and is under
/// other keys, until the store deletes it or does not hold it.
#[test]
fn content_marked_for_later_is_asked_again_only_under_other_keys() {
    let mut db = open(b'A', false);
    set_syncs(&db);
    db.insert("notes", &note("n1")).unwrap();
    let (_, old) = prepare(&db, 1, "one");
    let (_, new) = prepare(&db, 2, "two");
    put(&mut db, "n1", "a", &old);
    put(&mut db, "n1", "a", &new);
    let stable = BTreeMap::from([(db.device_id(), u64::MAX)]);
    assert_eq!(all_dropped(&db, &stable, &KEYS, 10), [old.address]);
    assert!(api::marked(&db, &old.address, &KEYS).unwrap());
    assert!(api::content(&db, &old.address).unwrap().is_none());
    assert_eq!(unused(&db), BTreeSet::from([old.address]));
    assert_eq!(all_dropped(&db, &stable, &KEYS, 10), Vec::<[u8; 32]>::new());
    // Under new keys it is dropped again, and may still be deleted.
    assert_eq!(all_dropped(&db, &stable, &NEW_KEYS, 10), [old.address]);
    assert!(api::still_dropped(&db, &old.address).unwrap());
    assert!(api::marked(&db, &old.address, &NEW_KEYS).unwrap());
    assert_eq!(
        all_dropped(&db, &stable, &NEW_KEYS, 10),
        Vec::<[u8; 32]>::new()
    );
    // The store no longer holds it: the address goes.
    assert!(api::deleted(&db, &old.address).unwrap());
    assert_eq!(unused(&db), BTreeSet::new());
    // Content in use is never marked, nor is an address not in the list.
    assert!(!api::marked(&db, &new.address, &KEYS).unwrap());
    assert!(api::content(&db, &new.address).unwrap().is_some());
    assert!(!api::marked(&db, &old.address, &KEYS).unwrap());
    // In use again, it leaves the list, its mark with it.
    put(&mut db, "n1", "b", &new);
    assert_eq!(unused(&db), BTreeSet::new());
}

/// What only a local-only collection named is no content of the remote store: a look takes its
/// row out and does not find it dropped, and removes its content if a quarantine kept it.
#[test]
fn content_of_a_local_only_collection_leaves_the_unused_list() {
    let mut db = open(b'A', true);
    set_syncs(&db);
    db.insert("notes", &note("n1")).unwrap();
    let (_, one) = prepare(&db, 1, "one");
    let (_, two) = prepare(&db, 2, "two");
    put(&mut db, "n1", "a", &one);
    put(&mut db, "n1", "a", &two);
    assert_eq!(unused(&db), BTreeSet::from([one.address]));
    assert!(api::content(&db, &one.address).unwrap().is_none());
    // The next leaves use while a transaction is quarantined.
    db.conn
        .execute(
            "INSERT INTO cairn_quarantine (dev, first, reason, version, body)
             VALUES (1, 1, 'schemaTooNew', 2, x'00')",
            [],
        )
        .unwrap();
    db.write(|tx| api::remove(tx, "notes", "n1", "a")).unwrap();
    assert!(api::content(&db, &two.address).unwrap().is_some());
    let stable = BTreeMap::new();
    let none = Vec::<[u8; 32]>::new();
    assert_eq!(all_dropped(&db, &stable, &KEYS, 1), none);
    assert_eq!(unused(&db), BTreeSet::from([one.address, two.address]));
    db.conn.execute("DELETE FROM cairn_quarantine", []).unwrap();
    assert_eq!(all_dropped(&db, &stable, &KEYS, 1), none);
    assert_eq!(unused(&db), BTreeSet::new());
    assert!(api::content(&db, &two.address).unwrap().is_none());
}

/// A look for dropped content reads at most `scan` rows, and says where the next goes on:
/// pages of every size find every address once, and the last page says the end was reached.
#[test]
fn dropped_content_is_looked_for_a_page_at_a_time() {
    let mut db = open(b'A', false);
    set_syncs(&db);
    db.insert("notes", &note("n1")).unwrap();
    let mut all = BTreeSet::new();
    let mut last = None;
    for fill in 1..=7 {
        let (_, m) = prepare(&db, fill, "x");
        put(&mut db, "n1", "a", &m);
        if let Some(previous) = last.replace(m.address) {
            all.insert(previous);
        }
    }
    assert_eq!(unused(&db), all);
    let stable = BTreeMap::from([(db.device_id(), u64::MAX)]);
    let in_order: Vec<[u8; 32]> = all.iter().copied().collect();
    for scan in 1..=8 {
        assert_eq!(all_dropped(&db, &stable, &KEYS, scan), in_order, "{scan}");
    }
    let page = api::dropped(&db, &stable, &KEYS, None, 2).unwrap();
    assert_eq!(page.found, in_order[..2]);
    assert_eq!(page.next, Some(in_order[1]));
    let page = api::dropped(&db, &stable, &KEYS, Some(&in_order[4]), 2).unwrap();
    assert_eq!(page.found, in_order[5..]);
    assert_eq!(page.next, None);
    // Rows marked under the keys are read, not found: the page still ends after them.
    for address in &in_order[..3] {
        assert!(api::marked(&db, address, &KEYS).unwrap());
    }
    let page = api::dropped(&db, &stable, &KEYS, None, 3).unwrap();
    assert_eq!(page.found, Vec::<[u8; 32]>::new());
    assert_eq!(page.next, Some(in_order[2]));
    assert_eq!(all_dropped(&db, &stable, &KEYS, 3), in_order[3..]);
}

/// A file whose `cairn_unused` was made before it kept who asked gains the column when it
/// opens, and what it held stays (`spec/storage.md` section 4.6).
#[test]
fn a_file_whose_unused_list_lacks_who_asked_gains_it_when_opened() {
    let dir = std::env::temp_dir().join(format!("cairndb-unused-asked-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("notes.db");
    let platform = Arc::new(TestPlatform::new(1_000, 5));
    let mut db = open_at(Location::File(&path), &platform, false);
    set_syncs(&db);
    db.insert("notes", &note("n1")).unwrap();
    let (_, old) = prepare(&db, 1, "one");
    let (_, new) = prepare(&db, 2, "two");
    put(&mut db, "n1", "a", &old);
    put(&mut db, "n1", "a", &new);
    db.close().unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("ALTER TABLE cairn_unused DROP COLUMN asked")
        .unwrap();
    drop(conn);
    let db = open_at(Location::File(&path), &platform, false);
    assert_eq!(unused(&db), BTreeSet::from([old.address]));
    assert!(api::marked(&db, &old.address, &KEYS).unwrap());
    let stable = BTreeMap::from([(db.device_id(), u64::MAX)]);
    assert_eq!(all_dropped(&db, &stable, &KEYS, 10), Vec::<[u8; 32]>::new());
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
