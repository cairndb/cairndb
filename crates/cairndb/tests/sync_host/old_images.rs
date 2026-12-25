//! A machine put back from an old image, or copied, after the relay deleted batches that a snapshot
//! covers and the image lacks (`spec/sync.md` section 7.9): it goes on under new keys, from the
//! snapshot. What it made reaches the others once, and it tells nothing as sent that was not.

use super::copied_files::{made, start};
use super::crash::{Crash, watch_commits};
use super::random_copies::counted;
use super::snapshot_waits::{assert_up_to_date, current_header, delete_covered_and};
use super::*;
use cairndb_core::{SyncChange, SyncMeta};
use cairndb_sync::protocol::SyncState;

/// What A had not sent when its machine was copied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unsent {
    Nothing,
    /// Three updates in no batch.
    Unsealed,
    /// Two updates in a batch that the relay did not get, and one after them.
    Sealed,
}

/// A and C sync, and A's machine is copied to each of `names`. A goes on: a snapshot covers what it
/// sent since, and the relay deletes that. Gives A, C and the copies, which are not started.
fn after_images(unsent: Unsent, names: &str) -> (World, [usize; 2], Vec<usize>) {
    let mut options = options();
    options.snapshot_transactions = 1;
    let mut world = World::new(options);
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, KEYS.len());
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    match unsent {
        Unsent::Nothing => {}
        Unsent::Unsealed => {
            world.lose_network(a);
            world.write(a, 3);
        }
        Unsent::Sealed => {
            world.lose_batches_of = Some(a);
            world.write(a, 2);
            world.pass(5);
            world.lose_network(a);
            world.lose_batches_of = None;
            world.write(a, 1);
        }
    }
    let id = world.devices[a].db().device_id();
    let copies: Vec<usize> = names
        .chars()
        .map(|name| world.copy_machine(a, name))
        .collect();
    for &at in &copies {
        world.devices[at].offline = true;
    }
    let sealed = batches_under(&world, c, id).len() as u64;
    start(&mut world, a);
    for _ in 0..2 {
        world.write(a, 2);
        world.settle();
    }
    world.write(c, 1);
    world.settle();
    world.report();
    world.report();
    let header = current_header(&world, a).expect("a snapshot");
    let covered = header.body().frontier[&id].0;
    assert!(covered > sealed, "{covered} covered, {sealed} at the copy");
    delete_covered_and(&world, a, 0);
    (world, [a, c], copies)
}

/// Each update of any device is on each of `devices` once, and they say that all is well.
fn assert_all_count_once(world: &World, devices: &[usize], what: &str) {
    println!("{what}");
    for &at in devices {
        let status = world.devices[at].status();
        assert_eq!(counted(world, at), made(world), "{what}, {at}: {status:?}");
    }
    assert_up_to_date(world, devices);
}

#[test]
fn an_old_image_goes_on_from_the_snapshot_and_its_updates_arrive() {
    for unsent in [Unsent::Nothing, Unsent::Unsealed, Unsent::Sealed] {
        for writes in [0, 1] {
            let (mut world, [a, c], copies) = after_images(unsent, "B");
            let b = copies[0];
            let old = fingerprint(&world, b);
            if writes > 0 {
                world.write(b, writes);
            }
            start(&mut world, b);
            world.pass(400);
            let what = format!("{unsent:?}, {writes} written");
            assert_all_count_once(&world, &[a, b, c], &what);
            assert_ne!(fingerprint(&world, b), old, "{what}");
            world.write(b, 2);
            world.write(a, 2);
            world.pass(200);
            assert_all_count_once(&world, &[a, b, c], &what);
        }
    }
}

