//! A device whose files are copied with updates that it has not sent, in each of the ways a copy
//! comes to be: the whole machine, a second file on the same machine, or the file alone. Both
//! copies may go on, go offline, lose what they send or its answers, restart, and remove the keys
//! they shared; or the first one is gone. No update ever counts twice. What was made on a device
//! that is still there counts, and so do the updates that both copies held, unless a device tells
//! of it (`spec/sync.md` section 7.9).

use super::crash::{Crash, watch_commits};
use super::own_batch_cutoff::told_left_out;
use super::random_copies::{counted, is_current};
use super::random_downloads::Random;
use super::snapshot_waits::assert_up_to_date;
use super::*;

/// The number of runs comes from `CAIRNDB_MACHINE_CASES`, 16 by default, and the first seed from
/// `CAIRNDB_MACHINE_SEED`.
#[test]
fn every_update_of_a_copied_machine_counts_once_or_is_told_of() {
    let number = |name: &str, default| {
        let set = std::env::var(name).ok();
        set.and_then(|n| n.parse().ok()).unwrap_or(default)
    };
    watch_commits();
    let first = number("CAIRNDB_MACHINE_SEED", 0);
    let mut failed = Vec::new();
    for seed in first..first + number("CAIRNDB_MACHINE_CASES", 16) {
        let run = std::panic::AssertUnwindSafe(|| random_machine(seed));
        if std::panic::catch_unwind(run).is_err() {
            failed.push(seed);
        }
    }
    assert!(failed.is_empty(), "seeds {failed:?}");
}

/// How the copy came to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    Machine,
    SameMachine,
    File,
}

struct Machines {
    world: World,
    how: How,
    /// A, its copy B, and C.
    devices: [usize; 3],
    /// The keys that A and B shared.
    old: Fingerprint,
    /// The updates made before the copy, and how many of them the relay had.
    shared: i64,
    sure: i64,
    goes_on: bool,
    /// The most updates that a device said only its file holds, and the most in one batch that
    /// waited for the relay.
    only_here: i64,
    largest: i64,
}

impl Machines {
    /// Notes what the devices hold now that a notice may tell of later.
    fn look(&mut self) {
        for at in [self.devices[0], self.devices[1]] {
            let device = &self.world.devices[at];
            let notices = device.status().map(|status| status.notices);
            for notice in notices.unwrap_or_default() {
                if let Notice::OnlyInThisCopy { changes, .. } = notice {
                    self.only_here = self.only_here.max(i64::try_from(changes).unwrap());
                }
            }
            let Some(db) = &device.db else {
                continue;
            };
            for sent in db.read_sync().unwrap().sent {
                let transactions = i64::try_from(sent.transactions).unwrap();
                self.largest = self.largest.max(transactions);
            }
        }
    }
}

fn made_by(world: &World, at: usize) -> i64 {
    let made = world.updates_by.iter();
    made.filter(|((by, _), _)| *by == at).map(|(_, n)| n).sum()
}

fn start(world: &mut World, at: usize) {
    let now = world.clock(at);
    host!(world, at, |h, db| h.start(db, now)).unwrap();
}

/// Updates of `at`: small ones, or long ones that fill a batch each.
fn write(world: &mut World, at: usize, random: &mut Random) {
    for _ in 0..=random.below(3) {
        if random.below(3) == 0 {
            world.write_long(at, KEYS[random.below(KEYS.len() as u64) as usize]);
        } else {
            world.write(at, 1);
        }
    }
}

/// Now one of the devices loses its batches or the answers to them, or none does.
fn lose_some(world: &mut World, at: usize, random: &mut Random) {
    world.lose_batches_of = None;
    world.lose_answers_of = None;
    match random.below(3) {
        0 => world.lose_batches_of = Some(at),
        1 => world.lose_answers_of = Some(at),
        _ => {}
    }
}

/// A wrote every record and C has them. Then A wrote more, which may be sealed and may have reached
/// the relay, and is copied.
fn copied(random: &mut Random) -> Machines {
    let mut options = options();
    options.max_batch_bytes = 64 << 10;
    let mut world = World::new(options);
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, KEYS.len());
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    world.write(a, random.below(3) as usize);
    world.settle();
    let (old, sure) = (fingerprint(&world, a), made_by(&world, a));
    match random.below(4) {
        0 => {}
        1 => lose_some(&mut world, a, random),
        _ => world.lose_network(a),
    }
    for _ in 0..random.below(4) {
        write(&mut world, a, random);
        world.pass(random.below(40));
    }
    let shared = made_by(&world, a);
    let (how, b) = match random.below(5) {
        0..=2 => (How::Machine, world.copy_machine(a, 'B')),
        3 => (How::SameMachine, world.copy_sharing_record(a, 'B')),
        _ => (How::File, world.copy(a, 'B')),
    };
    world.lose_batches_of = None;
    world.lose_answers_of = None;
    world.devices[a].offline = random.below(3) == 0;
    world.devices[b].offline = random.below(3) == 0;
    let goes_on = random.below(4) > 0;
    println!("{how:?}, A goes on: {goes_on}, {sure} sure, {shared} shared");
    if goes_on {
        start(&mut world, a);
    } else {
        world.lose(a);
    }
    start(&mut world, b);
    Machines {
        world,
        how,
        devices: [a, b, c],
        old,
        shared,
        sure,
        goes_on,
        only_here: 0,
        largest: 1,
    }
}

