//! Resets, pairings, removals and writes in a random order, a relay that deletes what a snapshot
//! covers, and then every device lost: a new one recovers with the words, with all that the last
//! one had sent (`spec/sync.md` sections 7.3, 7.8 and 8.4).

use super::after_theft::assert_goes_on;
use super::flows::delete_covered;
use super::random_devices::{pick, remove};
use super::random_downloads::Random;
use super::snapshot_waits::current_header;
use super::*;

/// The number of runs comes from `CAIRNDB_RECOVERY_CASES`, 4 by default, and the first seed from
/// `CAIRNDB_RECOVERY_SEED`.
#[test]
fn the_words_bring_everything_back_whatever_was_changed_before() {
    let number = |name: &str, default| {
        let set = std::env::var(name).ok();
        set.and_then(|n| n.parse().ok()).unwrap_or(default)
    };
    let first = number("CAIRNDB_RECOVERY_SEED", 0);
    for seed in first..first + number("CAIRNDB_RECOVERY_CASES", 4) {
        // Shown when a run fails.
        println!("seed {seed}");
        random_recovery(seed);
    }
}

fn is_stopped(world: &World, at: usize) -> bool {
    world.devices[at].status().unwrap().state == State::Stopped
}

fn delete_if_covered(world: &World, at: usize) {
    if current_header(world, at).is_some() {
        delete_covered(world, at);
    }
}

fn random_recovery(seed: u64) {
    let mut random = Random(seed);
    let mut opts = options();
    opts.snapshot_transactions = 1;
    let mut world = World::new(opts);
    let first = world.add('A');
    let mut current = vec![first];
    world.write(first, 2);
    world.create(first);
    world.settle();
    for _ in 0..14 {
        let at = pick(&mut random, &current);
        let action = random.below(10);
        println!("device {at}, action {action}, of {current:?}");
        match action {
            0..=2 if current.len() < 4 => {
                let new = world.add('N');
                world.pair(at, new, CodeKind::Scanned, false);
                current.push(new);
            }
            3 => {
                let now = world.clock(at);
                let mut keep = current.clone();
                keep.retain(|&other| other != at && random.below(2) == 0);
                let kept: Vec<_> = keep.iter().map(|&k| fingerprint(&world, k)).collect();
                let identity = PrivateKeys::from_seeds(&world.identity);
                host!(world, at, |h, db| h.reset(db, identity, &kept, false, now)).unwrap();
                world.pass(200);
            }
            4 if current.len() > 1 => {
                let mut others = current.clone();
                others.retain(|&other| other != at);
                assert!(remove(&mut world, at, pick(&mut random, &others), false));
                world.pass(200);
            }
            5 | 6 => delete_if_covered(&world, at),
            _ => {
                world.write(at, 1 + random.below(3) as usize);
                world.settle();
                world.report();
                world.report();
            }
        }
        world.settle();
        current.retain(|&at| !is_stopped(&world, at));
    }
    delete_if_covered(&world, current[0]);
    // The last thing before the loss is a removal, half of the time: of the snapshot's signer too.
    let last = pick(&mut random, &current);
    let mut others = current.clone();
    others.retain(|&other| other != last);
    if !others.is_empty() && random.below(2) == 0 {
        let gone = pick(&mut random, &others);
        println!("{last} removes {gone}");
        for &other in others.iter().filter(|&&other| other != gone) {
            world.lose(other);
        }
        assert!(remove(&mut world, last, gone, false));
        world.run_until(|world| is_stopped(world, gone));
    }
    let sent = world.devices[last].records();
    for at in 0..world.devices.len() {
        if world.devices[at].host.is_some() {
            world.lose(at);
        }
    }

    let new = world.recover('R');
    let status = world.devices[new].status().unwrap();
    assert_eq!(status.state, State::UpToDate, "seed {seed}: {status:?}");
    assert_eq!(world.devices[new].records(), sent, "seed {seed}");
    assert_goes_on(&mut world, new);
}