/// A's machine is copied to B with three unsent updates. A sends those and is gone, a snapshot
/// covers them, and the relay deleted them. B made `writes` updates more and is not started. Gives
/// B, C and the keys that A and B share.
fn image_with_shared_updates(writes: usize) -> (World, [usize; 2], [u8; 32]) {
    let mut options = options();
    options.snapshot_transactions = 1;
    let mut world = World::new(options);
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, KEYS.len());
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    world.lose_network(a);
    world.write(a, 3);
    let id = world.devices[a].db().device_id();
    let b = world.copy_machine(a, 'B');
    world.devices[b].offline = true;
    let sealed = batches_under(&world, c, id).len() as u64;
    start(&mut world, a);
    world.pass(60);
    world.report();
    world.report();
    let header = current_header(&world, a).expect("a snapshot");
    assert!(header.body().frontier[&id].0 > sealed);
    delete_covered_and(&world, a, 0);
    let old = fingerprint(&world, a);
    world.lose(a);
    world.write(b, writes);
    (world, [b, c], old)
}

/// The other copy sent what both held and nothing more, so the image holds all that the snapshot
/// has under the old keys. The person then removes those: the updates still count, once.
#[test]
fn shared_updates_stay_when_the_old_keys_of_an_image_are_removed() {
    for at_once in [false, true] {
        let (mut world, [b, c], old) = image_with_shared_updates(1);
        start(&mut world, b);
        let what = format!("removed at once: {at_once}");
        for _ in 0..600 {
            if fingerprint(&world, b) != old {
                break;
            }
            world.pass(1);
        }
        assert_ne!(fingerprint(&world, b), old, "{what}");
        if !at_once {
            world.pass(600);
        }
        let now = world.clock(b);
        host!(world, b, |h, db| h.remove_devices(db, &[old], false, now)).unwrap();
        world.pass(1_200);
        assert_all_count_once(&world, &[b, c], &what);
        world.write(b, 1);
        world.pass(200);
        assert_all_count_once(&world, &[b, c], &what);
        let cutoffs = world.devices[b].status().unwrap().devices;
        assert!(
            cutoffs.iter().all(|d| d.fingerprint != old || !d.current),
            "{what}"
        );
    }
}

/// With nothing of its own, the image makes the very batch that the other copy sent: the snapshot
/// shows it as its own, so its keys stay and all of it counts once.
#[test]
fn an_image_that_makes_the_same_batch_keeps_its_keys() {
    let (mut world, [b, c], old) = image_with_shared_updates(0);
    start(&mut world, b);
    world.pass(600);
    assert_eq!(fingerprint(&world, b), old);
    assert_all_count_once(&world, &[b, c], "the same batch");
}

/// While the image is not judged, nothing that it holds alone counts as sent.
#[test]
fn updates_of_an_old_image_wait_while_the_snapshot_does_not_come() {
    let (mut world, [a, c], copies) = after_images(Unsent::Nothing, "B");
    let b = copies[0];
    world.hostile = Hostile::GoneAfterOne;
    start(&mut world, b);
    world.write(b, 1);
    world.pass(1_000);
    let status = world.devices[b].status().unwrap();
    assert!(status.pending_up > 0, "{status:?}");
    world.hostile = Hostile::No;
    world.pass(8_000);
    assert_all_count_once(&world, &[a, b, c], "the snapshot came");
}

/// The same image is put back a second time, on a third machine.
#[test]
fn the_same_image_put_back_twice_makes_no_update_count_twice() {
    for unsent in [Unsent::Nothing, Unsent::Unsealed, Unsent::Sealed] {
        let (mut world, [a, c], copies) = after_images(unsent, "BD");
        for &at in &copies {
            start(&mut world, at);
            world.write(at, 1);
            world.pass(400);
        }
        let all = [a, c, copies[0], copies[1]];
        assert_all_count_once(&world, &all, &format!("{unsent:?}"));
    }
}

