//! Two copies of one machine use the same keys (`spec/sync.md` section 7.9): what one of them must
//! see of the other's batches before it counts its own writes as sent, also when a thief holds the
//! copy.

use super::copied_files::{made, start, three_unsent};
use super::crash::{Crash, watch_commits};
use super::damaged_content::database_key;
use super::own_batch_cutoff::{told_left_out, upload};
use super::random_copies::counted;
use super::recovery::sync_id;
use super::snapshot_waits::assert_up_to_date;
use super::*;
use cairndb_sync::batch::{Batch, Content, Packing};
use cairndb_sync::keys::EpochKeys;

/// The batch that whoever copied A's machine makes next: A's transactions `from` to `to` after the
/// last batch, naming `previous` or that batch.
fn made_with_copied_keys(
    world: &mut World,
    [a, c]: [usize; 2],
    (from, to): (usize, usize),
    (number, previous): (u64, Option<[u8; 32]>),
) -> Vec<u8> {
    let sync_id = sync_id(world, a);
    let db = world.devices[a].db();
    let id = db.device_id();
    let batches = db.read_sync().unwrap().batches;
    let last = batches.iter().rfind(|batch| batch.device == id).unwrap();
    let (hash, after) = (last.hash, last.last);
    let held = db.version_vector().unwrap();
    let mut vector: BTreeMap<DeviceId, u64> = held.keys().map(|id| (*id, u64::MAX)).collect();
    vector.insert(id, after);
    let page = db.entries_page(&vector, None, 1 << 20).unwrap();
    let transactions: Vec<Vec<u8>> = page.entries[from..to]
        .iter()
        .map(|entry| entry.as_bytes().to_vec())
        .collect();
    let mut keys = EpochKeys::new(sync_id);
    keys.insert(1, database_key(world, c, a));
    let packing = Packing {
        compress: false,
        padding_minimum: 4_096,
    };
    let signed = Batch::sign(
        sync_id,
        id,
        number,
        previous.unwrap_or(hash),
        Content::pack(transactions, packing),
        &world.device_keys(a),
        &OsRandom,
    )
    .unwrap();
    let key = keys.of_epoch(1).next().unwrap();
    let batch_key = keys.batch_key(key, 1);
    signed.seal(1, &batch_key, 4_096, &OsRandom).unwrap()
}

fn next_number(world: &World, [a, c]: [usize; 2]) -> u64 {
    let id = world.devices[a].db.as_ref().unwrap().device_id();
    batches_under(world, c, id).len() as u64 + 1
}

/// How often `at` told that another copy uses its keys.
fn told_of_a_copy(world: &World, at: usize) -> usize {
    let notices = world.devices[at].status().unwrap().notices;
    let copied = |notice: &&Notice| matches!(notice, Notice::Equivocation { .. });
    notices.iter().filter(copied).count()
}

/// Whoever has the copied keys sends A's own unsent updates in a batch that no other device takes
/// in: it names another batch before it, or leaves an update out. A does not count them as sent.
#[test]
fn updates_in_a_batch_that_no_device_takes_in_are_not_sent() {
    for (previous, from) in [(Some([7; 32]), 0), (None, 1)] {
        let (mut world, devices) = three_unsent();
        let [a, c] = devices;
        let number = next_number(&world, devices);
        let object = made_with_copied_keys(&mut world, devices, (from, 3), (number, previous));
        assert!(upload(&mut world, c, object));
        world.regain_network(a);
        world.pass(400);
        world.write(a, 1);
        world.pass(100);
        let what = format!("previous {previous:?}, from {from}");
        let counts = [a, c].map(|at| counted(&world, at));
        assert_eq!(counts, [made(&world); 2], "{what}");
        // The batch itself stays at the relay, where nobody takes it in.
        let status = world.devices[a].status().unwrap();
        assert_eq!(
            (status.pending_up, told_of_a_copy(&world, a)),
            (0, 1),
            "{what}"
        );
    }
}

