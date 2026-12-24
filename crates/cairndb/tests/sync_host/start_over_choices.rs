//! Whose set-aside work comes back when a device starts over: what a thief signs with keys it has,
//! also with a copy of this device's files, or shows through a dishonest relay, leaves out nothing
//! honest, and what the person removed on this device stays out (`spec/sync.md` 7.11).

use super::after_theft::{assert_goes_on, remove_naming_nothing, try_naming};
use super::recovery::sync_id;
use super::start_over::{preview, shown, start_over, try_start_over};
use super::*;
use cairndb::sync::{RemovedBy, SetAsideDevice, StartOverOptions, StartOverReport};
use cairndb_sync::device_list::{Body as EntryBody, LastBatch};

/// A and B share a database, and each wrote on what the other wrote.
fn both_wrote(world: &mut World) -> (usize, usize) {
    let (a, b) = (world.add('A'), world.add('B'));
    world.write(a, KEYS.len());
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.settle();
    for _ in 0..3 {
        world.write(b, 2);
        world.settle();
        world.write(a, 2);
        world.settle();
    }
    assert_same_records(world, &[a, b]);
    (a, b)
}

/// What the report says of the device with the keys `print`.
fn of(report: &StartOverReport, print: Fingerprint) -> &SetAsideDevice {
    let mut devices = report.set_aside.iter();
    devices.find(|d| d.fingerprint == Some(print)).unwrap()
}

/// The person on `at` removes the device with the keys `print`, and does not wait for what it did
/// last.
fn remove(world: &mut World, at: usize, print: Fingerprint) {
    let now = world.now;
    host!(world, at, |h, db| h.remove_devices(db, &[print], true, now)).unwrap();
}

/// The thief at `thief` deletes every record, and all but `a`, which is offline, get to know.
/// Then the person removes on `a` the device with the thief's keys.
fn thief_deletes_and_is_removed(world: &mut World, a: usize, thief: usize) {
    world.lose_network(a);
    for key in KEYS {
        world.devices[thief].db().delete("items", key).unwrap();
    }
    let now = world.now;
    host!(world, thief, |h, db| h.local_writes(db, now)).unwrap();
    world.pass(20);
    let print = fingerprint(world, thief);
    remove(world, a, print);
    world.regain_network(a);
    world.pass(400);
}

/// The file of `at` is put back from a backup of just now, so it makes new keys.
fn change_keys(world: &mut World, at: usize) {
    let old = fingerprint(world, at);
    let backup = world.backup(at);
    let now = world.now;
    host!(world, at, |h, db| h.start(db, now)).unwrap();
    world.write(at, 1);
    world.pass(30);
    world.restore(at, &backup);
    let now = world.now;
    host!(world, at, |h, db| h.start(db, now)).unwrap();
    world.write(at, 1);
    world.pass(200);
    assert_ne!(fingerprint(world, at), old);
}

/// Carries only device `at`'s messages, and lets a dishonest relay change what it answers.
fn carry_changed(world: &mut World, at: usize, change: &mut dyn FnMut(&mut Body)) {
    for _ in 0..200 {
        let up = world.devices[at].wire.borrow_mut().up.pop_front();
        if let Some(bytes) = up {
            let now = world.now;
            let out = world.relay.receive(at as u64, &bytes, now, &OsRandom);
            world.deliver(out);
        }
        while let Some(bytes) = world.devices[at].down.pop_front() {
            if bytes.is_empty() {
                continue;
            }
            let mut message = Message::decode(&bytes).unwrap();
            change(&mut message.body);
            let bytes = message.encode();
            let clock = world.clock(at);
            host!(world, at, |h, db| h.received(db, &bytes, clock)).unwrap();
        }
        if world.devices[at].wire.borrow().up.is_empty() {
            return;
        }
    }
}

/// A removes the stolen T, whose work of years is in the records. The thief signs, on the list
/// before that removal, that T leaves and wrote nothing; a dishonest relay gives A that entry.
#[test]
fn a_dishonest_relay_leaves_out_nothing_that_came_before_the_removal() {
    for changes_keys in [false, true] {
        for only_stolen_wrote in [false, true] {
            dishonest(only_stolen_wrote, changes_keys);
        }
    }
}

