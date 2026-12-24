//! Tests of starting over: what comes back, the new ids, and that a failure changes nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::*;
use crate::merge::exchange::Entry;
use crate::platform::Platform;
use crate::test_platform::TestPlatform;
use crate::{Location, OpenOptions, Schema, SyncMeta, Value};

fn schema() -> Schema {
    Schema::from_json(&serde_json::json!({ "version": 1, "collections": {
        "items": { "primaryKey": "id", "fields": {
            "id": { "type": "string" },
            "name": { "type": "string", "conflicts": "lastWins" },
            "text": { "type": "string" },
            "stock": { "type": "counter" }
        } },
        "drafts": { "primaryKey": "id", "local": true, "fields": { "id": { "type": "string" } } }
    } }))
    .unwrap()
}

struct Device {
    db: Database,
    platform: Arc<TestPlatform>,
}

fn device(seed: u64) -> Device {
    let platform = Arc::new(TestPlatform::new(1_000, seed));
    let shared = Box::new(Arc::clone(&platform));
    let db = Database::open(Location::Memory, "t", &[schema()], shared).unwrap();
    Device { db, platform }
}

fn text(value: &str) -> Value {
    Value::from(value)
}

fn insert(db: &mut Database, id: &str) {
    db.insert("items", &BTreeMap::from([("id".to_owned(), text(id))]))
        .unwrap();
}

fn update(db: &mut Database, id: &str, field: &str, value: &str) {
    let changes = BTreeMap::from([(field.to_owned(), text(value))]);
    db.update("items", id, &changes).unwrap();
}

/// `to` takes in all `from` holds.
fn send(from: &Database, to: &mut Database) {
    let entries = from.entries_since(&BTreeMap::new()).unwrap();
    to.apply(&entries).unwrap();
}