/// The thief goes on sending the updates that A holds, again and again: A has new keys soon.
#[test]
fn batches_that_repeat_updates_do_not_hold_new_keys_off() {
    let (mut world, devices) = three_unsent();
    let [a, c] = devices;
    let old = fingerprint(&world, a);
    let first = next_number(&world, devices);
    let batches: Vec<Vec<u8>> = (0..200)
        .map(|n| made_with_copied_keys(&mut world, devices, (0, 1), (first + n, None)))
        .collect();
    world.regain_network(a);
    for object in batches {
        upload(&mut world, c, object);
        world.pass(1);
    }
    assert_ne!(fingerprint(&world, a), old);
    world.pass(400);
    let counts = [a, c].map(|at| counted(&world, at));
    assert_eq!(counts, [made(&world); 2]);
    // Of the first one, and of the first that names a batch it does not follow.
    assert_eq!(told_of_a_copy(&world, a), 2);
}

/// A sends what both copies held in several requests, and B meets the first ones before A sent the
/// rest.
#[test]
fn updates_that_a_copy_sends_in_several_requests_count_once() {
    let mut options = options();
    options.max_batch_bytes = 64 << 10;
    let mut world = World::new(options);
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, KEYS.len());
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    world.lose_network(a);
    for at in 0..120 {
        world.write_long(a, KEYS[at % KEYS.len()]);
    }
    let b = world.copy_machine(a, 'B');
    start(&mut world, b);
    // B is online and has sent nothing yet when A sends.
    world.lose_batches_of = Some(b);
    start(&mut world, a);
    for _ in 0..400 {
        world.second();
        world.turn();
        world.lose_batches_of = None;
    }
    world.write(b, 1);
    world.pass(400);
    let counts = [a, b, c].map(|at| counted(&world, at));
    assert_eq!(counts, [made(&world); 3]);
    assert_up_to_date(&world, &[a, b, c]);
}

/// The file is copied twice, each time with updates that were not sent, and the person removes both
/// old keys at once: both copies' updates go on.
#[test]
fn updates_under_two_old_keys_removed_together_all_arrive() {
    let (mut world, [a, c]) = three_unsent();
    let first = fingerprint(&world, a);
    let b = world.copy(a, 'B');
    world.lose(a);
    start(&mut world, b);
    world.write(b, 1);
    world.pass(60);
    let second = fingerprint(&world, b);
    assert_ne!(first, second);
    world.lose_network(b);
    world.write(b, 2);
    let d = world.copy(b, 'D');
    world.lose(b);
    start(&mut world, d);
    world.write(d, 1);
    world.pass(60);
    let now = world.clock(d);
    host!(world, d, |h, db| h.remove_devices(
        db,
        &[first, second],
        false,
        now
    ))
    .unwrap();
    world.pass(600);
    let told = [first, second].map(|old| told_left_out(&world, d, old));
    let counts = [c, d].map(|at| counted(&world, at));
    assert_eq!(counts, [made(&world); 2], "told {told:?}");
    assert_eq!(told, [0; 2]);
    assert_up_to_date(&world, &[c, d]);
}

/// The app ends at each commit of a copied machine while it meets the other copy's batches by
/// fetching them, compares them, and takes new keys.
#[test]
fn an_app_that_ends_while_a_copied_machine_compares_counts_all_once() {
    end_at_each_commit(false);
}

/// The same, when it meets them as the relay refuses its own.
#[test]
fn an_app_that_ends_after_a_conflict_with_a_copy_counts_all_once() {
    end_at_each_commit(true);
}

fn end_at_each_commit(is_sealed: bool) {
    watch_commits();
    for commits in 1..150 {
        let (mut world, [a, c]) = three_unsent();
        if is_sealed {
            // The relay gets none of it.
            world.lose_batches_of = Some(a);
            world.regain_network(a);
            world.pass(20);
            world.lose_network(a);
            world.write(a, 2);
        }
        let b = world.copy_machine(a, 'B');
        world.lose_batches_of = None;
        start(&mut world, a);
        world.write(a, 1);
        world.pass(60);
        world.write(b, 1);
        world.crash = Some(Crash {
            at: b,
            commits,
            offline: false,
        });
        start(&mut world, b);
        world.pass(600);
        let counts = [a, b, c].map(|at| counted(&world, at));
        let what = format!("ended at commit {commits}");
        assert_eq!(counts, [made(&world); 3], "{what}");
        assert_up_to_date(&world, &[a, b, c]);
        if world.crash.is_some() {
            println!("{commits} commits");
            return;
        }
    }
    panic!("it takes fewer commits");
}
