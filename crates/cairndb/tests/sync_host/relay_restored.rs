//! A relay whose operator put back an older backup of its store (`spec/sync.md` section 7.5, "A
//! relay that lost data"): the device list and each device's own batches come back by themselves,
//! and no device says that it is up to date while the relay takes none of its writes.

use super::copied_files::made;
use super::crash::{Crash, watch_commits};
use super::damaged_content::database_key;
use super::own_batch_cutoff::{signed_by_the_thief, told_left_out};
use super::random_copies::counted;
use super::recovery::sync_id;
use super::snapshot_waits::{assert_up_to_date, current_header, delete_covered_and};
use super::start_over::start_over;
use super::*;
use cairndb_sync::keys::EpochKeys;

/// A creates the database and pairs `more` devices.
fn some_devices(more: usize) -> World {
    let mut world = World::new(options());
    world.add('A');
    world.write(0, 2);
    world.create(0);
    world.settle();
    for new in 1..=more {
        world.add(char::from(b'A' + new as u8));
        world.pair(0, new, CodeKind::Scanned, false);
    }
    world.settle();
    world.report();
    world
}

/// The relay's store as it is now.
fn backup(world: &World) -> MemoryStore {
    world.relay.store().inner.clone()
}

/// Device `at`, opened again, starts to sync.
fn start(world: &mut World, at: usize) {
    let clock = world.clock(at);
    host!(world, at, |h, db| h.start(db, clock)).unwrap();
}

/// Device `at` removes device 2, or resets the database without it.
fn drop_the_third(world: &mut World, at: usize, by_reset: bool) {
    let (now, gone) = (world.clock(at), fingerprint(world, 2));
    if by_reset {
        let words = PrivateKeys::from_seeds(&world.identity);
        let devices = world.devices[at].status().unwrap().devices;
        let others = devices.iter().filter(|d| d.current && !d.this_device);
        let keep: Vec<Fingerprint> = others
            .map(|d| d.fingerprint)
            .filter(|device| *device != gone)
            .collect();
        host!(world, at, |h, db| h.reset(db, words, &keep, true, now)).unwrap();
    } else {
        host!(world, at, |h, db| h.remove_devices(db, &[gone], true, now)).unwrap();
    }
}

fn state(world: &World, at: usize) -> State {
    world.devices[at].status().unwrap().state
}

/// The name of the error device `at` shows.
fn error(world: &World, at: usize) -> Option<&'static str> {
    world.devices[at].status().unwrap().error.map(|e| e.name)
}

/// The batches the relay holds, by device id: each one's number and epoch.
fn at_the_relay(world: &World, at: usize) -> BTreeMap<DeviceId, Vec<(u64, u32)>> {
    let sync_id = world.devices[at].host.as_ref().unwrap().sync_id().unwrap();
    let store = &world.relay.store().inner;
    let mut held: BTreeMap<DeviceId, Vec<(u64, u32)>> = BTreeMap::new();
    for id in store.batch_heads(&sync_id).unwrap().into_keys() {
        let batches = store.batches_from(&sync_id, &id, 1, (10_000, usize::MAX));
        for batch in batches.unwrap() {
            let header = cairndb_sync::batch::Header::read(&batch).unwrap();
            held.entry(id)
                .or_default()
                .push((header.number, header.epoch));
        }
    }
    held
}

/// A new device joins from what the relay has now, and then has what `devices` have.
fn assert_a_new_device_joins(world: &mut World, devices: &[usize]) {
    let new = world.add('N');
    world.pair(devices[0], new, CodeKind::Scanned, false);
    world.pass(100);
    assert_up_to_date(world, &[devices, &[new]].concat());
}

/// Both wrote after the backup. Whoever is online brings its own writes back, and what it writes
/// then follows. With both, a new device gets everything.
#[test]
fn lost_writes_come_back_when_their_writer_is_online() {
    for online in [vec![0], vec![1], vec![0, 1]] {
        let mut world = some_devices(1);
        world.write(1, 1);
        world.settle();
        let backup = backup(&world);
        for _ in 0..4 {
            world.write(0, 3);
            world.write_long(1, KEYS[1]);
            world.settle();
        }
        let before = at_the_relay(&world, 0);
        for at in [0, 1] {
            world.lose_network(at);
        }
        world.restore_relay(backup);
        for &at in &online {
            world.regain_network(at);
            world.write(at, 1);
            world.restart(at);
        }
        world.pass(100);
        assert_up_to_date(&world, &online[..1]);
        for &at in &online {
            let lost = (online.len() == 1).then_some("relayLostData");
            assert_eq!(error(&world, at), lost, "the other's are still missing");
            let id = world.devices[at].db().device_id();
            let mut numbers: Vec<_> = before[&id].iter().map(|(n, _)| *n).collect();
            numbers.push(numbers.len() as u64 + 1);
            let there = at_the_relay(&world, at);
            assert!(there[&id].iter().map(|(n, _)| *n).eq(numbers), "{there:?}");
        }
        for at in [0, 1] {
            world.regain_network(at);
        }
        world.pass(100);
        assert_eq!(error(&world, 0), None);
        assert_a_new_device_joins(&mut world, &[0, 1]);
    }
}

