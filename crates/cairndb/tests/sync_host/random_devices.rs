//! Devices that write, go offline, restart, crash, are removed, are added and are kept or left out
//! by resets, in a random order, with clocks that jump and a relay that deletes what a snapshot
//! covers: they end with the same records and nothing waiting (`spec/sync.md` sections 6.5, 7.5,
//! 7.7, 7.8 and 8.4). At every step, what each of them holds loads into an empty database as a
//! snapshot (`spec/storage.md` section 5.9).

use super::crash::{self, Crash};
use super::random_downloads::Random;
use super::*;
use cairndb::SnapshotLoad;

/// In milliseconds.
const DAY: u64 = 24 * 60 * 60 * 1000;

impl World {
    /// Device `at` loses the network, with what was on its way.
    pub(crate) fn lose_network(&mut self, at: usize) {
        let now = self.now;
        self.relay.close(at as u64, now);
        self.devices[at].offline = true;
        self.devices[at].down.clear();
        *self.devices[at].wire.borrow_mut() = Wire::default();
        let clock = self.clock(at);
        host!(self, at, |h, db| h.closed(db, clock)).unwrap();
    }

    /// Device `at` has the network again: it connects when it next tries.
    pub(crate) fn regain_network(&mut self, at: usize) {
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

/// A, offline, removes C, whose two later writes B took in; B's reset keeps A and C, and later B
/// removes C again. C's writes were set aside on A, and count there as on B after that: with
/// a restart of A in between or none, and with a further write of C or none (6.6).
#[test]
fn a_device_removed_kept_by_a_reset_and_removed_again_ends_the_same_everywhere() {
    for (restarts, writes) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut world = World::new(options());
        let (a, b, c) = (world.add('A'), world.add('B'), world.add('C'));
        world.write(a, 1);
        world.create(a);
        world.settle();
        world.pair(a, b, CodeKind::Scanned, false);
        world.pair(a, c, CodeKind::Scanned, false);
        world.write(c, 1);
        world.settle();
        world.report();
        let (now, fa, fc) = (world.now, fingerprint(&world, a), fingerprint(&world, c));
        world.lose_network(a);
        host!(world, a, |h, db| h.remove_devices(db, &[fc], now)).unwrap();
        for _ in 0..2 {
            world.write(c, 1);
            world.settle();
        }
        world.regain_network(a);
        world.pass(5);
        let identity = PrivateKeys::from_seeds(&world.identity);
        let now = world.now;
        host!(world, b, |h, db| h.reset(db, identity, &[fa, fc], now)).unwrap();
        world.pass(5);
        // Refused as removed meanwhile, C logs in once a day (7.8).
        world.now += DAY;
        world.pass(5);
        if restarts {
            world.restart(a);
        }
        if writes {
            world.write(c, 1);
        }
        world.pass(200);
        assert_same_records(&world, &[a, b, c]);
        let (now, fc) = (world.now, fingerprint(&world, c));
        host!(world, b, |h, db| h.remove_devices(db, &[fc], now)).unwrap();
        world.pass(200);
        for at in [a, b] {
            let status = world.devices[at].status().unwrap();
            assert_eq!(status.state, State::UpToDate, "{status:?}");
        }
        assert_same_records(&world, &[a, b]);
        world.restart(a);
        world.pass(5);
        assert_same_records(&world, &[a, b]);
    }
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

/// Every device's log, as a snapshot, loads into an empty database, which then shows the same.
/// Only those whose log changed since `checked` are looked at.
fn check_snapshots(world: &mut World, checked: &mut BTreeMap<usize, BTreeMap<DeviceId, u64>>) {
    for at in 0..world.devices.len() {
        let db = world.devices[at].db();
        let frontier = db.version_vector().unwrap();
        if checked.get(&at) == Some(&frontier) {
            continue;
        }
        let mut content = Vec::new();
        db.export_snapshot(&frontier, &mut content)
            .unwrap_or_else(|e| panic!("device {at} gives no snapshot: {e}"));
        let platform = Box::new(cairndb::TestPlatform::new(1, 0));
        let mut empty = Database::open(Location::Memory, "test", &[schema()], platform).unwrap();
        empty
            .load_snapshot(&mut content.as_slice(), &SnapshotLoad::default())
            .unwrap_or_else(|e| panic!("the snapshot of device {at} does not load: {e}"));
        for key in KEYS {
            let shown = |db: &Database| {
                let conflicts = db.conflicts("items", key).unwrap();
                (db.get("items", key).unwrap(), conflicts)
            };
            assert_eq!(shown(&empty), shown(world.devices[at].db()), "device {at}");
        }
        checked.insert(at, frontier);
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
        let print = own_fingerprint(world, device);
        list.iter().any(|d| {
            Some(d.fingerprint) == print && current.is_none_or(|current| d.current == current)
        })
    };
    let by = |pairs: &[(usize, usize)]| {
        let of: Vec<usize> = pairs.iter().filter(|p| p.0 == gone).map(|p| p.1).collect();
        of
    };
    shows(gone, Some(true))
        && by(added).into_iter().all(|new| shows(new, None))
        && by(removed).into_iter().all(|old| shows(old, Some(false)))
}

/// What device `at`'s list shows: every device's keys, and whether it is current.
fn list_of(world: &World, at: usize) -> Vec<(Fingerprint, bool)> {
    let status = world.devices[at].status().unwrap();
    let mut list: Vec<_> = status
        .devices
        .iter()
        .map(|d| (d.fingerprint, d.current))
        .collect();
    list.sort_unstable();
    list
}

/// The devices that `at`'s list shows as current.
fn current_by(world: &World, at: usize) -> Vec<usize> {
    let list = list_of(world, at);
    let shown =
        |i: &usize| own_fingerprint(world, *i).is_some_and(|print| list.contains(&(print, true)));
    (0..world.devices.len()).filter(shown).collect()
}

/// The relay's grace period passes: it has deleted every batch the current snapshot covers.
fn delete_covered(world: &World) {
    let sync_id = world.devices[0].host.as_ref().unwrap().sync_id().unwrap();
    let Some(header) = world.relay.store().inner.snapshot(&sync_id).unwrap() else {
        return;
    };
    let header = SnapshotHeader::decode(&header).unwrap();
    let mut pruned = world.pruned.borrow_mut();
    let deleted = pruned.get_or_insert_default();
    for (id, (n, _)) in &header.body().frontier {
        let at = deleted.entry(*id).or_insert(0);
        *at = (*at).max(*n);
    }
}

/// Device `at` resets the list with the recovery words. It keeps all, none or some of the
/// removed devices, and nearly every current one. Returns whether the device could: not while a
/// reset or a change of keys is under way.
fn reset(world: &mut World, at: usize, random: &mut Random) -> bool {
    let list = list_of(world, at);
    let which = random.below(3);
    let mut keep = Vec::new();
    for other in 0..world.devices.len() {
        let Some(print) = own_fingerprint(world, other).filter(|_| other != at) else {
            continue;
        };
        let kept = match list.iter().find(|(shown, _)| *shown == print) {
            Some((_, true)) => random.below(8) > 0,
            Some((_, false)) => which == 0 || which == 1 && random.below(2) == 0,
            None => false,
        };
        if kept {
            keep.push(print);
        }
    }
    let clock = world.clock(at);
    let identity = PrivateKeys::from_seeds(&world.identity);
    host!(world, at, |h, db| h.reset(db, identity, &keep, clock)).is_ok()
}

/// The devices that made their own writes again on top of a snapshot, under a new id. The others
/// hold the originals set aside as late, and take them back in when the snapshot stops counting,
/// because its signer was removed, left or was not kept: those writes then count twice. That is
/// a documented limit (`spec/sync.md` section 8.4, "Using one", and `spec/threat-model.md`
/// section 5.3), so a doubled write is let pass after it, and only then.
#[derive(Default)]
struct MadeAgain {
    /// Each device's id and the snapshot it started from, as last seen.
    seen: BTreeMap<usize, (DeviceId, Option<[u8; 16]>)>,
    /// The snapshots on which own writes were made again under a new id.
    under: BTreeSet<[u8; 16]>,
    /// The signer of one of them was not current at some time since.
    signer_went: bool,
    /// How many writes were made again, at most: those under the new ids when first seen.
    writes: i64,
}

impl MadeAgain {
    fn look(&mut self, world: &mut World) {
        for at in 0..world.devices.len() {
            let db = world.devices[at].db();
            let id = db.device_id();
            let kept = db.read_sync().unwrap();
            let state = kept.meta(SyncMeta::State);
            let state = state.map(|s| cairndb_sync::protocol::SyncState::decode(s).unwrap());
            let started = state.and_then(|state| state.started_from).map(|(id, _)| id);
            if let Some((old_id, old)) = self.seen.insert(at, (id, started))
                && let Some(snapshot) = started
                && old != started
                && old_id != id
            {
                self.under.insert(snapshot);
                let held = db.version_vector().unwrap();
                self.writes += i64::try_from(held.get(&id).copied().unwrap_or(0)).unwrap();
            }
        }
        if self.under.is_empty() || self.signer_went {
            return;
        }
        let sync_id = world.devices[0].host.as_ref().unwrap().sync_id().unwrap();
        let kept = world.relay.store().inner.snapshots(&sync_id).unwrap();
        let signers: Vec<_> = kept
            .iter()
            .map(|kept| SnapshotHeader::decode(&kept.header).unwrap())
            .filter(|header| self.under.contains(&header.body().snapshot_id))
            .map(|header| header.body().signer)
            .collect();
        self.signer_went = world.devices.iter().any(|device| {
            let status = device.status().unwrap();
            let mut gone = status.devices.iter().filter(|d| !d.current);
            status.state != State::Stopped && gone.any(|d| signers.contains(&d.fingerprint))
        });
    }
}

#[allow(clippy::too_many_lines, reason = "one step after another")]
fn random_devices(seed: u64) {
    const STEPS: usize = 60;
    crash::watch_commits();
    let mut random = Random(seed);
    let mut opts = options();
    opts.snapshot_transactions = 1;
    let mut world = World::new(opts);
    // As on a real clock: it can go back.
    world.now = 1_700_000_000_000;
    let mut current = vec![world.add('A')];
    world.write(0, 2);
    world.create(0);
    world.settle();
    for name in ['B', 'C'] {
        let new = world.add(name);
        world.pair(0, new, CodeKind::Scanned, false);
        current.push(new);
    }
    // The device whose removal or reset may not have reached the relay: no second one goes
    // meanwhile, so no two devices remove each other.
    let mut last_remover = None;
    // The last device that made a reset: current whatever the others did meanwhile.
    let mut last_reset = None;
    // Which device added and which removed each: a removal that has not seen what its target
    // did leaves the list needing a reset (6.4), so the one that removes must have seen it.
    let mut added = vec![(0, 1), (0, 2)];
    let mut removed: Vec<(usize, usize)> = Vec::new();
    // Those that left.
    let mut left = Vec::new();
    let mut made_again = MadeAgain::default();
    let mut checked = BTreeMap::new();
    for step in 0..STEPS {
        made_again.look(&mut world);
        check_snapshots(&mut world, &mut checked);
        let pick = |random: &mut Random, from: &[usize]| {
            from[usize::try_from(random.below(from.len() as u64)).unwrap()]
        };
        let at = pick(&mut random, &current);
        let syncs = !matches!(
            world.devices[at].status().unwrap().state,
            State::Joining | State::Stopped
        );
        let action = random.below(27);
        // Shown when a run fails.
        println!("step {step}: device {at}, action {action}, of {current:?}");
        match action {
            0..=7 => world.write(at, 1 + random.below(3) as usize),
            8..=10 if world.devices[at].offline => world.regain_network(at),
            8..=10 => world.lose_network(at),
            11 | 12 => world.restart(at),
            13 if last_remover.is_none() && current.len() > 2 && syncs => {
                let from: Vec<usize> = current.iter().copied().filter(|&i| i != at).collect();
                let gone = pick(&mut random, &from);
                let print = own_fingerprint(&world, gone);
                let known = if last_reset.is_some() {
                    list_of(&world, at) == list_of(&world, gone)
                } else {
                    print.is_some() && has_seen(&world, at, gone, &added, &removed)
                };
                let print = print.unwrap_or_default();
                let now = world.clock(at);
                if known && host!(world, at, |h, db| h.remove_devices(db, &[print], now)).is_ok() {
                    current.retain(|&i| i != gone);
                    last_remover = Some(at);
                    removed.push((at, gone));
                }
            }
            // A device that still joins cannot add another.
            // Nor can one that a reset removes meanwhile, or did unheard of.
            14 | 15
                if current.len() < 5
                    && (last_remover.is_none() || last_reset.is_none())
                    && !world.devices[at].offline
                    && syncs
                    && last_reset.is_none_or(|by| list_of(&world, at) == list_of(&world, by)) =>
            {
                let new = world.add(char::from(b'A' + world.devices.len() as u8));
                // Half of them are cut off at some commit of the join.
                world.crash = (random.below(2) == 0).then(|| Crash {
                    at: new,
                    commits: random.below(30) as u32 + 1,
                    offline: random.below(2) == 0,
                });
                if world.try_pair(at, new, CodeKind::Scanned) {
                    current.push(new);
                    added.push((at, new));
                } else {
                    // It has a reset or a change of keys under way, or was removed.
                    world.relay.close(new as u64, world.now);
                    world.devices.pop();
                    world.crash = None;
                }
            }
            16 if last_remover.is_none() && syncs => {
                if reset(&mut world, at, &mut random) {
                    (last_remover, last_reset) = (Some(at), Some(at));
                }
            }
            17 | 18 => delete_covered(&world),
            // It may meet a removal made offline that has not arrived.
            26 if current.len() > 2
                && syncs
                && !world.devices[at].offline
                && last_remover != Some(at)
                && last_reset != Some(at) =>
            {
                let clock = world.clock(at);
                if host!(world, at, |h, db| h.leave(db, clock)).is_ok() {
                    current.retain(|&i| i != at);
                    removed.push((at, at));
                    left.push(at);
                    world.pass(3);
                }
            }
            19 => {
                world.crash = Some(Crash {
                    at,
                    commits: random.below(12) as u32 + 1,
                    offline: false,
                });
            }
            // A clock is put back or ahead, by up to two hours.
            20 => {
                let hours = 2 * 60 * 60 * 1_000;
                world.devices[at].clock_ahead =
                    random.below(2 * hours + 1).cast_signed() - hours.cast_signed();
            }
            // No device hears anything for up to two days.
            21 => world.now += random.below(2 * DAY),
            _ => world.pass(1 + random.below(120)),
        }
        if let Some(at) = last_remover
            && !world.devices[at].offline
        {
            world.pass(3);
            last_remover = None;
            if last_reset == Some(at) {
                current = current_by(&world, at);
            }
        }
    }
    world.crash = None;
    for at in 0..world.devices.len() {
        world.regain_network(at);
    }
    made_again.look(&mut world);
    world.pass(1_200);
    made_again.look(&mut world);
    // One that left learns of a reset that kept it only after a restart (7.7).
    for &at in &left {
        world.restart(at);
    }
    // One that a reset kept logs in once a day (7.8).
    for _ in 0..3 {
        // A reset not sent before a restart waits for the recovery words again
        // (`identityNeeded`, 7.8).
        for at in 0..world.devices.len() {
            if world.devices[at].status().unwrap().identity_needed {
                let clock = world.clock(at);
                let identity = PrivateKeys::from_seeds(&world.identity);
                host!(world, at, |h, db| h.send_reset(db, identity, clock)).unwrap();
            }
        }
        world.now += DAY;
        world.pass(200);
        made_again.look(&mut world);
    }
    // The list one device that syncs shows is the one all of them must follow.
    let syncs = |world: &World| {
        let up = |at: &usize| {
            let state = world.devices[*at].status().unwrap().state;
            matches!(state, State::UpToDate | State::Waiting)
        };
        (0..world.devices.len()).find(up).expect("a device syncs")
    };
    // A reset may keep the keys a device replaced meanwhile. No device has them any more, so
    // they hold back every snapshot (`blocksCompaction`) until the person removes them.
    let sure = syncs(&world);
    let own: Vec<_> = (0..world.devices.len())
        .filter_map(|at| own_fingerprint(&world, at))
        .collect();
    let gone: Vec<_> = list_of(&world, sure)
        .into_iter()
        .filter(|(print, current)| *current && !own.contains(print))
        .map(|(print, _)| print)
        .collect();
    if !gone.is_empty() {
        let clock = world.clock(sure);
        host!(world, sure, |h, db| h.remove_devices(db, &gone, clock)).unwrap();
        for _ in 0..3 {
            world.now += DAY;
            world.pass(200);
        }
    }
    // Only a device that left held the key of a batch: the recovery words open it.
    let sure = syncs(&world);
    if world.devices[sure].status().unwrap().state == State::Waiting {
        world.now += DAY;
        world.pass(200);
        let status = world.devices[sure].status().unwrap();
        assert!(
            status.notices.contains(&Notice::ResetAdvised),
            "seed {seed}: {status:?}"
        );
        let keep: Vec<_> = list_of(&world, sure)
            .into_iter()
            .filter(|(_, current)| *current)
            .map(|(print, _)| print)
            .collect();
        let clock = world.clock(sure);
        let identity = PrivateKeys::from_seeds(&world.identity);
        host!(world, sure, |h, db| h.reset(db, identity, &keep, clock)).unwrap();
        for _ in 0..3 {
            world.now += DAY;
            world.pass(200);
        }
    }
    made_again.look(&mut world);
    let current = current_by(&world, syncs(&world));
    for at in 0..world.devices.len() {
        let status = world.devices[at].status().unwrap();
        let shown = format!("seed {seed}, {at} of {current:?}: {status:?}");
        if !current.contains(&at) {
            assert_eq!(status.state, State::Stopped, "{shown}");
            // `notDevice`: a reset came before the entry that adds it.
            let says = status.error.map(|error| error.name);
            let removed = says.is_none_or(|says| ["deviceRemoved", "notDevice"].contains(&says));
            assert!(removed && (says.is_some() || left.contains(&at)), "{shown}");
            continue;
        }
        assert_eq!(status.state, State::UpToDate, "{shown}");
        assert_eq!(status.pending_up, 0, "{shown}");
        assert_eq!(status.pending_down, 0, "{shown}");
        assert_eq!(status.waiting_for.transactions, 0, "{shown}");
    }
    assert_same_records(&world, &current);
    check_snapshots(&mut world, &mut checked);
    // Shown when a run fails.
    println!("made again and the signer went: {}", made_again.signer_went);
    // No update counts twice, but for the documented case that [`MadeAgain`] tells; one that a
    // removal, a reset or a snapshot sets aside not at all.
    for record in world.devices[current[0]].records().into_iter().flatten() {
        let Value::Decimal(stock) = &record.values["stock"] else {
            panic!("{record:?}");
        };
        let made = world.updates.get(record.key.as_str()).copied().unwrap_or(0);
        let twice = if made_again.signer_went {
            made_again.writes
        } else {
            0
        };
        assert!(
            stock.units() <= (made + twice).into(),
            "seed {seed}: {made} updates, {record:?}"
        );
    }
}
