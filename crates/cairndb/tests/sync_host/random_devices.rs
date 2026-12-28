//! Devices that write, go offline, restart, crash, are removed, leave, are added and are kept or
//! left out by resets, in a random order, with clocks that jump, a relay that deletes what a
//! snapshot covers, in some runs a thief at one of them, and in others backups of a device or of the relay put back: they end with the same records and
//! nothing waiting (`spec/sync.md` sections 6.3, 6.5, 7.5, 7.7, 7.8 and 8.4). At every step,
//! what each of them holds loads into an empty database as a snapshot (`spec/storage.md` section 5.9).

use super::crash::{self, Crash};
use super::random_downloads::Random;
use super::random_thieves::{Thieves, remove_thieves, take_back};
use super::*;
use cairndb::SnapshotLoad;
use std::collections::BTreeSet;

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

/// A, offline, is asked to remove C; B pairs D meanwhile. A makes the removal on the list that
/// has D, so D gets the new epoch's key with it, and its write is not held back (6.5 and 7.7).
#[test]
fn a_device_added_while_a_removal_waits_gets_its_key() {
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
    host!(world, a, |h, db| h.remove_devices(db, &[fc], false, now)).unwrap();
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

/// A, offline, is asked to remove C without its last batches (`anyway`), while B takes in a later
/// write of C's and writes after it: A and B both set that write aside, and wait for nothing
/// (6.6). B, whose own write goes with it, tells the app.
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
    host!(world, a, |h, db| h.remove_devices(db, &[fc], true, now)).unwrap();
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
        let told = |notice: &Notice| matches!(notice, Notice::Quarantined { .. });
        assert!(status.notices.iter().any(told), "{status:?}");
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
    host!(world, a, |h, db| h.remove_devices(db, &[fc], false, now)).unwrap();
    world.settle();
    world.pair(b, d, CodeKind::Scanned, false);
    world.restart(d);
    world.pass(5);
    let status = world.devices[d].status().unwrap();
    assert_eq!(status.state, State::UpToDate, "{status:?}");
    assert_eq!(status.pending_down, 0, "{status:?}");
    assert_same_records(&world, &[a, b, d]);
}

/// A seed whose run puts the relay back to a backup, though not every one that may does.
const PUTS_THE_RELAY_BACK: u64 = 800_082;