/// A store from before the current snapshot, from before the relay deleted what that covers, and
/// from after.
#[test]
fn lost_writes_come_back_around_a_snapshot() {
    for (before_snapshot, deleted) in [(true, false), (false, false), (false, true)] {
        let mut opts = options();
        opts.snapshot_transactions = 1;
        let mut world = World::new(opts);
        let [a, b] = ['A', 'B'].map(|name| world.add(name));
        world.write(a, 3);
        world.create(a);
        world.settle();
        world.pair(a, b, CodeKind::Scanned, false);
        world.settle();
        let older = backup(&world);
        world.write(b, 2);
        world.settle();
        world.report();
        world.report();
        let newer = backup(&world);
        assert!(current_header(&world, a).is_some());
        delete_covered_and(&world, a, 0);
        world.write(a, 1);
        world.settle();
        if !deleted {
            *world.pruned.borrow_mut() = None;
        }
        world.restore_relay(if before_snapshot { older } else { newer });
        world.write(a, 1);
        world.pass(200);
        assert_up_to_date(&world, &[a, b]);
        assert_eq!((error(&world, a), error(&world, b)), (None, None));
        assert_a_new_device_joins(&mut world, &[a, b]);
    }
}

/// Device `at` holds another hash for the batch it made `before_last` batches before its last one, so
/// it cannot make that one again. The device is stopped.
fn forget_the_hash(world: &mut World, at: usize, before_last: u64) {
    let id = world.devices[at].db().device_id();
    let last = at_the_relay(world, at)[&id].len() as u64;
    world.reopen(at, |dir| {
        let conn = rusqlite::Connection::open(dir.join("db.cairn")).unwrap();
        let changed = conn.execute(
            "UPDATE cairn_batches SET hash = zeroblob(32) WHERE number = ?1
             AND dev = (SELECT dev FROM cairn_devices WHERE id = ?2)",
            rusqlite::params![(last - before_last).cast_signed(), id.as_slice()],
        );
        assert_eq!(changed.unwrap(), 1);
    });
}

/// The log no longer gives a batch as it was: that one and those after it stay away, also after a
/// restart, and the device says so. Nothing new is sealed.
#[test]
fn a_batch_that_cannot_be_made_as_it_was_is_not_sent() {
    let mut world = some_devices(1);
    let backup = backup(&world);
    for _ in 0..4 {
        world.write(0, 1);
        world.settle();
    }
    let id = world.devices[0].db().device_id();
    let last = at_the_relay(&world, 0)[&id].len() as u64;
    forget_the_hash(&mut world, 0, 1);
    world.restore_relay(backup);
    start(&mut world, 0);
    world.write(0, 1);
    for step in ["restored", "restarted"] {
        world.pass(2 * 60 * 60);
        assert_eq!(state(&world, 0), State::Waiting, "{step}");
        assert_eq!(error(&world, 0), Some("relayLostData"), "{step}");
        assert_eq!(world.devices[0].status().unwrap().pending_up, 1);
        assert_eq!(at_the_relay(&world, 0)[&id].len() as u64, last - 2);
        world.restart(0);
    }
}

/// C was removed after the lost batches were made. They go again under the epoch after that, which
/// C has no key of, and no number is claimed for them.
#[test]
fn lost_batches_go_again_under_the_current_epoch() {
    let mut world = some_devices(2);
    let backup = backup(&world);
    world.write(0, 2);
    world.settle();
    drop_the_third(&mut world, 0, false);
    world.settle();
    let id = world.devices[0].db().device_id();
    let before = at_the_relay(&world, 0)[&id].clone();
    assert_eq!(before.last().unwrap().1, 1, "sealed before the removal");
    let claimed = |world: &mut World| {
        let db = world.devices[0].db();
        (0..20).filter(|n| db.made_batch(&id, *n).unwrap()).count()
    };
    let claims = claimed(&mut world);
    world.restore_relay(backup);
    world.pass(100);
    let there = at_the_relay(&world, 0)[&id].clone();
    assert_eq!(there.len(), before.len());
    assert_eq!(there.last().unwrap().1, 2, "{there:?}");
    assert_eq!(claimed(&mut world), claims);
    assert_up_to_date(&world, &[0, 1]);
}

/// Two copies of one machine, with the same keys, both bring the same batches back: the relay has
/// the first ones, and answers `conflict` to the other copy, since each sealed them itself. They
/// are the same signed batches, so neither makes new keys.
#[test]
fn two_copies_of_a_machine_bring_the_same_batches_back() {
    let mut world = some_devices(1);
    let backup = backup(&world);
    for _ in 0..3 {
        world.write(0, 1);
        world.settle();
    }
    let copy = world.copy_machine(0, 'a');
    let id = world.devices[0].db().device_id();
    world.restore_relay(backup);
    world.traffic.reset();
    for at in [0, copy] {
        start(&mut world, at);
    }
    world.pass(300);
    let puts = |at: usize| {
        let mut sent = world.traffic.of(at, Way::Up);
        sent.any(|(name, _)| name == "putBatches")
    };
    assert!(puts(0) && puts(copy), "both sent them");
    assert_up_to_date(&world, &[0, 1, copy]);
    for at in [0, copy] {
        let status = world.devices[at].status().unwrap();
        // The other device's report names what the relay lacked for a while.
        let is_of_the_loss = |notice: &Notice| matches!(notice, Notice::ForkSuspected { .. });
        assert!(status.notices.iter().all(is_of_the_loss), "{status:?}");
        assert_eq!(world.devices[at].db().device_id(), id);
    }
    world.write(0, 1);
    world.pass(5);
    assert_up_to_date(&world, &[0, 1]);
}

