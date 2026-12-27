//! Removals, leaves and resets that wait until they lose nothing (`spec/sync.md` sections 6.3,
//! 7.7 and 7.8): asked for offline, at the same time on two devices, while a thief writes, and
//! with the app ending at any commit.

use super::crash::{self, Crash};
use super::snapshot_waits::{
    assert_up_to_date, current_header, delete_covered_and, with_a_snapshot,
};
use super::*;

/// What device `at` is asked to change and what that waits for.
fn change(world: &World, at: usize) -> Option<(ChangeKind, ChangeWait)> {
    let change = world.devices[at].status().unwrap().change?;
    Some((change.kind, change.waits_for))
}

fn remove(world: &mut World, at: usize, gone: usize) {
    let (now, print) = (world.clock(at), fingerprint(world, gone));
    host!(world, at, |h, db| h.remove_devices(
        db,
        &[print],
        false,
        now
    ))
    .unwrap();
}

fn leave(world: &mut World, at: usize, anyway: bool) {
    let now = world.clock(at);
    host!(world, at, |h, db| h.leave(db, anyway, now)).unwrap();
}

fn is_stopped(world: &World, at: usize) -> bool {
    world.devices[at].status().unwrap().state == State::Stopped
}

/// A device that creates the database, and `more` that it added, up to date.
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

/// The old phone signed the current snapshot, the relay deleted what it covers, and the old
/// phone pairs the new one and is asked to leave before that has loaded anything. It leaves once
/// the new one has everything, which a further device then joins from, whether a third device
/// stays or not.
#[test]
fn an_old_phone_leaves_once_the_new_one_has_everything() {
    for others in [false, true] {
        let (mut world, [a, b, new]) = with_a_snapshot();
        delete_covered_and(&world, a, 0);
        let signer = current_header(&world, a).unwrap().body().signer;
        let (old, other) = if fingerprint(&world, a) == signer {
            (a, b)
        } else {
            (b, a)
        };
        if !others {
            remove(&mut world, old, other);
            world.pass(5);
            assert!(is_stopped(&world, other));
        }
        // The new phone loses the network and its app closes before its download ends.
        world.endless_snapshots_of = Some(new);
        world.pair(old, new, CodeKind::Scanned, false);
        world.lose_network(new);
        world.restart(new);
        world.endless_snapshots_of = None;
        assert!(world.devices[new].records().iter().all(Option::is_none));
        leave(&mut world, old, false);
        world.pass(200);
        if !others {
            let waits = Some((ChangeKind::Leave, ChangeWait::OtherDevice));
            assert_eq!(change(&world, old), waits);
            world.restart(old);
            world.pass(200);
            assert_eq!(change(&world, old), waits, "after a restart");
        }
        world.regain_network(new);
        world.pass(400);
        assert!(is_stopped(&world, old), "{others}");
        let mut stay = vec![new];
        stay.extend(others.then_some(other));
        assert_up_to_date(&world, &stay);
        let written = world.devices[new].records().into_iter().flatten().count();
        assert_eq!(written, 5, "{others}");
        let second = world.add('D');
        world.pair(new, second, CodeKind::Scanned, false);
        world.pass(600);
        stay.push(second);
        assert_up_to_date(&world, &stay);
    }
}