fn dishonest(only_stolen_wrote: bool, changes_keys: bool) {
    let mut world = World::new(options());
    let (a, thief) = if only_stolen_wrote {
        let (a, b) = (world.add('A'), world.add('T'));
        world.write(a, 1);
        world.create(a);
        world.settle();
        world.pair(a, b, CodeKind::Scanned, false);
        world.settle();
        for _ in 0..4 {
            world.write(b, 1);
            world.settle();
        }
        (a, b)
    } else {
        both_wrote(&mut world)
    };
    let before = world.devices[a].records();
    let id = sync_id(&world, a);
    let keys = world.device_keys(thief);
    let old_identity = PrivateKeys::from_seeds(&world.identity)
        .public_keys()
        .fingerprint();
    let mut list = DeviceList::new(id, old_identity);
    for entry in world.relay.store().inner.entries(&id).unwrap() {
        list.receive(&entry.bytes).unwrap();
    }
    let print = fingerprint(&world, thief);
    let ids = &list.state().known_device_ids()[&print];
    let heads: Vec<Hash> = list.state().heads().iter().copied().collect();
    let number = heads
        .iter()
        .map(|h| list.entry(h).unwrap().body().number)
        .max()
        .unwrap()
        + 1;
    let nothing = LastBatch {
        number: 0,
        hash: None,
    };
    let leave = Entry::sign(
        EntryBody {
            sync_id: id,
            number,
            parents: heads,
            signer: print,
            kind: Kind::RemoveDevice {
                device: print,
                cutoffs: ids.iter().map(|id| (*id, nothing)).collect(),
                epoch: None,
            },
        },
        &keys,
        &OsRandom,
    )
    .unwrap();
    let hash = leave.hash();
    let leave = leave.encode();
    let now = world.now;
    host!(world, a, |h, db| h.remove_devices(db, &[print], false, now)).unwrap();
    world.pass(400);
    assert!(world.devices[a].status().unwrap().change.is_none());
    assert_eq!(world.devices[a].records(), before);
    world.lose(thief);
    let choice = StartOverOptions::default();
    assert_eq!(preview(&mut world, a, &choice).set_aside, []);
    if changes_keys {
        change_keys(&mut world, a);
    }
    let before = shown(&world, a);
    let now = world.now;
    host!(world, a, |h, db| h.sync_now(db, now)).unwrap();
    carry_changed(&mut world, a, &mut |body| match body {
        Body::Heads { databases } => databases[0].entry_heads.push(hash),
        Body::Entries { entries, .. } => entries.push(leave.clone()),
        _ => {}
    });
    assert_ne!(shown(&world, a), before, "the thief's entry counts");
    let report = start_over(&mut world, a, &choice);
    let device = of(&report, print);
    let by = [RemovedBy::ThisDevice, RemovedBy::Device(print)];
    assert_eq!(device.removed_by, by.into());
    assert!(device.left_out);
    assert_eq!(device.stays_out, 0);
    assert_eq!(
        shown(&world, a),
        before,
        "{only_stolen_wrote} {changes_keys}"
    );
}

/// A thief copied A's machine. A found out and made new keys, and the person removed the old ones,
/// which the thief goes on with: it deleted everything meanwhile.
#[test]
fn a_thief_with_the_earlier_keys_of_this_device_stays_out() {
    let mut world = World::new(options());
    let (a, _) = both_wrote(&mut world);
    let (thief, old) = copied(&mut world, a);
    let before = shown(&world, a);
    thief_deletes_and_is_removed(&mut world, a, thief);
    assert_eq!(shown(&world, a), before);
    // It looks the same as work of A's own from before a backup was put back.
    refuse_default(&mut world, a, old);
    let named = StartOverOptions::default().with_leave_out(vec![old]);
    let report = start_over(&mut world, a, &named);
    let device = of(&report, old);
    assert!(!device.this_device && device.earlier_keys_of_this_device);
    assert_eq!(device.removed_by, [RemovedBy::ThisDevice].into());
    assert!(device.left_out && device.stays_out > 0);
    assert_eq!(shown(&world, a), before, "the thief's deletes stay out");
    world.settle();
    assert_goes_on(&mut world, a);
}

/// A thief copies the machine of `a`, and `a` finds out and makes new keys. Gives the thief and the
/// old keys, which it goes on with.
fn copied(world: &mut World, a: usize) -> (usize, Fingerprint) {
    let old = fingerprint(world, a);
    let thief = world.copy_machine(a, 'T');
    for at in [thief, a] {
        let now = world.now;
        host!(world, at, |h, db| h.start(db, now)).unwrap();
        world.write(at, 1);
        world.pass(if at == a { 100 } else { 5 });
    }
    assert_ne!(fingerprint(world, a), old);
    assert_eq!(fingerprint(world, thief), old);
    world.restart(a);
    world.pass(100);
    (thief, old)
}