/// Everything the records show, the open conflicts' values too.
fn shown(db: &mut Database) -> String {
    let mut out = Vec::new();
    let options = crate::ExportOptions::default().with_conflicts(true);
    db.export_with(&options, &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    text.lines().skip(1).collect::<Vec<_>>().join("\n")
}

fn start_over(db: &mut Database, leave_out: &[DeviceId]) -> StartOverWork {
    let leave_out: Vec<_> = leave_out.iter().map(|id| (*id, 0)).collect();
    let leave_out = leave_out.as_slice();
    let preview = db.start_over_preview(leave_out).unwrap();
    let ids = db.ids_to_start_over(&preview).unwrap();
    let mut told = Vec::new();
    let work = db
        .start_over(
            leave_out,
            &ids,
            &[SyncChange::Meta(SyncMeta::SyncId, Some(&[7; 16]))],
            |work| {
                assert_eq!(*work, preview, "the person was told what happens");
                Ok(())
            },
            &mut |done, total| told.push((done, total)),
        )
        .unwrap();
    assert_eq!(work, preview);
    let (done, total) = *told.last().unwrap();
    assert_eq!(done, total);
    db.check_derived_tables().unwrap();
    work
}

/// How many transactions of each device came back, and how many stay out.
fn back(work: &StartOverWork) -> BTreeMap<DeviceId, (u64, u64)> {
    let count = |w: &SetAsideWork| (w.transactions - w.stays_out, w.stays_out);
    work.set_aside
        .iter()
        .map(|(id, w)| (*id, count(w)))
        .collect()
}

/// Three devices that wrote at the same time, and a conflict between them.
fn three() -> (Device, Device, Device) {
    let (mut a, mut b, mut c) = (device(1), device(2), device(3));
    insert(&mut a.db, "r1");
    update(&mut a.db, "r1", "text", "base");
    send(&a.db, &mut b.db);
    send(&a.db, &mut c.db);
    // The same clock reading on each: the device ids decide.
    for (device, value) in [(&mut a, "of a"), (&mut b, "of b"), (&mut c, "of c")] {
        update(&mut device.db, "r1", "text", value);
        update(&mut device.db, "r1", "name", value);
        device
            .db
            .add("items", "r1", "stock", &Value::from(1))
            .unwrap();
    }
    send(&b.db, &mut a.db);
    send(&c.db, &mut a.db);
    let draft = BTreeMap::from([("id".to_owned(), text("mine"))]);
    a.db.insert("drafts", &draft).unwrap();
    (a, b, c)
}

#[test]
fn the_records_stay_as_they_are_under_ids_never_used_before() {
    let (mut a, ..) = three();
    let before = shown(&mut a.db);
    assert!(before.contains("of b"), "a conflict is open: {before}");
    let old: BTreeSet<DeviceId> = a.db.version_vector().unwrap().into_keys().collect();
    let held: Vec<u64> = a.db.version_vector().unwrap().into_values().collect();

    let work = start_over(&mut a.db, &[]);
    assert_eq!(work.set_aside, BTreeMap::new());
    assert_eq!(work.writers, old.iter().copied().collect::<Vec<_>>());
    assert_eq!(shown(&mut a.db), before);
    let vector = a.db.version_vector().unwrap();
    assert!(vector.keys().all(|id| !old.contains(id)));
    assert_eq!(vector.values().copied().collect::<Vec<_>>(), held);
    let new: Vec<DeviceId> = vector.keys().copied().collect();
    assert_eq!(a.db.own_device_ids().unwrap(), new);
    assert!(new.contains(&a.db.device_id()));
    for (id, n) in &vector {
        assert_eq!(a.platform.load_write_number(id).unwrap(), Some(*n));
        // Batches are claimed from 1 under each.
        assert!(a.db.claim_batch(*id, 1, &[]).unwrap());
    }

    // It writes on, and another device takes all of it in, with the same records.
    update(&mut a.db, "r1", "name", "later");
    let entries: Vec<Entry> = a.db.entries_since(&BTreeMap::new()).unwrap();
    let mut other = device(9);
    let report = other.db.apply(&entries).unwrap();
    assert_eq!((report.held_back, report.refused.len()), (0, 0));
    a.db.delete("drafts", "mine").unwrap();
    assert_eq!(shown(&mut other.db), shown(&mut a.db));
}

#[test]
fn what_a_thief_cut_off_comes_back_with_what_depends_on_it() {
    let (mut a, b, c) = three();
    let before = shown(&mut a.db);
    let (b, c) = (b.db.device_id(), c.db.device_id());
    a.db.cutoff(b, Some(0)).unwrap();
    a.db.cutoff(c, Some(0)).unwrap();
    assert_ne!(shown(&mut a.db), before);
    let work = start_over(&mut a.db, &[]);
    assert_eq!(back(&work), BTreeMap::from([(b, (3, 0)), (c, (3, 0))]));
    assert_eq!(
        (work.set_aside[&b].records, work.set_aside[&b].deleted),
        (1, 0)
    );
    assert!(work.set_aside[&b].first >= 1_000 && work.set_aside[&b].last < 2_000);
    assert_eq!(shown(&mut a.db), before);
    assert_eq!(a.db.excluded_ids().unwrap(), BTreeSet::new());
}

#[test]
fn the_device_whose_own_writes_were_cut_off_gets_them_back() {
    let (mut a, ..) = three();
    let (before, own) = (shown(&mut a.db), a.db.device_id());
    // Everything depends on what this device wrote first.
    a.db.cutoff(own, Some(0)).unwrap();
    assert_eq!(shown(&mut a.db).lines().count(), 1, "only the draft");
    let work = start_over(&mut a.db, &[]);
    assert_eq!(back(&work).values().map(|(back, _)| back).sum::<u64>(), 11);
    assert_eq!(shown(&mut a.db), before);
}

#[test]
fn what_the_person_leaves_out_stays_out_whatever_the_new_database_decides() {
    let (mut a, mut thief, mut c) = three();
    let (gone, honest) = (thief.db.device_id(), c.db.device_id());
    a.db.cutoff(gone, Some(1)).unwrap();
    a.db.cutoff(honest, Some(0)).unwrap();
    // After its removal, the thief deletes a record, and a device that did not know builds on it.
    thief.db.delete("items", "r1").unwrap();
    send(&thief.db, &mut c.db);
    insert(&mut c.db, "built on it");
    for from in [&thief.db, &c.db] {
        let late = from.entries_since(&a.db.version_vector().unwrap()).unwrap();
        a.db.quarantine_received(&late).unwrap();
    }
    let error =
        a.db.start_over_preview(&[(a.db.device_id(), 0)])
            .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue);

    let work = start_over(&mut a.db, &[gone]);
    assert_eq!(
        back(&work),
        BTreeMap::from([(gone, (0, 3)), (honest, (3, 1))])
    );
    assert_eq!(
        (
            work.set_aside[&gone].deleted,
            work.set_aside[&gone].dependent
        ),
        (1, 0)
    );
    assert_eq!(work.set_aside[&honest].dependent, 1);
    assert!(a.db.get("items", "r1").unwrap().is_some());
    let after = shown(&mut a.db);
    // Not in what the others are told waits, but an export still counts it.
    assert_eq!(a.db.quarantine_counts().unwrap().0, 0);
    let mut out = Vec::new();
    assert_eq!(a.db.export(None, &mut out).unwrap().set_aside, 4);

    // A cut-off of the new database comes and goes.
    let new = a.db.own_device_ids().unwrap();
    let another = *new.iter().find(|id| **id != a.db.device_id()).unwrap();
    a.db.cutoff(another, Some(0)).unwrap();
    a.db.cutoff(another, None).unwrap();
    assert_eq!(shown(&mut a.db), after);
    assert!(!a.db.version_vector().unwrap().contains_key(&gone));
    // And it can start over again.
    assert_eq!(start_over(&mut a.db, &[]).set_aside, BTreeMap::new());
    assert_eq!(shown(&mut a.db), after);
}