fn random_machine(seed: u64) {
    println!("seed {seed}");
    let mut random = Random(seed);
    let mut m = copied(&mut random);
    let [a, b, c] = m.devices;
    for step in 0..20 {
        m.look();
        let world = &mut m.world;
        let at = if m.goes_on && random.below(2) == 0 {
            a
        } else {
            b
        };
        let action = random.below(12);
        println!("step {step}: {at} does {action}");
        match action {
            0..=2 => write(world, at, &mut random),
            3 => world.write(c, 1),
            4 if world.devices[at].offline => world.regain_network(at),
            4 => world.lose_network(at),
            5 => world.restart(at),
            6 => lose_some(world, at, &mut random),
            7 if !uses(world, &m.devices, m.goes_on, m.old) => {
                let now = world.clock(at);
                let taken = host!(world, at, |h, db| h.remove_devices(
                    db,
                    &[m.old],
                    false,
                    now
                ));
                println!("removes the old keys: {}", taken.is_ok());
            }
            8 => {
                // Its app ends at one of its next commits.
                world.crash = Some(Crash {
                    at,
                    commits: 1 + u32::try_from(random.below(12)).unwrap(),
                    offline: world.devices[at].offline,
                });
                world.pass(1 + random.below(60));
                world.crash = None;
            }
            _ => world.pass(1 + random.below(60)),
        }
    }
    settle_down(&mut m);
    m.look();
    check(&m, seed);
}

/// Whether A or B still uses the keys `old`.
fn uses(world: &World, [a, b, _]: &[usize; 3], goes_on: bool, old: Fingerprint) -> bool {
    fingerprint(world, *b) == old || goes_on && fingerprint(world, *a) == old
}

fn settle_down(m: &mut Machines) {
    m.look();
    let [a, b, _] = m.devices;
    let world = &mut m.world;
    world.lose_batches_of = None;
    world.lose_answers_of = None;
    world.regain_network(a);
    world.regain_network(b);
    world.pass(1_200);
    // Each copy meets the other's batches once it writes.
    for at in [b, a] {
        if world.devices[at].host.is_some()
            && world.devices[at].status().unwrap().state != State::Stopped
        {
            world.write(at, 1);
            world.pass(200);
        }
    }
    world.pass(400);
    // The person removes the keys that nobody uses, on B.
    if !uses(world, &m.devices, m.goes_on, m.old) && is_current(world, b, m.old) == Some(true) {
        let now = world.clock(b);
        host!(world, b, |h, db| h.remove_devices(db, &[m.old], false, now)).unwrap();
        world.pass(400);
    }
}

fn check(m: &Machines, seed: u64) {
    let ([a, b, c], world) = (m.devices, &m.world);
    let is_out = |at: usize| world.devices[at].status().unwrap().state == State::Stopped;
    let here = [a, b].into_iter().filter(|at| *at == b || m.goes_on);
    let current: Vec<usize> = here.filter(|at| !is_out(*at)).chain([c]).collect();
    assert_up_to_date(world, &current);
    assert_same_records(world, &current);
    let counts = counted(world, c);
    let made: i64 = world.updates.values().sum();
    // Those of a device that is gone or was removed may be lost, but not what both held.
    let by = |at: &usize| made_by(world, *at) - if *at == a { m.shared } else { 0 };
    let must = m.shared + current.iter().map(by).sum::<i64>();
    let statuses = [a, b].map(|at| world.devices[at].status());
    let told: u64 = current
        .iter()
        .map(|at| told_left_out(world, *at, m.old))
        .sum();
    println!("{counts} of {made} count, {must} must, told {told}");
    // A notice counts batches. One tells of all that only a file held, the others of a batch each.
    let told = i64::try_from(told).unwrap();
    let told = if told > 0 {
        m.only_here + told * m.largest
    } else {
        0
    };
    let least = must - told.min(m.shared - m.sure);
    assert!(
        (least..=made).contains(&counts),
        "seed {seed}, {:?}: {counts} of {made} count, at least {least} must: {statuses:?}",
        m.how
    );
}