/// Two copies bring back many batches: each learns with one look what the other one brought.
#[test]
fn two_copies_do_not_fetch_the_lost_batches_again_and_again() {
    let mut world = some_devices(1);
    let backup = backup(&world);
    for _ in 0..40 {
        world.write_long(0, KEYS[1]);
        world.settle();
    }
    let copy = world.copy_machine(0, 'a');
    world.restore_relay(backup);
    world.traffic.reset();
    for at in [0, copy] {
        start(&mut world, at);
    }
    world.pass(300);
    assert_up_to_date(&world, &[0, 1, copy]);
    for at in [0, copy] {
        let down = world.traffic.total(at, Way::Down);
        assert!(down < 700_000, "{at}: {down}");
    }
}

/// Another copy of the machine wrote first after the backup: its batches stand where the relay lost
/// this device's. The device takes new keys, and what it writes then goes. What was lost stays with
/// those that have it, and the device says so, also once the copy wrote as much.
#[test]
fn a_copy_that_wrote_first_after_the_backup_leads_to_new_keys() {
    let mut world = some_devices(1);
    let backup = backup(&world);
    let copy = world.copy_machine(0, 'a');
    let id = world.devices[0].db().device_id();
    world.lose_network(copy);
    start(&mut world, 0);
    for _ in 0..3 {
        world.write(0, 1);
        world.settle();
    }
    world.lose_network(0);
    world.restore_relay(backup);
    world.regain_network(copy);
    start(&mut world, copy);
    world.write(copy, 1);
    world.pass(200);
    world.regain_network(0);
    world.pass(300);
    let notices = world.devices[0].status().unwrap().notices;
    let is_told = |notice: &Notice| matches!(notice, Notice::Equivocation { device_id, .. } if *device_id == id);
    assert!(notices.iter().any(is_told), "{notices:?}");
    assert_ne!(world.devices[0].db().device_id(), id);
    world.write(0, 1);
    world.pass(100);
    assert_eq!(world.devices[0].status().unwrap().pending_up, 0);
    assert_same_records(&world, &[0, 1]);
    for _ in 0..4 {
        world.write(copy, 1);
        world.pass(200);
    }
    assert_eq!(error(&world, 0), Some("relayLostData"));
}

/// The same, with batches sealed that the relay refused and writes not sealed yet, and the app ends
/// at each commit in turn: while it keeps the proof, that it needs new keys, that it drops the
/// batches, and the new keys with the writes that move. What moves counts once, and what was lost
/// stays with those that have it.
#[test]
fn an_app_that_ends_after_it_met_a_copy_in_a_lost_place_counts_all_once() {
    end_at_each_commit(false);
}

/// The same, with a batch that the relay stored and gave to B before it lost it, while its answer
/// never came. It does not move, as it would count twice on B, and the app is told.
#[test]
fn an_app_that_ends_as_it_leaves_a_lost_batch_out_counts_all_once() {
    end_at_each_commit(true);
}

fn end_at_each_commit(is_unanswered: bool) {
    watch_commits();
    for commits in 1..150 {
        let what = format!("ended at commit {commits}");
        let mut world = some_devices(1);
        // Every record is there, so that each write from here on is counted.
        world.write(0, KEYS.len());
        world.settle();
        let older = backup(&world);
        let copy = world.copy_machine(0, 'a');
        world.lose_network(copy);
        start(&mut world, 0);
        for _ in 0..3 {
            world.write(0, 1);
            world.settle();
        }
        let old = fingerprint(&world, 0);
        if is_unanswered {
            world.lose_answers_of = Some(0);
            world.write(0, 2);
            world.pass(20);
            world.lose_answers_of = None;
            assert_eq!(counted(&world, 1), made(&world), "B has it");
        } else {
            let mut full = Settings::new(ORIGIN);
            full.quota_bytes = Some(1);
            let newest = backup(&world);
            world.restart_relay(newest, full);
            world.write(0, 2);
            world.pass(20);
            assert_eq!(error(&world, 0), Some("quotaExceeded"), "{what}");
        }
        assert_eq!(world.devices[0].status().unwrap().pending_up, 2, "{what}");
        world.lose_network(0);
        world.write(0, 1);
        world.restore_relay(older);
        world.regain_network(copy);
        start(&mut world, copy);
        // Nobody takes in what the copy wrote in the place of a batch that they hold.
        let own = made(&world);
        world.write(copy, 1);
        world.pass(200);
        world.crash = Some(Crash {
            at: 0,
            commits,
            offline: false,
        });
        world.regain_network(0);
        world.pass(900);
        let counts = [0, 1].map(|at| counted(&world, at));
        assert_eq!(counts, [own; 2], "{what}");
        assert_same_records(&world, &[0, 1]);
        let status = world.devices[0].status().unwrap();
        assert_eq!(status.pending_up, 0, "{what}: {status:?}");
        let told = told_left_out(&world, 0, old);
        assert_eq!(told > 0, is_unanswered, "{what}: {status:?}");
        if world.crash.is_some() {
            println!("{commits} commits");
            return;
        }
    }
    panic!("it takes fewer commits");
}

