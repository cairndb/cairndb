//! One answer to a `putBatches` is lost, and the relay took only some of its batches, as a thief
//! put junk under the first one's number (`spec/sync.md` 7.5, "A lost answer"): every write still
//! reaches the others, or the app is told.

use super::own_batch_cutoff::{told_left_out, upload_junk, upload_junk_at};
use super::random_copies::{counted, is_current};
use super::*;

/// Two writes made with [`World::write_long`] do not fit in one batch.
fn small_batches() -> SyncOptions {
    let mut options = options();
    options.max_batch_bytes = 64 << 10;
    options
}

/// A, another device and the thief T, all up to date. A wrote every record.
fn with_a_thief(other: char) -> (World, [usize; 3]) {
    let mut world = World::new(small_batches());
    let devices = [world.add('A'), world.add(other), world.add('T')];
    world.write(devices[0], KEYS.len());
    world.create(devices[0]);
    world.settle();
    for at in &devices[1..] {
        world.pair(devices[0], *at, CodeKind::Scanned, false);
        world.settle();
    }
    world.report();
    (world, devices)
}

fn made(world: &World) -> i64 {
    world.updates.values().sum()
}

/// The thief puts junk under the next numbers of B, which then sends more batches than that in one
/// request. B gives the lowest number up, and all its writes reach A, while the thief is there and
/// after it was removed.
#[test]
fn junk_under_several_numbers_in_a_row_stops_nothing() {
    for (junk, removes) in [(1, false), (2, false), (3, false), (2, true)] {
        let what = format!("junk under {junk} numbers, removes {removes}");
        println!("{what}");
        let (mut world, [a, b, thief]) = with_a_thief('B');
        world.write(b, 1);
        world.settle();
        let id = world.devices[b].db().device_id();
        world.lose_network(b);
        let now = world.clock(b);
        host!(world, b, |h, db| h.closed(db, now)).unwrap();
        for number in 2..2 + junk {
            assert!(upload_junk_at(&mut world, thief, id, number), "{what}");
        }
        for key in ["k1", "k2", "k3", "k4"] {
            world.write_long(b, key);
        }
        world.regain_network(b);
        if removes {
            world.pass(5);
            let gone = fingerprint(&world, thief);
            let now = world.clock(a);
            host!(world, a, |h, db| h.remove_devices(db, &[gone], false, now)).unwrap();
        }
        world.pass(1_200);
        let status = world.devices[b].status();
        assert_eq!(counted(&world, a), made(&world), "{what}: {status:?}");
    }
}

/// B, offline, makes three batches, comes back and leaves. With junk under the first number, a
/// leave with `anyway` goes on without them after two minutes (`spec/sync.md` 7.7), and not before.
#[test]
fn a_device_leaves_with_all_its_batches_though_one_answer_is_lost() {
    for (junk, lost) in [(false, true), (true, false), (true, true)] {
        for anyway in [false, true] {
            let what = format!("junk {junk}, lost {lost}, anyway {anyway}");
            println!("{what}");
            let (mut world, [a, b, thief]) = with_a_thief('B');
            world.write(b, 1);
            world.settle();
            let id = world.devices[b].db().device_id();
            world.lose_network(b);
            let now = world.clock(b);
            host!(world, b, |h, db| h.closed(db, now)).unwrap();
            if junk {
                upload_junk(&mut world, thief, id);
            }
            for key in ["k1", "k2", "k3"] {
                world.write_long(b, key);
            }
            let now = world.clock(b);
            host!(world, b, |h, db| h.leave(db, anyway, now)).unwrap();
            world.lose_answers_of = lost.then_some(b);
            world.regain_network(b);
            // Until the one request with all three is at the relay.
            for _ in 0..10 {
                world.turn();
                let sent = world.devices[b].db().read_sync().unwrap().sent;
                if sent.iter().any(|batch| batch.may_be_stored) {
                    break;
                }
                world.second();
            }
            world.lose_answers_of = None;
            if junk && anyway {
                world.pass(90);
                let own = fingerprint(&world, b);
                assert_eq!(is_current(&world, a, own), Some(true), "{what}");
                continue;
            }
            world.pass(1_200);
            assert_eq!(counted(&world, a), made(&world), "{what}");
        }
    }
}

/// A sealed three batches that the relay never got, and in half the runs wrote once more. Its files are copied to B,
/// which sends the batches. What is in no batch counts as one, and nothing is told twice when A's
/// keys are removed.
#[test]
fn batches_of_copied_keys_are_told_of_though_one_answer_is_lost() {
    for (lost, more) in [(false, 0_u8), (false, 1), (true, 0), (true, 1)] {
        let what = format!("lost {lost}, {more} more");
        println!("{what}");
        let (mut world, [a, c, thief]) = with_a_thief('C');
        let id = world.devices[a].db().device_id();
        let old = fingerprint(&world, a);
        world.lose_batches_of = Some(a);
        world.lose_network(a);
        for key in ["k1", "k2", "k3"] {
            world.write_long(a, key);
        }
        world.regain_network(a);
        world.pass(5);
        world.write(a, usize::from(more));
        let b = world.copy(a, 'B');
        assert_eq!(world.devices[b].db().read_sync().unwrap().sent.len(), 3);
        world.lose(a);
        world.lose_batches_of = None;
        upload_junk(&mut world, thief, id);
        world.lose_answers_of = lost.then_some(b);
        let now = world.clock(b);
        host!(world, b, |h, db| h.start(db, now)).unwrap();
        world.pass(20);
        world.lose_answers_of = None;
        world.pass(1_200);
        assert_eq!(
            counted(&world, c),
            made(&world) - 3 - i64::from(more),
            "{what}"
        );
        let now = world.clock(c);
        host!(world, c, |h, db| h.remove_devices(db, &[old], false, now)).unwrap();
        world.pass(400);
        assert_eq!(is_current(&world, b, old), Some(false), "{what}");
        assert_eq!(told_left_out(&world, b, old), 3 + u64::from(more), "{what}");
    }
}
