//! Starting over while other things go on or go wrong: random interruptions and a crash at each
//! commit of the first upload, answers for the old database, a change and a pairing under way,
//! and a key store that fails (`spec/sync.md` 7.11).

use super::after_theft::{assert_goes_on, remove_naming_nothing};
use super::crash::{Crash, watch_commits};
use super::random_downloads::Random;
use super::recovery::sync_id;
use super::start_over::{preview, shown, start_over, try_start_over, two_with_a_conflict};
use super::*;
use cairndb::sync::StartOverOptions;

/// Starts over with the default choice, which the app may not live to see done.
fn attempt(world: &mut World, at: usize) -> cairndb::Result<()> {
    let options = StartOverOptions::default();
    let token = preview(world, at, &options).token;
    try_start_over(world, at, &options, token).map(|_| ())
}

/// What the docs promise: `upToDate` with nothing pending means that all of it is sent.
fn assert_said_right(world: &World, at: usize, seed: u64) {
    let Some(status) = world.devices[at].status() else {
        return;
    };
    let db = world.devices[at].db.as_ref().unwrap();
    let held = db.version_vector().unwrap();
    let sealed = db.sealed_own_ids().unwrap();
    let unsent: u64 = sealed
        .iter()
        .map(|(id, sealed)| held.get(id).copied().unwrap_or(0) - sealed)
        .sum();
    let sent = db.read_sync().unwrap().sent.len();
    if status.pending_up == 0 && status.state != State::Stopped {
        assert_eq!((unsent, sent), (0, 0), "seed {seed}: {status:?}");
    }
}

/// A and B, and in half of the runs a thief, share a database. A starts over, and its app ends at
/// some commit; then it writes, pairs, crashes and loses its network in a random order. At the end
/// every device of the new database shows all there was.
#[allow(clippy::too_many_lines, reason = "one step after another")]
fn run(seed: u64) {
    let mut random = Random(seed);
    let mut opts = options();
    if random.below(2) == 0 {
        opts.snapshot_transactions = 1;
    }
    let mut world = World::new(opts);
    let (a, b, thief) = (world.add('A'), world.add('B'), world.add('T'));
    world.write(a, KEYS.len());
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.pair(a, thief, CodeKind::Scanned, false);
    world.settle();
    for _ in 0..2 {
        for at in [a, b, thief] {
            world.lose_network(at);
            world.write(at, 1 + random.below(5) as usize);
        }
        for at in [a, b, thief] {
            world.regain_network(at);
        }
        world.pass(70);
        world.settle();
    }
    let before = shown(&world, a);
    let theft = random.below(2) == 0;
    if theft {
        remove_naming_nothing(&mut world, thief, b);
        world.pass(5);
        remove_naming_nothing(&mut world, thief, a);
        world.pass(5);
    }
    let old = sync_id(&world, a);
    world.identity = Seeds::generate(&OsRandom).unwrap();
    world.crash = Some(Crash {
        at: a,
        commits: 2 + random.below(60) as u32,
        offline: false,
    });
    world.arm(a);
    let _ = attempt(&mut world, a);
    world.crashed(a);
    if sync_id(&world, a) == old {
        world.crash = None;
        attempt(&mut world, a).unwrap();
    }
    assert_eq!(shown(&world, a), before, "seed {seed}");
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    assert_said_right(&world, a, seed);
    let mut wrote = false;
    let mut other = None;
    let mut offline = false;
    for _ in 0..12 {
        match random.below(8) {
            0 => {
                world.write(a, 1 + random.below(3) as usize);
                wrote = true;
            }
            1 => world.restart(a),
            2 if !offline => {
                world.lose_network(a);
                offline = true;
            }
            3 => {
                world.lose_batches_of = if world.lose_batches_of.is_some() {
                    None
                } else {
                    Some(a)
                };
            }
            4 if other.is_none() && !offline && world.crash.is_none() => {
                let now = world.now;
                host!(world, a, |h, db| h.start(db, now)).unwrap();
                world.pass(3);
                let new = world.add('C');
                if world.try_pair(a, new, CodeKind::Scanned) {
                    other = Some(new);
                }
            }
            5 => {
                if let Some(other) = other
                    && world.devices[other]
                        .status()
                        .is_some_and(|s| s.state != State::Joining)
                {
                    world.write(other, 1);
                    wrote = true;
                }
            }
            6 if world.crash.is_none() => {
                world.crash = Some(Crash {
                    at: a,
                    commits: 1 + random.below(12) as u32,
                    offline: false,
                });
            }
            _ => {
                world.regain_network(a);
                offline = false;
                world.pass(1 + random.below(20));
            }
        }
        assert_said_right(&world, a, seed);
    }
    world.crash = None;
    world.lose_batches_of = None;
    world.regain_network(a);
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.pass(400);
    let last = world.add('D');
    world.pair(a, last, CodeKind::Scanned, false);
    world.pass(400);
    let mut all = vec![a, last];
    all.extend(other);
    for &at in &all {
        let status = world.devices[at].status().unwrap();
        assert_eq!(status.state, State::UpToDate, "seed {seed} {at} {status:?}");
        assert_eq!(status.pending_up, 0, "seed {seed} {at} {status:?}");
        assert_said_right(&world, at, seed);
        assert_eq!(shown(&world, at), shown(&world, a), "seed {seed} {at}");
        world.devices[at].db().check_derived_tables().unwrap();
    }
    if !wrote {
        assert_eq!(shown(&world, a), before, "seed {seed}");
    }
    assert_no_fork(&world, &all);
}