/// A relay that works with the removed C stores A's batch and gives it to B, but tells A that it
/// refused it. Then it says that it lost earlier ones, and shows a batch of C's in the place of
/// one. The refused batch does not move, as it would count twice on B, and the app is told. What A
/// had not sealed reaches B. The app may have ended before, or end at commit `commits` of this.
/// Gives whether it did.
fn meet_a_batch_of_the_removed(is_restarted: bool, commits: Option<u32>) -> bool {
    let what = format!("restarted: {is_restarted}, ended at commit {commits:?}");
    let mut world = some_devices(2);
    let mut keys = EpochKeys::new(sync_id(&world, 2));
    keys.insert(1, database_key(&mut world, 2, 0));
    // Every record is there, so that each write from here on is counted.
    world.write(0, KEYS.len());
    world.settle();
    let (id, old) = (world.devices[0].db().device_id(), fingerprint(&world, 0));
    let (kept, _) = *at_the_relay(&world, 0)[&id].last().unwrap();
    let place = (id, kept + 1);
    let theirs = signed_by_the_thief(&world, 2, &keys, id, kept + 1);
    drop_the_third(&mut world, 0, false);
    world.settle();
    for _ in 0..3 {
        world.write(0, 1);
        world.settle();
    }
    world.lie_about_batches_of = Some(0);
    world.write(0, 1);
    world.pass(20);
    assert_eq!(counted(&world, 1), made(&world), "{what}: B has it");
    assert!(world.devices[0].status().unwrap().pending_up > 0, "{what}");
    world.lose_network(0);
    world.lie_about_batches_of = None;
    world.write(0, 1);
    if is_restarted {
        world.restart(0);
    }
    world.changed.borrow_mut().lost_from = Some((id, kept + 2));
    world.changed.borrow_mut().batches.insert(place, theirs);
    world.crash = commits.map(|commits| Crash {
        at: 0,
        commits,
        offline: false,
    });
    world.regain_network(0);
    world.pass(900);
    let status = world.devices[0].status().unwrap();
    let is_told = |notice: &Notice| matches!(notice, Notice::BatchConflict { device_id, .. } if *device_id == id);
    let has_ended = commits.is_some() && world.crash.is_none();
    // The file does not keep this notice.
    assert!(
        has_ended || status.notices.iter().any(is_told),
        "{what}: {status:?}"
    );
    let counts = [0, 1].map(|at| counted(&world, at));
    assert_eq!(counts, [made(&world); 2], "{what}: {status:?}");
    assert_same_records(&world, &[0, 1]);
    assert_eq!(status.pending_up, 0, "{what}: {status:?}");
    assert!(told_left_out(&world, 0, old) > 0, "{what}: {status:?}");
    has_ended
}

#[test]
fn a_relay_that_works_with_a_removed_device_makes_no_write_count_twice() {
    for is_restarted in [false, true] {
        meet_a_batch_of_the_removed(is_restarted, None);
    }
}

#[test]
fn an_app_that_ends_after_it_met_a_removed_devices_batch_counts_all_once() {
    watch_commits();
    for commits in 1..150 {
        if !meet_a_batch_of_the_removed(false, Some(commits)) {
            println!("{commits} commits");
            return;
        }
    }
    panic!("it takes fewer commits");
}

/// The batches go again on each new connection, however often one drops before the relay answers.
#[test]
fn dropped_connections_do_not_keep_lost_batches_away() {
    let mut world = some_devices(1);
    let backup = backup(&world);
    world.write(0, 1);
    world.settle();
    world.restore_relay(backup);
    world.lose_batches_of = Some(0);
    for times in 0..8 {
        world.traffic.reset();
        world.pass(90);
        let mut sent = world.traffic.of(0, Way::Up);
        assert!(sent.any(|(name, _)| name == "putBatches"), "{times}");
        drop(sent);
        world.lose_network(0);
        world.regain_network(0);
    }
    world.lose_batches_of = None;
    world.pass(90);
    assert_up_to_date(&world, &[0, 1]);
}

/// A device that leaves first brings back what the relay lost of it: nobody else could.
#[test]
fn a_leave_waits_until_the_lost_batches_are_back() {
    let mut world = some_devices(1);
    let backup = backup(&world);
    for _ in 0..3 {
        world.write(1, 1);
        world.settle();
    }
    world.report();
    world.lose_network(1);
    world.restore_relay(backup);
    let now = world.now;
    host!(world, 1, |h, db| h.leave(db, false, now)).unwrap();
    world.regain_network(1);
    world.pass(600);
    assert_eq!(state(&world, 1), State::Stopped);
    assert_up_to_date(&world, &[0]);
    assert_a_new_device_joins(&mut world, &[0]);
}