/// A new phone that has loaded nothing is asked to remove the only device that holds the
/// records, while the relay has deleted batches and has no snapshot, as its signer was removed.
/// It waits until it has loaded: with that device gone, nothing could give it the records.
#[test]
fn a_new_phone_removes_the_last_full_device_only_once_it_has_loaded() {
    let (mut world, [a, b, new]) = with_a_snapshot();
    delete_covered_and(&world, a, 0);
    let signer = current_header(&world, a).unwrap().body().signer;
    let (old, other) = if fingerprint(&world, a) == signer {
        (a, b)
    } else {
        (b, a)
    };
    world.endless_snapshots_of = Some(new);
    world.pair(old, new, CodeKind::Scanned, false);
    world.lose_network(new);
    world.restart(new);
    world.endless_snapshots_of = None;
    // The other device makes no snapshot in the seconds before it goes offline.
    world.options.snapshot_transactions = 1_000;
    world.restart(other);
    remove(&mut world, other, old);
    world.pass(5);
    assert!(is_stopped(&world, old));
    world.lose_network(other);

    remove(&mut world, new, other);
    world.regain_network(new);
    // Longer than the relay refuses a cut-off that is too low.
    world.pass(1_500);
    let waits = Some((ChangeKind::Remove, ChangeWait::Loading));
    assert_eq!(change(&world, new), waits);
    world.options.snapshot_transactions = 1;
    world.restart(other);
    world.regain_network(other);
    world.pass(400);
    assert!(is_stopped(&world, other));
    assert_up_to_date(&world, &[new]);
    let written = world.devices[new].records().into_iter().flatten().count();
    assert_eq!(written, 5);
}

/// With reports an hour apart, as they are by default, a device that leaves is told within a few
/// minutes that another holds everything (8.1, "When").
#[test]
fn a_leave_does_not_wait_for_the_report_interval() {
    let mut opts = options();
    opts.report_interval = SyncOptions::default().report_interval;
    let mut world = World::new(opts);
    let [a, b] = ['A', 'B'].map(|name| world.add(name));
    world.write(a, 2);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.pass(10);
    world.write(a, 1);
    leave(&mut world, a, false);
    world.pass(200);
    assert!(is_stopped(&world, a), "{:?}", change(&world, a));
    assert_up_to_date(&world, &[b]);
    let written = world.devices[b].records().into_iter().flatten().count();
    assert_eq!(written, 3);
}

/// The last device waits, since no other can report; its person can give the leave up, or leave
/// all the same.
#[test]
fn the_last_device_can_stay_or_leave_anyway() {
    for stays in [true, false] {
        let mut world = some_devices(0);
        leave(&mut world, 0, false);
        world.pass(400);
        let waits = Some((ChangeKind::Leave, ChangeWait::OtherDevice));
        assert_eq!(change(&world, 0), waits);
        if stays {
            let now = world.now;
            host!(world, 0, |h, db| h.cancel_change(db, now)).unwrap();
            world.write(0, 1);
            world.settle();
            assert_eq!(change(&world, 0), None);
        } else {
            leave(&mut world, 0, true);
            world.pass(5);
            assert!(is_stopped(&world, 0));
        }
    }
}

/// A and B are asked to remove one another at the same moment, connected or not: the relay takes
/// one of the two, and the other device learns that it was removed.
#[test]
fn of_two_devices_that_remove_each_other_one_stays() {
    for offline in [false, true] {
        let mut world = some_devices(2);
        for at in [0, 1] {
            if offline {
                world.lose_network(at);
            }
            world.write(at, 1);
        }
        remove(&mut world, 0, 1);
        remove(&mut world, 1, 0);
        for at in [0, 1] {
            world.regain_network(at);
        }
        world.pass(60);
        let (stays, gone): (Vec<_>, Vec<_>) =
            [0, 1].into_iter().partition(|&at| !is_stopped(&world, at));
        assert_eq!((stays.len(), gone.len()), (1, 1), "{offline}");
        assert_eq!(change(&world, stays[0]), None);
        assert_eq!(change(&world, gone[0]), None);
        assert_up_to_date(&world, &[stays[0], 2]);
    }
}

/// B removes C while A removes B: whichever the relay takes first, A and D stay and show the
/// same, and no device waits.
#[test]
fn a_device_removed_while_it_removes_another() {
    for by_b_first in [false, true] {
        let mut world = some_devices(3);
        let (a, b, c, d) = (0, 1, 2, 3);
        world.write(b, 1);
        world.write(c, 1);
        if by_b_first {
            remove(&mut world, b, c);
            remove(&mut world, a, b);
        } else {
            remove(&mut world, a, b);
            remove(&mut world, b, c);
        }
        world.pass(60);
        assert!(is_stopped(&world, b));
        let mut stay = vec![a, d];
        stay.extend((!is_stopped(&world, c)).then_some(c));
        assert_up_to_date(&world, &stay);
        for at in stay {
            assert_eq!(change(&world, at), None);
        }
    }
}

