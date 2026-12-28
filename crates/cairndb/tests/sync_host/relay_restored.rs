//! A relay whose operator put back an older backup of its store (`spec/sync.md` section 7.5, "A
//! relay that lost data"): the device list comes back by itself, and no device says that it is up
//! to date while the relay takes none of its writes.

use super::snapshot_waits::{assert_up_to_date, current_header, delete_covered_and};
use super::start_over::start_over;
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

/// Device `at` starts syncing with the database it holds.
fn start(world: &mut World, at: usize) {
    let now = world.clock(at);
    host!(world, at, |h, db| h.start(db, now)).unwrap();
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
    world.restore_relay(older);
    world.pass(100);
    assert_eq!(state(&world, 0), State::Waiting);
    let old = fingerprint(&world, 0);
    new_keys_offline(&mut world, 0);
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