/// Lost batches that cannot be made again never come. A leave waits for them as for any write that
/// does not go; one with `anyway` for two minutes.
#[test]
fn a_leave_goes_without_batches_that_cannot_be_made_again() {
    let mut world = some_devices(1);
    let backup = backup(&world);
    for _ in 0..3 {
        world.write(1, 1);
        world.settle();
    }
    world.report();
    let id = world.devices[1].db().device_id();
    forget_the_hash(&mut world, 1, 1);
    world.restore_relay(backup);
    start(&mut world, 1);
    world.pass(60);
    let now = world.clock(1);
    host!(world, 1, |h, db| h.leave(db, false, now)).unwrap();
    world.pass(10 * 60);
    let change = world.devices[1].status().unwrap().change.expect("it waits");
    assert_eq!(change.waits_for, ChangeWait::OwnWrites);
    let now = world.clock(1);
    host!(world, 1, |h, db| h.leave(db, true, now)).unwrap();
    world.pass(5 * 60);
    assert_eq!(state(&world, 1), State::Stopped);
    assert!(at_the_relay(&world, 0).contains_key(&id));
}

/// A relay that loses the same batches every minute for hours gets them less and less often.
#[test]
fn a_relay_that_loses_batches_again_and_again_does_not_get_them_without_pause() {
    let mut world = some_devices(1);
    let older = backup(&world);
    world.write(0, 3);
    world.settle();
    world.lose_network(1);
    world.traffic.reset();
    let hours = 6;
    for _ in 0..hours * 60 {
        world.restore_relay(older.clone());
        world.pass(60);
    }
    let sent = world.traffic.of(0, Way::Up);
    let sent = sent.filter(|(name, _)| *name == "putBatches");
    let messages: u64 = sent.map(|(_, count)| count.messages).sum();
    assert!((3..=6 + hours).contains(&messages), "{messages}");
}

/// A removed C after the backup, by a removal or by a reset. Any device that was there brings that
/// back when it next connects, though it writes nothing. The relay lets C in until then.
#[test]
fn a_removal_after_the_backup_comes_back_by_itself() {
    for by_reset in [false, true] {
        for online in [0, 1] {
            let mut world = some_devices(2);
            let (other, c) = (1 - online, 2);
            let backup = backup(&world);
            drop_the_third(&mut world, 0, by_reset);
            world.settle();
            assert_eq!(state(&world, c), State::Stopped);
            for at in [0, 1] {
                world.lose_network(at);
            }
            world.restore_relay(backup);
            world.restart(c);
            world.pass(5);
            assert_eq!(state(&world, c), State::UpToDate, "nobody told the relay");
            world.regain_network(online);
            let start = world.now;
            world.run_until(|world| state(world, c) == State::Stopped);
            assert!(world.now - start < 30_000, "as soon as it is connected");
            assert_eq!(state(&world, c), State::Stopped, "{by_reset} {online}");
            assert_eq!(error(&world, c), Some("deviceRemoved"));
            world.write(c, 1);
            world.restart(c);
            world.regain_network(other);
            world.write(other, 1);
            world.pass(200);
            assert_eq!(state(&world, c), State::Stopped);
            assert_up_to_date(&world, &[0, 1]);
            assert_same_records(&world, &[0, 1]);
        }
    }
}

/// B was offline while A removed C, and the backup put back has neither the removal nor B's key of
/// the epoch it started: A gives it again.
#[test]
fn a_device_gets_a_key_that_the_relay_lost() {
    let mut world = some_devices(2);
    let backup = backup(&world);
    world.lose_network(1);
    drop_the_third(&mut world, 0, false);
    world.settle();
    world.restore_relay(backup);
    world.pass(5);
    world.regain_network(1);
    world.write(1, 1);
    world.pass(400);
    assert_eq!(state(&world, 2), State::Stopped);
    assert_up_to_date(&world, &[0, 1]);
    assert_same_records(&world, &[0, 1]);
}

/// C was added after the backup. The relay does not know it: C waits, and is let in by itself once
/// a device that holds the entry adding it was online. Then a further device can join.
#[test]
fn a_device_added_after_the_backup_is_let_in_again() {
    let mut world = some_devices(1);
    let backup = backup(&world);
    let c = world.add('C');
    world.pair(0, c, CodeKind::Scanned, false);
    world.settle();
    for at in [0, 1] {
        world.lose_network(at);
    }
    world.restore_relay(backup);
    world.pass(10 * 60);
    let status = world.devices[c].status().unwrap();
    assert_eq!(status.state, State::Waiting);
    let shown = status.error.expect("the app is told");
    assert_eq!(shown.name, "notDevice");
    assert!(shown.retry_at.is_some());
    world.regain_network(1);
    world.pass(100);
    assert_up_to_date(&world, &[1, c]);
    world.regain_network(0);
    let d = world.add('D');
    world.pair(c, d, CodeKind::Scanned, false);
    world.write(c, 1);
    world.pass(100);
    assert_up_to_date(&world, &[0, 1, c, d]);
    assert_same_records(&world, &[0, 1, c, d]);
}