/// A thief copied A's machine, and with A's keys removes B, naming no batch of its. The person did
/// not do that, so B's work comes back, before A has new keys and after.
#[test]
fn a_removal_by_a_copy_of_this_device_leaves_out_nothing_by_default() {
    for changes_keys in [false, true] {
        let mut world = World::new(options());
        let (a, b) = both_wrote(&mut world);
        let before = shown(&world, a);
        let honest = fingerprint(&world, b);
        let thief = world.copy_machine(a, 'T');
        for at in [a, thief] {
            let now = world.now;
            host!(world, at, |h, db| h.start(db, now)).unwrap();
        }
        world.pass(5);
        remove_naming_nothing(&mut world, thief, b);
        world.pass(5);
        assert_ne!(shown(&world, a), before);
        if changes_keys {
            change_keys(&mut world, a);
        }
        let report = preview(&mut world, a, &StartOverOptions::default());
        let device = of(&report, honest);
        assert_eq!(device.removed_by, [RemovedBy::KeysOfThisDevice].into());
        assert!(!device.left_out && !device.this_device);
        assert!(!device.earlier_keys_of_this_device);
        assert_eq!((device.stays_out, device.deleted), (0, 0));
        // The person can still say that it was them.
        let named = StartOverOptions::default().with_leave_out(vec![honest]);
        assert!(of(&preview(&mut world, a, &named), honest).stays_out > 0);
        start_over(&mut world, a, &StartOverOptions::default());
        if !changes_keys {
            assert_eq!(shown(&world, a), before);
        }
        assert_eq!(records(&world, a), records(&world, b));
    }
}

/// How many of the records `at` shows.
fn records(world: &World, at: usize) -> usize {
    world.devices[at].records().iter().flatten().count()
}

/// The default would leave out work with the earlier keys `old` that the device may have written
/// itself: the preview says so, and only a choice of the person does.
fn refuse_default(world: &mut World, at: usize, old: Fingerprint) {
    let choice = StartOverOptions::default();
    let report = preview(world, at, &choice);
    let device = of(&report, old);
    assert!(device.left_out && device.maybe_own > 0);
    let error = try_start_over(world, at, &choice, report.token).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue);
    assert!(error.message().contains("ask the person"), "{error}");
}

/// Someone removed this device's earlier keys, naming no batch. Leaving those keys out leaves out
/// what the thief wrote with them, and nothing this device sealed, as far as its file knows.
#[test]
fn what_this_device_sealed_with_earlier_keys_comes_back() {
    let mut world = World::new(options());
    let (a, b) = both_wrote(&mut world);
    let (thief, old) = copied(&mut world, a);
    let before = shown(&world, a);
    world.lose_network(a);
    for key in KEYS {
        world.devices[thief].db().delete("items", key).unwrap();
    }
    let now = world.now;
    host!(world, thief, |h, db| h.local_writes(db, now)).unwrap();
    world.pass(20);
    remove_naming_nothing(&mut world, b, thief);
    world.regain_network(a);
    world.pass(100);
    assert_ne!(shown(&world, a), before);
    let choice = StartOverOptions::default().with_leave_out(vec![old]);
    let report = start_over(&mut world, a, &choice);
    let device = of(&report, old);
    assert!(device.earlier_keys_of_this_device && device.left_out);
    assert!(device.stays_out > 0 && device.stays_out < device.transactions);
    // One record showed what the thief wrote last, before it was found out.
    let mut of_thief = 0;
    for (before, after) in before.iter().zip(shown(&world, a)) {
        if before.contains("(\"T") {
            of_thief += 1;
            assert!(after.contains("(\"A"), "{after}");
        } else {
            assert_eq!(*before, after);
        }
    }
    assert_eq!(of_thief, 1);
}

/// A removed the thief, who had deleted everything. Later A's file is put back from a backup made
/// after that, so A makes new keys.
#[test]
fn what_this_device_removed_before_it_changed_keys_stays_out() {
    let mut world = World::new(options());
    let (a, thief) = both_wrote(&mut world);
    let print = fingerprint(&world, thief);
    thief_deletes_and_is_removed(&mut world, a, thief);
    change_keys(&mut world, a);
    let before = shown(&world, a);
    let report = start_over(&mut world, a, &StartOverOptions::default());
    let device = of(&report, print);
    assert_eq!(device.removed_by, [RemovedBy::ThisDevice].into());
    assert!(device.left_out && device.deleted > 0);
    assert_eq!(shown(&world, a), before, "the thief's deletes stay out");
}

