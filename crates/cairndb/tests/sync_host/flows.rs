//! Creating, joining, removing, resetting, new keys and snapshots, with restarts between.

use super::crash::{self, Crash};
use super::random_downloads::Random;
use super::*;

/// A creates the database with records it wrote before; B joins by a scanned code and C by a
/// typed one. All three edit, and A, B and C each restart in the middle; they end with the same
/// records, each holding the others as current devices.
#[test]
fn devices_create_join_by_pairing_and_edit_across_restarts() {
    let mut world = World::new(options());
    let (a, b, c) = (world.add('A'), world.add('B'), world.add('C'));
    world.write(a, 3);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, true);
    world.write(a, 2);
    world.restart(b);
    world.settle();
    world.pair(b, c, CodeKind::Typed, false);
    world.write(b, 2);
    world.write(c, 2);
    world.restart(c);
    world.write(c, 1);
    world.settle();
    world.report();
    assert_same_records(&world, &[a, b, c]);
    for at in [a, b, c] {
        let status = world.devices[at].status().unwrap();
        assert_eq!(status.state, State::UpToDate);
        assert_eq!(status.error, None, "device {}", world.devices[at].name);
        assert_eq!(status.devices.len(), 3);
        assert!(status.devices.iter().all(|d| d.current));
    }
}

