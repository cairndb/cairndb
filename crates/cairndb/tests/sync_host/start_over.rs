//! Starting over: one device's records become the first of a new database, whatever a thief did
//! to the old one (`spec/sync.md` 7.11).

use super::after_theft::{assert_goes_on, remove_naming_nothing};
use super::crash::{Crash, watch_commits};
use super::own_batch_cutoff::upload_junk;
use super::random_downloads::Random;
use super::recovery::sync_id;
use super::snapshot_waits::assert_up_to_date;
use super::*;
use cairndb::sync::{RemovedBy, StartOver, StartOverOptions, StartOverReport};

/// Everything the records of `at` show, the versions of the open conflicts too, without the
/// device ids.
pub(crate) fn shown(world: &World, at: usize) -> Vec<String> {
    let db = world.devices[at].db.as_ref().unwrap();
    KEYS.iter()
        .map(|key| {
            let conflicts = db.conflicts("items", key).unwrap();
            let mut versions: Vec<String> = conflicts
                .iter()
                .flat_map(|conflicts| &conflicts.fields)
                .flat_map(|(field, conflict)| {
                    let versions = conflict.versions.iter();
                    versions.map(move |version| format!("{field} {:?}", version.value))
                })
                .collect();
            versions.sort();
            let record = db.get("items", key).unwrap().map(|record| record.values);
            format!("{key} {record:?} {versions:?}")
        })
        .collect()
}

/// How many versions of the name of `key` conflict on `at`.
fn versions(world: &World, at: usize, key: &str) -> usize {
    let db = world.devices[at].db.as_ref().unwrap();
    let conflicts = db.conflicts("items", key).unwrap();
    conflicts.map_or(0, |c| c.fields.get("name").map_or(0, |c| c.versions.len()))
}

pub(crate) fn preview(world: &mut World, at: usize, options: &StartOverOptions) -> StartOverReport {
    host!(world, at, |h, db| h.start_over_preview(db, options)).unwrap()
}

pub(crate) fn try_start_over(
    world: &mut World,
    at: usize,
    options: &StartOverOptions,
    token: [u8; 32],
) -> cairndb::Result<StartOverReport> {
    let now = world.clock(at);
    let identity = PrivateKeys::from_seeds(&world.identity);
    let new = StartOver {
        token,
        options,
        origin: ORIGIN,
        identity: &identity,
        admission: None,
    };
    host!(world, at, |h, db| h.start_over(
        db,
        &new,
        &mut |_, _| (),
        now
    ))
}

/// The person on device `at` agrees to the preview, and gets new words.
pub(crate) fn start_over(
    world: &mut World,
    at: usize,
    options: &StartOverOptions,
) -> StartOverReport {
    let shown = preview(world, at, options);
    world.identity = Seeds::generate(&OsRandom).unwrap();
    let report = try_start_over(world, at, options, shown.token).unwrap();
    assert_eq!(report, shown);
    report
}

/// A and B share a database, and an open conflict.
pub(crate) fn two_with_a_conflict(world: &mut World) -> (usize, usize) {
    let (a, b) = (world.add('A'), world.add('B'));
    world.write(a, KEYS.len());
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.settle();
    world.lose_network(b);
    world.write(a, KEYS.len());
    world.write(b, KEYS.len());
    world.regain_network(b);
    world.settle();
    assert_same_records(world, &[a, b]);
    assert_eq!(versions(world, a, KEYS[0]), 2);
    (a, b)
}

#[test]
fn every_record_and_open_conflict_goes_on_in_a_database_of_its_own() {
    let mut world = World::new(options());
    let (a, b) = two_with_a_conflict(&mut world);
    let (before, old) = (shown(&world, a), sync_id(&world, a));
    let old_ids = world.devices[a].db().version_vector().unwrap();
    let old_key = fingerprint(&world, a);

    let report = start_over(&mut world, a, &StartOverOptions::default());
    assert_eq!(
        (report.set_aside.len(), report.unread_batches),
        (0, Some(0))
    );
    assert_ne!(sync_id(&world, a), old);
    assert_ne!(fingerprint(&world, a), old_key);
    world.settle();
    let status = world.devices[a].status().unwrap();
    assert_eq!(
        (status.state, status.pending_up),
        (State::UpToDate, 0),
        "{status:?}"
    );
    assert_eq!(status.devices.len(), 1);
    assert_eq!(shown(&world, a), before);

    // Only the new keys are left in its key store.
    let kept = world.devices[a].keys.0.lock().unwrap().len();
    assert_eq!(kept, 3);

    // Another device gets the same, the conflict open; the old one goes on in the old database.
    let c = world.add('C');
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    assert_eq!(shown(&world, c), before);
    assert_same_log(&world, &[a, c]);
    let ids = world.devices[c].db().version_vector().unwrap();
    assert!(ids.keys().all(|id| !old_ids.contains_key(id)));
    world.restart(a);
    assert_goes_on(&mut world, a);
    assert_eq!(sync_id(&world, b), old);
    assert_eq!(shown(&world, b), before);
}