/// The person removed a thief here, reset with the words later, and then lost the words.
#[test]
fn a_thief_dropped_with_the_words_stays_out() {
    let mut world = World::new(options());
    let (a, thief) = both_wrote(&mut world);
    let print = fingerprint(&world, thief);
    thief_deletes_and_is_removed(&mut world, a, thief);
    let identity = PrivateKeys::from_seeds(&world.identity);
    let now = world.now;
    host!(world, a, |h, db| h.reset(db, identity, &[], false, now)).unwrap();
    world.pass(400);
    let before = shown(&world, a);
    let report = start_over(&mut world, a, &StartOverOptions::default());
    let by = [RemovedBy::ThisDevice, RemovedBy::RecoveryWords];
    assert_eq!(of(&report, print).removed_by, by.into());
    assert_eq!(shown(&world, a), before);
}

/// The thief deleted the records and then removed this device. The deletes are in the records, so
/// leaving the thief out would do nothing, and the person must not think that it does.
#[test]
fn a_thief_that_nobody_removed_cannot_be_left_out() {
    let mut world = World::new(options());
    let (a, thief) = both_wrote(&mut world);
    let print = fingerprint(&world, thief);
    for key in KEYS {
        world.devices[thief].db().delete("items", key).unwrap();
    }
    let now = world.now;
    host!(world, thief, |h, db| h.local_writes(db, now)).unwrap();
    world.settle();
    remove_naming_nothing(&mut world, thief, a);
    world.pass(60);
    assert_eq!(world.devices[a].status().unwrap().state, State::Stopped);
    let options = StartOverOptions::default().with_leave_out(vec![print]);
    let error = host!(world, a, |h, db| h.start_over_preview(db, &options)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue);
    assert!(
        error.message().contains("nothing would be left out"),
        "{error}"
    );
}

/// The keys of a device that changed keys once are all forgotten.
#[test]
fn earlier_keys_are_forgotten() {
    let mut world = World::new(options());
    let (a, _) = both_wrote(&mut world);
    change_keys(&mut world, a);
    assert!(world.devices[a].keys.0.lock().unwrap().len() > 3);
    start_over(&mut world, a, &StartOverOptions::default());
    world.settle();
    assert_eq!(world.devices[a].keys.0.lock().unwrap().len(), 3);
}

/// The relay says it has more batches than can be.
#[test]
fn a_dishonest_relay_can_name_any_number_of_unread_batches() {
    let mut world = World::new(options());
    let (a, _) = both_wrote(&mut world);
    let now = world.now;
    host!(world, a, |h, db| h.sync_now(db, now)).unwrap();
    carry_changed(&mut world, a, &mut |body| {
        if let Body::Heads { databases } = body {
            for head in databases[0].batch_heads.values_mut() {
                *head = u64::MAX;
            }
        }
    });
    let report = preview(&mut world, a, &StartOverOptions::default());
    assert!(report.unread_batches.unwrap() > 1 << 62);
    assert!(world.devices[a].status().unwrap().pending_down > 1 << 62);
}

/// The person clicks on an old preview again and again.
#[test]
fn refused_calls_leave_nothing_behind() {
    let mut world = World::new(options());
    let (a, _) = both_wrote(&mut world);
    let choice = StartOverOptions::default();
    for n in 0..70 {
        let error = try_start_over(&mut world, a, &choice, [n; 32]).unwrap_err();
        assert!(error.message().contains("preview"), "{n}: {error}");
    }
    assert_eq!(world.devices[a].keys.0.lock().unwrap().len(), 3);
    start_over(&mut world, a, &choice);
    world.settle();
    assert_goes_on(&mut world, a);
}

/// The app's second version, with a field of its own.
fn second_version(field: &str) -> Vec<Schema> {
    let second = Schema::from_json(&json!({
        "version": 2,
        "collections": { "items": {
            "primaryKey": "id",
            "attachments": true,
            "fields": {
                "id": { "type": "string" },
                "name": { "type": "string" },
                "stock": { "type": "counter" },
                field: { "type": "string" }
            }
        } }
    }))
    .unwrap();
    vec![schema(), second]
}