/// Whatever the order, every device still current ends with the same records and nothing
/// waiting.
///
/// The number of runs comes from `CAIRNDB_DEVICE_CASES`, and the first seed from
/// `CAIRNDB_DEVICE_SEED`. Without either, five runs, one of which puts the relay back.
#[test]
fn devices_that_come_and_go_end_with_the_same_records() {
    let number = |name: &str| std::env::var(name).ok().and_then(|n| n.parse::<u64>().ok());
    let asked = (
        number("CAIRNDB_DEVICE_SEED"),
        number("CAIRNDB_DEVICE_CASES"),
    );
    let seeds: Vec<u64> = match asked {
        (None, None) => vec![0, 1, PUTS_THE_RELAY_BACK, 3, 4],
        (first, cases) => {
            let first = first.unwrap_or(0);
            (first..first + cases.unwrap_or(5)).collect()
        }
    };
    let mut restores = 0;
    for seed in seeds {
        // Shown when a run fails.
        println!("seed {seed}");
        let mut met = Met::default();
        random_devices(seed, &mut met);
        println!(
            "met: {} starts, {} with unsent writes; {} new keys with unsent writes; {} \
             transactions beside a snapshot; {} times the relay was put back",
            met.starts,
            met.starts_with_unsent,
            met.keys_with_unsent,
            met.beside_a_snapshot,
            met.restores
        );
        restores += met.restores;
    }
    assert!(
        asked != (None, None) || restores > 0,
        "the relay was never put back: choose another seed for PUTS_THE_RELAY_BACK"
    );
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

/// The person at device `at` asks for a reset that keeps nearly every current device. Refused
/// while another change is pending, or when the device was removed.
fn reset(world: &mut World, at: usize, random: &mut Random) -> bool {
    let own = own_fingerprint(world, at);
    let keep: Vec<_> = list_of(world, at)
        .into_iter()
        .filter(|&(print, current)| current && Some(print) != own && random.below(8) > 0)
        .map(|(print, _)| print)
        .collect();
    let clock = world.clock(at);
    let identity = PrivateKeys::from_seeds(&world.identity);
    host!(world, at, |h, db| h
        .reset(db, identity, &keep, false, clock))
    .is_ok()
}

/// The person at device `at` asks to remove `gone`; tells whether the device took it. Nobody
/// says `anyway` on a device that has not loaded the database: that can lose all of it.
pub(crate) fn remove(world: &mut World, at: usize, gone: usize, anyway: bool) -> bool {
    let anyway = anyway && world.devices[at].status().unwrap().state != State::Joining;
    let Some(print) = own_fingerprint(world, gone) else {
        return false;
    };
    let clock = world.clock(at);
    host!(world, at, |h, db| h.remove_devices(
        db,
        &[print],
        anyway,
        clock
    ))
    .is_ok()
}

/// The list as the relay holds it, watched for what its checks rule out: a cut-off that changes
/// other than by a reset, which only raises one (7.8), or one below the frontier of a snapshot that counts (6.3 and 8.4).
pub(crate) struct RelayList {
    list: DeviceList,
    entries: usize,
    cutoffs: BTreeMap<DeviceId, u64>,
    /// Whether an entry since the start removed a device: one that did not leave by itself.
    removes: bool,
    /// Whether a thief's software removed a device as if it had never written anything: the
    /// relay then drops its current snapshot, but keeps the others it still has.
    pub(crate) names_nothing: bool,
}

impl RelayList {
    fn new(world: &World) -> Self {
        let sync_id = world.devices[0].host.as_ref().unwrap().sync_id().unwrap();
        let identity = PrivateKeys::from_seeds(&world.identity)
            .public_keys()
            .fingerprint();
        Self {
            list: DeviceList::new(sync_id, identity),
            entries: 0,
            cutoffs: BTreeMap::new(),
            removes: false,
            names_nothing: false,
        }
    }

    pub(crate) fn look(&mut self, world: &World) {
        let sync_id = world.devices[0].host.as_ref().unwrap().sync_id().unwrap();
        let store = &world.relay.store().inner;
        let entries = store.entries(&sync_id).unwrap();
        let mut resets = false;
        for entry in &entries[self.entries..] {
            self.list.receive(&entry.bytes).unwrap();
            let entry = Entry::decode(&entry.bytes).unwrap();
            let body = entry.body();
            resets |= matches!(body.kind, Kind::Reset { .. });
            self.removes |= match &body.kind {
                Kind::RemoveDevice { device, .. } => *device != body.signer,
                Kind::Reset { .. } => true,
                _ => false,
            };
        }
        self.entries = entries.len();
        let state = self.list.state();
        assert!(state.untrusted().is_empty(), "every removal saw the others");
        let now: BTreeMap<_, _> = state
            .cutoffs()
            .iter()
            .map(|(id, cutoff)| (*id, cutoff.number))
            .collect();
        for (id, number) in &self.cutoffs {
            let now = now[id];
            assert!(
                now == *number || resets && now > *number,
                "a cut-off changed"
            );
        }
        self.cutoffs = now;
        let current = store.snapshot(&sync_id).unwrap();
        for kept in store.snapshots(&sync_id).unwrap() {
            if self.names_nothing && Some(&kept.header) != current.as_ref() {
                continue;
            }
            let header = SnapshotHeader::decode(&kept.header).unwrap();
            if !state.snapshot_signer_counts(&header.body().signer) {
                continue;
            }
            for (id, &(number, _)) in &header.body().frontier {
                let cutoff = self.cutoffs.get(id).copied().unwrap_or(u64::MAX);
                assert!(cutoff >= number, "a cut-off lies below a snapshot");
            }
        }
    }

    pub(crate) fn is_current(&self, world: &World, at: usize) -> bool {
        own_fingerprint(world, at).is_some_and(|print| self.list.state().is_current(&print))
    }

    /// The devices of `joined` that are current at the relay, or that it does not know yet.
    pub(crate) fn current(&self, world: &World, joined: &[usize]) -> Vec<usize> {
        let state = self.list.state();
        let is_in = |at: &usize| {
            own_fingerprint(world, *at).is_some_and(|print| {
                state.is_current(&print)
                    || !state.removed().contains(&print)
                        && world.devices[*at].status().unwrap().state != State::Stopped
            })
        };
        joined.iter().copied().filter(is_in).collect()
    }
}

/// A frontier as last write numbers.
type Writes = BTreeMap<DeviceId, u64>;

/// What the runs met of what no other test makes at random: writes made without having seen
/// what a snapshot covers, devices that start again, and new keys with writes not sent yet
/// (`spec/sync.md` sections 7.9 and 8.4). Each such write still counts once.
#[derive(Default)]
struct Met {
    /// Each device's id, the snapshot it started from and how many writes it had not sent, as
    /// last seen.
    seen: BTreeMap<usize, (DeviceId, Option<[u8; 16]>, u64)>,
    /// The frontiers of the snapshots the relay had.
    frontiers: BTreeMap<[u8; 16], Writes>,
    /// Devices that started again from a snapshot.
    starts: usize,
    /// Those that then had writes of their own not sent yet.
    starts_with_unsent: usize,
    /// Devices that took new keys with writes not sent yet.
    keys_with_unsent: usize,
    /// Transactions above the frontier of a snapshot that did not see all it covers.
    beside_a_snapshot: usize,
    /// How often the relay was put back to a backup.
    restores: usize,
}

impl Met {
    fn look(&mut self, world: &mut World) {
        for at in 0..world.devices.len() {
            let db = world.devices[at].db();
            let id = db.device_id();
            let kept = db.read_sync().unwrap();
            let state = kept.meta(SyncMeta::State);
            let state = state.map(|s| cairndb_sync::protocol::SyncState::decode(s).unwrap());
            let started = state.and_then(|state| state.started_from).map(|(id, _)| id);
            let (held, aside) = (db.version_vector().unwrap(), db.set_aside_from().unwrap());
            let own = db.sealed_own_ids().unwrap();
            let unsent = own
                .iter()
                .map(|(id, sealed)| {
                    let held = held.get(id).copied().unwrap_or(0);
                    held.saturating_sub(*sealed) + u64::from(aside.get(id) > Some(sealed))
                })
                .sum();
            if let Some((old_id, old, had)) = self.seen.insert(at, (id, started, unsent)) {
                let starts = started.is_some() && old != started;
                self.starts += usize::from(starts);
                self.starts_with_unsent += usize::from(starts && had > 0);
                self.keys_with_unsent += usize::from(old_id != id && had > 0);
            }
        }
        let sync_id = world.devices[0].host.as_ref().unwrap().sync_id().unwrap();
        for kept in world.relay.store().inner.snapshots(&sync_id).unwrap() {
            let header = SnapshotHeader::decode(&kept.header).unwrap();
            let body = header.body();
            if self.frontiers.contains_key(&body.snapshot_id) {
                continue;
            }
            let writes = world.devices.iter_mut().find_map(|device| {
                let batches = device.db().read_sync().unwrap().batches;
                let last = |(id, (number, _)): (&DeviceId, &(u64, _))| {
                    let mut known = batches.iter();
                    let batch = known.find(|b| b.device == *id && b.number == *number)?;
                    Some((*id, batch.last))
                };
                body.frontier.iter().map(last).collect::<Option<Writes>>()
            });
            if let Some(writes) = writes {
                self.frontiers.insert(body.snapshot_id, writes);
            }
        }
    }

    /// Counts what device `at` ended with.
    fn end(&mut self, world: &mut World, at: usize) {
        let entries = world.devices[at]
            .db()
            .entries_since(&Writes::new())
            .unwrap();
        for entry in entries {
            let (device, first, saw) = device_first_and_saw(entry.as_bytes());
            let is_beside = |frontier: &Writes| {
                let lacks = |(id, last): (&DeviceId, &u64)| {
                    *id != device && saw.get(id).copied().unwrap_or(0) < *last
                };
                first > frontier.get(&device).copied().unwrap_or(0) && frontier.iter().any(lacks)
            };
            self.beside_a_snapshot += usize::from(self.frontiers.values().any(is_beside));
        }
    }
}

/// The start of a transaction (`spec/storage.md` section 5.6): its device id, its first write
/// number and what it saw.
fn device_first_and_saw(mut bytes: &[u8]) -> (DeviceId, u64, Writes) {
    fn head(bytes: &mut &[u8]) -> u64 {
        let (first, rest) = bytes.split_first().unwrap();
        let length = match first & 0x1f {
            short @ 0..=23 => {
                *bytes = rest;
                return u64::from(short);
            }
            long => 1 << (long - 24),
        };
        let (number, rest) = rest.split_at(length);
        *bytes = rest;
        number.iter().fold(0, |n, byte| n << 8 | u64::from(*byte))
    }
    fn id(bytes: &mut &[u8]) -> DeviceId {
        assert_eq!(head(bytes), 16);
        let (id, rest) = bytes.split_at(16);
        *bytes = rest;
        id.try_into().unwrap()
    }
    assert_eq!(head(&mut bytes), 6);
    let (device, first) = (id(&mut bytes), head(&mut bytes));
    let count = head(&mut bytes);
    let saw = (0..count).map(|_| (id(&mut bytes), head(&mut bytes)));
    (device, first, saw.collect())
}

pub(crate) fn pick(random: &mut Random, from: &[usize]) -> usize {
    from[usize::try_from(random.below(from.len() as u64)).unwrap()]
}

/// Device `at` adds a new one, whose app ends at a commit of the join if `crash` says so; `None`
/// when it cannot: it has a change of devices pending, changes its keys or was removed.
pub(crate) fn add(world: &mut World, at: usize, crash: Option<(u32, bool)>) -> Option<usize> {
    let new = world.add(char::from(
        b'A' + u8::try_from(world.devices.len()).unwrap(),
    ));
    world.crash = crash.map(|(commits, offline)| Crash {
        at: new,
        commits,
        offline,
    });
    if world.try_pair(at, new, CodeKind::Scanned) {
        return Some(new);
    }
    world.relay.close(new as u64, world.now);
    world.devices.pop();
    world.crash = None;
    None
}

/// A new device recovers the database with the words, and its app ends at a commit of that if
/// `crash` says so; `None` when it could not reach the relay, or ended before it kept anything.
pub(crate) fn recover(world: &mut World, crash: Option<u32>) -> Option<usize> {
    let new = world.add(char::from(
        b'A' + u8::try_from(world.devices.len()).unwrap(),
    ));
    world.crash = crash.map(|commits| Crash {
        at: new,
        commits,
        offline: false,
    });
    let identity = PrivateKeys::from_seeds(&world.identity);
    world.start_recovery(new, identity, None);
    for _ in 0..60 {
        world.pass(1);
        if world.devices[new].status().is_some() {
            return Some(new);
        }
    }
    world.relay.close(new as u64, world.now);
    world.devices.pop();
    world.crash = None;
    None
}

/// Gives the recovery words again to the devices that ask for them after a restart (7.3, 7.8).
pub(crate) fn give_words(world: &mut World) {
    for at in 0..world.devices.len() {
        let status = world.devices[at].status().unwrap();
        let waits = |change: PendingChange| change.waits_for == ChangeWait::Words;
        if status.needs_words || status.change.is_some_and(waits) {
            let clock = world.clock(at);
            let identity = PrivateKeys::from_seeds(&world.identity);
            host!(world, at, |h, db| h.send_reset(db, identity, clock)).unwrap();
        }
    }
}

/// Three days, a few minutes of each online.
fn days(world: &mut World, met: &mut Met) {
    for _ in 0..3 {
        give_words(world);
        world.now += DAY;
        world.pass(200);
        met.look(world);
    }
}

/// Device `at` is put back to a backup of some days before, and its app writes before it is
/// online again. If nothing was written on it meanwhile, it goes on under its id: it starts
/// again from a snapshot when the relay deleted what it lacks, and what it then wrote did not
/// see that. Else another holder of its id moved on, and what it then wrote needs new keys.
/// Only while everything it wrote is sent: what was not sent is lost with the file.
fn go_back_to_a_backup(
    world: &mut World,
    relay: &RelayList,
    at: usize,
    random: &mut Random,
    met: &mut Met,
) {
    let all_sent = |world: &World| {
        let status = world.devices[at].status().unwrap();
        relay.is_current(world, at)
            && status.state == State::UpToDate
            && status.pending_up == 0
            && status.change.is_none()
    };
    if world.devices[at].offline || !all_sent(world) {
        return;
    }
    let start = |world: &mut World| {
        let clock = world.clock(at);
        host!(world, at, |h, db| h.start(db, clock)).unwrap();
    };
    let backup = world.backup(at);
    start(world);
    world.write(at, random.below(2) as usize);
    for _ in 0..=random.below(3) {
        let others: Vec<usize> = (0..world.devices.len())
            .filter(|&other| other != at && relay.is_current(world, other))
            .collect();
        if !others.is_empty() {
            world.write(pick(random, &others), 1);
        }
        world.now += DAY;
        world.pass(200);
    }
    delete_covered(world);
    if !all_sent(world) {
        return;
    }
    println!("{at} goes back to a backup");
    world.restore(at, &backup);
    world.write(at, 1 + random.below(3) as usize);
    met.look(world);
    start(world);
    world.pass(1 + random.below(120));
}

/// The relay's operator puts back a backup of its store, from before some devices wrote. Those
/// devices are online and bring their writes back while they stay so. Another may be offline: the
/// relay lost nothing of it. No change of an online device is on its way: a removal that the relay
/// took after the backup may be kept out for good by the next change of the list, and what a device
/// that is gone since wrote cannot come back, so the devices would rightly not end the same.
fn put_the_relay_back(
    world: &mut World,
    relay: &mut RelayList,
    random: &mut Random,
    met: &mut Met,
) {
    let current: Vec<usize> = (0..world.devices.len())
        .filter(|&at| relay.is_current(world, at) && !world.devices[at].offline)
        .collect();
    let is_settled = |&at: &usize| {
        let status = world.devices[at].status().unwrap();
        status.state == State::UpToDate && status.pending_up == 0 && status.change.is_none()
    };
    if current.is_empty() || !current.iter().all(is_settled) {
        return;
    }
    met.restores += 1;
    let backup = world.relay.store().inner.clone();
    for _ in 0..=random.below(5) {
        world.write(pick(random, &current), 1 + random.below(3) as usize);
        world.pass(random.below(90));
    }
    println!("the relay is put back");
    world.restore_relay(backup);
    // It is another list from here on.
    let removes = relay.removes;
    *relay = RelayList::new(world);
    relay.removes = removes;
    relay.look(world);
    if random.below(2) == 0 {
        world.write(pick(random, &current), 1);
    }
    world.pass(300);
}

/// The person brings back with the words what a thief cut off (7.8), keeping every device they
/// have. Tried again while a change of the device's is on its way, or it is still joining.
fn undo(world: &mut World, relay: &RelayList, joined: &[usize]) {
    for _ in 0..200 {
        give_words(world);
        for at in relay.current(world, joined) {
            let keep: Vec<_> = list_of(world, at)
                .into_iter()
                .filter(|(_, current)| *current)
                .map(|(print, _)| print)
                .collect();
            let clock = world.clock(at);
            let identity = PrivateKeys::from_seeds(&world.identity);
            if host!(world, at, |h, db| h
                .reset(db, identity, &keep, false, clock))
            .is_ok()
            {
                println!("{at} brings back what was cut off");
                return;
            }
        }
        world.pass(60);
    }
    panic!("no device can reset");
}

/// The person resets the list, long before a theft, and pairs devices after that: one of them may
/// sign the snapshot that is the last one when the thief has removed them all. The relay deletes
/// what it covers.
fn reset_and_pair(world: &mut World, by: usize, joined: &mut Vec<usize>, random: &mut Random) {
    world.regain_network(by);
    world.pass(60);
    println!("{by} resets before a theft: {}", reset(world, by, random));
    world.pass(300);
    for _ in 0..2 {
        if let Some(new) = add(world, by, None) {
            println!("{by} adds {new}");
            joined.push(new);
            world.write(new, 2);
            world.pass(300);
        }
    }
    delete_covered(world);
}

/// For each record, the updates of the `current` devices that saw a write of a removed device above
/// its cut-off, made before their device heard of the removal: they are set aside with that write
/// (`spec/storage.md` section 5.7).
fn built_on_left_out(
    world: &mut World,
    relay: &RelayList,
    current: &[usize],
) -> BTreeMap<&'static str, i64> {
    // The earlier keys of a current device are removed too, but it moved what it wrote.
    let mut own = BTreeSet::new();
    for &at in current {
        let ids = world.devices[at].db().sealed_own_ids().unwrap();
        own.extend(ids.into_iter().map(|(id, _)| id));
    }
    let counts = world.devices[current[0]].db().version_vector().unwrap();
    let is_left_out = |(id, &last): (&DeviceId, &u64)| {
        relay.cutoffs.contains_key(id)
            && !own.contains(id)
            && last > counts.get(id).copied().unwrap_or(0)
    };
    let mut updates = BTreeMap::new();
    for (at, key, saw) in &world.updates_saw {
        if current.contains(at) && saw.iter().any(is_left_out) {
            *updates.entry(*key).or_default() += 1;
        }
    }
    updates
}