/// The removed device changed the list before the removal came back. The relay takes a removal only
/// on the newest list, so it takes this one no more, and the others say so, also before they write.
#[test]
fn a_removal_that_cannot_come_back_is_told_of() {
    let mut world = some_devices(2);
    let backup = backup(&world);
    drop_the_third(&mut world, 0, false);
    world.settle();
    for at in [0, 1] {
        world.lose_network(at);
    }
    world.restore_relay(backup);
    world.restart(2);
    world.pass(5);
    let d = world.add('D');
    world.pair(2, d, CodeKind::Scanned, false);
    world.regain_network(0);
    world.pass(200);
    assert_eq!(state(&world, 0), State::Waiting);
    assert_eq!(error(&world, 0), Some("relayLostRemoval"));
    let held = world.devices[2].records();
    world.write(0, 1);
    world.pass(200);
    assert_eq!(state(&world, 0), State::Waiting);
    assert_eq!(error(&world, 0), Some("relayLostRemoval"));
    assert_eq!(world.devices[0].status().unwrap().pending_up, 1);
    assert_eq!(world.devices[2].records(), held, "C gets nothing new");
}

/// A relay that loses the same entries every minute for hours gets them less and less often. Once
/// it kept them for a while, it gets those it loses after that at once.
#[test]
fn a_relay_that_loses_the_list_again_and_again_does_not_get_it_without_pause() {
    let mut world = some_devices(2);
    let older = backup(&world);
    drop_the_third(&mut world, 0, false);
    world.settle();
    world.lose_network(1);
    world.lose_network(2);
    world.traffic.reset();
    let hours = 6;
    for _ in 0..hours * 60 {
        world.restore_relay(older.clone());
        world.pass(60);
    }
    let sent = world.traffic.of(0, Way::Up);
    let sent = sent.filter(|(name, _)| *name == "appendEntries");
    let messages: u64 = sent.map(|(_, count)| count.messages).sum();
    assert!((3..=6 + hours).contains(&messages), "{messages}");
    world.pass(3 * 60 * 60);
    world.restore_relay(older);
    let start = world.now;
    world.regain_network(2);
    world.run_until(|world| state(world, 2) == State::Stopped);
    assert!(world.now - start < 30_000);
}

/// Device `at` goes on from an older copy of its file, and makes new keys, offline. The entry
/// that adds them has seen what the list was.
fn new_keys_offline(world: &mut World, at: usize) {
    let host = world.devices[at].host.take();
    world.write(at, 2);
    world.devices[at].host = host;
    let file = world.backup(at);
    start(world, at);
    world.pass(20);
    world.lose_network(at);
    world.restore(at, &file);
    start(world, at);
    world.pass(2);
}

/// The relay's entries: the hash, the number, and whether it removes devices.
fn relay_entries(world: &World) -> Vec<(Hash, u64, bool)> {
    let sync_id = world.devices[0].host.as_ref().unwrap().sync_id().unwrap();
    let entries = world.relay.store().inner.entries(&sync_id).unwrap();
    let entries = entries.iter().map(|e| Entry::decode(&e.bytes).unwrap());
    let removes = |e: &Entry| {
        matches!(
            e.body().kind,
            Kind::RemoveDevice { .. } | Kind::Reset { .. }
        )
    };
    entries
        .map(|e| (e.hash(), e.body().number, removes(&e)))
        .collect()
}

/// B signed an entry before it heard of the removal, or of the reset, of C. After the removal the
/// relay took it; before it, it would take the removal no more. The number of B's entry is the
/// same, with a higher or a lower hash, or lower.
#[test]
fn a_removal_goes_before_an_entry_that_has_not_seen_it() {
    for (by_reset, lower) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut hash_orders = std::collections::BTreeSet::new();
        for _ in 0..12 {
            let mut world = some_devices(2);
            let older = backup(&world);
            new_keys_offline(&mut world, 1);
            if lower {
                let d = world.add('D');
                world.pair(0, d, CodeKind::Scanned, false);
            }
            let before = relay_entries(&world).len();
            drop_the_third(&mut world, 0, by_reset);
            world.settle();
            world.regain_network(1);
            world.pass(200);
            assert_eq!(state(&world, 2), State::Stopped);
            let entries = relay_entries(&world);
            let (removal, unseen) = (entries[before], entries[before + 1]);
            assert!(removal.2 && !unseen.2);
            assert_eq!((unseen.1 < removal.1, unseen.1 <= removal.1), (lower, true));
            hash_orders.insert(unseen.0 < removal.0);
            world.lose_network(1);
            world.lose_network(0);
            world.restore_relay(older);
            world.restart(2);
            world.pass(5);
            assert_eq!(state(&world, 2), State::UpToDate);
            world.regain_network(0);
            world.pass(200);
            assert_eq!(state(&world, 2), State::Stopped, "{by_reset} {lower}");
            assert_eq!(error(&world, 2), Some("deviceRemoved"));
            assert_ne!(error(&world, 0), Some("relayLostRemoval"));
            if hash_orders.len() == 2 || lower {
                break;
            }
        }
        assert!(lower || hash_orders.len() == 2, "both orders");
    }
}