/// The thief removes every honest device, naming no batch of theirs.
#[test]
fn a_thief_who_removed_everyone_keeps_nothing_from_the_person() {
    for leave_out in [None, Some(Vec::new())] {
        let mut world = World::new(options());
        let (a, b) = two_with_a_conflict(&mut world);
        let thief = world.add('T');
        world.pair(a, thief, CodeKind::Scanned, false);
        world.settle();
        let before = shown(&world, a);
        let prints = [fingerprint(&world, a), fingerprint(&world, b)];
        remove_naming_nothing(&mut world, thief, b);
        world.pass(5);
        assert_ne!(shown(&world, a), before);
        remove_naming_nothing(&mut world, thief, a);
        world.pass(5);
        assert_eq!(world.devices[a].status().unwrap().state, State::Stopped);

        let choice = match leave_out {
            None => StartOverOptions::default(),
            Some(devices) => StartOverOptions::default().with_leave_out(devices),
        };
        let report = start_over(&mut world, a, &choice);
        let thief_print = fingerprint(&world, thief);
        assert_ne!(report.set_aside, []);
        for device in &report.set_aside {
            assert!(prints.contains(&device.fingerprint.unwrap()));
            assert_eq!(device.this_device, device.fingerprint == Some(prints[0]));
            let by = [RemovedBy::Device(thief_print)];
            assert_eq!(device.removed_by, by.into());
            assert_eq!((device.left_out, device.stays_out), (false, 0));
            assert!(device.transactions > 0 && device.records > 0 && device.deleted == 0);
        }
        assert_eq!(shown(&world, a), before);
        let now = world.now;
        host!(world, a, |h, db| h.start(db, now)).unwrap();
        world.settle();
        assert_goes_on(&mut world, a);
        // The thief sees none of it.
        assert_ne!(sync_id(&world, thief), sync_id(&world, a));
        // The thief's keys are none of the new database's, and what it writes comes to nobody.
        let devices = world.devices[a].status().unwrap().devices;
        assert!(devices.iter().all(|d| d.fingerprint != thief_print));
        let mine = shown(&world, a);
        world.write(thief, 1);
        world.settle();
        assert_eq!(shown(&world, a), mine);
        let theirs = shown(&world, thief);
        world.write(a, 1);
        world.settle();
        assert_ne!(shown(&world, a), mine);
        assert_eq!(shown(&world, thief), theirs);
    }
}

/// The person removed the thief, who deleted records before it heard; an honest device that had
/// not heard either built on that.
#[test]
fn the_work_of_a_device_the_person_removed_stays_out_unless_they_want_it() {
    for wanted in [false, true] {
        let mut world = World::new(options());
        let (a, thief) = two_with_a_conflict(&mut world);
        let before = shown(&world, a);
        let print = fingerprint(&world, thief);
        world.lose_network(a);
        let db = world.devices[thief].db();
        for key in KEYS {
            db.delete("items", key).unwrap();
        }
        let now = world.now;
        host!(world, thief, |h, db| h.local_writes(db, now)).unwrap();
        world.settle();
        // The person did not wait for what the thief did last.
        host!(world, a, |h, db| h.remove_devices(db, &[print], true, now)).unwrap();
        world.regain_network(a);
        world.pass(5);
        assert_eq!(shown(&world, a), before);
        let set_aside = world.devices[a].db().quarantine_counts().unwrap().0;

        let choice = StartOverOptions::default();
        let everything = choice.clone().with_leave_out(Vec::new());
        let report = if wanted {
            start_over(&mut world, a, &everything)
        } else {
            // Naming it is the same choice.
            let named = choice.clone().with_leave_out(vec![print]);
            let named = preview(&mut world, a, &named);
            assert_eq!(named, preview(&mut world, a, &choice));
            start_over(&mut world, a, &choice)
        };
        assert!(set_aside > 0, "the thief's deletes came");
        assert_eq!(report.set_aside.len(), 1);
        let device = &report.set_aside[0];
        assert_eq!(device.fingerprint, Some(print));
        assert_eq!(device.removed_by, [RemovedBy::ThisDevice].into());
        assert_eq!(device.deleted, KEYS.len() as u64);
        assert_eq!(device.left_out, !wanted);
        assert_eq!(device.stays_out, if wanted { 0 } else { set_aside });
        let is_empty = world.devices[a].records().iter().all(Option::is_none);
        assert_eq!(is_empty, wanted);
        if !wanted {
            assert_eq!(shown(&world, a), before);
        }
        world.settle();
        assert_goes_on(&mut world, a);
    }
}

