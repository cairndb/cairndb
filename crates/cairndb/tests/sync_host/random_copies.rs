//! A device whose files are copied to another machine, with batches that the relay may or may not
//! have, several in one request, requests or answers that are lost, junk that a thief puts under
//! the next number of any device, and a removal of the old keys by any device at any time. Every update then counts once. Only those that the first device made shortly before the
//! copy, or after it, may be missing, and then a device tells of it: how many batches were left out,
//! or that it was removed (`spec/sync.md` sections 7.5, 7.7 and 7.9).

use super::own_batch_cutoff::{told_left_out, upload_junk_at};
use super::random_downloads::Random;
use super::snapshot_waits::assert_up_to_date;
use super::*;

/// The number of runs comes from `CAIRNDB_COPY_CASES`, 16 by default, and the first seed from
/// `CAIRNDB_COPY_SEED`.
#[test]
fn every_update_of_a_copied_device_counts_or_is_told_of() {
    let number = |name: &str, default| {
        let set = std::env::var(name).ok();
        set.and_then(|n| n.parse().ok()).unwrap_or(default)
    };
    let first = number("CAIRNDB_COPY_SEED", 0);
    for seed in first..first + number("CAIRNDB_COPY_CASES", 16) {
        // Shown when a run fails.
        println!("seed {seed}");
        random_copy(seed);
    }
}

/// A run in which one answer is lost to a request of which the relay took only the later batches.
#[test]
fn a_run_with_junk_and_a_lost_answer() {
    random_copy(23);
}

/// The updates that `at` made, by record.
fn made_by(world: &World, at: usize) -> BTreeMap<&'static str, i64> {
    let made = world.updates_by.iter().filter(|((by, _), _)| *by == at);
    made.map(|((_, key), count)| (*key, *count)).collect()
}

/// What of a device's batches is lost.
#[derive(Clone, Copy, Debug)]
enum Loses {
    Nothing,
    Batches,
    Answers,
}

fn lose(world: &mut World, at: usize, what: Loses) {
    println!("device {at} loses {what:?}");
    world.lose_batches_of = matches!(what, Loses::Batches).then_some(at);
    world.lose_answers_of = matches!(what, Loses::Answers).then_some(at);
}

/// How many updates count at `at`: each adds one to the stock of its record.
pub(crate) fn counted(world: &World, at: usize) -> i64 {
    let records = world.devices[at].records().into_iter().flatten();
    records.map(|record| stock(&record)).sum()
}

fn stock(record: &cairndb::Record) -> i64 {
    match &record.values["stock"] {
        Value::Decimal(stock) => i64::try_from(stock.units()).unwrap(),
        other => panic!("{other:?}"),
    }
}

/// Whether `at` shows `device` as current; `None` when it does not know it.
pub(crate) fn is_current(world: &World, at: usize, device: Fingerprint) -> Option<bool> {
    let status = world.devices[at].status().unwrap();
    let mut devices = status.devices.iter();
    let device = devices.find(|d| d.fingerprint == device);
    device.map(|device| device.current)
}

/// Writes of `at` that go in several batches of one request, made offline.
fn write_batches(world: &mut World, at: usize, random: &mut Random) {
    let was_offline = world.devices[at].offline;
    if !was_offline {
        world.lose_network(at);
        world.pass(2);
    }
    for _ in 0..2 + random.below(2) {
        world.write_long(at, KEYS[random.below(KEYS.len() as u64) as usize]);
    }
    if !was_offline {
        world.regain_network(at);
    }
}

/// The device at `thief` puts junk where the next batch under `id` goes, as far as it knows. Gives
/// its number, or 0 if the relay does not take it.
fn put_junk(world: &mut World, thief: usize, id: DeviceId) -> u64 {
    let number = batches_under(world, thief, id).len() as u64 + 1;
    let is_taken = upload_junk_at(world, thief, id, number);
    println!("junk under {number} of {:02x}: {is_taken}", id[0]);
    if is_taken { number } else { 0 }
}

/// The devices, and what is known of A when its files were copied.
struct Copied {
    /// A; B, the copy; and C and D.
    devices: [usize; 4],
    /// A's keys and id.
    old: Fingerprint,
    old_id: DeviceId,
    /// The updates of A that surely count.
    sure: BTreeMap<&'static str, i64>,
    /// The last batch of A that waited for the relay.
    last_sent: u64,
    /// Whether A had writes in no batch.
    unsealed: bool,
    /// The number of the junk under A's id, or 0.
    junk: u64,
}