/// The relay was put back twice, and took one removal in between that had not seen the other. It
/// can take only one of them again, and the devices that hold both say so.
#[test]
fn of_two_removals_that_did_not_see_each_other_one_comes_back() {
    let mut world = some_devices(3);
    let older = backup(&world);
    world.lose_network(1);
    drop_the_third(&mut world, 0, false);
    world.run_until(|world| state(world, 2) == State::Stopped);
    // D holds the first removal too, and would bring it back before the second is made.
    for at in [0, 3] {
        world.lose_network(at);
    }
    world.restore_relay(older.clone());
    world.regain_network(1);
    let (now, d) = (world.clock(1), fingerprint(&world, 3));
    host!(world, 1, |h, db| h.remove_devices(db, &[d], true, now)).unwrap();
    world.pass(20);
    world.regain_network(3);
    world.pass(200);
    assert_eq!(state(&world, 3), State::Stopped);
    world.regain_network(0);
    world.pass(200);
    assert_eq!(error(&world, 0), Some("relayLostRemoval"), "it holds both");
    world.lose_network(1);
    world.restore_relay(older);
    world.restart(2);
    world.restart(3);
    world.pass(200);
    let stopped = [2, 3].map(|at| state(&world, at) == State::Stopped);
    assert!(stopped[0] != stopped[1], "{stopped:?}");
    assert_eq!(state(&world, 0), State::Waiting);
    assert_eq!(error(&world, 0), Some("relayLostRemoval"));
}

/// A removes C and pairs another device. The relay loses both, and C changes the list: the entry
/// built on the removal waits with it, and A never says that all is well.
#[test]
fn a_removal_that_cannot_come_back_is_told_of_with_an_entry_built_on_it() {
    let mut world = some_devices(2);
    let older = backup(&world);
    drop_the_third(&mut world, 0, false);
    world.settle();
    let e = world.add('E');
    world.pair(0, e, CodeKind::Scanned, false);
    world.settle();
    for at in [0, 1, e] {
        world.lose_network(at);
    }
    world.restore_relay(older);
    world.restart(2);
    world.pass(5);
    let d = world.add('D');
    world.pair(2, d, CodeKind::Scanned, false);
    world.regain_network(0);
    world.pass(60);
    for _ in 0..2 * 60 * 60 {
        world.pass(1);
        let status = world.devices[0].status().unwrap();
        assert_ne!(status.state, State::UpToDate);
        assert_eq!(status.error.map(|e| e.name), Some("relayLostRemoval"));
    }
}

/// In the window the removed device C removes the others. They stop, and the person takes the
/// database back: a new device recovers it with the words, and resets the list without C.
#[test]
fn the_words_take_back_a_database_that_a_removed_device_took_over() {
    let mut world = some_devices(2);
    let older = backup(&world);
    drop_the_third(&mut world, 0, false);
    world.settle();
    for at in [0, 1] {
        world.lose_network(at);
    }
    world.restore_relay(older);
    world.restart(2);
    world.pass(5);
    let (now, others) = (world.clock(2), [0, 1].map(|at| fingerprint(&world, at)));
    host!(world, 2, |h, db| h.remove_devices(db, &others, true, now)).unwrap();
    world.pass(20);
    for at in [0, 1] {
        world.regain_network(at);
    }
    world.pass(100);
    for at in [0, 1] {
        assert_eq!(state(&world, at), State::Stopped);
        assert_eq!(error(&world, at), Some("deviceRemoved"));
    }
    let new = world.recover('R');
    world.settle();
    let (now, words) = (world.clock(new), PrivateKeys::from_seeds(&world.identity));
    host!(world, new, |h, db| h.reset(db, words, &[], true, now)).unwrap();
    world.pass(100);
    assert_eq!(state(&world, 2), State::Stopped);
    assert_eq!(error(&world, 2), Some("deviceRemoved"));
    let again = world.add('S');
    world.pair(new, again, CodeKind::Scanned, false);
    world.write(new, 1);
    world.settle();
    assert_up_to_date(&world, &[new, again]);
    assert_same_records(&world, &[new, again]);
}

/// A removed C, the relay lost that, and `adder` pairs a device before A is back. Returns the
/// world, with A connected again. B never heard of the removal.
fn list_changed_first(by_honest: bool) -> World {
    let mut world = some_devices(2);
    let older = backup(&world);
    world.lose_network(1);
    drop_the_third(&mut world, 0, false);
    world.settle();
    world.lose_network(0);
    world.restore_relay(older);
    world.restart(2);
    world.regain_network(1);
    world.pass(5);
    let d = world.add('D');
    let adder = if by_honest { 1 } else { 2 };
    world.pair(adder, d, CodeKind::Scanned, false);
    world.regain_network(0);
    world.pass(200);
    assert_eq!(state(&world, 0), State::Waiting);
    assert_eq!(error(&world, 0), Some("relayLostRemoval"));
    world
}