/// Part `part` of 3 of the random runs: `CAIRNDB_START_OVER_CASES` in all, 15 by default.
fn run_part(part: u64) {
    watch_commits();
    let cases = std::env::var("CAIRNDB_START_OVER_CASES").ok();
    let cases = cases.and_then(|n| n.parse().ok()).unwrap_or(15);
    for seed in (part..cases).step_by(3) {
        // Shown when a run fails.
        println!("seed {seed}");
        run((seed + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    }
}

/// The random runs, in parts that a test runner runs side by side.
mod a_first_upload_interrupted_at_random_arrives_whole {
    use super::run_part;

    #[test]
    fn part_one() {
        run_part(0);
    }

    #[test]
    fn part_two() {
        run_part(1);
    }

    #[test]
    fn part_three() {
        run_part(2);
    }
}

/// An upload and a download are under way when the person starts over; their answers come after.
#[test]
fn answers_for_the_old_database_come_after_starting_over() {
    let mut world = World::new(options());
    let (a, b) = (world.add('A'), world.add('B'));
    world.create(a);
    world.pair(a, b, CodeKind::Scanned, false);
    world.put_photo(b, "k2", &vec![2; 40_000]);
    world.settle();
    world.transfer(b);
    world.settle();
    let _ = world.read_photo(a, "k2");
    let request = world.transfer_unanswered(a);
    world.put_photo(a, "k1", &vec![1; 40_000]);
    attempt(&mut world, a).unwrap();
    let now = world.now;
    host!(world, a, |h, db| h.blob_answer(
        db,
        request.id,
        BlobAnswer::Part {
            size: 40_100,
            out_of_time: false,
            bytes: vec![0; 100]
        },
        now
    ))
    .unwrap();
    world.settle();
    world.transfer(a);
    let c = world.add('C');
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let _ = world.read_photo(c, "k1");
    world.transfer(c);
    assert_eq!(world.read_photo(c, "k1").unwrap(), vec![1; 40_000]);
}

/// A removal waits for the relay, and a pairing is under way.
#[test]
fn a_change_and_a_pairing_under_way_go_with_the_old_database() {
    let mut world = World::new(options());
    let (a, b) = (world.add('A'), world.add('B'));
    world.write(a, 5);
    world.create(a);
    world.pair(a, b, CodeKind::Scanned, false);
    world.settle();
    let now = world.now;
    host!(world, a, |h, db| h.start_pairing(
        db,
        CodeKind::Scanned,
        now
    ))
    .unwrap();
    world.lose_network(a);
    let print = fingerprint(&world, b);
    host!(world, a, |h, db| h.remove_devices(db, &[print], false, now)).unwrap();
    assert!(world.devices[a].status().unwrap().change.is_some());
    attempt(&mut world, a).unwrap();
    assert_eq!(world.devices[a].status().unwrap().change, None);
    world.regain_network(a);
    world.settle();
    assert_goes_on(&mut world, a);
}

/// The key store fails right after the commit.
#[test]
fn a_key_store_that_fails_during_it() {
    for puts in 0..4 {
        let mut world = World::new(options());
        let a = world.add('A');
        world.write(a, 5);
        world.create(a);
        world.settle();
        let before = shown(&world, a);
        let old = sync_id(&world, a);
        world.devices[a].keys.fail_after(puts);
        let result = attempt(&mut world, a);
        assert_eq!(result.is_err(), sync_id(&world, a) == old, "{puts}");
        assert_eq!(shown(&world, a), before);
        world.settle();
        world.restart(a);
        world.settle();
        assert_goes_on(&mut world, a);
    }
}

/// The app ends at each commit of the first upload of several ids in turn.
#[test]
fn a_crash_at_any_commit_of_the_first_upload_loses_nothing() {
    watch_commits();
    let mut times = 0;
    for commits in 1..80 {
        let mut world = World::new(options());
        let (a, _) = two_with_a_conflict(&mut world);
        let now = world.now;
        host!(world, a, |h, db| h.stop(db, now)).unwrap();
        start_over(&mut world, a, &StartOverOptions::default());
        let before = world.devices[a].records();
        world.crash = Some(Crash {
            at: a,
            commits,
            offline: false,
        });
        world.arm(a);
        let now = world.now;
        let _ = host!(world, a, |h, db| h.start(db, now));
        let mut crashed = world.crashed(a);
        for _ in 0..40 {
            world.pass(1);
            crashed |= world.crash.is_none();
        }
        world.crash = None;
        world.pass(200);
        let status = world.devices[a].status().unwrap();
        assert_eq!(
            (status.state, status.pending_up),
            (State::UpToDate, 0),
            "{commits}: {status:?}"
        );
        assert_eq!(world.devices[a].records(), before, "{commits}");
        let c = world.add('C');
        world.pair(a, c, CodeKind::Scanned, false);
        world.pass(200);
        assert_eq!(world.devices[c].records(), before, "{commits}");
        assert_same_log(&world, &[a, c]);
        assert_no_fork(&world, &[a, c]);
        if !crashed {
            break;
        }
        times += 1;
    }
    assert!(times > 5);
}
