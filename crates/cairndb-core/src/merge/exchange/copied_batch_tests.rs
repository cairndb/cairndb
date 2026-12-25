//! What a batch of another copy of the machine says of this device's own unsent transactions
//! ([`Database::compare_batch`]): those it holds too are sent, up to the first that differs.

use std::collections::{BTreeMap, BTreeSet};

use super::Entry;
use super::unsent_tests::{id, open, sync, take, text};
use crate::{Database, SnapshotLoad};

/// The two copies of a machine: both made the same first two transactions, then each its own.
fn copies() -> [(Database, Vec<Entry>); 2] {
    ["one", "two"].map(|own| {
        let (mut db, clock) = open(b'A', "keepBoth");
        clock.set_time(2_000);
        db.insert("notes", &id("n")).unwrap();
        clock.set_time(3_000);
        db.insert("marks", &id("m")).unwrap();
        clock.set_time(4_000);
        db.update("notes", "n", &text(own)).unwrap();
        clock.set_time(9_000);
        let made = db.entries_since(&BTreeMap::new()).unwrap();
        (db, made)
    })
}

#[test]
fn what_both_copies_made_is_sent_and_does_not_move() {
    let [(mut db, _), (other, theirs)] = copies();
    let old = db.device_id();
    assert!(db.compare_batch(&old, &theirs[..1]).unwrap());
    assert_eq!(db.brought_writes().unwrap()[&old], 1);
    // The same again changes nothing.
    assert!(db.compare_batch(&old, &theirs[..1]).unwrap());
    assert!(!db.compare_batch(&old, &theirs[1..]).unwrap());
    assert_eq!(db.brought_writes().unwrap()[&old], 2);
    assert_eq!(db.sealed_own_ids().unwrap(), [(old, 2)]);
    take(&mut db, 0x0b);
    let held = db.version_vector().unwrap();
    assert_eq!((held[&old], held[&[0x0b; 16]]), (2, 1));
    // The rest of the other copy goes in as another device's.
    sync(&other, &mut db);
    assert_eq!(db.version_vector().unwrap()[&old], 3);
    db.check_derived_tables().unwrap();
}

/// A transaction beyond one that is missing says nothing, nor do bytes that are none, nor those
/// under an id of another device.
#[test]
fn what_does_not_follow_says_nothing() {
    let [(mut db, _), (_, theirs)] = copies();
    let old = db.device_id();
    assert!(!db.compare_batch(&old, &theirs[1..2]).unwrap());
    assert!(
        !db.compare_batch(&old, &[Entry::from_bytes(vec![1])])
            .unwrap()
    );
    assert!(!db.compare_batch(&[0x0c; 16], &theirs[..1]).unwrap());
    assert!(db.brought_writes().unwrap().is_empty());
}

/// The other copy's content, as a snapshot holds it.
fn content(db: &Database) -> Vec<u8> {
    let mut out = Vec::new();
    db.export_snapshot(&db.version_vector().unwrap(), &mut out)
        .unwrap();
    out
}

#[test]
fn a_content_says_what_both_copies_made_and_is_not_taken_in() {
    let [(mut db, _), (other, _)] = copies();
    let old = db.device_id();
    let before = db.version_vector().unwrap();
    let own = BTreeSet::from([old]);
    let options = SnapshotLoad::default();
    let compared = db
        .compare_snapshot(&mut &content(&other)[..], &options, &own)
        .unwrap();
    assert_eq!(compared, [(old, (3, false))].into());
    assert_eq!(db.brought_writes().unwrap()[&old], 2);
    assert_eq!(db.version_vector().unwrap(), before);
    take(&mut db, 0x0b);
    let again = SnapshotLoad {
        restart: true,
        ..SnapshotLoad::default()
    };
    db.load_snapshot(&mut &content(&other)[..], &again).unwrap();
    let held = db.version_vector().unwrap();
    assert_eq!((held[&old], held[&[0x0b; 16]]), (3, 1));
    db.check_derived_tables().unwrap();
}

/// This device holds more than the content: all that the content has is here, and the rest moves.
#[test]
fn a_content_that_ends_before_the_own_updates_is_held_whole() {
    let [(mut db, _), (other, _)] = copies();
    let old = db.device_id();
    let mut part = Vec::new();
    other
        .export_snapshot(&[(old, 2)].into(), &mut part)
        .unwrap();
    let own = BTreeSet::from([old]);
    let compared = db
        .compare_snapshot(&mut &part[..], &SnapshotLoad::default(), &own)
        .unwrap();
    assert_eq!(compared, [(old, (2, true))].into());
    assert_eq!(db.brought_writes().unwrap()[&old], 2);
}

/// A content that breaks off, has more bytes, or names other ids than its header leaves all as it
/// was, and so does one asked about an id that is not this device's.
#[test]
fn a_damaged_content_says_nothing() {
    let [(mut db, _), (other, _)] = copies();
    let own = BTreeSet::from([db.device_id()]);
    let good = content(&other);
    let longer = [&good[..], &[0]].concat();
    let options = SnapshotLoad::default();
    let named = SnapshotLoad {
        ids: Some(BTreeSet::from([[0x0c; 16]])),
        ..SnapshotLoad::default()
    };
    let strange = BTreeSet::from([[0x0c; 16]]);
    for (bytes, options, own) in [
        (&good[..good.len() - 1], &options, &own),
        (&longer, &options, &own),
        (&good, &named, &own),
        (&good, &options, &strange),
    ] {
        assert!(db.compare_snapshot(&mut &*bytes, options, own).is_err());
        assert!(db.brought_writes().unwrap().is_empty());
    }
}
