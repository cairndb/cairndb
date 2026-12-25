//! What becomes of the transactions of an id left to another copy once its keys are removed
//! ([`Database::judge_left`]): they move when nobody else can hold them, and stay in doubt.

use std::sync::Arc;

use super::LeftUnsent;
use super::unsent_tests::{id, open, sync, take, text};
use crate::{Database, DeviceId, Platform, SyncChange, TestPlatform};

const NEW: DeviceId = [0x0b; 16];

/// Two edits of a note and a mark, made at 2000, 3000 and 4000.
fn write(db: &mut Database, clock: &TestPlatform) {
    clock.set_time(2_000);
    db.insert("notes", &id("n")).unwrap();
    clock.set_time(3_000);
    db.update("notes", "n", &text("mine")).unwrap();
    clock.set_time(4_000);
    db.insert("marks", &id("m")).unwrap();
}

/// A copied file: its core left the id it wrote under to the other copy, and a cut-off excludes
/// all of it. Gives the id too.
fn copied() -> (Database, Arc<TestPlatform>, DeviceId) {
    let (mut db, clock) = open(b'A', "keepBoth");
    write(&mut db, &clock);
    let left = db.device_id();
    let is_alone = db.judge_left(&left, &[]).unwrap() == LeftUnsent::None;
    assert!(is_alone, "an id that is not left is not judged");
    let dev = "SELECT dev FROM cairn_devices WHERE id = ?1";
    let dev = db.conn.query_row(dev, [left.to_vec()], |r| r.get(0));
    db.cap_saw_of(dev.unwrap()).unwrap();
    db.cutoff(left, Some(0)).unwrap();
    assert_eq!(db.left_device_ids().unwrap(), [left]);
    assert!(db.get("notes", "n").unwrap().is_none());
    clock.set_time(9_000);
    (db, clock, left)
}

#[test]
fn what_nobody_else_holds_moves_with_the_next_keys() {
    let (mut db, clock, left) = copied();
    assert_eq!(db.judge_left(&left, &[]).unwrap(), LeftUnsent::Move(0));
    let before = clock.load_write_number(&left).unwrap();
    let mut from = db.sealed_own_ids().unwrap();
    from.push((left, 0));
    db.write_sync(&[SyncChange::TakeDeviceId {
        id: NEW,
        from: &from,
        offset: 7,
    }])
    .unwrap();
    db.check_derived_tables().unwrap();
    let note = db.get("notes", "n").unwrap().unwrap();
    assert_eq!(note.values["text"], "mine".into());
    assert!(db.get("marks", "m").unwrap().is_some());
    assert_eq!(db.version_vector().unwrap().get(&NEW), Some(&3));
    assert_eq!(clock.load_write_number(&left).unwrap(), before);
    assert_eq!(db.judge_left(&left, &[]).unwrap(), LeftUnsent::None);
    // Another device takes them in as made.
    let (mut other, _) = open(b'O', "keepBoth");
    sync(&db, &mut other);
    assert!(other.get("marks", "m").unwrap().is_some());
}

/// The other copy sent the same transactions under another id: they keep their clock readings.
#[test]
fn what_came_under_another_id_does_not_move() {
    let (mut db, _, left) = copied();
    let (mut moved, clock) = open(b'M', "keepBoth");
    write(&mut moved, &clock);
    sync(&moved, &mut db);
    assert_eq!(db.judge_left(&left, &[]).unwrap(), LeftUnsent::None);
    take(&mut db, 0x0c);
    assert!(!db.version_vector().unwrap().contains_key(&[0x0c; 16]));
}

/// Only some of them came, or something else that wrote the same record at the same time.
#[test]
fn what_came_in_part_or_looks_alike_stays() {
    for is_alike in [false, true] {
        let (mut db, _, left) = copied();
        let (mut other, clock) = open(b'M', "keepBoth");
        clock.set_time(2_000);
        let mut note = id("n");
        if is_alike {
            note.extend(text("another"));
        }
        other.insert("notes", &note).unwrap();
        sync(&other, &mut db);
        let judged = db.judge_left(&left, &[]).unwrap();
        assert_eq!(judged, LeftUnsent::Stay, "alike {is_alike}");
    }
}

/// A device that the removed keys added since may be the other copy with the same transactions,
/// until one of its writes is newer than they are.
#[test]
fn what_a_newer_device_may_hold_stays() {
    let (mut db, _, left) = copied();
    let (mut added, clock) = open(b'N', "keepBoth");
    let new = added.device_id();
    assert_eq!(db.judge_left(&left, &[new]).unwrap(), LeftUnsent::Stay);
    for (time, judged) in [(3_999, LeftUnsent::Stay), (4_001, LeftUnsent::Move(0))] {
        clock.set_time(time);
        added.insert("marks", &id(&time.to_string())).unwrap();
        sync(&added, &mut db);
        assert_eq!(db.judge_left(&left, &[new]).unwrap(), judged, "at {time}");
    }
}

/// Another copy on this machine took them: the record of write numbers they share is far ahead.
#[test]
fn what_a_copy_on_this_machine_took_stays() {
    let (db, clock, left) = copied();
    let there = clock.load_write_number(&left).unwrap().unwrap();
    let is_set = clock.compare_and_set_write_number(&left, there, there + (1 << 40) + 5);
    assert!(is_set.unwrap());
    assert_eq!(db.judge_left(&left, &[]).unwrap(), LeftUnsent::Stay);
}