#[test]
fn it_starts_over_once_for_what_the_person_was_shown() {
    let mut world = World::new(options());
    let (a, b) = two_with_a_conflict(&mut world);
    let choice = StartOverOptions::default();
    let print = fingerprint(&world, b);
    let refused = |world: &mut World, options: &StartOverOptions, token| {
        let before = (sync_id(world, a), fingerprint(world, a), shown(world, a));
        let error = try_start_over(world, a, options, token).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidValue);
        assert_eq!(
            (sync_id(world, a), fingerprint(world, a), shown(world, a)),
            before
        );
        assert_eq!(world.devices[a].keys.0.lock().unwrap().len(), 3);
    };
    let own = choice.clone().with_leave_out(vec![fingerprint(&world, a)]);
    let unknown = choice.clone().with_leave_out(vec![[9; 32]]);
    // Nobody removed it.
    let current = choice.clone().with_leave_out(vec![print]);
    for bad in [&own, &unknown, &current] {
        let error = host!(world, a, |h, db| h.start_over_preview(db, bad)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidValue);
    }
    let shown_first = preview(&mut world, a, &choice);
    // A removal the person has not seen.
    world.lose_network(b);
    world.write(b, 1);
    let now = world.now;
    host!(world, a, |h, db| h.remove_devices(db, &[print], true, now)).unwrap();
    world.regain_network(b);
    world.pass(5);
    refused(&mut world, &choice, shown_first.token);
    // What this device writes meanwhile changes nothing the person was shown.
    let shown_last = preview(&mut world, a, &choice);
    let everything = choice.clone().with_leave_out(Vec::new());
    refused(&mut world, &everything, shown_last.token);
    world.write(a, 1);
    try_start_over(&mut world, a, &choice, shown_last.token).unwrap();
    // A second click.
    refused(&mut world, &choice, shown_last.token);
    world.settle();
    assert_goes_on(&mut world, a);
}

#[test]
fn a_database_that_still_loads_starts_over_only_anyway() {
    let mut world = World::new(options());
    let a = world.add('A');
    world.create(a);
    world.put_photo(a, "k1", &[1; 1000]);
    // More than the relay sends in one answer.
    let mut random = Random(1);
    for n in 0..8 {
        let name: String = (0..900_000)
            .map(|_| char::from(b'a' + random.below(26) as u8))
            .collect();
        let record = BTreeMap::from([
            ("id".to_owned(), Value::from(format!("big{n}").as_str())),
            ("name".to_owned(), Value::from(name.as_str())),
        ]);
        world.devices[a].db().insert("items", &record).unwrap();
        let now = world.now;
        host!(world, a, |h, db| h.local_writes(db, now)).unwrap();
        world.settle();
    }
    world.lose(a);
    let b = world.add('B');
    world.stop_joining = Some(b);
    let identity = PrivateKeys::from_seeds(&world.identity);
    world.start_recovery(b, identity, None);
    world.pass(5);
    assert_eq!(world.devices[b].status().unwrap().state, State::Joining);
    world.lose_network(b);
    let choice = StartOverOptions::default();
    let error = host!(world, b, |h, db| h.start_over_preview(db, &choice)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue);
    let anyway = choice.with_anyway(true);
    let report = start_over(&mut world, b, &anyway);
    assert_eq!(report.unread_batches, None);
    world.stop_joining = None;
    world.regain_network(b);
    world.settle();
    assert_goes_on(&mut world, b);
}

