//! A relay whose operator put back an older backup of its store (`spec/sync.md` section 7.5, "A
//! relay that lost data"): the device list comes back by itself, and no device says that it is up
//! to date while the relay takes none of its writes.

use super::snapshot_waits::{assert_up_to_date, current_header, delete_covered_and};
use super::*;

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

/// Device `at` removes device 2, or resets the database without it.
fn drop_the_third(world: &mut World, at: usize, by_reset: bool) {
    let (now, other, gone) = (
        world.clock(at),
        fingerprint(world, 1 - at),
        fingerprint(world, 2),
    );
    if by_reset {
        let words = PrivateKeys::from_seeds(&world.identity);
        host!(world, at, |h, db| h.reset(db, words, &[other], true, now)).unwrap();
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

/// Device `at` holds batches of its own that the relay lost, and says so, before it writes, after,
/// and after a restart.
fn assert_says_what_is_lost(world: &mut World, at: usize) {
    for step in ["restored", "wrote", "restarted"] {
        match step {
            "wrote" => world.write(at, 2),
            "restarted" => world.restart(at),
            _ => {}
        }
        world.pass(200);
        let status = world.devices[at].status().unwrap();
        assert_eq!(status.state, State::Waiting, "{at} {step}: {status:?}");
        assert_eq!(error(world, at), Some("relayLostData"), "{at} {step}");
        assert_eq!(status.pending_up > 0, step != "restored", "{at} {step}");
    }
}

/// Both wrote after the backup. Whoever is online, each says that the relay lost its writes, and
/// that the new ones do not go.
#[test]
fn a_device_says_that_the_relay_lost_its_writes() {
    for online in [vec![0], vec![1], vec![0, 1]] {
        let mut world = some_devices(1);
        world.write(1, 1);
        world.settle();
        let backup = backup(&world);
        world.write(0, 3);
        world.write(1, 1);
        world.settle();
        for at in [0, 1] {
            if !online.contains(&at) {
                world.lose_network(at);
            }
        }
        world.restore_relay(backup);
        for at in online {
            assert_says_what_is_lost(&mut world, at);
        }
    }
}

/// A store from before the current snapshot, from before the relay deleted what that covers, and
/// from after.
#[test]
fn a_relay_put_back_around_a_snapshot_is_told_of() {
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
        assert_says_what_is_lost(&mut world, a);
        // B lost nothing of its own unless the store is from before it wrote, and goes on.
        let own = if before_snapshot {
            State::Waiting
        } else {
            State::UpToDate
        };
        assert_eq!(state(&world, b), own);
        assert_eq!(error(&world, b), Some("relayLostData"));
    }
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
    assert_eq!(error(&world, 0), Some("relayLostData"));
    let held = world.devices[2].records();
    world.write(0, 1);
    world.pass(200);
    assert_eq!(state(&world, 0), State::Waiting);
    assert_eq!(error(&world, 0), Some("relayLostData"));
    assert_eq!(world.devices[0].status().unwrap().pending_up, 1);
    assert_eq!(world.devices[2].records(), held, "C gets nothing new");
}

/// A relay that loses the same entries every minute for hours gets them less and less often.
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
}
