//! A removal or a reset of this device's own earlier keys while the relay lacks a batch sealed
//! under them (`spec/sync.md` 7.5, 7.7 and 7.9): the writes in it still reach every device.

use super::damaged_content::database_key;
use super::flows::assert_each_update_counts_once;
use super::random_copies::{counted, is_current};
use super::recovery::sync_id;
use super::snapshot_waits::{assert_up_to_date, current_header};
use super::*;
use cairndb_sync::batch::{Batch, Content, Header, Packing};
use cairndb_sync::keys::EpochKeys;
use std::collections::BTreeSet;

/// A sealed a batch of two writes that the relay never got. Its files are copied to B, which has
/// new keys, was never online, and holds that batch too. A is lost, and C syncs. Gives A's keys.
fn moved_with_an_unsent_batch() -> (World, usize, usize, Fingerprint) {
    moved_after(2)
}

/// The same, after A wrote `first` times.
fn moved_after(first: usize) -> (World, usize, usize, Fingerprint) {
    let mut world = World::new(options());
    let (a, c) = (world.add('A'), world.add('C'));
    world.write(a, first);
    world.create(a);
    world.settle();
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    let old = fingerprint(&world, a);
    world.lose_batches_of = Some(a);
    world.write(a, 2);
    world.pass(5);
    let b = world.copy(a, 'B');
    let sent = world.devices[b].db().read_sync().unwrap().sent;
    assert_eq!(sent.len(), 1, "the batch waits");
    world.lose(a);
    world.lose_network(b);
    let now = world.clock(b);
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.write(b, 1);
    world.pass(5);
    assert_ne!(fingerprint(&world, b), old, "B has keys of its own");
    (world, b, c, old)
}

fn ask(world: &mut World, at: usize, old: Fingerprint, keep: Option<usize>, anyway: bool) {
    let now = world.clock(at);
    if let Some(keep) = keep {
        let identity = PrivateKeys::from_seeds(&world.identity);
        let keep = [fingerprint(world, keep)];
        host!(world, at, |h, db| h.reset(db, identity, &keep, anyway, now)).unwrap();
    } else {
        host!(world, at, |h, db| h.remove_devices(db, &[old], anyway, now)).unwrap();
    }
}

/// The change is made, and B's and the old keys' writes are on both devices.
fn assert_nothing_is_lost(world: &World, [b, c]: [usize; 2], old: Fingerprint, what: &str) {
    let status = world.devices[b].status().unwrap();
    assert_eq!(status.change, None, "{what}: {status:?}");
    let gone = status.devices.iter().find(|d| d.fingerprint == old);
    assert!(!gone.unwrap().current, "{what}");
    for at in [b, c] {
        let records = world.devices[at].records().into_iter().flatten().count();
        assert_eq!(records, 5, "{what}: device {at}");
        assert_each_update_counts_once(world, at);
    }
    assert_up_to_date(world, &[b, c]);
}

#[test]
fn a_batch_of_the_replaced_keys_goes_before_they_are_removed() {
    for resets in [false, true] {
        for anyway in [false, true] {
            let what = format!("resets {resets}, anyway {anyway}");
            println!("{what}");
            let (mut world, b, c, old) = moved_with_an_unsent_batch();
            ask(&mut world, b, old, resets.then_some(c), anyway);
            world.regain_network(b);
            world.pass(400);
            assert_nothing_is_lost(&world, [b, c], old, &what);
        }
    }
}

/// How many batches of `device` the notices of `at` say were left out.
pub(crate) fn told_left_out(world: &World, at: usize, device: Fingerprint) -> u64 {
    let status = world.devices[at].status().unwrap();
    let left_out = status.notices.iter().map(|notice| match notice {
        Notice::BatchesLeftOut {
            device: of,
            batches,
        } if *of == device => *batches,
        _ => 0,
    });
    left_out.sum()
}