/// The app ends at each commit of starting over in turn: the person is in the old database or in
/// the new one, whole, and no key of the other is left.
#[test]
fn a_crash_at_any_step_leaves_one_whole_database() {
    watch_commits();
    let (mut before, mut after) = (0, 0);
    for commits in 1..40 {
        let mut world = World::new(options());
        let (a, _) = two_with_a_conflict(&mut world);
        let (shown_before, old) = (shown(&world, a), sync_id(&world, a));
        let choice = StartOverOptions::default();
        let token = preview(&mut world, a, &choice).token;
        world.identity = Seeds::generate(&OsRandom).unwrap();
        world.crash = Some(Crash {
            at: a,
            commits,
            offline: false,
        });
        world.arm(a);
        let result = try_start_over(&mut world, a, &choice, token);
        let crashed = world.crashed(a);
        assert_eq!(shown(&world, a), shown_before, "{commits} commits");
        assert_eq!(world.devices[a].keys.0.lock().unwrap().len(), 3);
        if sync_id(&world, a) == old {
            assert!(result.is_err());
            before += 1;
            world.crash = None;
            start_over(&mut world, a, &choice);
        } else {
            after += 1;
        }
        world.settle();
        assert_goes_on(&mut world, a);
        if !crashed {
            break;
        }
    }
    assert!(before > 0 && after > 1, "{before} before, {after} after");
}

#[test]
fn files_held_here_go_to_the_new_database_and_others_are_counted() {
    let mut world = World::new(options());
    let (a, b) = (world.add('A'), world.add('B'));
    world.create(a);
    world.pair(a, b, CodeKind::Scanned, false);
    let photo = |n: u8| vec![n; 40_000];
    for (at, key, n) in [(a, "k1", 1), (b, "k2", 2), (b, "k3", 3)] {
        world.put_photo(at, key, &photo(n));
        world.settle();
        world.transfer(at);
    }
    world.settle();
    // A read one of B's, and so holds it.
    let _ = world.read_photo(a, "k2");
    world.transfer(a);
    assert_eq!(world.read_photo(a, "k2").unwrap(), photo(2));

    let report = start_over(&mut world, a, &StartOverOptions::default());
    assert_eq!(report.missing_attachments, 1);
    world.settle();
    world.transfer(a);
    let c = world.add('C');
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    for (key, n) in [("k1", 1), ("k2", 2)] {
        let _ = world.read_photo(c, key);
        world.transfer(c);
        assert_eq!(world.read_photo(c, key).unwrap(), photo(n));
    }
    let _ = world.read_photo(c, "k3");
    world.transfer(c);
    assert!(world.read_photo(c, "k3").is_err());
}

/// The file is copied before the new database is sent: both copies go on, no conflict closes,
/// and every write reaches every device once.
#[test]
fn a_copy_made_before_the_first_upload_closes_no_conflict() {
    for first in [0, 1] {
        let mut world = World::new(options());
        let (a, _) = two_with_a_conflict(&mut world);
        let before = shown(&world, a);
        let now = world.now;
        host!(world, a, |h, db| h.stop(db, now)).unwrap();
        start_over(&mut world, a, &StartOverOptions::default());
        let b = world.copy_sharing_record(a, 'B');
        // One writes, and so finds the other.
        let writes = [a, b][first];
        let host = world.devices[writes].host.take();
        let new = BTreeMap::from([("name".to_owned(), Value::from("later"))]);
        world.devices[writes]
            .db()
            .update("items", KEYS[1], &new)
            .unwrap();
        world.devices[writes].host = host;
        for at in [b, a] {
            let now = world.now;
            host!(world, at, |h, db| h.start(db, now)).unwrap();
        }
        world.settle();
        world.pass(30);
        let c = world.add('C');
        world.pair(a, c, CodeKind::Scanned, false);
        world.settle();
        assert_up_to_date(&world, &[a, b, c]);
        assert_same_records(&world, &[a, b, c]);
        assert_eq!(shown(&world, c)[0], before[0], "the conflict is still open");
        world.write(a, 2);
        world.write(b, 2);
        world.settle();
        assert_same_records(&world, &[a, b, c]);
        assert_no_fork(&world, &[a, b, c]);
    }
}