/// A thief's device writes without pause, and adds a device of its own: both are removed within
/// moments, and what they wrote before stays.
#[test]
fn a_thief_that_writes_without_pause_is_removed() {
    let mut world = some_devices(2);
    let (a, b, thief) = (0, 1, 2);
    for _ in 0..5 {
        world.write(thief, 3);
        world.pass(1);
    }
    let accomplice = world.add('D');
    world.pair(thief, accomplice, CodeKind::Scanned, false);
    for gone in [thief, accomplice] {
        remove(&mut world, a, gone);
    }
    let mut seconds = 0;
    while !(is_stopped(&world, thief) && is_stopped(&world, accomplice)) {
        seconds += 1;
        assert!(seconds < 60, "{:?}", change(&world, a));
        for at in [thief, accomplice] {
            if !is_stopped(&world, at) {
                world.write(at, 3);
            }
        }
        world.pass(1);
    }
    println!("removed after {seconds} seconds");
    world.pass(60);
    assert_up_to_date(&world, &[a, b]);
}

/// A thief whose device is still current removes B, naming a batch of B far before its last. A
/// reset that drops the thief names what A holds of B instead: with that cut-off, what B had sent
/// after it would stay set aside on every device.
#[test]
fn a_reset_brings_back_what_a_current_thief_cut_off() {
    let mut world = some_devices(2);
    let (a, b, thief) = (0, 1, 2);
    world.lose_network(thief);
    let (now, print) = (world.clock(thief), fingerprint(&world, b));
    host!(world, thief, |h, db| h.remove_devices(
        db,
        &[print],
        true,
        now
    ))
    .unwrap();
    world.write(b, 1);
    world.settle();
    let sent = world.devices[a].records();
    world.regain_network(thief);
    world.pass(5);
    assert!(is_stopped(&world, b));
    let now = world.clock(a);
    let identity = PrivateKeys::from_seeds(&world.identity);
    host!(world, a, |h, db| h.reset(db, identity, &[], false, now)).unwrap();
    world.pass(5);
    assert!(is_stopped(&world, thief));
    assert_eq!(change(&world, a), None);
    assert_eq!(world.devices[a].records(), sent);
}

/// The app of the device that was asked ends at each commit in turn, from the call until the
/// relay has the entry: the change is still pending then, or made, and ends made once.
#[test]
fn a_change_cut_off_at_any_commit_is_made_once() {
    crash::watch_commits();
    for kind in [ChangeKind::Remove, ChangeKind::Leave, ChangeKind::Reset] {
        for offline in [false, true] {
            let mut ended = false;
            for commits in 1..60 {
                if cut_off_at(kind, commits, offline) {
                    assert!(commits > 2, "{kind:?} is kept, then made");
                    ended = true;
                    break;
                }
            }
            assert!(ended, "{kind:?} takes less than 60 commits");
        }
    }
}