/// Also an honest device's change keeps the removal out. That device goes on with C, and shows
/// no error.
#[test]
fn an_honest_change_of_the_list_keeps_a_lost_removal_out() {
    let mut world = list_changed_first(true);
    world.write(1, 1);
    world.pass(100);
    assert_up_to_date(&world, &[1, 2, 3]);
    assert_same_records(&world, &[1, 2, 3]);
}

/// A reset by A, which holds the lost removal, is built on it and never completes. One by B, which
/// never held it, drops C. A keeps saying that its own removal is lost.
#[test]
fn a_reset_gets_through_from_a_device_that_does_not_hold_the_lost_removal() {
    let mut world = list_changed_first(false);
    let [a, b] = [0, 1].map(|at| fingerprint(&world, at));
    let words = |world: &World| PrivateKeys::from_seeds(&world.identity);
    let (now, identity) = (world.clock(0), words(&world));
    host!(world, 0, |h, db| h.reset(db, identity, &[b], true, now)).unwrap();
    for _ in 0..60 {
        world.pass(60);
        assert_ne!(state(&world, 0), State::UpToDate);
        assert_eq!(error(&world, 0), Some("relayLostRemoval"));
    }
    assert_eq!(state(&world, 2), State::UpToDate, "C is still let in");
    let (now, identity) = (world.clock(1), words(&world));
    host!(world, 1, |h, db| h.reset(db, identity, &[a], true, now)).unwrap();
    world.pass(400);
    assert_eq!(state(&world, 2), State::Stopped);
    assert_eq!(error(&world, 2), Some("deviceRemoved"));
    assert_eq!(state(&world, 1), State::UpToDate);
    assert_eq!(error(&world, 0), Some("relayLostRemoval"));
}

/// A wrote, the relay lost that, and A makes new keys, as an older copy of its file was put back.
/// What it writes from then on goes, so it does not wait.
#[test]
fn new_keys_do_not_wait_for_what_the_relay_lost_of_the_old_ones() {
    let mut world = some_devices(1);
    let older = backup(&world);
    world.write(0, 3);
    world.settle();
    let old = fingerprint(&world, 0);
    new_keys_offline(&mut world, 0);
    world.restore_relay(older);
    world.regain_network(0);
    world.pass(200);
    world.write(0, 1);
    world.pass(200);
    assert_ne!(fingerprint(&world, 0), old);
    assert_eq!(state(&world, 0), State::UpToDate);
    assert_eq!(world.devices[0].status().unwrap().pending_up, 0);
}

/// C wrote, only B got it, and the relay lost it. Then A removes C, with a cut-off below that: the
/// relay lacks nothing that counts. B gets the relay's heads before it hears of the removal.
#[test]
fn a_cutoff_explains_what_the_relay_lacks() {
    let mut world = some_devices(2);
    world.lose_network(0);
    let older = backup(&world);
    world.write(2, 2);
    world.settle();
    world.lose_network(2);
    world.restore_relay(older);
    world.pass(100);
    assert_eq!(error(&world, 1), Some("relayLostData"));
    world.lose_network(1);
    world.regain_network(0);
    drop_the_third(&mut world, 0, false);
    world.pass(200);
    world.regain_network(1);
    world.pass(20);
    assert_eq!(error(&world, 1), None);
    world.pass(100);
    assert_up_to_date(&world, &[0, 1]);
}

/// R recovered after the backup, and is the only device left. No device brings back the entry that
/// added it.
fn recovered_alone() -> (World, usize) {
    let mut world = some_devices(1);
    let older = backup(&world);
    for at in [0, 1] {
        world.lose(at);
    }
    let r = world.recover('R');
    world.settle();
    world.restore_relay(older);
    world.write(r, 1);
    world.pass(4 * 60 * 60);
    assert_eq!(state(&world, r), State::Waiting);
    assert_eq!(error(&world, r), Some("notDevice"));
    (world, r)
}

/// The words work once more on another device, which gets what the relay holds, but not what R
/// wrote.
#[test]
fn a_device_that_recovered_after_the_backup_is_replaced_by_another() {
    let (mut world, r) = recovered_alone();
    let again = world.recover('S');
    world.pass(60);
    assert_up_to_date(&world, &[again]);
    assert_ne!(world.devices[again].records(), world.devices[r].records());
    world.pass(60 * 60);
    assert_eq!(state(&world, r), State::Waiting, "nobody holds its entry");
}

/// R starts over, and keeps every record.
#[test]
fn a_device_that_recovered_after_the_backup_starts_over() {
    let (mut world, r) = recovered_alone();
    let held = world.devices[r].records();
    start_over(&mut world, r, &cairndb::sync::StartOverOptions::default());
    start(&mut world, r);
    world.settle();
    assert_up_to_date(&world, &[r]);
    let new = world.add('S');
    world.pair(r, new, CodeKind::Scanned, false);
    world.settle();
    assert_up_to_date(&world, &[r, new]);
    assert_eq!(world.devices[new].records(), held);
}
