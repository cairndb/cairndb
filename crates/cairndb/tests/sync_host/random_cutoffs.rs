//! A thief's device removes the person's, naming a random last batch, true or made up, and the
//! person's resets and removals come in a random order. The last reset keeps no other device: it
//! names no batch below what any device holds and the relay had, unless one of the person's own
//! entries named less, and a number that nobody holds goes (`spec/sync.md` section 7.8 step 4).

use super::after_theft::{assert_goes_on, try_naming};
use super::flows::delete_covered;
use super::random_devices::{pick, remove};
use super::random_downloads::Random;
use super::recovery::{has_loaded, sync_id};
use super::snapshot_waits::current_header;
use super::*;
use cairndb_sync::device_list::LastBatch;

/// The number of runs comes from `CAIRNDB_CUTOFF_CASES`, 6 by default, and the first seed from
/// `CAIRNDB_CUTOFF_SEED`.
#[test]
fn a_reset_never_lowers_a_cut_off_below_what_anyone_holds() {
    let number = |name: &str, default| {
        let set = std::env::var(name).ok();
        set.and_then(|n| n.parse().ok()).unwrap_or(default)
    };
    let first = number("CAIRNDB_CUTOFF_SEED", 0);
    for seed in first..first + number("CAIRNDB_CUTOFF_CASES", 6) {
        // Shown when a run fails.
        println!("seed {seed}");
        let is_lowered = random_cutoffs(seed);
        // One of the default seeds, so that every run of this test has the case.
        assert!(is_lowered || seed != 4, "seed 4 lowers a cut-off");
    }
}

/// The last batch of each device id that a device, the relay or its snapshot has. A batch the
/// relay never took is not counted.
fn last_anywhere(world: &mut World, at: usize) -> BTreeMap<DeviceId, u64> {
    let id = sync_id(world, at);
    let mut last = world.relay.store().inner.batch_heads(&id).unwrap();
    let mut held: Vec<(DeviceId, u64)> = Vec::new();
    for device in &mut world.devices {
        let kept = device.db().read_sync().unwrap();
        held.extend(
            kept.batches
                .iter()
                .map(|batch| (batch.device, batch.number)),
        );
    }
    if let Some(header) = current_header(world, at) {
        let frontier = &header.body().frontier;
        held.extend(frontier.iter().map(|(id, (number, _))| (*id, *number)));
    }
    for (id, number) in held {
        let most = last.entry(id).or_default();
        *most = number.max(*most);
    }
    last
}

/// The lowest number that a reset, or a removal by `maker`, named for each device id.
fn lowest_named(entries: &[Entry], maker: Fingerprint) -> BTreeMap<DeviceId, u64> {
    let mut lowest = BTreeMap::new();
    for entry in entries {
        let cutoffs = match &entry.body().kind {
            Kind::Reset { cutoffs, .. } => cutoffs,
            Kind::RemoveDevice { cutoffs, .. } if entry.body().signer == maker => cutoffs,
            _ => continue,
        };
        for (id, last) in cutoffs {
            let least = lowest.entry(*id).or_insert(last.number);
            *least = last.number.min(*least);
        }
    }
    lowest
}

fn entries(world: &World, id: &SyncId) -> Vec<Entry> {
    let entries = world.relay.store().inner.entries(id).unwrap();
    let decoded = entries.iter().map(|e| Entry::decode(&e.bytes).unwrap());
    decoded.collect()
}

fn reset(world: &mut World, at: usize, keep: &[usize]) {
    let keep: Vec<_> = keep.iter().map(|&k| fingerprint(world, k)).collect();
    let now = world.clock(at);
    let identity = PrivateKeys::from_seeds(&world.identity);
    host!(world, at, |h, db| h.reset(db, identity, &keep, true, now)).unwrap();
    world.pass(200);
    let status = world.devices[at].status().unwrap();
    assert_eq!(status.change, None, "{status:?}");
}

/// A thief's device removed the person's first one, which wrote as `own_id`.
struct Theft {
    world: World,
    thief: usize,
    /// The person's other devices.
    others: [usize; 2],
    id: SyncId,
    own_id: DeviceId,
    /// The last batch of `own_id` that the relay has.
    head: u64,
    /// The one the thief named.
    named: u64,
}

fn theft(random: &mut Random) -> Theft {
    let mut opts = options();
    if random.below(2) == 0 {
        opts.snapshot_transactions = 1;
    }
    let mut world = World::new(opts);
    let [first, thief, b, c] = ['A', 'T', 'B', 'C'].map(|name| world.add(name));
    world.write(first, 1);
    world.create(first);
    world.settle();
    for new in [thief, b, c] {
        world.pair(first, new, CodeKind::Scanned, false);
        world.settle();
    }
    for _ in 0..random.below(6) {
        let writer = pick(random, &[first, first, b, thief]);
        world.write(writer, 1);
        world.settle();
    }
    // Some devices miss the last writes of the one that is removed.
    let mut away = vec![b, c];
    away.retain(|_| random.below(3) == 0);
    for &at in &away {
        world.lose_network(at);
    }
    for _ in 0..=random.below(3) {
        world.write(first, 1);
        world.pass(5);
    }
    world.report();
    world.report();

    let id = sync_id(&world, first);
    let own_id = world.devices[first].db().device_id();
    let head = world.relay.store().inner.batch_heads(&id).unwrap()[&own_id];
    let named = match random.below(4) {
        0 => 1 + random.below(head),
        1 => head + 1,
        2 => head + 2 + random.below(5),
        _ => 1_000_000,
    };
    println!("the thief names {named}, the last is {head}, {away:?} away");
    let gone = fingerprint(&world, first);
    let naming = |_: &DeviceId| LastBatch {
        number: named,
        hash: Some([9; 32]),
    };
    let mut tries = 0;
    while !try_naming(&mut world, thief, gone, naming) {
        tries += 1;
        assert!(tries < 30, "the relay takes it after ten minutes");
        world.pass(60);
    }
    world.lose(first);
    world.pass(20);
    if current_header(&world, thief).is_some() && random.below(2) == 0 {
        println!("the relay deletes what the snapshot covers");
        delete_covered(&world, thief);
    }
    for at in away {
        world.regain_network(at);
    }
    world.pass(100);
    Theft {
        world,
        thief,
        others: [b, c],
        id,
        own_id,
        head,
        named,
    }
}