/// A wrote every record, C and D have them, and A may have sealed batches that the relay never
/// answered. Its files go to B.
fn copied(random: &mut Random) -> (World, Copied) {
    let mut options = options();
    options.max_batch_bytes = 64 << 10;
    let mut world = World::new(options);
    let (a, c, d) = (world.add('A'), world.add('C'), world.add('D'));
    world.write(a, KEYS.len());
    world.create(a);
    world.settle();
    for other in [c, d] {
        world.pair(a, other, CodeKind::Scanned, false);
        world.settle();
    }
    world.write(a, random.below(4) as usize);
    world.settle();
    let (old, old_id) = (fingerprint(&world, a), world.devices[a].db().device_id());
    let sure = made_by(&world, a);
    match random.below(5) {
        0 => {}
        1 => world.lose_network(a),
        2 => lose(&mut world, a, Loses::Answers),
        _ => lose(&mut world, a, Loses::Batches),
    }
    for _ in 0..random.below(4) {
        if random.below(3) == 0 {
            write_batches(&mut world, a, random);
        } else {
            world.write(a, 1 + random.below(2) as usize);
        }
        world.pass(random.below(60));
    }
    let pending = world.devices[a].status().unwrap().pending_up as u64;
    let sent = world.devices[a].db().read_sync().unwrap().sent;
    let unsealed = pending > sent.iter().map(|batch| batch.transactions).sum();
    let last_sent = sent.iter().map(|batch| batch.number).max().unwrap_or(0);
    let b = world.copy(a, 'B');
    lose(&mut world, a, Loses::Nothing);
    let junk = match random.below(3) {
        0 => put_junk(&mut world, d, old_id),
        _ => 0,
    };
    let goes_on = random.below(2) == 0;
    println!("A goes on: {goes_on}, last sent {last_sent}, unsealed {unsealed}");
    if goes_on {
        let now = world.clock(a);
        host!(world, a, |h, db| h.start(db, now)).unwrap();
    } else {
        world.lose(a);
    }
    match random.below(4) {
        0 => lose(&mut world, b, Loses::Answers),
        1 => lose(&mut world, b, Loses::Batches),
        _ => {}
    }
    let now = world.clock(b);
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    let copied = Copied {
        devices: [a, b, c, d],
        old,
        old_id,
        sure,
        last_sent,
        unsealed,
        junk,
    };
    (world, copied)
}

fn random_copy(seed: u64) {
    let mut random = Random(seed);
    let (mut world, mut copied) = copied(&mut random);
    let ([a, b, c, d], old) = (copied.devices, copied.old);
    let goes_on = world.devices[a].host.is_some();
    for step in 0..30 {
        let action = random.below(17);
        println!("step {step}: action {action}");
        match action {
            0..=2 => world.write(b, 1 + random.below(2) as usize),
            3 => world.write(if random.below(2) == 0 { c } else { d }, 1),
            // Its device may be removed before they are sent.
            4 if goes_on => world.write(a, 1),
            5 | 6 if world.devices[b].offline => world.regain_network(b),
            5 => world.lose_network(b),
            7 => world.restart(b),
            8 => {
                let is_losing = world.lose_batches_of.or(world.lose_answers_of).is_some();
                let what = match random.below(2) {
                    _ if is_losing => Loses::Nothing,
                    0 => Loses::Batches,
                    _ => Loses::Answers,
                };
                lose(&mut world, b, what);
            }
            9 | 10 => {
                // A device that still logs in with the old keys must be paired again.
                let by = if action == 9 { b } else { c };
                let new = fingerprint(&world, b);
                if new != old && is_current(&world, c, new) == Some(true) {
                    let now = world.clock(by);
                    let taken = host!(world, by, |h, db| h.remove_devices(db, &[old], false, now));
                    println!("{by} removes the old keys: {}", taken.is_ok());
                }
            }
            14 => write_batches(&mut world, b, &mut random),
            15 => {
                let of = [a, b, c][random.below(3) as usize];
                let id = if of == a {
                    copied.old_id
                } else {
                    world.devices[of].db().device_id()
                };
                let number = put_junk(&mut world, d, id);
                if of == a {
                    copied.junk = copied.junk.max(number);
                }
            }
            _ => world.pass(1 + random.below(120)),
        }
    }
    settle_down(&mut world, copied.devices);
    check(&world, &copied, seed);
}

/// Everything arrives that can, and the keys that no device uses any more go.
fn settle_down(world: &mut World, [a, b, c, d]: [usize; 4]) {
    lose(world, b, Loses::Nothing);
    world.regain_network(a);
    world.regain_network(b);
    world.pass(1_200);
    // Junk under the next number of a device holds the others back until that device meets it.
    for at in [a, b, c] {
        let is_here = world.devices[at].host.is_some();
        if is_here && world.devices[at].status().unwrap().state != State::Stopped {
            world.write(at, 1);
        }
    }
    world.pass(1_200);
    // Keys that no device uses any more. Writes that A had not sealed when it was copied show on
    // B only until its keys go (`spec/storage.md` section 15.1).
    let used = [a, b, c, d].map(|at| {
        let is_here = world.devices[at].host.is_some();
        is_here.then(|| fingerprint(world, at))
    });
    let devices = world.devices[c].status().unwrap().devices;
    let current = devices.iter().filter(|device| device.current);
    let unused: Vec<Fingerprint> = current
        .map(|device| device.fingerprint)
        .filter(|device| !used.contains(&Some(*device)))
        .collect();
    if !unused.is_empty() {
        let now = world.clock(c);
        host!(world, c, |h, db| h.remove_devices(db, &unused, false, now)).unwrap();
        world.pass(400);
    }
}

