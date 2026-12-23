//! Devices that write, go offline, restart, are removed and are added, in a random order: they
//! end with the same records and nothing waiting (`spec/sync.md` sections 6.5, 7.5 and 7.7).

use super::random_downloads::Random;
use super::*;

impl World {
    /// Device `at` loses the network, with what was on its way.
    fn lose_network(&mut self, at: usize) {
        let now = self.now;
        self.relay.close(at as u64, now);
        self.devices[at].offline = true;
        self.devices[at].down.clear();
        *self.devices[at].wire.borrow_mut() = Wire::default();
        host!(self, at, |h, db| h.closed(db, now)).unwrap();
    }

    /// Device `at` has the network again: it connects when it next tries.
    fn regain_network(&mut self, at: usize) {
        self.devices[at].offline = false;
    }
}

/// A, offline, removes C, which starts epoch 2 for A and B; B pairs D meanwhile, so D has the
/// key of epoch 1 only. D's write cannot be sealed before a device that holds epoch 2's key
/// learns that D lacks it: D's report says so although the write waits, and D is not up to
/// date meanwhile (6.5, "Grants", and 8.1).
#[test]
fn a_device_that_lacks_the_current_key_gets_it_while_its_write_waits() {
    let mut world = World::new(options());
    let (a, b, c, d) = (
        world.add('A'),
        world.add('B'),
        world.add('C'),
        world.add('D'),
    );
    world.write(a, 1);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    world.report();
    let now = world.now;
    let fc = fingerprint(&world, c);
    world.lose_network(a);
    host!(world, a, |h, db| h.remove_devices(db, &[fc], now)).unwrap();
    world.pair(b, d, CodeKind::Scanned, false);
    world.settle();
    world.regain_network(a);
    world.pass(3);
    world.write(d, 1);
    world.pass(1);
    let shown = world.devices[d].status().unwrap();
    assert!(
        shown.pending_up == 0 || shown.state != State::UpToDate,
        "{shown:?}"
    );
    world.pass(180);
    assert_eq!(world.devices[d].status().unwrap().pending_up, 0);
    world.settle();
    assert_same_records(&world, &[a, b, d]);
}