/// Three changes of keys that others could cause were made within a day: the next one waits until
/// the first of them is a day old, and comes without anything the person does.
#[test]
fn an_old_image_goes_on_by_itself_once_a_day_is_over() {
    const DAY: u64 = 24 * 60 * 60 * 1_000;
    for unsent in [Unsent::Nothing, Unsent::Unsealed, Unsent::Sealed] {
        let (mut world, [a, c], copies) = after_images(unsent, "B");
        let b = copies[0];
        let old = fingerprint(&world, b);
        let first_change = world.now;
        let db = world.devices[b].db.as_mut().unwrap();
        let kept = db.read_sync().unwrap();
        let mut state = SyncState::decode(kept.meta(SyncMeta::State).unwrap()).unwrap();
        state.gave_up_at = vec![first_change; 3];
        let state = state.encode();
        let change = SyncChange::Meta(SyncMeta::State, Some(&state));
        db.write_sync(&[change]).unwrap();
        world.devices[b].offline = false;
        world.restart(b);
        world.write(b, 1);
        world.pass(400);
        let waits = |world: &World, what: &str| {
            let status = world.devices[b].status().unwrap();
            assert!(status.pending_up > 0, "{unsent:?}, {what}: {status:?}");
            assert_ne!(status.state, State::UpToDate, "{unsent:?}, {what}");
            let is_told = |notice: &Notice| matches!(notice, Notice::ForkSuspected { .. });
            assert!(status.notices.iter().any(is_told), "{unsent:?}, {what}");
            assert_eq!(fingerprint(world, b), old, "{unsent:?}, {what}");
        };
        waits(&world, "at first");
        world.now = first_change + DAY - 60_000;
        world.pass(50);
        waits(&world, "just before the day is over");
        world.pass(1_000);
        assert_ne!(fingerprint(&world, b), old, "{unsent:?}");
        assert_all_count_once(&world, &[a, b, c], &format!("{unsent:?}"));
    }
}

/// The relay stored A's batches, the answers were lost, and a snapshot of C covers them before A
/// asks again: they are A's own, so its keys stay and all of it counts once.
#[test]
fn batches_deleted_before_their_answer_came_are_taken_as_sent() {
    let mut options = options();
    options.snapshot_transactions = 1;
    let mut world = World::new(options);
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, KEYS.len());
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let (id, keys) = (world.devices[a].db().device_id(), fingerprint(&world, a));
    world.lose_answers_of = Some(a);
    world.write(a, 2);
    world.pass(5);
    world.lose_network(a);
    world.lose_answers_of = None;
    let sent = batches_under(&world, c, id).len() as u64;
    assert!(world.devices[a].status().unwrap().pending_up > 0);
    world.write(c, 1);
    world.settle();
    world.report();
    world.report();
    let header = current_header(&world, c).expect("a snapshot");
    assert_eq!(header.body().frontier[&id].0, sent);
    delete_covered_and(&world, c, 0);
    world.write(a, 1);
    world.regain_network(a);
    world.pass(400);
    assert_all_count_once(&world, &[a, c], "answers lost");
    assert_eq!(fingerprint(&world, a), keys);
    let notices = world.devices[a].status().unwrap().notices;
    assert!(notices.is_empty(), "{notices:?}");
}

/// The app ends at each commit from the image's first exchange on.
#[test]
fn an_app_that_ends_while_an_old_image_is_judged_counts_all_once() {
    end_at_each_commit(Unsent::Unsealed);
}

#[test]
fn an_app_that_ends_while_an_old_image_with_a_batch_is_judged_counts_all_once() {
    end_at_each_commit(Unsent::Sealed);
}

fn end_at_each_commit(unsent: Unsent) {
    watch_commits();
    for commits in 1..120 {
        let (mut world, [a, c], copies) = after_images(unsent, "B");
        let b = copies[0];
        world.write(b, 1);
        world.crash = Some(Crash {
            at: b,
            commits,
            offline: false,
        });
        start(&mut world, b);
        world.pass(600);
        assert_all_count_once(&world, &[a, b, c], &format!("ended at commit {commits}"));
        if world.crash.is_some() {
            println!("{commits} commits");
            return;
        }
    }
    panic!("it takes fewer commits");
}