#[test]
fn a_transaction_that_waits_for_one_never_received_stays_out() {
    let (mut a, mut b, mut c) = (device(1), device(2), device(3));
    insert(&mut c.db, "c1");
    insert(&mut b.db, "b1");
    send(&c.db, &mut b.db);
    insert(&mut b.db, "b2");
    let (b_id, c_id) = (b.db.device_id(), c.db.device_id());
    let entries = b.db.entries_since(&BTreeMap::from([(c_id, 1)])).unwrap();
    a.db.cutoff(b_id, Some(0)).unwrap();
    a.db.quarantine_received(&entries).unwrap();
    let work = start_over(&mut a.db, &[]);
    assert_eq!(back(&work), BTreeMap::from([(b_id, (1, 1))]));
    assert!(a.db.get("items", "b1").unwrap().is_some());
    assert!(a.db.get("items", "b2").unwrap().is_none());
}

#[test]
fn a_failure_part_way_changes_nothing() {
    let (mut a, b, _) = three();
    a.db.cutoff(b.db.device_id(), Some(0)).unwrap();
    let sync_id = SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16]));
    a.db.write_sync(&[sync_id]).unwrap();
    let state = |db: &mut Database| {
        let entries = db.entries_since(&BTreeMap::new()).unwrap();
        (shown(db), entries, db.read_sync().unwrap(), db.device_id())
    };
    let before = state(&mut a.db);
    let work = a.db.start_over_preview(&[]).unwrap();
    let ids = a.db.ids_to_start_over(&work).unwrap();
    // An id left out of the list, one given twice, one known, a row that cannot be stored, and
    // a person who does not agree.
    let twice: Vec<_> = ids.iter().map(|(old, _)| (*old, ids[0].1)).collect();
    let known: Vec<_> = ids.iter().map(|(old, _)| (*old, *old)).collect();
    let bad_row = SyncChange::Entry {
        hash: [0; 32],
        number: u64::MAX,
        kind: 1,
        signer: [0; 32],
        entry: &[],
    };
    for (ids, changes, agrees) in [
        (&ids[1..], &[][..], true),
        (&twice, &[], true),
        (&known, &[], true),
        (&ids, &[bad_row], true),
        (&ids, &[], false),
    ] {
        let agree = |_: &StartOverWork| {
            if agrees {
                Ok(())
            } else {
                err(ErrorKind::InvalidValue, "no")
            }
        };
        a.db.start_over(&[], ids, changes, agree, &mut |_, _| ())
            .unwrap_err();
        assert_eq!(state(&mut a.db), before);
        a.db.check_derived_tables().unwrap();
    }
    insert(&mut a.db, "goes on");
    start_over(&mut a.db, &[]);
}

#[test]
fn a_database_opened_with_normal_durability_does_not_start_over() {
    let platform = Box::new(TestPlatform::new(1, 1));
    let options = OpenOptions {
        durability: Durability::Normal,
        ..OpenOptions::default()
    };
    let mut db =
        Database::open_with(Location::Memory, "t", &[schema()], platform, options).unwrap();
    let error = db
        .start_over(&[], &[], &[], |_| Ok(()), &mut |_, _| ())
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue);
}