/// As above, but the copy that holds this device's own id is never opened again.
#[test]
fn a_copy_that_is_gone_keeps_back_nothing_of_the_others() {
    let mut world = World::new(options());
    let (a, _) = two_with_a_conflict(&mut world);
    let before = shown(&world, a);
    let now = world.now;
    host!(world, a, |h, db| h.stop(db, now)).unwrap();
    start_over(&mut world, a, &StartOverOptions::default());
    let core = world.devices[a].db().device_id();
    let others: Vec<DeviceId> = {
        let ids = world.devices[a].db().version_vector().unwrap();
        ids.into_keys().filter(|id| *id != core).collect()
    };
    let b = world.copy_sharing_record(a, 'B');
    let host = world.devices[b].host.take();
    let new = BTreeMap::from([("name".to_owned(), Value::from("later"))]);
    world.devices[b]
        .db()
        .update("items", KEYS[1], &new)
        .unwrap();
    world.devices[b].host = host;
    world.lose(b);
    world.write(a, 1);
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.settle();
    world.pass(30);
    assert_eq!(shown(&world, a)[2..], before[2..]);
    assert_eq!(versions(&world, a, KEYS[2]), 2);
    for id in others {
        assert!(
            !batches_under(&world, a, id).is_empty(),
            "sent under its own id"
        );
    }
}

/// The machine was rolled back with all it keeps, so nothing here knows of the copy, which has
/// sent the first upload meanwhile. This device takes the copy's batches in, and goes on under
/// new keys.
#[test]
fn a_first_upload_the_relay_has_already_closes_no_conflict() {
    first_upload_of_an_unknown_copy(false);
}

/// The same, and this device had sealed its first batches already: the relay holds other bytes
/// under their numbers.
#[test]
fn a_batch_conflict_in_the_first_upload_closes_no_conflict() {
    first_upload_of_an_unknown_copy(true);
}

fn first_upload_of_an_unknown_copy(sealed: bool) {
    let mut world = World::new(options());
    let (a, _) = two_with_a_conflict(&mut world);
    let before = shown(&world, a);
    let now = world.now;
    host!(world, a, |h, db| h.stop(db, now)).unwrap();
    start_over(&mut world, a, &StartOverOptions::default());
    let b = world.copy_machine(a, 'B');
    if sealed {
        world.lose_batches_of = Some(a);
        let now = world.now;
        host!(world, a, |h, db| h.start(db, now)).unwrap();
        world.pass(3);
        let now = world.now;
        host!(world, a, |h, db| h.stop(db, now)).unwrap();
        world.lose_batches_of = None;
    }
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.pass(60);
    let c = world.add('C');
    world.pair(b, c, CodeKind::Scanned, false);
    world.pass(60);
    assert_eq!(shown(&world, c), before);
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.pass(300);
    for at in [a, b, c] {
        let status = world.devices[at].status().unwrap();
        assert_eq!((status.state, status.error), (State::UpToDate, None));
        assert_eq!(shown(&world, at), before);
    }
    world.write(a, 1);
    world.settle();
    assert_same_log(&world, &[a, c]);
    assert_eq!(shown(&world, a)[2..], before[2..]);
}

/// A device just paired puts bytes that nobody can read where the first upload goes on, under an
/// id that no later keys can own. Moving its writes would close conflicts, so the device sends
/// nothing more and says so. All is still here to start over again.
#[test]
fn junk_in_the_first_upload_stops_it_and_closes_no_conflict() {
    let mut world = World::new(options());
    let (a, _) = two_with_a_conflict(&mut world);
    let before = shown(&world, a);
    world.lose_batches_of = Some(a);
    start_over(&mut world, a, &StartOverOptions::default());
    let ids = world.devices[a].db().version_vector().unwrap();
    let core = world.devices[a].db().device_id();
    let other = *ids.keys().find(|id| **id != core).unwrap();
    world.pass(5);
    let thief = world.add('T');
    world.pair(a, thief, CodeKind::Scanned, false);
    world.pass(30);
    upload_junk(&mut world, thief, other);
    world.lose_batches_of = None;
    world.pass(1200);
    for restarts in [false, true] {
        if restarts {
            world.restart(a);
            let now = world.now;
            host!(world, a, |h, db| h.start(db, now)).unwrap();
            world.pass(60);
        }
        let status = world.devices[a].status().unwrap();
        assert_eq!(status.state, State::Stopped, "{status:?}");
        assert_eq!(status.error.unwrap().name, "firstUploadStopped");
        assert_eq!(shown(&world, a), before);
    }
    world.lose(thief);
    start_over(&mut world, a, &StartOverOptions::default());
    world.settle();
    assert_eq!(shown(&world, a), before);
    assert_goes_on(&mut world, a);
}