/// One such case; `true` when the change was over before commit `commits`.
fn cut_off_at(kind: ChangeKind, commits: u32, offline: bool) -> bool {
    let mut world = some_devices(2);
    let (a, b, c) = (0, 1, 2);
    world.write(c, 1);
    world.settle();
    if offline {
        world.lose_network(a);
        world.write(a, 1);
    }
    world.crash = Some(Crash {
        at: a,
        commits,
        offline: false,
    });
    let (now, fc, fb) = (world.now, fingerprint(&world, c), fingerprint(&world, b));
    let identity = || PrivateKeys::from_seeds(&world.identity);
    let words = identity();
    let ask = |world: &mut World| {
        host!(world, a, |h, db| match kind {
            ChangeKind::Remove => h.remove_devices(db, &[fc], false, now),
            ChangeKind::Leave => h.leave(db, false, now),
            _ => h.reset(db, words, &[fb], false, now),
        })
        .is_ok()
    };
    world.arm(a);
    let taken = ask(&mut world);
    let cut_off = world.crashed(a);
    let shown = format!("{kind:?}, commit {commits}, offline {offline}");
    assert!(cut_off || taken, "{shown}");
    if cut_off && change(&world, a).is_none() {
        // Not kept: the person sees that nothing is pending. The first commit keeps it.
        return false;
    }
    world.regain_network(a);
    for _ in 0..10 {
        if matches!(change(&world, a), Some((_, ChangeWait::Words))) {
            let (now, identity) = (world.now, PrivateKeys::from_seeds(&world.identity));
            host!(world, a, |h, db| h.send_reset(db, identity, now)).unwrap();
        }
        world.pass(1);
    }
    let over = world.crash.take().is_some();
    world.pass(if kind == ChangeKind::Leave { 130 } else { 5 });
    let (gone, stay) = if kind == ChangeKind::Leave {
        (a, [b, c])
    } else {
        (c, [a, b])
    };
    assert!(is_stopped(&world, gone), "{shown}");
    assert_up_to_date(&world, &stay);
    for at in [a, b, c] {
        assert_eq!(change(&world, at), None, "{shown}");
    }
    let entries = world.devices[b].status().unwrap().devices;
    assert_eq!(entries.iter().filter(|d| d.current).count(), 2, "{shown}");
    over
}

/// Two devices remove a lost one at the same moment, so the relay refuses one of the removals and
/// takes no new device for half a minute. A phone paired in that time gets the keys all the same,
/// with the entry that adds it (7.5).
#[test]
fn a_phone_paired_right_after_a_crossed_removal_gets_its_keys() {
    let mut world = some_devices(2);
    let (a, b, lost) = (0, 1, 2);
    remove(&mut world, a, lost);
    remove(&mut world, b, lost);
    world.pass(3);
    assert!(is_stopped(&world, lost));
    let new = world.add('D');
    let start = world.now;
    world.pair(a, new, CodeKind::Scanned, false);
    assert!(world.now - start > 20_000, "the relay made it wait");
    world.pass(200);
    assert_up_to_date(&world, &[a, b, new]);
    assert_same_records(&world, &[a, b, new]);
}

/// A device that alone is online after the relay's operator put back a backup from before it added
/// another: the relay lacks that entry, and nothing but the device list shows it.
fn with_an_older_relay() -> World {
    let mut world = some_devices(1);
    let backup = world.relay.store().inner.clone();
    let lost = world.add('C');
    world.pair(0, lost, CodeKind::Scanned, false);
    world.settle();
    world.lose_network(1);
    world.lose_network(lost);
    world.restore_relay(backup);
    world.pass(5);
    world
}

/// The relay refuses what is built on an entry it lacks with `unknownParent`: the device sends
/// that entry first, then the new device's, at once (7.5, "Order").
#[test]
fn a_phone_pairs_on_a_relay_put_back_from_a_backup() {
    let mut world = with_an_older_relay();
    let new = world.add('D');
    let start = world.now;
    world.pair(0, new, CodeKind::Scanned, false);
    assert!(world.now - start < 20_000, "nothing waits");
    world.pass(200);
    assert_up_to_date(&world, &[0, new]);
    assert_same_records(&world, &[0, new]);
}

#[test]
fn a_removal_goes_to_a_relay_put_back_from_a_backup() {
    for reset in [false, true] {
        let mut world = with_an_older_relay();
        let (a, b, lost) = (0, 1, 2);
        let (now, keep) = (world.clock(a), fingerprint(&world, b));
        if reset {
            let words = PrivateKeys::from_seeds(&world.identity);
            host!(world, a, |h, db| h.reset(db, words, &[keep], true, now)).unwrap();
        } else {
            remove(&mut world, a, lost);
        }
        world.pass(200);
        assert_eq!(change(&world, a), None, "reset {reset}");
        world.regain_network(b);
        world.regain_network(lost);
        world.pass(200);
        assert!(is_stopped(&world, lost));
        assert_up_to_date(&world, &[a, b]);
        assert_same_records(&world, &[a, b]);
    }
}