/// The relay never takes the batch. The change does not wait for good, also not with `anyway`.
/// Another copy of the files may hold the two writes too, so B does not send them under its own
/// id: it says that they were left out. What it wrote on top of them reaches C, and so does what
/// it writes from then on.
#[test]
fn a_batch_the_relay_never_takes_does_not_hold_the_change_up_for_good() {
    for resets in [false, true] {
        for anyway in [false, true] {
            let what = format!("resets {resets}, anyway {anyway}");
            println!("{what}");
            let (mut world, b, c, old) = moved_with_an_unsent_batch();
            world.lose_batches_of = Some(b);
            ask(&mut world, b, old, resets.then_some(c), anyway);
            world.regain_network(b);
            world.pass(30);
            let change = world.devices[b].status().unwrap().change;
            let waits_for = change.map(|change| change.waits_for);
            assert_eq!(waits_for, Some(ChangeWait::OwnWrites), "{what}");
            world.pass(1200);
            let status = world.devices[b].status().unwrap();
            assert_eq!(status.change, None, "{what}: {status:?}");
            world.lose_batches_of = None;
            world.write(b, 1);
            world.pass(400);
            assert_eq!(told_left_out(&world, b, old), 1, "{what}");
            assert_up_to_date(&world, &[b, c]);
            for at in [b, c] {
                assert_each_update_counts_once(&world, at);
            }
            let first = world.devices[c].records()[0].clone().unwrap();
            assert_eq!(first.values["name"], Value::from("B5"), "{what}");
            assert!(names(&world, c).contains(&"B4".to_owned()), "{what}");
        }
    }
}

/// The names of the records at `at`, in order.
fn names(world: &World, at: usize) -> Vec<String> {
    let records = world.devices[at].records().into_iter().flatten();
    let name = |record: cairndb::Record| match &record.values["name"] {
        Value::String(name) => name.clone(),
        other => panic!("{other:?}"),
    };
    records.map(name).collect()
}

/// B's keys reach the relay, but not the batch that A had sealed. On C the person removes A's
/// keys, with a cut-off below it, while B is offline and used for a week. All that B wrote there
/// saw the batch. A may have sent it, so what is in it stays out, and B tells of it. Nothing that
/// B wrote after it stays out as well, also when its app ends at any point.
#[test]
fn another_device_cuts_off_a_batch_never_sent_and_only_that_is_left_out() {
    for restarts in [false, true] {
        let (mut world, b, c, old) = moved_after(5);
        let may_be_there = |world: &mut World| {
            let sent = world.devices[b].db().read_sync().unwrap().sent;
            sent.iter()
                .map(|sent| sent.may_be_stored)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            may_be_there(&mut world),
            [true],
            "A sent it before the copy"
        );
        world.lose_batches_of = Some(b);
        world.regain_network(b);
        let new = fingerprint(&world, b);
        let is_known = |world: &World| {
            let status = world.devices[c].status().unwrap();
            status.devices.iter().any(|d| d.fingerprint == new)
        };
        world.run_until(is_known);
        world.pass(5);
        world.lose_network(b);
        world.lose_batches_of = None;
        remove(&mut world, c, old);
        for _ in 0..4 {
            world.write(b, 1);
            world.pass(60);
        }
        world.regain_network(b);
        for _ in 0..40 {
            if restarts {
                world.restart(b);
            }
            world.pass(10);
        }
        assert_eq!(told_left_out(&world, b, old), 1, "restarts {restarts}");
        assert_eq!(names(&world, c), ["B10", "B11", "B7", "B8", "B9"]);
        assert_up_to_date(&world, &[b, c]);
        for at in [b, c] {
            assert_eq!(counted(&world, at), world.updates.values().sum::<i64>() - 2);
        }
    }
}

/// Device `at` removes the keys `gone`, and the relay has it.
fn remove(world: &mut World, at: usize, gone: Fingerprint) {
    let now = world.clock(at);
    host!(world, at, |h, db| h.remove_devices(db, &[gone], false, now)).unwrap();
    world.pass(400);
    let status = world.devices[at].status().unwrap();
    assert_eq!(status.change, None, "{status:?}");
}