/// A database that very many devices wrote, up to the most a first device may have ids for: it
/// starts over, another device loads it, and can remove the first. One more is refused.
#[test]
fn a_database_of_very_many_devices_starts_over_up_to_a_limit() {
    let mut world = World::new(options());
    let a = world.add('A');
    world.create(a);
    world.settle();
    let mut written = 0;
    let mut write = |world: &mut World, devices: u64| {
        for _ in 0..devices {
            written += 1;
            let platform = Box::new(cairndb::TestPlatform::new(1_000, 1_000 + written));
            let mut other =
                Database::open(Location::Memory, "test", &[schema()], platform).unwrap();
            let id = format!("r{written}");
            let record = BTreeMap::from([("id".to_owned(), Value::from(id.as_str()))]);
            other.insert("items", &record).unwrap();
            let entries = other.entries_since(&BTreeMap::new()).unwrap();
            world.devices[a].db().apply(&entries).unwrap();
        }
    };
    write(&mut world, 512);
    let choice = StartOverOptions::default();
    let error = host!(world, a, |h, db| h.start_over_preview(db, &choice)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue);
    assert!(error.message().contains("import"), "{error}");

    // This device's own id is the last of 512.
    let mut world = World::new(options());
    world.add('A');
    world.create(a);
    world.settle();
    write(&mut world, 511);
    start_over(&mut world, a, &choice);
    world.settle();
    assert_eq!(world.devices[a].status().unwrap().pending_up, 0);
    let b = world.add('B');
    world.pair(a, b, CodeKind::Scanned, false);
    world.settle();
    assert_same_log(&world, &[a, b]);
    assert_eq!(world.devices[b].db().version_vector().unwrap().len(), 511);
    world.report();
    let print = fingerprint(&world, a);
    let now = world.now;
    host!(world, b, |h, db| h.remove_devices(db, &[print], false, now)).unwrap();
    world.settle();
    assert_eq!(world.devices[a].status().unwrap().state, State::Stopped);
    let status = world.devices[b].status().unwrap();
    assert_eq!((status.state, status.error), (State::UpToDate, None));
}

/// 200,000 transactions by two devices, or `CAIRNDB_START_OVER_TRANSACTIONS`. Prints the time and
/// the memory, SQLite's not counted.
#[test]
#[ignore = "a measurement: prints what it measured"]
fn a_large_database_starts_over() {
    let transactions = std::env::var("CAIRNDB_START_OVER_TRANSACTIONS");
    let transactions = transactions.map_or(200_000, |n| n.parse().unwrap());
    let mut world = World::new(options());
    let a = world.add('A');
    world.create(a);
    world.settle();
    for (writer, share) in [(1, transactions * 9 / 10), (2, transactions / 10)] {
        let platform = Box::new(cairndb::TestPlatform::new(1_000, 1_000 + writer));
        let mut other = Database::open(Location::Memory, "test", &[schema()], platform).unwrap();
        for n in 0..share {
            let id = format!("r{writer}-{}", n % 20_000);
            let name = Value::from(format!("name {n}").as_str());
            let mut record = BTreeMap::from([("name".to_owned(), name)]);
            if n < 20_000 {
                record.insert("id".to_owned(), Value::from(id.as_str()));
                other.insert("items", &record).unwrap();
            } else {
                other.update("items", &id, &record).unwrap();
            }
        }
        let mut after = None;
        loop {
            let page = other
                .entries_page(&BTreeMap::new(), after, 1 << 20)
                .unwrap();
            world.devices[a].db().apply(&page.entries).unwrap();
            after = page.next;
            if after.is_none() {
                break;
            }
        }
    }
    let options = StartOverOptions::default();
    let before = std::time::Instant::now();
    let (shown, peak) = super::memory::peak(|| preview(&mut world, a, &options));
    println!("preview: {:.1?}, {} KiB", before.elapsed(), peak >> 10);
    let before = std::time::Instant::now();
    let (made, peak) = super::memory::peak(|| try_start_over(&mut world, a, &options, shown.token));
    println!("start over: {:.1?}, {} KiB", before.elapsed(), peak >> 10);
    made.unwrap();
}