/// A, offline, removes C while B takes in a later write of C's and writes after it: A and B
/// both set that write aside, and wait for nothing (6.6).
#[test]
fn a_write_that_saw_a_removed_devices_cut_write_is_set_aside_everywhere() {
    let mut world = World::new(options());
    let (a, b, c) = (world.add('A'), world.add('B'), world.add('C'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let (now, fc) = (world.now, fingerprint(&world, c));
    world.lose_network(a);
    host!(world, a, |h, db| h.remove_devices(db, &[fc], now)).unwrap();
    world.write(c, 1);
    world.settle();
    world.write(b, 1);
    world.settle();
    world.regain_network(a);
    world.pass(200);
    for at in [a, b] {
        let status = world.devices[at].status().unwrap();
        assert_eq!(status.state, State::UpToDate, "{status:?}");
        assert_eq!(status.waiting_for.transactions, 0, "{status:?}");
    }
    assert_same_records(&world, &[a, b]);
    // A restart keeps it so, for what comes after as well.
    world.restart(a);
    world.write(b, 1);
    world.pass(5);
    assert_eq!(
        world.devices[a].status().unwrap().waiting_for.transactions,
        0
    );
    assert_same_records(&world, &[a, b]);
}

/// D joins a list with a removed device, whose batches below the cut-off are accepted only once
/// the one after each is: D fetches them again by itself, and takes in what saw them (6.6).
#[test]
fn a_device_joins_a_list_with_a_removed_device() {
    let mut world = World::new(options());
    let (a, b, c, d) = (
        world.add('A'),
        world.add('B'),
        world.add('C'),
        world.add('D'),
    );
    world.write(a, 1);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.pair(a, c, CodeKind::Scanned, false);
    for _ in 0..5 {
        world.write(c, 1);
        world.settle();
        world.write(b, 1);
        world.settle();
    }
    let (now, fc) = (world.now, fingerprint(&world, c));
    host!(world, a, |h, db| h.remove_devices(db, &[fc], now)).unwrap();
    world.settle();
    world.pair(b, d, CodeKind::Scanned, false);
    world.restart(d);
    world.pass(5);
    let status = world.devices[d].status().unwrap();
    assert_eq!(status.state, State::UpToDate, "{status:?}");
    assert_eq!(status.pending_down, 0, "{status:?}");
    assert_same_records(&world, &[a, b, d]);
}

/// Whatever the order, every device still current ends with the same records and nothing
/// waiting.
///
/// The number of runs comes from `CAIRNDB_DEVICE_CASES`, 5 by default, and the first seed from
/// `CAIRNDB_DEVICE_SEED`.
#[test]
fn devices_that_come_and_go_end_with_the_same_records() {
    let number = |name: &str, default| {
        std::env::var(name)
            .ok()
            .and_then(|n| n.parse().ok())
            .unwrap_or(default)
    };
    let first = number("CAIRNDB_DEVICE_SEED", 0);
    for seed in first..first + number("CAIRNDB_DEVICE_CASES", 5) {
        // Shown when a run fails.
        println!("seed {seed}");
        random_devices(seed);
    }
}

/// Whether device `at`'s list holds `gone`'s keys, and what `gone` did to the list: the
/// devices it added and those it removed.
fn has_seen(
    world: &World,
    at: usize,
    gone: usize,
    added: &[(usize, usize)],
    removed: &[(usize, usize)],
) -> bool {
    let list = world.devices[at].status().unwrap().devices;
    let shows = |device: usize, current: Option<bool>| {
        let print = fingerprint(world, device);
        list.iter()
            .any(|d| d.fingerprint == print && current.is_none_or(|current| d.current == current))
    };
    let by = |pairs: &[(usize, usize)]| {
        let of: Vec<usize> = pairs.iter().filter(|p| p.0 == gone).map(|p| p.1).collect();
        of
    };
    shows(gone, Some(true))
        && by(added).into_iter().all(|new| shows(new, None))
        && by(removed).into_iter().all(|old| shows(old, Some(false)))
}

fn random_devices(seed: u64) {
    const STEPS: usize = 40;
    let mut random = Random(seed);
    let mut world = World::new(options());
    let mut current = vec![world.add('A')];
    world.write(0, 2);
    world.create(0);
    world.settle();
    for name in ['B', 'C'] {
        let new = world.add(name);
        world.pair(0, new, CodeKind::Scanned, false);
        current.push(new);
    }
    // The device whose removal of another may not have reached the relay: no second removal
    // goes meanwhile, so no two devices remove each other.
    let mut last_remover = None;
    // Which device added and which removed each: a removal that has not seen what its target
    // did leaves the list needing a reset (6.4), so the one that removes must have seen it.
    let mut added = vec![(0, 1), (0, 2)];
    let mut removed: Vec<(usize, usize)> = Vec::new();
    for _ in 0..STEPS {
        let pick = |random: &mut Random, from: &[usize]| {
            from[usize::try_from(random.below(from.len() as u64)).unwrap()]
        };
        let at = pick(&mut random, &current);
        match random.below(20) {
            0..=7 => world.write(at, 1 + random.below(3) as usize),
            8..=10 if world.devices[at].offline => world.regain_network(at),
            8..=10 => world.lose_network(at),
            11 | 12 => world.restart(at),
            13 if last_remover.is_none() && current.len() > 2 => {
                let from: Vec<usize> = current.iter().copied().filter(|&i| i != at).collect();
                let gone = pick(&mut random, &from);
                let print = fingerprint(&world, gone);
                let known = has_seen(&world, at, gone, &added, &removed);
                let now = world.now;
                if known && host!(world, at, |h, db| h.remove_devices(db, &[print], now)).is_ok() {
                    current.retain(|&i| i != gone);
                    last_remover = Some(at);
                    removed.push((at, gone));
                }
            }
            // A device that still joins cannot add another.
            14 | 15
                if current.len() < 5
                    && !world.devices[at].offline
                    && world.devices[at].status().unwrap().state != State::Joining =>
            {
                let new = world.add(char::from(b'A' + world.devices.len() as u8));
                world.pair(at, new, CodeKind::Scanned, false);
                current.push(new);
                added.push((at, new));
            }
            _ => world.pass(1 + random.below(90)),
        }
        if let Some(at) = last_remover
            && !world.devices[at].offline
        {
            world.pass(3);
            last_remover = None;
        }
    }
    for at in 0..world.devices.len() {
        world.regain_network(at);
    }
    world.pass(1_200);
    for &at in &current {
        let status = world.devices[at].status().unwrap();
        assert_eq!(
            status.state,
            State::UpToDate,
            "seed {seed}, {at}: {status:?}"
        );
        assert_eq!(status.pending_up, 0, "seed {seed}, {at}: {status:?}");
        assert_eq!(status.pending_down, 0, "seed {seed}, {at}: {status:?}");
        assert_eq!(
            status.waiting_for.transactions, 0,
            "seed {seed}, {at}: {status:?}"
        );
    }
    assert_same_records(&world, &current);
}