/// The person's devices reset, keeping some others, remove the thief's device and write. Those
/// of the person's that are left.
fn random_changes(
    world: &mut World,
    theft: (usize, [usize; 2]),
    random: &mut Random,
) -> Vec<usize> {
    let (thief, [b, c]) = theft;
    let mut current = vec![thief, b, c];
    for _ in 0..random.below(5) {
        let mut person = current.clone();
        person.retain(|&at| at != thief);
        let at = pick(random, &person);
        match random.below(5) {
            0 | 1 => {
                let mut keep = current.clone();
                keep.retain(|&other| other != at && random.below(3) > 0);
                if keep.is_empty() {
                    continue;
                }
                println!("{at} resets, keeps {keep:?}");
                reset(world, at, &keep);
            }
            2 if current.contains(&thief) => {
                println!("{at} removes the thief's device");
                assert!(remove(world, at, thief, true));
                world.pass(100);
            }
            _ => {
                world.write(at, 1);
                world.pass(60);
            }
        }
        current.retain(|&at| world.devices[at].status().unwrap().state != State::Stopped);
    }
    current.retain(|&at| at != thief);
    current
}

/// One run; whether the last reset lowered a cut-off.
fn random_cutoffs(seed: u64) -> bool {
    let mut random = Random(seed);
    let Theft {
        mut world,
        thief,
        others,
        id,
        own_id,
        head,
        named,
    } = theft(&mut random);
    let person = random_changes(&mut world, (thief, others), &mut random);

    // The last reset, by a device that has all of it, or by a new one that has to load it.
    let other_bytes = random.below(4) == 0;
    let mut bad = u64::MAX;
    let maker = if other_bytes || random.below(3) == 0 {
        for at in [thief, others[0], others[1]] {
            world.lose(at);
        }
        if other_bytes {
            bad = 1 + random.below(head);
            serve_other_bytes(&world, &id, own_id, bad);
        }
        let new = world.add('N');
        let identity = PrivateKeys::from_seeds(&world.identity);
        world.start_recovery(new, identity, None);
        world.pass(400);
        // With other bytes it may never load; the person then goes on without what is missing.
        assert!(other_bytes || has_loaded(&world, new), "seed {seed}");
        new
    } else {
        pick(&mut random, &person)
    };
    let there = last_anywhere(&mut world, maker);
    let lowest = lowest_named(&entries(&world, &id), fingerprint(&world, maker));
    println!("{maker} resets, keeps none");
    reset(&mut world, maker, &[]);
    let stored = entries(&world, &id);
    let Kind::Reset { cutoffs, .. } = &stored.last().unwrap().body().kind else {
        panic!("seed {seed}: the reset is made");
    };
    let mut is_lowered = false;
    for (device, cutoff) in cutoffs {
        let mut most = there.get(device).copied().unwrap_or(0);
        if *device == own_id {
            // Nothing from there on can be proven.
            most = most.min(bad - 1);
        }
        let before = lowest.get(device).copied();
        let told = format!("seed {seed}: {cutoff:?}, last {most}, named {before:?}");
        // What cannot be proven goes when the person says so, unless an entry of theirs named it.
        if !other_bytes || before.is_some() {
            assert!(cutoff.number >= most.min(before.unwrap_or(most)), "{told}");
        }
        if !other_bytes {
            assert!(cutoff.number <= most, "{told}");
        }
        if before.is_some_and(|before| cutoff.number < before) {
            println!("lowered: {told}");
            is_lowered = true;
            let notices = world.devices[maker].status().unwrap().notices;
            let all = before.map(|before| before - cutoff.number);
            let is_told = notices
                .iter()
                .any(|notice| matches!(notice, Notice::BatchesLeftOut { batches, .. } if all.is_some_and(|all| *batches >= all)));
            assert!(is_told, "{told}: {notices:?}");
        }
    }
    if !other_bytes && named > head {
        assert_goes_on(&mut world, maker);
    }
    is_lowered
}

fn serve_other_bytes(world: &World, id: &SyncId, device: DeviceId, number: u64) {
    let batch = world.relay.store().inner.batch(id, &device, number);
    if let Some(mut batch) = batch.unwrap() {
        println!("the relay serves other bytes for batch {number}");
        *batch.last_mut().unwrap() ^= 1;
        let mut changed = world.changed.borrow_mut();
        changed.batches.insert((device, number), batch);
    }
}