/// The thief at `thief` uploads bytes that mean nothing as the next batch of `device_id`, which nobody
/// can read. Gives its number.
pub(crate) fn upload_junk(world: &mut World, thief: usize, device_id: DeviceId) -> u64 {
    let number = batches_under(world, thief, device_id).len() as u64 + 1;
    assert!(upload_junk_at(world, thief, device_id, number));
    number
}

/// The same under `number`. Gives whether the relay took it.
pub(crate) fn upload_junk_at(
    world: &mut World,
    thief: usize,
    device_id: DeviceId,
    number: u64,
) -> bool {
    let sync_id = sync_id(world, thief);
    let header = Header {
        suite: 1,
        sync_id,
        device_id,
        number,
        epoch: 1,
    };
    let mut object = header.to_bytes().to_vec();
    object.extend([0x5a; 5000]);
    upload(world, thief, object)
}

/// The device at `at` uploads `object` as a batch. Gives whether the relay stored it.
pub(crate) fn upload(world: &mut World, at: usize, object: Vec<u8>) -> bool {
    let body = Body::PutBatches {
        sync_id: sync_id(world, at),
        batches: vec![object],
    };
    let bytes = Message::new(u32::MAX, body).encode();
    let now = world.now;
    let out = world.relay.receive(at as u64, &bytes, now, &OsRandom);
    let is_stored = out.iter().any(|output| {
        matches!(output, Output::Send { to, message, .. } if *to == at as u64
            && matches!(Message::decode(message).map(|message| message.body),
                Ok(Body::Results { results }) if results[0].code == 0))
    });
    world.deliver(out);
    is_stored
}