/// Every update counts once, or is told of.
fn check(world: &World, copied: &Copied, seed: u64) {
    let ([a, b, c, d], old) = (copied.devices, copied.old);
    let goes_on = world.devices[a].host.is_some();
    let is_removed = is_current(world, c, old) == Some(false);
    // A gave a number up and removed its keys before B had its own: B is paired again.
    let is_b_removed = world.devices[b].status().unwrap().state == State::Stopped;
    let mut current = vec![c, d];
    if is_b_removed {
        assert!(goes_on, "seed {seed}: nobody else removes B");
    } else {
        current.push(b);
    }
    if goes_on && !is_removed {
        current.push(a);
    }
    assert_up_to_date(world, &current);
    assert_same_records(world, &current);
    let status = world.devices[b].status().unwrap();
    let mut missing = 0;
    for record in world.devices[c].records().into_iter().flatten() {
        let key = record.key.as_str();
        let by = |at| made_by(world, at).get(key).copied().unwrap_or(0);
        let made = world.updates.get(key).copied().unwrap_or(0);
        let of_b = if is_b_removed { 0 } else { by(b) };
        let of_others = of_b + by(c) + by(d) + copied.sure.get(key).copied().unwrap_or(0);
        let counts = stock(&record);
        assert!(
            (of_others..=made).contains(&counts),
            "seed {seed}: {counts} of {made} count, at least {of_others} must: {record:?}, {status:?}"
        );
        missing += made - counts;
    }
    println!("removed {is_removed}, {missing} missing");
    if !goes_on {
        check_what_is_told(world, copied, seed);
    }
    let is_told = |at: &usize| {
        let status = world.devices[*at].status().unwrap();
        status.notices.iter().any(|notice| {
            matches!(notice, Notice::DeviceRemoved)
                || matches!(notice, Notice::BatchesLeftOut { device, .. } if *device == old)
        })
    };
    let mut told = vec![b, c, d];
    told.extend(goes_on.then_some(a));
    assert!(
        missing == 0 || told.iter().any(is_told),
        "seed {seed}: {missing}, {status:?}"
    );
}

/// A is gone, so B alone knows what A sealed: it tells how many batches reach nobody. What A had
/// in no batch counts if B removed A's keys, unless junk under A's id made B give it up: else B
/// tells of it as of one batch more.
fn check_what_is_told(world: &World, copied: &Copied, seed: u64) {
    let [_, b, c, _] = copied.devices;
    let cutoff = cutoff_of(world, c, copied.old_id);
    let received = batches_under(world, c, copied.old_id);
    let sealed = received
        .iter()
        .copied()
        .max()
        .unwrap_or(0)
        .max(copied.last_sent);
    let status = world.devices[b].status().unwrap();
    let by_b = remover(world, c, copied.old).is_some_and(|by| {
        let mut devices = status.devices.iter().filter(|d| d.fingerprint == by);
        devices.any(|d| d.this_device || d.earlier_keys_of_this_device)
    });
    let unsealed = u64::from(copied.unsealed);
    let lacks = sealed.saturating_sub(cutoff) + if by_b { 0 } else { unsealed };
    let told = told_left_out(world, b, copied.old);
    // Junk above them that B's own removal cuts off counts too: B cannot read it.
    let stays = if by_b && copied.junk > 0 { unsealed } else { 0 };
    let most = lacks + stays + copied.junk.saturating_sub(sealed.max(cutoff));
    assert!(
        (lacks..=most).contains(&told),
        "seed {seed}: {lacks} to {most} of {sealed} batches left out, {told} told: {status:?}"
    );
}

/// The device list as `at` holds it.
fn list_of(world: &World, at: usize) -> DeviceList {
    let db = world.devices[at].db.as_ref().unwrap();
    let entries = db.read_sync().unwrap().entries;
    let first = Entry::decode(&entries[0]).unwrap();
    let mut list = DeviceList::new(first.body().sync_id, first.body().signer);
    for entry in &entries {
        list.receive(entry).unwrap();
    }
    list
}

/// The keys that removed `device`, as `at` knows it.
fn remover(world: &World, at: usize, device: Fingerprint) -> Option<Fingerprint> {
    let list = list_of(world, at);
    let removal = list.entries().find(|entry| {
        matches!(&entry.body().kind, Kind::RemoveDevice { device: gone, .. } if *gone == device)
    });
    removal.map(|entry| entry.body().signer)
}

/// The number that the cut-off of `id` names, as `at` knows it.
fn cutoff_of(world: &World, at: usize, id: DeviceId) -> u64 {
    let list = list_of(world, at);
    let cutoffs = list.state().cutoffs();
    cutoffs.get(&id).map_or(u64::MAX, |cutoff| cutoff.number)
}