/// A removes C (7.7); A restarts before the removal is sent. C stops; A and B go on writing to
/// the same records.
#[test]
fn a_removed_device_stops_and_the_others_go_on() {
    let mut world = World::new(options());
    let (a, b, c) = (world.add('A'), world.add('B'), world.add('C'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let fc = fingerprint(&world, c);
    let now = world.now;
    world.devices[a].offline = true;
    host!(world, a, |h, db| h.remove_devices(db, &[fc], false, now)).unwrap();
    world.restart(a);
    world.devices[a].offline = false;
    world.settle();
    world.write(a, 2);
    world.write(b, 2);
    world.settle();
    assert_same_records(&world, &[a, b]);
    let status = world.devices[c].status().unwrap();
    assert_eq!(status.state, State::Stopped);
    assert!(status.notices.contains(&Notice::DeviceRemoved));
    for at in [a, b] {
        let status = world.devices[at].status().unwrap();
        assert!(
            status
                .devices
                .iter()
                .any(|d| d.fingerprint == fc && !d.current)
        );
    }
}

/// A removes B by mistake. B, stopped, cannot reset the list, and no reset can keep it (7.8): the
/// person pairs it again as a new device, with a new database.
#[test]
fn a_removed_device_is_paired_again_as_a_new_one() {
    let mut world = World::new(options());
    let (a, b, c) = (world.add('A'), world.add('B'), world.add('C'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.write(b, 2);
    world.settle();
    let (fa, fb) = (fingerprint(&world, a), fingerprint(&world, b));
    let now = world.now;
    host!(world, a, |h, db| h.remove_devices(db, &[fb], false, now)).unwrap();
    world.settle();
    // Its app is opened again, and the relay refuses it.
    world.restart(b);
    world.pass(2);
    for (at, keep) in [(b, fa), (a, fb)] {
        let identity = PrivateKeys::from_seeds(&world.identity);
        let refused = host!(world, at, |h, db| h.reset(
            db,
            identity,
            &[keep],
            false,
            now
        ));
        assert_eq!(refused.unwrap_err().kind(), ErrorKind::DeviceRemoved);
    }
    world.settle();
    assert_eq!(world.devices[b].status().unwrap().state, State::Stopped);
    world.pair(a, c, CodeKind::Scanned, false);
    world.write(c, 1);
    world.settle();
    assert_same_records(&world, &[a, c]);
}

/// The core sets this device's own writes aside under a cut-off on its own id, and moves to a
/// new id (`spec/storage.md` section 5.7): the host makes new keys, binds the new id to them,
/// and the device goes on writing under it (`spec/sync.md` section 7.9). B restarts before
/// the new keys reach the relay.
#[test]
fn a_cut_off_on_this_devices_own_id_makes_new_keys() {
    let mut world = World::new(options());
    let (a, b) = (world.add('A'), world.add('B'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.write(b, 1);
    world.settle();
    let before = fingerprint(&world, b);
    let first_id = world.devices[b].db().device_id();
    let accepted = world.devices[b].db().version_vector().unwrap()[&first_id];
    // A write the host is not told of, which the cut-off sets aside before it is sent.
    let host = world.devices[b].host.take();
    world.write(b, 1);
    world.devices[b].host = host;
    let report = world.devices[b]
        .db()
        .cutoff(first_id, Some(accepted))
        .unwrap();
    assert!(report.own);
    let new_id = world.devices[b].db().device_id();
    assert_ne!(new_id, first_id, "the core moved to a new id");
    let now = world.now;
    host!(world, b, |h, db| h.local_writes(db, now)).unwrap();
    world.restart(b);
    world.settle();
    world.write(b, 2);
    world.write(a, 1);
    world.settle();
    world.report();
    assert_same_records(&world, &[a, b]);
    let status = world.devices[b].status().unwrap();
    let this = status.devices.iter().find(|d| d.this_device).unwrap();
    assert_ne!(this.fingerprint, before, "B has new keys");
    assert!(this.device_ids.contains(&world.devices[b].db().device_id()));
    assert_eq!(status.error, None);
}

/// B's keys change after a cut-off on its own id; its earlier keys' seeds stay in the key
/// store when A removes them, since a reset may restate the cut-off, and go once B
/// leaves, as the list no longer shows them current; `forget_device_keys` forgets the rest
/// when the app deletes the database. The
/// removal's cut-off names B's own last batch under the earlier id: B keeps the writes it
/// sealed there.
#[test]
fn earlier_keys_are_kept_until_this_device_leaves() {
    let mut world = World::new(options());
    let (a, b) = (world.add('A'), world.add('B'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.write(b, 1);
    world.settle();
    let earlier = fingerprint(&world, b);
    let first_id = world.devices[b].db().device_id();
    let accepted = world.devices[b].db().version_vector().unwrap()[&first_id];
    world.devices[b]
        .db()
        .cutoff(first_id, Some(accepted))
        .unwrap();
    let now = world.now;
    host!(world, b, |h, db| h.local_writes(db, now)).unwrap();
    world.settle();
    world.report();
    assert_ne!(fingerprint(&world, b), earlier, "B has new keys");
    let stored = |world: &World| world.devices[b].keys.0.lock().unwrap().len();
    assert_eq!(
        stored(&world),
        6,
        "both key sets, while the earlier one is current"
    );
    world.restart(b);
    assert_eq!(stored(&world), 6);
    let now = world.now;
    host!(world, a, |h, db| h.remove_devices(
        db,
        &[earlier],
        false,
        now
    ))
    .unwrap();
    world.settle();
    assert_eq!(stored(&world), 6, "kept: a reset may restate the cut-off");
    world.write(b, 1);
    world.write(a, 1);
    world.settle();
    assert_same_records(&world, &[a, b]);
    let now = world.now;
    host!(world, b, |h, db| h.leave(db, false, now)).unwrap();
    world.settle();
    assert!(
        !world.devices[b]
            .status()
            .unwrap()
            .devices
            .iter()
            .any(|d| d.current && d.fingerprint == earlier),
        "the list shows the earlier keys removed"
    );
    assert_eq!(
        stored(&world),
        3,
        "B left: its earlier keys' seeds are gone"
    );
    let keys = world.devices[b].keys.clone();
    cairndb::sync::forget_device_keys(world.devices[b].db(), keys.as_ref()).unwrap();
    assert_eq!(stored(&world), 0, "nothing is left for a deleted database");
}

/// A's file is copied at rest on the same machine, sharing its key store; the copy makes keys
/// of its own, keeping A's as its earlier keys, and then leaves, and the app deletes it. A's
/// keys stay current in the list, so neither the leave nor `forget_device_keys` forgets them:
/// A restarts and goes on with C.
#[test]
fn a_copys_leave_keeps_the_keys_the_other_copy_uses() {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let keys_of_a = fingerprint(&world, a);
    let b = world.copy(a, 'B');
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.write(b, 1);
    world.settle();
    world.report();
    world.settle();
    assert_ne!(fingerprint(&world, b), keys_of_a, "B made keys of its own");
    let earlier = world.devices[b].db().read_sync().unwrap();
    let state =
        cairndb_sync::protocol::SyncState::decode(earlier.meta(SyncMeta::State).unwrap()).unwrap();
    assert!(
        state.earlier_keys.iter().any(|(f, _)| *f == keys_of_a),
        "A's keys are B's earlier keys"
    );
    let held = |world: &World| {
        use std::fmt::Write as _;
        let mut prefix = String::from("cairndb-sync-device/");
        for byte in keys_of_a {
            let _ = write!(prefix, "{byte:02x}");
        }
        prefix.push('/');
        world.devices[a]
            .keys
            .0
            .lock()
            .unwrap()
            .keys()
            .filter(|id| id.starts_with(prefix.as_bytes()))
            .count()
    };
    assert_eq!(held(&world), 3);
    let now = world.now;
    host!(world, b, |h, db| h.leave(db, false, now)).unwrap();
    world.settle();
    assert_eq!(held(&world), 3, "B's leave keeps A's keys");
    let keys = world.devices[b].keys.clone();
    cairndb::sync::forget_device_keys(world.devices[b].db(), keys.as_ref()).unwrap();
    assert_eq!(held(&world), 3, "deleting B keeps A's keys");
    world.restart(a);
    world.write(a, 1);
    world.write(c, 1);
    world.settle();
    assert_same_records(&world, &[a, c]);
    assert_eq!(world.devices[a].status().unwrap().error, None);
}

/// A new device reads two codes, then its process dies before either pairing ends: the keys
/// made for them are forgotten when it prepares to pair again.
#[test]
fn keys_of_pairings_the_process_did_not_finish_are_forgotten() {
    let mut world = World::new(options());
    let (a, b) = (world.add('A'), world.add('B'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    let now = world.now;
    let options = world.options;
    let device = &mut world.devices[b];
    let new_sync = device.new_sync(options);
    device.host = Some(SyncHost::for_pairing(device.db.as_mut().unwrap(), new_sync).unwrap());
    for _ in 0..2 {
        let (_, code) = host!(world, a, |h, db| h.start_pairing(
            db,
            CodeKind::Scanned,
            now
        ))
        .unwrap();
        host!(world, b, |h, db| {
            let PairingCode::Scanned(bytes) = &code else {
                unreachable!("a scanned code")
            };
            h.pair_with_code(db, CodeInput::Scanned(bytes), now)
        })
        .unwrap();
    }
    let stored = |world: &World| world.devices[b].keys.0.lock().unwrap().len();
    assert_eq!(stored(&world), 6);
    // The process dies: the host goes, the file and the key store stay.
    world.devices[b].host = None;
    let device = &mut world.devices[b];
    let new_sync = device.new_sync(options);
    device.host = Some(SyncHost::for_pairing(device.db.as_mut().unwrap(), new_sync).unwrap());
    assert_eq!(stored(&world), 0);
}

/// A and B, which made a snapshot once a batch was stable, a relay that deleted the batches it
/// covers, and C, not paired yet.
fn a_relay_with_a_snapshot() -> (World, usize, usize, usize) {
    a_relay_with_a_snapshot_of(|world, at| world.write(at, 2))
}

/// As [`a_relay_with_a_snapshot`], with what `write` has B write.
pub(crate) fn a_relay_with_a_snapshot_of(
    write: impl Fn(&mut World, usize),
) -> (World, usize, usize, usize) {
    let mut opts = options();
    opts.snapshot_transactions = 1;
    let mut world = World::new(opts);
    let (a, b, c) = (world.add('A'), world.add('B'), world.add('C'));
    world.write(a, 3);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    write(&mut world, b);
    world.settle();
    world.report();
    world.report();
    assert!(
        world.devices[a].status().unwrap().snapshot.is_some(),
        "a snapshot is current"
    );
    // The relay deletes the batches the current snapshot covers.
    let sync_id = world.devices[a].host.as_ref().unwrap().sync_id().unwrap();
    let header = world
        .relay
        .store()
        .inner
        .snapshot(&sync_id)
        .unwrap()
        .unwrap();
    let header = SnapshotHeader::decode(&header).unwrap();
    let frontier = header
        .body()
        .frontier
        .iter()
        .map(|(id, (n, _))| (*id, *n))
        .collect();
    *world.pruned.borrow_mut() = Some(frontier);
    // B joined from a snapshot of A's.
    world.snapshots_asked = 0;
    (world, a, b, c)
}

/// Whether device `at` started from a snapshot.
pub(crate) fn started_from_a_snapshot(world: &World, at: usize) -> bool {
    started_from(world, at).is_some()
}

/// The id of the snapshot device `at` started from, if it did.
pub(crate) fn started_from(world: &World, at: usize) -> Option<[u8; 16]> {
    let kept = world.devices[at].db.as_ref().unwrap().read_sync().unwrap();
    let state = kept.meta(SyncMeta::State).unwrap();
    let state = cairndb_sync::protocol::SyncState::decode(state).unwrap();
    state.started_from.map(|(id, _)| id)
}

/// A relay that gives other bytes for the snapshot is asked for it after `retryLater`, then
/// after twice as long each time, however often the app asks for an exchange: each time costs
/// the whole download. Once it gives the right ones, the device joins.
#[test]
fn a_snapshot_with_wrong_bytes_is_hardly_downloaded_again() {
    let (mut world, a, b, c) = a_relay_with_a_snapshot();
    world.hostile = Hostile::WrongBytes;
    world.pair(b, c, CodeKind::Scanned, false);
    // In the unit of `retryLater`: after 0, 1, 3, 7 and 15.
    let later = options().retry_later / 1_000;
    for _ in 0..20 * later {
        world.pass(1);
        let now = world.now;
        host!(world, c, |h, db| h.sync_now(db, now)).unwrap();
        world.turn();
    }
    assert_eq!(world.snapshots_asked, 5);
    assert!(!started_from_a_snapshot(&world, c));
    world.hostile = Hostile::No;
    world.pass(13 * later);
    assert_eq!(world.snapshots_asked, 6);
    assert!(started_from_a_snapshot(&world, c));
    assert_same_records(&world, &[a, b, c]);
}

/// A relay that breaks each download of the snapshot off before its end is asked for it less
/// and less often too, but an exchange the app asks for tries at once.
#[test]
fn a_snapshot_that_breaks_off_is_downloaded_less_and_less_often() {
    let (mut world, a, b, c) = a_relay_with_a_snapshot();
    world.hostile = Hostile::GoneAfterOne;
    world.pair(b, c, CodeKind::Scanned, false);
    // In the unit of `retryLater`: after 0, 1, 3, 7 and 15.
    let later = options().retry_later / 1_000;
    world.pass(20 * later);
    assert_eq!(world.snapshots_asked, 5);
    let error = world.devices[c].status().unwrap().error.unwrap();
    assert_eq!(error.name, "snapshotRequired");
    assert!(error.retry_at.unwrap() > world.now + 10 * later * 1_000);
    world.hostile = Hostile::No;
    let now = world.now;
    host!(world, c, |h, db| h.sync_now(db, now)).unwrap();
    world.settle();
    assert_eq!(world.snapshots_asked, 6);
    assert!(started_from_a_snapshot(&world, c));
    assert_same_records(&world, &[a, b, c]);
}

/// While the relay still has every batch, C starts from the snapshot all the same: it is
/// smaller than they are (7.3). A relay that gives other bytes for it does not hold C up.
#[test]
fn a_new_device_takes_the_snapshot_before_the_batches() {
    for hostile in [Hostile::No, Hostile::WrongBytes, Hostile::GoneAfterOne] {
        let honest = matches!(hostile, Hostile::No);
        let (mut world, a, b, c) = a_relay_with_a_snapshot();
        *world.pruned.borrow_mut() = None;
        world.hostile = hostile;
        world.pair(b, c, CodeKind::Scanned, false);
        world.settle();
        assert_eq!(world.snapshots_asked, 1);
        assert_eq!(started_from_a_snapshot(&world, c), honest);
        world.write(c, 2);
        world.write(a, 1);
        world.settle();
        assert_same_records(&world, &[a, b, c]);
        assert_no_fork(&world, &[a, b, c]);
    }
}

/// C's app closes before the snapshot came, which nothing keeps: the next run takes the
/// batches, each of which is kept, while the relay has them. Once it deleted them, only the
/// snapshot is left, and C asks for it in each run.
#[test]
fn a_join_cut_off_by_a_restart_goes_on_with_the_batches() {
    for pruned in [false, true] {
        let (mut world, a, b, c) = a_relay_with_a_snapshot();
        if !pruned {
            *world.pruned.borrow_mut() = None;
        }
        world.endless_snapshots_of = Some(c);
        world.pair(b, c, CodeKind::Scanned, false);
        world.pass(3);
        assert_eq!(world.snapshots_asked, 1);
        world.restart(c);
        world.pass(3);
        if pruned {
            assert_eq!(world.snapshots_asked, 2);
            world.endless_snapshots_of = None;
            world.restart(c);
        } else {
            assert_eq!(world.snapshots_asked, 1);
        }
        world.settle();
        assert_eq!(started_from_a_snapshot(&world, c), pruned);
        assert_same_records(&world, &[a, b, c]);
    }
}

/// The batches the relay's current snapshot covers are deleted.
pub(crate) fn delete_covered(world: &World, at: usize) {
    let sync_id = world.devices[at].host.as_ref().unwrap().sync_id().unwrap();
    let header = world.relay.store().inner.snapshot(&sync_id).unwrap();
    let header = SnapshotHeader::decode(&header.expect("a snapshot is current")).unwrap();
    let frontier = &header.body().frontier;
    let covered = frontier.iter().map(|(id, (n, _))| (*id, *n)).collect();
    *world.pruned.borrow_mut() = Some(covered);
}

/// D's join is cut off at each of its commits in turn, with some of the batches taken in, some
/// of a removed device, and the relay then deletes those the snapshot covers: D takes the
/// snapshot on top of what it holds (7.3, 8.4). In every other run D writes meanwhile, which is
/// kept, and in every third its app ends once more on the way.
///
/// By default only the first two commits with another device's batches held are gone on from;
/// with `CAIRNDB_JOIN_ALL` set, every one is.
#[test]
fn a_join_cut_off_at_any_commit_ends_with_the_snapshot() {
    crash::watch_commits();
    let all = std::env::var_os("CAIRNDB_JOIN_ALL").is_some();
    let mut half_done = 0;
    let mut random = Random(1);
    let mut rounds = 1;
    let mut commits = 0_u32;
    loop {
        commits += 1;
        println!("cut off at commit {commits}");
        let mut world = World::new(options());
        let (a, b, c) = (world.add('A'), world.add('B'), world.add('C'));
        world.write(a, 3);
        world.create(a);
        world.settle();
        world.pair(a, b, CodeKind::Scanned, false);
        world.pair(a, c, CodeKind::Scanned, false);
        for at in [c, b, c] {
            // So large that D is given one batch at a time.
            let long: String = (0..700_000)
                .map(|_| char::from(b' ' + random.below(95) as u8))
                .collect();
            let change = BTreeMap::from([("name".to_owned(), Value::from(long.as_str()))]);
            let db = world.devices[at].db();
            db.write(|tx| tx.update("items", KEYS[0], &change)).unwrap();
            let now = world.now;
            host!(world, at, |h, db| h.local_writes(db, now)).unwrap();
            world.settle();
        }
        let (now, fc) = (world.now, fingerprint(&world, c));
        host!(world, a, |h, db| h.remove_devices(db, &[fc], false, now)).unwrap();
        world.settle();
        let d = world.add('D');
        world.crash = Some(Crash {
            at: d,
            commits,
            offline: true,
        });
        world.pair(b, d, CodeKind::Scanned, false);
        world.pass(2);
        let status = world.devices[d].status();
        if world.crash.is_some() || status.is_some_and(|s| s.state != State::Joining) {
            // D had joined by then. The order of the device ids, which are random, says after how
            // many commits it holds a batch that counts, so a round can miss it.
            if half_done > 0 {
                return;
            }
            assert!(rounds < 6, "the join was never cut off with batches held");
            (rounds, commits) = (rounds + 1, 0);
            continue;
        }
        let holds = !world.devices[d].db().version_vector().unwrap().is_empty();
        half_done += usize::from(holds);
        if !all && !holds {
            continue;
        }
        if commits.is_multiple_of(2) {
            world.write(d, 2);
        }
        // Only now the others make a snapshot.
        world.options.snapshot_transactions = 1;
        world.restart(a);
        world.restart(b);
        world.write(a, 2);
        world.settle();
        world.report();
        world.report();
        delete_covered(&world, a);
        world.devices[d].offline = false;
        if commits.is_multiple_of(3) {
            world.crash = Some(Crash {
                at: d,
                commits: commits % 20,
                offline: false,
            });
        }
        world.pass(200);
        world.crash = None;
        assert!(started_from_a_snapshot(&world, d));
        for at in [a, b, d] {
            let status = world.devices[at].status().unwrap();
            assert_eq!(status.state, State::UpToDate, "{at}: {status:?}");
            assert_eq!(status.pending_up, 0, "{at}: {status:?}");
            let blamed = |n: &Notice| matches!(n, Notice::SnapshotNotTaken { .. });
            assert!(!status.notices.iter().any(blamed), "{status:?}");
        }
        assert_same_records(&world, &[a, b, d]);
        assert_no_fork(&world, &[a, b, d]);
        if !all && half_done == 2 {
            return;
        }
    }
}

/// A clock set back by two hours while the app runs makes no wait longer: what was due in a
/// minute still is, and a clock set right again changes nothing either.
#[test]
fn a_clock_set_back_makes_no_wait_longer() {
    let mut world = World::new(options());
    let a = world.add('A');
    world.write(a, 1);
    world.create(a);
    world.now += 24 * 60 * 60 * 1_000;
    world.settle();
    let now = world.now;
    let waits = |world: &mut World, clock: u64| {
        host!(world, a, |h, db| h.tick(db, clock)).unwrap();
        let wakes_at = world.devices[a].host.as_ref().unwrap().wakes_at();
        i128::from(wakes_at.expect("a wait")) - i128::from(clock)
    };
    let before = waits(&mut world, now);
    assert!(before > 0, "{before}");
    let back = now - 2 * 60 * 60 * 1_000;
    for clock in [back, back + 1, now + 2] {
        let after = waits(&mut world, clock);
        assert!((0..=before).contains(&after), "{after} of {before}");
    }
}

/// A removal is cut off at each of its commits in turn: its entry is in the list and waits to
/// be sent, or neither. So the removal made after it, before anything is sent, goes too: the
/// relay takes no entry whose parent it lacks.
#[test]
fn a_removal_cut_off_at_any_commit_is_sent_or_not_made() {
    crash::watch_commits();
    for commits in 1.. {
        let mut world = World::new(options());
        let (a, b) = (world.add('A'), world.add('B'));
        let (c, d) = (world.add('C'), world.add('D'));
        world.write(a, 1);
        world.create(a);
        world.settle();
        world.pair(a, b, CodeKind::Scanned, false);
        world.pair(a, c, CodeKind::Scanned, false);
        world.pair(a, d, CodeKind::Scanned, false);
        world.settle();
        world.devices[a].offline = true;
        world.pass(1);
        world.crash = Some(Crash {
            at: a,
            commits,
            offline: true,
        });
        let (now, fc) = (world.now, fingerprint(&world, c));
        world.arm(a);
        let removed = host!(world, a, |h, db| h.remove_devices(db, &[fc], false, now));
        if !world.crashed(a) {
            removed.unwrap();
            assert!(commits > 1, "a removal commits");
            return;
        }
        let shown = world.devices[a].status().unwrap().devices;
        let mut left = vec![fingerprint(&world, d)];
        // Not made: the person removes C again.
        if shown.iter().any(|d| d.current && d.fingerprint == fc) {
            left.push(fc);
        }
        let now = world.now;
        host!(world, a, |h, db| h.remove_devices(db, &left, false, now)).unwrap();
        world.devices[a].offline = false;
        world.write(a, 1);
        world.settle();
        world.report();
        for at in [a, b] {
            let status = world.devices[at].status().unwrap();
            assert_eq!(status.state, State::UpToDate, "{commits}, {at}: {status:?}");
            assert_eq!(status.pending_up, 0, "{commits}, {at}: {status:?}");
            let current = status.devices.iter().filter(|d| d.current).count();
            assert_eq!(current, 2, "{commits}, {at}: {status:?}");
        }
        assert_same_records(&world, &[a, b]);
    }
}

/// A new device joins a list with a removed device, whose batches the relay deleted: the
/// content goes in, though no batch proved its writes yet (6.6).
#[test]
fn a_new_device_takes_a_removed_devices_writes_from_a_snapshot() {
    let (mut world, a, b, c) = a_relay_with_a_snapshot();
    let (now, fb) = (world.now, fingerprint(&world, b));
    host!(world, a, |h, db| h.remove_devices(db, &[fb], false, now)).unwrap();
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.pass(5);
    let status = world.devices[c].status().unwrap();
    assert_eq!(status.state, State::UpToDate, "{status:?}");
    assert_eq!(status.notices, [], "{status:?}");
    assert_same_records(&world, &[a, c]);
}

/// C pairs and starts from the snapshot (8.4), loading its content into its empty database,
/// then catches up and edits like the others.
#[test]
fn a_new_device_joins_from_a_snapshot() {
    let (mut world, a, b, c) = a_relay_with_a_snapshot();
    world.pair(b, c, CodeKind::Scanned, false);
    world.restart(c);
    world.settle();
    assert!(started_from_a_snapshot(&world, c));
    world.write(c, 2);
    world.write(a, 1);
    world.settle();
    assert_same_records(&world, &[a, b, c]);
}

/// B's file is put back from a backup taken before A's later batches; meanwhile a snapshot
/// covered them and the relay deleted them. B writes without having seen them. B, not joining,
/// starts again from the snapshot (8.4, "Using one") and keeps that write as it was, under the
/// same id and keys: it counts once on every device, whatever comes of the snapshot's signer.
#[test]
fn a_device_behind_deleted_batches_starts_again_from_a_snapshot() {
    let (mut world, a, b) = b_started_again();
    world.write(a, 1);
    world.settle();
    assert_same_records(&world, &[a, b]);
    assert_no_fork(&world, &[a, b]);
    assert_each_update_counts_once(&world, a);
    // The signer of the snapshot goes.
    let sync_id = world.devices[b].host.as_ref().unwrap().sync_id().unwrap();
    let header = world.relay.store().inner.snapshot(&sync_id).unwrap();
    let header = SnapshotHeader::decode(&header.unwrap()).unwrap();
    let signer = header.body().signer;
    let stays = if fingerprint(&world, a) == signer {
        b
    } else {
        a
    };
    let now = world.now;
    host!(world, stays, |h, db| h.remove_devices(
        db,
        &[signer],
        false,
        now
    ))
    .unwrap();
    world.pass(400);
    assert_each_update_counts_once(&world, stays);
}

/// As above, for a write B had sealed, whose batch was lost on its way to the relay: B still
/// sends that batch, under the same id, once it started again (7.5 and 8.4).
#[test]
fn a_sealed_batch_the_relay_never_stored_is_sent_after_a_start() {
    let (mut world, a, b, backup) = b_is_behind();
    world.restore(b, &backup);
    let own = world.devices[b].db().device_id();
    world.lose_batches_of = Some(b);
    world.write(b, 1);
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    let sent = |world: &World| {
        let db = world.devices[b].db.as_ref().unwrap();
        db.read_sync().unwrap().sent
    };
    world.run_until(|world| !sent(world).is_empty());
    let sealed = sent(&world);
    world.run_until(|world| started_from_a_snapshot(world, b));
    let after = sent(&world);
    assert_eq!(sealed, after, "the batch waits as it was sealed");
    assert_eq!(batches_under(&world, a, own), Vec::<u64>::new());
    world.lose_batches_of = None;
    world.pass(400);
    assert_eq!(sent(&world), []);
    assert_eq!(world.devices[b].db().device_id(), own);
    assert_eq!(batches_under(&world, a, own), [sealed[0].number]);
    assert_same_records(&world, &[a, b]);
    assert_each_update_counts_once(&world, a);
}

/// A backup of B is put back from before writes B sent, whose batches the relay deleted since:
/// B takes new keys, and the snapshot brings those writes back, with one it made before it was
/// online again.
#[test]
fn a_backup_older_than_what_it_sent_starts_again_from_a_snapshot() {
    let (mut world, a, b, backup) = b_is_behind();
    let own = world.devices[b].db().device_id();
    world.write(b, 2);
    world.settle();
    world.report();
    world.report();
    prune_covered(&world, a);
    world.restore(b, &backup);
    world.write(b, 1);
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.pass(400);
    assert_ne!(world.devices[b].db().device_id(), own);
    assert!(started_from_a_snapshot(&world, b));
    assert_same_records(&world, &[a, b]);
    assert_each_update_counts_once(&world, a);
    // B shows what it wrote before: it edits that, and deletes it, as any device does.
    let name = |name: &str| BTreeMap::from([("name".to_owned(), Value::from(name))]);
    let db = world.devices[b].db();
    db.update("items", KEYS[0], &name("edited")).unwrap();
    db.delete("items", KEYS[1]).unwrap();
    world.pass(400);
    assert_same_records(&world, &[a, b]);
    let db = world.devices[a].db();
    let edited = db.get("items", KEYS[0]).unwrap().unwrap();
    assert_eq!(edited.values["name"], Value::from("edited"));
    assert!(!edited.in_conflict, "{edited:?}");
    assert_eq!(db.get("items", KEYS[1]).unwrap(), None);
}

/// B started again from a snapshot, with its own write on top. It is then the only device left,
/// and the relay has no snapshot but the one B makes next, and deletes what that covers. C
/// joins from it, with every record.
#[test]
fn a_device_that_started_again_makes_a_snapshot_a_new_one_joins_from() {
    let (mut world, _, b) = b_started_again();
    let (now, identity) = (world.now, PrivateKeys::from_seeds(&world.identity));
    host!(world, b, |h, db| h.reset(db, identity, &[], false, now)).unwrap();
    world.pass(5);
    world.write(b, 1);
    world.pass(600);
    prune_covered(&world, b);
    let c = world.add('C');
    world.pair(b, c, CodeKind::Scanned, false);
    world.pass(600);
    let status = world.devices[c].status().unwrap();
    assert_eq!(status.state, State::UpToDate, "{status:?}");
    assert!(started_from_a_snapshot(&world, c));
    assert_same_records(&world, &[b, c]);
}

/// The relay deletes every batch its current snapshot covers.
fn prune_covered(world: &World, at: usize) {
    let sync_id = world.devices[at].host.as_ref().unwrap().sync_id().unwrap();
    let header = world.relay.store().inner.snapshot(&sync_id).unwrap();
    let header = SnapshotHeader::decode(&header.expect("a snapshot is current")).unwrap();
    let covered = header.body().frontier.iter();
    *world.pruned.borrow_mut() = Some(covered.map(|(id, (n, _))| (*id, *n)).collect());
}

/// Every update a device made is in the stock of its record, once.
pub(crate) fn assert_each_update_counts_once(world: &World, at: usize) {
    for record in world.devices[at].records().into_iter().flatten() {
        let made = world.updates.get(record.key.as_str()).copied().unwrap_or(0);
        let Value::Decimal(stock) = &record.values["stock"] else {
            panic!("{record:?}");
        };
        assert_eq!(stock.units(), i128::from(made), "{record:?}");
    }
}

/// A and B, and a backup of B from before batches the relay deleted since.
fn b_is_behind() -> (World, usize, usize, TempDir) {
    let mut opts = options();
    opts.snapshot_transactions = 1;
    let mut world = World::new(opts);
    let (a, b) = (world.add('A'), world.add('B'));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.settle();
    let backup = world.backup(b);
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.write(a, 3);
    world.settle();
    world.report();
    world.report();
    prune_covered(&world, a);
    (world, a, b, backup)
}

/// A and B, which was behind batches the relay deleted, wrote, and started again.
fn b_started_again() -> (World, usize, usize) {
    let (mut world, a, b, backup) = b_is_behind();
    let (id, keys) = (world.devices[b].db().device_id(), fingerprint(&world, b));
    world.restore(b, &backup);
    world.write(b, 1);
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.settle();
    assert!(started_from_a_snapshot(&world, b), "B started again");
    assert_eq!(world.devices[b].db().device_id(), id);
    assert_eq!(fingerprint(&world, b), keys);
    (world, a, b)
}

/// The keys, sync id and epoch key come from the operating system, never from the app's
/// platform: two databases on platforms whose random bytes are all zeros get different ones.
#[test]
fn sync_draws_no_random_byte_from_the_platform() {
    let made = |seed| {
        let zeros = Arc::new(AtomicBool::new(false));
        let platform = Zeros(cairndb::TestPlatform::new(1, seed), zeros.clone());
        let mut db =
            Database::open(Location::Memory, "z", &[schema()], Box::new(platform)).unwrap();
        zeros.store(true, Ordering::Relaxed);
        let keys = Arc::new(MemoryKeys::default());
        let new = NewSync {
            origin: ORIGIN,
            options: options(),
            key_store: keys.clone(),
            transport: Box::new(Pipe(Rc::default())),
            allow_plain_on_disk: true,
        };
        let identity = PrivateKeys::from_seeds(&Seeds::generate(&OsRandom).unwrap());
        let host = SyncHost::create(&mut db, new, &identity, None).unwrap();
        let record = db.read_sync().unwrap();
        let seeds: Vec<[u8; 32]> = keys.0.lock().unwrap().values().copied().collect();
        (
            host.sync_id().unwrap(),
            record.meta(SyncMeta::Keys).unwrap().to_vec(),
            seeds,
        )
    };
    let (id1, keys1, seeds1) = made(1);
    let (id2, keys2, seeds2) = made(1);
    assert_ne!(id1, [0; 16]);
    assert_ne!(id1, id2);
    assert_ne!(keys1, keys2);
    for seed in seeds1.iter().chain(&seeds2) {
        assert_ne!(*seed, [0; 32]);
    }
}

/// A database opened with durability `normal` cannot sync (`spec/storage.md` section 4.5).
#[test]
fn a_database_opened_with_durability_normal_cannot_sync() {
    let dir = TempDir::new("normal");
    let platform = SystemPlatform::new(dir.0.join("device")).unwrap();
    let mut db = Database::open_with(
        Location::File(&dir.0.join("db.cairn")),
        "test",
        &[schema()],
        Box::new(platform),
        OpenOptions::default().with_durability(Durability::Normal),
    )
    .unwrap();
    let keys = Arc::new(MemoryKeys::default());
    let new = |keys: &Arc<MemoryKeys>| NewSync {
        origin: ORIGIN,
        options: options(),
        key_store: keys.clone(),
        transport: Box::new(Pipe(Rc::default())),
        allow_plain_on_disk: true,
    };
    let identity = PrivateKeys::from_seeds(&Seeds::generate(&OsRandom).unwrap());
    let refused = SyncHost::create(&mut db, new(&keys), &identity, None)
        .err()
        .unwrap();
    assert_eq!(refused.kind(), ErrorKind::InvalidValue);
    let refused = SyncHost::for_pairing(&mut db, new(&keys)).err().unwrap();
    assert_eq!(refused.kind(), ErrorKind::InvalidValue);
    assert!(keys.0.lock().unwrap().is_empty(), "no keys were made");
}

/// A database file syncs only encrypted on disk, or plain when the app says so; a
/// database in memory is never on disk (`spec/encryption.md` section 11).
#[test]
fn a_plain_database_file_syncs_only_when_the_app_says_so() {
    let identity = PrivateKeys::from_seeds(&Seeds::generate(&OsRandom).unwrap());
    let new = |keys: &Arc<MemoryKeys>, allow_plain_on_disk| NewSync {
        origin: ORIGIN,
        options: options(),
        key_store: keys.clone(),
        transport: Box::new(Pipe(Rc::default())),
        allow_plain_on_disk,
    };
    let open = |dir: &TempDir, encrypted: bool| {
        let platform = SystemPlatform::new(dir.0.join("device")).unwrap();
        let mut options = OpenOptions::default();
        if encrypted {
            let encryption = cairndb::encryption::Encryption::new(
                cairndb::encryption::Unlock::app_key("k", Key::from_bytes([7; 32])),
            );
            options = options.with_file_layer(Box::new(encryption));
        }
        let location = Location::File(&dir.0.join("db.cairn"));
        Database::open_with(location, "test", &[schema()], Box::new(platform), options).unwrap()
    };

    let dir = TempDir::new("plain");
    let mut db = open(&dir, false);
    let keys = Arc::new(MemoryKeys::default());
    let refused = SyncHost::create(&mut db, new(&keys, false), &identity, None);
    assert_eq!(refused.err().unwrap().kind(), ErrorKind::InvalidValue);
    let refused = SyncHost::for_pairing(&mut db, new(&keys, false));
    assert_eq!(refused.err().unwrap().kind(), ErrorKind::InvalidValue);
    assert!(keys.0.lock().unwrap().is_empty(), "no keys were made");
    drop(SyncHost::create(&mut db, new(&keys, true), &identity, None).unwrap());
    // A database that syncs plain resumes only when the app still says so.
    let resume = |db: &mut Database, allow| {
        let transport = Box::new(Pipe(Rc::default()));
        SyncHost::resume(db, options(), keys.clone(), transport, allow)
    };
    let refused = resume(&mut db, false).err().unwrap();
    assert_eq!(refused.kind(), ErrorKind::InvalidValue);
    // Refused before the key store is used: a store that fails every call is never reached.
    let transport = Box::new(Pipe(Rc::default()));
    let refused = SyncHost::resume(&mut db, options(), Arc::new(Untouched), transport, false)
        .err()
        .unwrap();
    assert_eq!(refused.kind(), ErrorKind::InvalidValue, "{refused}");
    assert!(resume(&mut db, true).unwrap().is_some());

    let dir = TempDir::new("encrypted");
    let mut db = open(&dir, true);
    let keys = Arc::new(MemoryKeys::default());
    SyncHost::create(&mut db, new(&keys, false), &identity, None).unwrap();

    let platform = cairndb::TestPlatform::new(1, 1);
    let mut db = Database::open(Location::Memory, "test", &[schema()], Box::new(platform)).unwrap();
    let keys = Arc::new(MemoryKeys::default());
    SyncHost::create(&mut db, new(&keys, false), &identity, None).unwrap();
}

/// The relay is reached over TLS; plain `http:` only on this machine (`spec/sync.md` 4.1).
#[test]
fn a_relay_without_tls_is_refused_unless_on_this_machine() {
    for (origin, allowed) in [
        ("http://relay.example.org", false),
        ("ftp://relay.example.org", false),
        ("http://localhost:8080", true),
        ("http://127.0.0.1:8080", true),
        ("http://[::1]:8080", true),
    ] {
        let mut world = World::new(options());
        let a = world.add('A');
        let identity = PrivateKeys::from_seeds(&world.identity);
        let device = &mut world.devices[a];
        let new = NewSync {
            origin,
            options: options(),
            key_store: device.keys.clone(),
            transport: Box::new(Pipe(device.wire.clone())),
            allow_plain_on_disk: true,
        };
        let made = SyncHost::create(device.db.as_mut().unwrap(), new, &identity, None);
        match made {
            Ok(_) => assert!(allowed, "{origin}"),
            Err(refused) => {
                assert!(!allowed, "{origin}: {refused}");
                assert_eq!(refused.kind(), ErrorKind::InvalidValue);
            }
        }
    }
}

/// A database closed between `create` and `start` resumes, and syncs once started.
#[test]
fn a_database_closed_before_it_started_resumes() {
    let mut world = World::new(options());
    let a = world.add('A');
    world.write(a, 1);
    let options = world.options;
    let identity = PrivateKeys::from_seeds(&world.identity);
    let device = &mut world.devices[a];
    let new = device.new_sync(options);
    let host = SyncHost::create(device.db.as_mut().unwrap(), new, &identity, None).unwrap();
    device.host = Some(host);
    let made = fingerprint(&world, a);
    let device = &mut world.devices[a];
    device.host = None;
    device.db.take().unwrap().close().unwrap();
    device.db = Some(open(
        &device.dir,
        &device.record,
        device.zeros,
        &device.schemas,
    ));
    let transport = Box::new(Pipe(device.wire.clone()));
    let keys = device.keys.clone();
    let host = SyncHost::resume(device.db(), options, keys, transport, true)
        .unwrap()
        .expect("the database syncs");
    device.host = Some(host);
    assert_eq!(fingerprint(&world, a), made);
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.settle();
    assert_eq!(world.devices[a].status().unwrap().state, State::UpToDate);
}

/// A database that holds data cannot join one that syncs (`spec/sync.md` section 7.3).
#[test]
fn a_database_with_data_cannot_join() {
    let mut world = World::new(options());
    let a = world.add('A');
    world.write(a, 1);
    let device = &mut world.devices[a];
    let new = device.new_sync(options());
    let refused = SyncHost::for_pairing(device.db.as_mut().unwrap(), new)
        .err()
        .unwrap();
    assert_eq!(refused.kind(), ErrorKind::DatabaseNotEmpty, "{refused}");
}