/// B's app had another second version, so what it wrote then stays set aside for good. It does not
/// come back, the preview says so, and the new database syncs.
#[test]
fn work_under_another_schema_stays_out_and_sync_goes_on() {
    let mut world = World::new(options());
    let (a, b) = both_wrote(&mut world);
    world.devices[b].schemas = second_version("colour");
    world.restart(b);
    let record = BTreeMap::from([
        ("id".to_owned(), Value::from("other")),
        ("colour".to_owned(), Value::from("red")),
    ]);
    world.devices[b].db().insert("items", &record).unwrap();
    let now = world.now;
    host!(world, b, |h, db| h.local_writes(db, now)).unwrap();
    world.settle();
    world.devices[a].schemas = second_version("size");
    world.restart(a);
    world.settle();
    let set_aside = world.devices[a].db().quarantine_counts().unwrap().0;
    assert_eq!(set_aside, 1);
    let before = shown(&world, a);

    for _ in 0..2 {
        let report = start_over(&mut world, a, &StartOverOptions::default());
        assert_eq!(report.set_aside.len(), 1);
        let device = &report.set_aside[0];
        assert_eq!((device.transactions, device.stays_out), (1, 1));
        assert!(!device.left_out);
        assert_eq!(shown(&world, a), before);
        world.settle();
    }
    let c = world.add('C');
    world.devices[c].schemas = second_version("size");
    world.pair(a, c, CodeKind::Scanned, false);
    world.write(a, 1);
    world.write(c, 1);
    world.settle();
    assert_same_records(&world, &[a, c]);
    let status = world.devices[a].status().unwrap();
    assert_eq!((status.state, status.pending_up), (State::UpToDate, 0));
    assert_no_fork(&world, &[a, c]);
}

fn insert(world: &mut World, at: usize, id: &str) {
    let record = BTreeMap::from([
        ("id".to_owned(), Value::from(id)),
        ("name".to_owned(), Value::from("honest")),
    ]);
    world.devices[at].db().insert("items", &record).unwrap();
    let now = world.now;
    host!(world, at, |h, db| h.local_writes(db, now)).unwrap();
}

fn has(world: &World, at: usize, id: &str) -> bool {
    let db = world.devices[at].db.as_ref().unwrap();
    db.get("items", id).unwrap().is_some()
}

/// How the earlier keys of A are removed after its file was put back from a backup.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Removal {
    /// By A, before it got back what it wrote after the backup.
    AtOnce,
    /// By A, once it has all that the earlier keys wrote.
    Waits,
    /// By B, naming no batch.
    ByAnother,
}

/// No thief at all. A's file was put back from a backup, so A made new keys, and what it wrote
/// between the backup and that came back from the relay. It is not lost unless the person says so.
#[test]
fn own_work_from_before_a_backup_was_put_back_is_never_dropped_silently() {
    for removal in [Removal::AtOnce, Removal::Waits, Removal::ByAnother] {
        for leave_out in [false, true] {
            put_back_from_a_backup(removal, leave_out);
        }
    }
}

fn put_back_from_a_backup(removal: Removal, leave_out: bool) {
    let mut world = World::new(options());
    let (a, b) = both_wrote(&mut world);
    let old = fingerprint(&world, a);
    let backup = world.backup(a);
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    insert(&mut world, a, "after-backup");
    world.settle();
    world.restore(a, &backup);
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.write(a, 1);
    let mut asked = false;
    for _ in 0..400 {
        if !asked && fingerprint(&world, a) != old {
            asked = if removal == Removal::ByAnother {
                let nothing = |_: &DeviceId| LastBatch {
                    number: 0,
                    hash: None,
                };
                has(&world, a, "after-backup") && try_naming(&mut world, b, old, nothing)
            } else {
                let anyway = removal == Removal::AtOnce;
                let now = world.now;
                host!(world, a, |h, db| h.remove_devices(db, &[old], anyway, now)).is_ok()
            };
        }
        world.pass(1);
    }
    assert!(asked);
    let choice = StartOverOptions::default();
    // One that waited names the last batch, so nothing is set aside.
    assert_eq!(has(&world, a, "after-backup"), removal == Removal::Waits);
    let mut choice = match removal {
        Removal::AtOnce => {
            refuse_default(&mut world, a, old);
            choice.with_leave_out(Vec::new())
        }
        // By default all of it comes back.
        Removal::Waits | Removal::ByAnother => choice,
    };
    if leave_out {
        choice = StartOverOptions::default().with_leave_out(vec![old]);
    }
    let report = start_over(&mut world, a, &choice);
    if removal == Removal::Waits {
        assert_eq!(report.set_aside, []);
    } else {
        assert_eq!(of(&report, old).maybe_own, u64::from(leave_out));
    }
    let comes_back = !leave_out || removal == Removal::Waits;
    assert_eq!(
        has(&world, a, "after-backup"),
        comes_back,
        "{removal:?} {leave_out}"
    );
}