/// The thief puts a batch that it signed itself where B's next one goes, sealed under the key of
/// the epoch: B reports `batchConflict`, and moves what it wrote. The relay had B's own batch all
/// along, and shows it later: no write counts twice.
#[test]
fn a_batch_the_thief_signed_under_an_own_number_makes_no_write_count_twice() {
    let mut world = World::new(options());
    let (a, b, thief) = (world.add('A'), world.add('B'), world.add('T'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    for other in [b, thief] {
        world.pair(a, other, CodeKind::Scanned, false);
        world.settle();
    }
    world.write(b, 1);
    world.settle();
    let old = fingerprint(&world, b);
    let id = world.devices[b].db().device_id();
    let mut keys = EpochKeys::new(sync_id(&world, thief));
    keys.insert(1, database_key(&mut world, thief, a));
    let object = signed_by_the_thief(&world, thief, &keys, id, 2);
    world.lose_batches_of = Some(b);
    world.write(b, 5);
    world.pass(5);
    let sent = world.devices[b].db().read_sync().unwrap().sent;
    let own = sent[0].sealed.clone();
    assert!(upload(&mut world, thief, object));
    world.lose_batches_of = None;
    world.pass(400);
    let notices = world.devices[b].status().unwrap().notices;
    let conflict = |notice: &Notice| matches!(notice, Notice::BatchConflict { .. });
    assert!(notices.iter().any(conflict), "{notices:?}");
    assert_eq!(is_current(&world, a, old), Some(false), "they go too");
    world.changed.borrow_mut().batches.insert((id, 2), own);
    world.restart(a);
    let late = world.add('L');
    world.pair(b, late, CodeKind::Scanned, false);
    world.pass(400);
    for at in [a, b, late] {
        assert_eq!(names(&world, at).len(), 5);
        assert_each_update_counts_once(&world, at);
    }
}

/// A thief that is current goes on doing that, for ten minutes, under each new id of B: B makes
/// new keys each time, and its list grows. B can still remove the thief, and no write is lost.
#[test]
fn a_thief_that_makes_a_device_change_keys_again_and_again_can_be_removed() {
    let mut world = World::new(options());
    let (a, b, thief) = (world.add('A'), world.add('B'), world.add('T'));
    world.write(a, 5);
    world.create(a);
    world.settle();
    for other in [b, thief] {
        world.pair(a, other, CodeKind::Scanned, false);
        world.settle();
    }
    let mut keys = EpochKeys::new(sync_id(&world, thief));
    keys.insert(1, database_key(&mut world, thief, a));
    let mut met = BTreeSet::new();
    for second in 0..600 {
        let id = world.devices[b].db().device_id();
        if !met.contains(&id) {
            for number in 1..=3 {
                let object = signed_by_the_thief(&world, thief, &keys, id, number);
                if upload(&mut world, thief, object) {
                    met.insert(id);
                }
            }
        }
        if second % 20 == 0 {
            world.write(b, 1);
        }
        world.turn();
        world.second();
    }
    println!("{} ids", met.len());
    assert!(met.len() > 3, "more often than for bytes nobody can read");
    let gone = fingerprint(&world, thief);
    let now = world.clock(b);
    host!(world, b, |h, db| h.remove_devices(db, &[gone], false, now)).unwrap();
    world.pass(1_200);
    assert_eq!(is_current(&world, a, gone), Some(false));
    for at in [a, b] {
        assert_each_update_counts_once(&world, at);
    }
}

/// A batch under `id` and `number` that `thief` signed, sealed under the first epoch's key.
pub(crate) fn signed_by_the_thief(
    world: &World,
    thief: usize,
    keys: &EpochKeys,
    id: DeviceId,
    number: u64,
) -> Vec<u8> {
    let (sync_id, thief_keys) = (sync_id(world, thief), world.device_keys(thief));
    let packing = Packing {
        compress: false,
        padding_minimum: 4_096,
    };
    let content = Content::pack(vec![vec![0x5a; 100]], packing);
    let signed = Batch::sign(
        sync_id,
        id,
        number,
        [7; 32],
        content,
        &thief_keys,
        &OsRandom,
    );
    let key = keys.of_epoch(1).next().unwrap();
    let batch_key = keys.batch_key(key, 1);
    let sealed = signed.unwrap().seal(1, &batch_key, 4_096, &OsRandom);
    sealed.unwrap()
}

/// A, B and the thief T, with B's writes everywhere. B is offline while T puts junk where B's
/// next batch goes, then writes five times.
fn junk_under_the_next_number() -> (World, [usize; 3], Fingerprint) {
    junk_with(options())
}

fn junk_with(options: SyncOptions) -> (World, [usize; 3], Fingerprint) {
    let mut world = World::new(options);
    let (a, b, thief) = (world.add('A'), world.add('B'), world.add('T'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    for other in [b, thief] {
        world.pair(a, other, CodeKind::Scanned, false);
        world.settle();
    }
    world.write(b, 1);
    world.settle();
    world.report();
    let old = fingerprint(&world, b);
    world.lose_network(b);
    let now = world.clock(b);
    host!(world, b, |h, db| h.closed(db, now)).unwrap();
    let id = world.devices[b].db().device_id();
    assert_eq!(upload_junk(&mut world, thief, id), 2);
    world.write(b, 5);
    (world, [a, b, thief], old)
}

/// Junk where B's next batch goes, behind a relay that does all it should: B gives that number
/// up, takes new keys, and its writes reach the others, also after a restart at any step.
#[test]
fn junk_under_an_own_number_does_not_hold_the_writes_up() {
    for restarts in [false, true] {
        let (mut world, [a, b, _], old) = junk_under_the_next_number();
        world.regain_network(b);
        let id = world.devices[b].db().device_id();
        let sent = |world: &World| {
            let db = world.devices[b].db.as_ref().unwrap();
            db.read_sync().unwrap().sent
        };
        world.run_until(|world| !sent(world).is_empty());
        let sealed = sent(&world)[0].sealed.clone();
        for _ in 0..40 {
            world.pass(20);
            if restarts {
                world.restart(b);
            }
        }
        world.pass(200);
        assert_ne!(fingerprint(&world, b), old, "B has new keys");
        let records = world.devices[a].records().into_iter().flatten().count();
        assert_eq!(records, 5, "{:?}", world.devices[b].status());
        let status = world.devices[b].status().unwrap();
        let before = status.devices.iter().find(|d| d.fingerprint == old);
        assert!(!before.unwrap().current, "nothing counts there any more");
        assert_eq!(status.change, None);
        assert_eq!(told_left_out(&world, b, old), 0);
        // A relay that had B's batch all along, and shows it now: no write counts twice.
        world.changed.borrow_mut().batches.insert((id, 2), sealed);
        world.restart(a);
        let late = world.add('L');
        world.pair(b, late, CodeKind::Scanned, false);
        world.pass(400);
        for at in [a, b, late] {
            assert_each_update_counts_once(&world, at);
        }
        assert_up_to_date(&world, &[a, b, late]);
    }
}

/// The same under keys that B took over with a copy of A's files. A, or another copy, may hold
/// the batch: B says that its writes were left out, and what B wrote itself reaches C.
#[test]
fn junk_under_a_number_of_copied_keys_is_told_of() {
    let (mut world, b, c, old) = moved_with_an_unsent_batch();
    let earlier = world.devices[b].db().read_sync().unwrap().sent[0].device;
    assert_eq!(upload_junk(&mut world, c, earlier), 2);
    world.regain_network(b);
    world.pass(900);
    assert_eq!(told_left_out(&world, b, old), 1);
    let status = world.devices[b].status().unwrap();
    let before = status.devices.iter().find(|d| d.fingerprint == old);
    assert!(before.unwrap().current, "A may still use its keys");
    let last = world.devices[c].records()[4].clone().unwrap();
    assert_eq!(last.values["name"], Value::from("B4"));
}

/// B gave a number up, and before it can remove those keys the person removes the thief, who
/// made a snapshot whose frontier names that number. The relay refuses B's cut-off below it
/// for ten minutes (`spec/sync.md` 6.7), but not the removal of the thief.
#[test]
fn a_thief_does_not_hold_up_its_removal_with_a_number_given_up() {
    for anyway in [false, true] {
        let mut opts = options();
        opts.snapshot_transactions = 1;
        let (mut world, [a, b, thief], old) = junk_with(opts);
        let id = world.devices[b].db().device_id();
        let header = current_header(&world, a).expect("a snapshot is current");
        let keys = world.device_keys(thief);
        let mut body = header.body().clone();
        body.signer = fingerprint(&world, thief);
        body.frontier.insert(id, (2, [7; 32]));
        let header = SnapshotHeader::sign(body, &keys, &OsRandom).unwrap();
        world.changed.borrow_mut().snapshot = Some(header.encode());
        world.regain_network(b);
        world.run_until(|world| fingerprint(world, b) != old);
        let gone = fingerprint(&world, thief);
        let now = world.clock(b);
        host!(world, b, |h, db| h.remove_devices(db, &[gone], anyway, now)).unwrap();
        world.pass(200);
        let is_current = |world: &World, device| {
            let status = world.devices[a].status().unwrap();
            let mut devices = status.devices.iter();
            devices.any(|d| d.fingerprint == device && d.current)
        };
        assert!(!is_current(&world, gone), "anyway {anyway}");
        assert!(is_current(&world, old), "the relay refuses that cut-off");
        assert_eq!(world.devices[b].status().unwrap().change, None);
        world.pass(900);
        assert!(!is_current(&world, old));
        assert_up_to_date(&world, &[a, b]);
        for at in [a, b] {
            assert_each_update_counts_once(&world, at);
        }
    }
}

/// B gives a number up while it waits to leave the database: its earlier keys, which nobody would
/// remove later, go first, and all that B wrote is there.
#[test]
fn a_leaving_device_removes_the_keys_it_gave_up_first() {
    for asked_before in [false, true] {
        let (mut world, [a, b, _], old) = junk_under_the_next_number();
        let leave = |world: &mut World| {
            let now = world.clock(b);
            host!(world, b, |h, db| h.leave(db, false, now)).unwrap();
        };
        if asked_before {
            leave(&mut world);
        }
        world.regain_network(b);
        world.run_until(|world| fingerprint(world, b) != old);
        let new = fingerprint(&world, b);
        if !asked_before {
            leave(&mut world);
        }
        world.pass(900);
        let status = world.devices[a].status().unwrap();
        for device in [old, new] {
            let of = status.devices.iter().find(|d| d.fingerprint == device);
            assert!(!of.unwrap().current, "asked {asked_before}: {status:?}");
        }
        assert_eq!(names(&world, a).len(), 5);
        assert_each_update_counts_once(&world, a);
    }
}

/// B gave a number up, and its own removal of the earlier keys is on its way when the person
/// makes a reset that keeps A only, online or offline. The relay stores that removal first. The
/// reset is made all the same, without asking for the recovery words again.
#[test]
fn a_reset_goes_on_after_the_removal_of_the_keys_given_up() {
    for offline in [false, true] {
        let (mut world, [a, b, thief], old) = junk_under_the_next_number();
        world.lose_removals_of = Some(b);
        world.regain_network(b);
        world.run_until(|world| is_current(world, b, old) == Some(false));
        assert_eq!(is_current(&world, a, old), Some(true), "it is on its way");
        if offline {
            world.lose_network(b);
        }
        ask(&mut world, b, old, Some(a), false);
        world.lose_removals_of = None;
        if offline {
            world.regain_network(b);
        }
        world.pass(400);
        let status = world.devices[b].status().unwrap();
        assert_eq!(status.change, None, "offline {offline}");
        let resets = |notice: &Notice| matches!(notice, Notice::ResetNotMade { .. });
        assert!(!status.notices.iter().any(resets), "{status:?}");
        for gone in [fingerprint(&world, thief), old] {
            assert_eq!(is_current(&world, a, gone), Some(false), "{offline}");
        }
        assert_eq!(names(&world, a).len(), 5);
        assert_up_to_date(&world, &[a, b]);
        for at in [a, b] {
            assert_each_update_counts_once(&world, at);
        }
    }
}

/// The relay takes the batch of the replaced keys, but its answers never reach B. The relay's heads
/// show the batch: B fetches it, sees that it is its own, and the removal or the reset does not
/// leave it out.
#[test]
fn a_batch_the_relay_took_without_an_answer_is_not_left_out() {
    for resets in [false, true] {
        for anyway in [false, true] {
            let what = format!("resets {resets}, anyway {anyway}");
            println!("{what}");
            let (mut world, b, c, old) = moved_with_an_unsent_batch();
            world.lose_answers_of = Some(b);
            ask(&mut world, b, old, resets.then_some(c), anyway);
            world.regain_network(b);
            world.pass(400);
            world.lose_answers_of = None;
            world.pass(400);
            assert_nothing_is_lost(&world, [b, c], old, &what);
            assert_eq!(told_left_out(&world, b, old), 0, "{what}");
        }
    }
}

/// The same for a device that leaves: it does not wait for good for an answer, and with `anyway`
/// what the relay has stays accepted.
#[test]
fn a_device_leaves_though_no_answer_to_its_batches_comes() {
    for anyway in [false, true] {
        let mut world = World::new(options());
        let (a, b) = (world.add('A'), world.add('B'));
        world.write(a, 5);
        world.create(a);
        world.settle();
        world.pair(a, b, CodeKind::Scanned, false);
        world.settle();
        world.lose_answers_of = Some(b);
        world.write(b, 2);
        let now = world.clock(b);
        host!(world, b, |h, db| h.leave(db, anyway, now)).unwrap();
        world.pass(600);
        let gone = fingerprint(&world, b);
        assert_eq!(is_current(&world, a, gone), Some(false), "anyway {anyway}");
        assert_each_update_counts_once(&world, a);
    }
}