fn tells_of_batches_left_out(world: &World, at: usize) -> bool {
    let status = world.devices[at].status().unwrap();
    let mut notices = status.notices.iter();
    notices.any(|notice| matches!(notice, Notice::BatchesLeftOut { .. }))
}

#[allow(clippy::too_many_lines, reason = "one step after another")]
fn random_devices(seed: u64, met: &mut Met) {
    const STEPS: usize = 60;
    crash::watch_commits();
    let mut random = Random(seed);
    let mut opts = options();
    opts.snapshot_transactions = 1;
    if seed / 4 % 2 == 1 {
        // A few writes above a cut-off are more than a device sets aside.
        opts.removed_work = (400, 1_000);
    }
    let mut world = World::new(opts);
    // As on a real clock: it can go back.
    world.now = 1_700_000_000_000;
    let mut joined = vec![world.add('A')];
    world.write(0, 2);
    world.create(0);
    world.settle();
    for name in ['B', 'C'] {
        let new = world.add(name);
        world.pair(0, new, CodeKind::Scanned, false);
        joined.push(new);
    }
    let mut relay = RelayList::new(&world);
    let mut thieves = Thieves::default();
    // In every fourth run a device is stolen.
    let stolen_at = (seed % 4 == 3).then(|| usize::try_from(random.below(50)).unwrap());
    // In another fourth, devices go back to backups, drawn apart so that the other runs stay
    // the ones they were.
    let mut backups = (seed % 4 == 1).then_some(Random(!seed));
    // In the last fourth, the relay is put back to one.
    let mut relay_backups = (seed % 4 == 2).then_some(Random(!seed));
    let mut checked = BTreeMap::new();
    for step in 0..STEPS {
        met.look(&mut world);
        check_snapshots(&mut world, &mut checked);
        thieves.act(&mut world, &relay, &mut joined, &mut random);
        relay.names_nothing = thieves.named_nothing;
        relay.look(&world);
        let mut current = relay.current(&world, &joined);
        if stolen_at == Some(step) {
            if seed / 8 % 2 == 1 {
                let by = pick(&mut random, &current);
                reset_and_pair(&mut world, by, &mut joined, &mut random);
                relay.look(&world);
                current = relay.current(&world, &joined);
            }
            thieves.devices.push(pick(&mut random, &current));
        }
        current.retain(|at| !thieves.devices.contains(at));
        if current.is_empty() {
            break;
        }
        // Its owner, or another person, misses the stolen device.
        if !thieves.devices.is_empty() && random.below(5) == 0 {
            let (by, gone) = (
                pick(&mut random, &current),
                pick(&mut random, &thieves.devices),
            );
            let taken = remove(&mut world, by, gone, random.below(2) == 0);
            println!("{by} removes the thief's {gone}: {taken}");
        }
        if let Some(random) = &mut backups
            && world.crash.is_none()
            && random.below(8) == 0
        {
            let at = pick(random, &current);
            go_back_to_a_backup(&mut world, &relay, at, random, met);
            met.look(&mut world);
            relay.look(&world);
            current = relay.current(&world, &joined);
        }
        if let Some(random) = &mut relay_backups
            && world.crash.is_none()
            && random.below(8) == 0
        {
            put_the_relay_back(&mut world, &mut relay, random, met);
            met.look(&mut world);
            relay.look(&world);
            current = relay.current(&world, &joined);
        }
        let at = pick(&mut random, &current);
        let action = random.below(30);
        // Shown when a run fails.
        println!("step {step}: device {at}, action {action}, of {current:?}");
        match action {
            0..=7 => world.write(at, 1 + random.below(3) as usize),
            8..=10 if world.devices[at].offline => world.regain_network(at),
            8..=10 => world.lose_network(at),
            11 | 12 => world.restart(at),
            // One device removes another, connected or not, sometimes while that one removes a
            // third or the first.
            13 | 28 if current.len() > 2 => {
                let mut by = at;
                for _ in 0..=usize::from(random.below(4) == 0) {
                    let from: Vec<usize> = current.iter().copied().filter(|&i| i != by).collect();
                    let gone = pick(&mut random, &from);
                    let taken = remove(&mut world, by, gone, random.below(4) == 0);
                    println!("{by} removes {gone}: {taken}");
                    by = gone;
                }
            }
            // A device comes back after a long time, and its person at once removes another.
            27 if current.len() > 2 => {
                if !world.devices[at].offline {
                    world.lose_network(at);
                }
                let others: Vec<usize> = current.iter().copied().filter(|&i| i != at).collect();
                for _ in 0..=random.below(4) {
                    world.write(pick(&mut random, &others), 1);
                    world.now += random.below(5 * DAY);
                    world.pass(200);
                    if random.below(3) == 0 {
                        delete_covered(&world);
                    }
                }
                let gone = pick(&mut random, &others);
                world.regain_network(at);
                let taken = remove(&mut world, at, gone, false);
                println!("{at}, just back, removes {gone}: {taken}");
            }
            14 | 15 if joined.len() < 12 && current.len() < 5 && !world.devices[at].offline => {
                // Half of them are cut off at some commit of the join.
                let crash = (random.below(2) == 0)
                    .then(|| (random.below(30) as u32 + 1, random.below(2) == 0));
                joined.extend(add(&mut world, at, crash));
            }
            // The words bring one more device in, though others are current.
            22 if joined.len() < 12 && current.len() < 5 => {
                let crash = (random.below(2) == 0).then(|| random.below(30) as u32 + 1);
                let new = recover(&mut world, crash);
                println!("recovers: {new:?}");
                joined.extend(new);
            }
            16 => println!("{at} resets: {}", reset(&mut world, at, &mut random)),
            17 | 18 => delete_covered(&world),
            26 if current.len() > 2 => {
                let clock = world.clock(at);
                let taken = host!(world, at, |h, db| h.leave(db, false, clock)).is_ok();
                println!("{at} leaves: {taken}");
            }
            29 => {
                let clock = world.clock(at);
                let taken = host!(world, at, |h, db| h.cancel_change(db, clock)).is_ok();
                println!("{at} gives up its change: {taken}");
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
    }
    world.crash = None;
    for at in 0..world.devices.len() {
        world.regain_network(at);
    }
    give_words(&mut world);
    if !remove_thieves(
        &mut world,
        &mut relay,
        &mut joined,
        &mut thieves,
        &mut random,
    ) {
        println!("the thief has won");
        take_back(
            &mut world,
            &mut relay,
            &mut joined,
            &mut thieves,
            &mut random,
        );
    }
    if thieves.named_nothing {
        undo(&mut world, &relay, &joined);
    }
    met.look(&mut world);
    world.pass(1_200);
    met.look(&mut world);
    days(&mut world, met);
    relay.look(&world);
    // The last device leaves only when the person says so: here it stays.
    let mut left = relay.current(&world, &joined);
    if let [last] = left[..]
        && let Some(change) = world.devices[last].status().unwrap().change
    {
        assert_eq!(change.kind, ChangeKind::Leave, "{change:?}");
        let clock = world.clock(last);
        host!(world, last, |h, db| h.cancel_change(db, clock)).unwrap();
    }
    // A reset may keep the keys a device replaced meanwhile. No device has them any more, so
    // they hold back every snapshot (`holdsBackSnapshots`) until the person removes them.
    left.retain(|&at| relay.is_current(&world, at));
    // A device that waits for such a snapshot, to join or since the relay deleted what it lacks,
    // cannot remove them: another one does.
    let has_all = |at: usize| {
        let status = world.devices[at].status().unwrap();
        let error = status.error.map(|error| error.name);
        status.state != State::Joining && error != Some("snapshotRequired")
    };
    let joined_at = |at: usize| world.devices[at].status().unwrap().state != State::Joining;
    let sure = *left
        .iter()
        .find(|&&at| has_all(at))
        .or_else(|| left.iter().find(|&&at| joined_at(at)))
        .expect("a device that has joined is left");
    let own: Vec<_> = (0..world.devices.len())
        .filter_map(|at| own_fingerprint(&world, at))
        .collect();
    let gone: Vec<_> = list_of(&world, sure)
        .into_iter()
        .filter(|(print, current)| *current && !own.contains(print))
        .map(|(print, _)| print)
        .collect();
    // The old keys go once every device holds what they sealed, so that loses nothing.
    let mut loses = relay.removes;
    if !gone.is_empty() {
        println!("old keys");
        let clock = world.clock(sure);
        host!(world, sure, |h, db| h
            .remove_devices(db, &gone, false, clock))
        .unwrap_or_else(|e| panic!("{e}: {:?}", world.devices[sure].status()));
        days(&mut world, met);
    }
    // Only a device that is gone held the key of a batch: the recovery words open it.
    let status = world.devices[sure].status().unwrap();
    if status.state == State::Waiting {
        assert!(
            status.notices.contains(&Notice::ResetAdvised),
            "seed {seed}: {status:?}"
        );
        println!("a reset is advised");
        loses = true;
        let keep: Vec<_> = list_of(&world, sure)
            .into_iter()
            .filter(|(_, current)| *current)
            .map(|(print, _)| print)
            .collect();
        let clock = world.clock(sure);
        let identity = PrivateKeys::from_seeds(&world.identity);
        host!(world, sure, |h, db| h
            .reset(db, identity, &keep, false, clock))
        .unwrap();
        days(&mut world, met);
    }
    // A report may be on its way in the last second.
    let is_syncing = |device: &Device| {
        device
            .status()
            .is_some_and(|status| status.state == State::Syncing)
    };
    for _ in 0..10 {
        if world.devices.iter().any(is_syncing) {
            world.pass(1);
        }
    }
    met.look(&mut world);
    relay.look(&world);
    let current: Vec<usize> = (0..world.devices.len())
        .filter(|&at| relay.is_current(&world, at))
        .collect();
    for at in 0..world.devices.len() {
        let status = world.devices[at].status().unwrap();
        let shown = format!("seed {seed}, {at} of {current:?}: {status:?}");
        if !current.contains(&at) {
            assert_eq!(status.state, State::Stopped, "{shown}");
            continue;
        }
        assert_eq!(status.state, State::UpToDate, "{shown}");
        assert_eq!(status.change, None, "{shown}");
        assert_eq!(status.pending_up, 0, "{shown}");
        assert_eq!(status.pending_down, 0, "{shown}");
        assert_eq!(status.waiting_for.transactions, 0, "{shown}");
    }
    assert_same_records(&world, &current);
    check_snapshots(&mut world, &mut checked);
    met.end(&mut world, current[0]);
    let on_left_out = built_on_left_out(&mut world, &relay, &current);
    // No update counts twice; one that a removal or a reset sets aside not at all. When devices
    // only left, each update counts, whoever started again or took new keys.
    for record in world.devices[current[0]].records().into_iter().flatten() {
        let Value::Decimal(stock) = &record.values["stock"] else {
            panic!("{record:?}");
        };
        let made = world.updates.get(record.key.as_str()).copied().unwrap_or(0);
        assert!(
            stock.units() <= made.into(),
            "seed {seed}: {made} updates, {record:?}"
        );
        assert!(
            loses || stock.units() == made.into(),
            "seed {seed}: {made} updates, {record:?}"
        );
        // What does not count is of a device that knows that it was removed, or lies in batches
        // that some device tells were left out, or was built on those.
        let of_removed: i64 = (0..world.devices.len())
            .filter(|at| !current.contains(at))
            .filter_map(|at| world.updates_by.get(&(at, record.key.as_str())))
            .sum();
        let on_left_out = on_left_out.get(record.key.as_str()).copied().unwrap_or(0);
        assert!(
            !thieves.devices.is_empty()
                || (0..world.devices.len()).any(|at| tells_of_batches_left_out(&world, at))
                || stock.units() >= (made - of_removed - on_left_out).into(),
            "seed {seed}: {made} updates, {of_removed} of removed devices, \
             {on_left_out} on what was left out, {record:?}"
        );
    }
}