/// A saw what a copy of it wrote with the earlier keys, and then wrote a record with its new ones.
/// If the person leaves the earlier keys out, that record stays out too, and the preview counts it.
#[test]
fn own_work_that_saw_what_is_left_out_stays_out_and_is_counted() {
    let mut world = World::new(options());
    let (a, b) = both_wrote(&mut world);
    let (thief, old) = copied(&mut world, a);
    insert(&mut world, a, "own-new");
    let new = fingerprint(&world, a);
    world.settle();
    remove_naming_nothing(&mut world, b, thief);
    world.pass(100);
    let everything = preview(&mut world, a, &StartOverOptions::default());
    assert!(everything.set_aside.iter().all(|d| d.stays_out == 0));
    let choice = StartOverOptions::default().with_leave_out(vec![old]);
    let report = start_over(&mut world, a, &choice);
    // A made keys again when its own work was set aside.
    let own = of(&report, new);
    assert!(own.earlier_keys_of_this_device && !own.left_out && own.stays_out > 0);
    assert_eq!((own.dependent, own.maybe_own), (own.stays_out, 0));
    assert!(!has(&world, a, "own-new"));
}

/// A removal is known as this device's own when the app restarts at any point of it, also when the
/// device is offline at first.
#[test]
fn a_removal_with_restarts_is_known_as_own() {
    for restart_after in 0..12 {
        for lost in [false, true] {
            let mut world = World::new(options());
            let (a, b) = both_wrote(&mut world);
            let gone = fingerprint(&world, b);
            world.lose_network(b);
            insert(&mut world, b, "late");
            if lost {
                world.lose_network(a);
            }
            let now = world.now;
            host!(world, a, |h, db| h.remove_devices(db, &[gone], true, now)).unwrap();
            for turn in 0..12 {
                if turn == restart_after {
                    world.restart(a);
                }
                world.turn();
                if lost && turn == 6 {
                    world.regain_network(a);
                }
            }
            world.pass(60);
            world.restart(a);
            world.regain_network(b);
            world.pass(200);
            // The late write comes to A only if the relay takes it; what matters is who removed.
            let kept = world.devices[a].db().read_sync().unwrap();
            let state =
                cairndb_sync::protocol::SyncState::decode(kept.meta(SyncMeta::State).unwrap())
                    .unwrap();
            let removals: Vec<Hash> = kept
                .entries
                .iter()
                .filter_map(|e| Entry::decode(e).ok())
                .filter(|e| matches!(e.body().kind, Kind::RemoveDevice { .. }))
                .map(|e| e.hash())
                .collect();
            assert!(!removals.is_empty(), "{restart_after} {lost}");
            for removal in &removals {
                assert!(
                    state.own_removals.contains(removal),
                    "{restart_after} {lost}"
                );
            }
        }
    }
}

/// What this device writes itself, and restarts, do not change what the person agreed to.
#[test]
fn the_token_holds_over_own_writes_and_restarts() {
    let mut world = World::new(options());
    let (a, b) = both_wrote(&mut world);
    let gone = fingerprint(&world, b);
    world.lose_network(a);
    insert(&mut world, b, "late");
    world.pass(5);
    let now = world.now;
    host!(world, a, |h, db| h.remove_devices(db, &[gone], true, now)).unwrap();
    world.regain_network(a);
    world.pass(100);
    let choice = StartOverOptions::default();
    let first = preview(&mut world, a, &choice);
    assert!(
        first
            .set_aside
            .iter()
            .any(|d| d.left_out && d.removed_by == [RemovedBy::ThisDevice].into())
    );
    for _ in 0..3 {
        world.write(a, 2);
        world.pass(30);
        world.restart(a);
        world.pass(30);
        assert_eq!(preview(&mut world, a, &choice).token, first.token);
    }
    let before = shown(&world, a);
    world.identity = Seeds::generate(&OsRandom).unwrap();
    try_start_over(&mut world, a, &choice, first.token).unwrap();
    assert_eq!(shown(&world, a), before);
}
