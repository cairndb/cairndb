//! A batch that nobody can read, which a thief's device sent or a relay damaged, holds a device
//! that recovers or joins up for a few minutes at most (`spec/sync.md` section 7.3, "Batches that
//! fail their checks").

use super::after_theft::assert_goes_on;
use super::own_batch_cutoff::{upload, upload_junk, upload_junk_at};
use super::recovery::{has_loaded, sync_id};
use super::snapshot_waits::{assert_up_to_date, current_header};
use super::*;
use std::fmt::Write as _;

use cairndb_sync::batch::Header;
use cairndb_sync::device_list::EpochStart;

/// A and the thief T, both up to date.
fn with_a_thief(options: SyncOptions) -> (World, [usize; 2]) {
    let mut world = World::new(options);
    let (a, thief) = (world.add('A'), world.add('T'));
    world.write(a, 3);
    world.create(a);
    world.settle();
    world.pair(a, thief, CodeKind::Scanned, false);
    world.write(thief, 1);
    world.settle();
    (world, [a, thief])
}

/// A new device starts to recover the database with the words.
fn recovers(world: &mut World) -> usize {
    let new = world.add('N');
    let identity = PrivateKeys::from_seeds(&world.identity);
    world.start_recovery(new, identity, None);
    new
}

/// What the device `at` was told of refused batches of `id`.
fn told_refused(world: &World, at: usize, id: DeviceId) -> bool {
    let notices = world.devices[at].status().unwrap().notices;
    let refused = |notice: &Notice| matches!(notice, Notice::BatchRefused { device_id, .. } if *device_id == id);
    notices.iter().any(refused)
}

/// Bytes with the header of batch `number` of `id` that no key opens.
fn junk(world: &World, at: usize, id: DeviceId, number: u64) -> Vec<u8> {
    let header = Header {
        suite: 1,
        sync_id: sync_id(world, at),
        device_id: id,
        number,
        epoch: 1,
    };
    let mut object = header.to_bytes().to_vec();
    object.extend([0x5a; 5000]);
    object
}

/// Removes every device but `at`, one by one or with the words, without `anyway`.
fn drop_the_others(world: &mut World, at: usize, with_words: bool) {
    let now = world.clock(at);
    if with_words {
        let identity = PrivateKeys::from_seeds(&world.identity);
        host!(world, at, |h, db| h.reset(db, identity, &[], false, now)).unwrap();
    } else {
        let status = world.devices[at].status().unwrap();
        let others = status.devices.iter();
        let others = others.filter(|d| d.current && !d.this_device);
        let others: Vec<_> = others.map(|d| d.fingerprint).collect();
        host!(world, at, |h, db| h.remove_devices(db, &others, false, now)).unwrap();
    }
}

/// The thief sends one batch of random bytes, under its own next number or the lost device's. The
/// recovery ends, the new device writes, and the thief goes without `anyway`.
#[test]
fn junk_of_a_thief_does_not_hold_a_recovery_up() {
    for (under_own, with_words, restarts) in [
        (true, false, false),
        (true, true, true),
        (false, false, true),
        (false, true, false),
    ] {
        let what = format!("own {under_own}, words {with_words}, restarts {restarts}");
        let (mut world, [a, thief]) = with_a_thief(options());
        let before = world.devices[a].records();
        let id = world.devices[if under_own { thief } else { a }]
            .db()
            .device_id();
        world.lose(a);
        upload_junk(&mut world, thief, id);
        world.lose(thief);

        let new = recovers(&mut world);
        world.pass(5);
        assert!(!has_loaded(&world, new), "it asks again first: {what}");
        world.pass(200);
        assert!(has_loaded(&world, new), "{what}");
        assert_eq!(world.devices[new].records(), before, "{what}");
        assert!(told_refused(&world, new, id), "{what}");
        world.write(new, 1);
        if restarts {
            world.restart(new);
            world.pass(5);
            assert!(has_loaded(&world, new), "{what}");
        }
        drop_the_others(&mut world, new, with_words);
        world.pass(400);
        assert_eq!(world.devices[new].status().unwrap().change, None, "{what}");
        assert_up_to_date(&world, &[new]);
        assert_goes_on(&mut world, new);
    }
}

/// The person asks for the thief's removal, or a reset, while the recovery still waits.
#[test]
fn a_change_asked_for_during_such_a_recovery_is_made() {
    for with_words in [false, true] {
        let (mut world, [a, thief]) = with_a_thief(options());
        let before = world.devices[a].records();
        let id = world.devices[thief].db().device_id();
        world.lose(a);
        upload_junk(&mut world, thief, id);
        world.lose(thief);
        let new = recovers(&mut world);
        world.pass(20);
        assert!(!has_loaded(&world, new));
        drop_the_others(&mut world, new, with_words);
        world.pass(600);
        assert_eq!(world.devices[new].status().unwrap().change, None);
        assert_eq!(world.devices[new].records(), before);
        assert_up_to_date(&world, &[new]);
    }
}

/// The relay gives wrong bytes for a batch of an honest device, once or twice, also with the
/// connection lost in between. The recovery does not end without that batch.
#[test]
fn wrong_bytes_that_pass_do_not_end_a_recovery_early() {
    for (seconds, cuts) in [(1, false), (70, false), (100, true)] {
        let (mut world, [a, thief]) = with_a_thief(options());
        let before = world.devices[a].records();
        let id = world.devices[a].db().device_id();
        let bytes = junk(&world, a, id, 1);
        world.changed.borrow_mut().batches.insert((id, 1), bytes);
        world.lose(a);
        world.lose(thief);
        let new = recovers(&mut world);
        for second in 0..seconds {
            world.pass(1);
            assert!(!has_loaded(&world, new), "{seconds} s, cuts {cuts}");
            if cuts && second % 10 == 9 {
                world.lose_network(new);
                world.pass(1);
                world.regain_network(new);
            }
        }
        world.changed.borrow_mut().batches.clear();
        world.run_until(|w| has_loaded(w, new));
        assert_eq!(world.devices[new].records(), before);
        world.pass(5);
        assert_up_to_date(&world, &[new]);
    }
}

/// The relay's copy of an honest device's batch is damaged, and another device's batch depends on
/// it. The recovery ends with the rest, the app is told, and both come in once the relay has the
/// right bytes again.
#[test]
fn a_damaged_batch_of_an_honest_device_is_told_of_and_asked_for_again() {
    let (mut world, [a, b]) = with_a_thief(options());
    world.write(a, 1);
    world.settle();
    world.write(b, 1);
    world.settle();
    let before = world.devices[a].records();
    let id = world.devices[a].db().device_id();
    let last = *batches_under(&world, b, id).iter().max().unwrap();
    let bytes = junk(&world, a, id, last);
    world.changed.borrow_mut().batches.insert((id, last), bytes);
    world.lose(a);
    world.lose(b);
    let new = recovers(&mut world);
    world.pass(300);
    let status = world.devices[new].status().unwrap();
    assert_eq!(status.state, State::Waiting, "{status:?}");
    assert!(told_refused(&world, new, id), "{status:?}");
    assert!(status.pending_down > 0, "{status:?}");
    assert!(status.waiting_for.transactions > 0, "{status:?}");
    assert_ne!(world.devices[new].records(), before);

    world.changed.borrow_mut().batches.clear();
    let now = world.now;
    host!(world, new, |h, db| h.sync_now(db, now)).unwrap();
    world.pass(5);
    assert_eq!(world.devices[new].records(), before);
    assert_up_to_date(&world, &[new]);
}

/// The thief's snapshot names a batch of random bytes. The person's device starts from it, removes
/// the thief, and pairs another, which gets those bytes from the relay as a batch that counts.
#[test]
fn junk_that_a_snapshot_names_does_not_hold_a_join_up() {
    let mut opts = options();
    opts.snapshot_transactions = 1;
    let (mut world, [a, thief]) = with_a_thief(opts);
    for _ in 0..3 {
        world.write(a, 1);
        world.report();
    }
    let header = current_header(&world, a).expect("a snapshot is current");
    let id = world.devices[thief].db().device_id();
    let covered = header.body().frontier[&id].0;
    let number = batches_under(&world, a, id).len() as u64 + 1;
    assert_eq!(number, covered + 1, "the snapshot covers all");
    assert!(upload_junk_at(&mut world, thief, id, number));
    let keys = world.device_keys(thief);
    let mut body = header.body().clone();
    body.signer = fingerprint(&world, thief);
    body.frontier.insert(id, (number, [7; 32]));
    let signed = SnapshotHeader::sign(body, &keys, &OsRandom).unwrap();
    world.changed.borrow_mut().snapshot = Some(signed.encode());
    let before = world.devices[a].records();
    world.lose(a);
    world.lose(thief);
    let new = recovers(&mut world);
    world.run_until(|w| has_loaded(w, new));
    assert_eq!(world.devices[new].records(), before);
    world.changed.borrow_mut().snapshot = None;
    drop_the_others(&mut world, new, false);
    world.pass(200);
    assert_eq!(world.devices[new].status().unwrap().change, None);

    let second = world.add('S');
    world.pair(new, second, CodeKind::Scanned, false);
    world.pass(400);
    assert!(
        has_loaded(&world, second),
        "{:?}",
        world.devices[second].status()
    );
    assert_eq!(world.devices[second].records(), before);
    world.write(second, 1);
    world.pass(5);
    assert_same_records(&world, &[new, second]);
}

/// Options with which batches that wait for a key may take 4 MiB.
fn little_memory() -> SyncOptions {
    let mut opts = options();
    opts.catch_up_memory = 8 << 20;
    opts
}

/// The thief uploads `count` batches of 600 KB under the next numbers of `id`, of an epoch
/// whose key a new device does not get.
fn upload_without_a_key(world: &mut World, thief: usize, id: DeviceId, epoch: u32, count: u64) {
    let from = batches_under(world, thief, id).len() as u64 + 1;
    for number in from..from + count {
        let header = Header {
            suite: 1,
            sync_id: sync_id(world, thief),
            device_id: id,
            number,
            epoch,
        };
        let mut object = header.to_bytes().to_vec();
        object.resize(600_000, 0x5a);
        assert!(upload(world, thief, object));
    }
}

/// The thief starts an epoch whose key the words do not give, and uploads more batches of it than
/// wait in memory, under its own id or the lost device's; then one under the other id, which finds
/// no room. The recovery ends with the rest, and the thief goes.
#[test]
fn batches_without_a_key_that_fill_the_memory_do_not_hold_a_recovery_up() {
    for (under_own, with_words) in [(true, false), (false, true)] {
        let what = format!("own {under_own}, words {with_words}");
        let (mut world, [a, thief]) = with_a_thief(little_memory());
        let before = world.devices[a].records();
        let mut ids = [a, thief].map(|at| world.devices[at].db().device_id());
        if under_own {
            ids.reverse();
        }
        world.lose(a);
        assert_eq!(world.rotate_as_thief(thief, None, 8), 1);
        upload_without_a_key(&mut world, thief, ids[0], 2, 16);
        upload_without_a_key(&mut world, thief, ids[1], 2, 1);
        world.lose(thief);

        let new = recovers(&mut world);
        world.pass(200);
        let status = world.devices[new].status().unwrap();
        assert!(has_loaded(&world, new), "{what}: {status:?}");
        assert_eq!(world.devices[new].records(), before, "{what}");
        let notice = Notice::KeyNotRecovered { epoch: 2 };
        assert!(status.notices.contains(&notice), "{what}: {status:?}");
        drop_the_others(&mut world, new, with_words);
        world.pass(400);
        assert_eq!(world.devices[new].status().unwrap().change, None, "{what}");
        assert_up_to_date(&world, &[new]);
        assert_goes_on(&mut world, new);
    }
}

/// The same batches reach a device that has joined, of an epoch whose key the thief gave to
/// nobody: the device still sends what it writes.
#[test]
fn batches_without_a_key_that_fill_the_memory_do_not_stop_a_device_that_joined() {
    let (mut world, [a, thief]) = with_a_thief(little_memory());
    let id = sync_id(&world, thief);
    let identity = PrivateKeys::from_seeds(&world.identity);
    let stored = world.sign_as_thief_after(thief, None, |list, epoch, signer| {
        let wrong = |to: &cairndb_crypto::PublicKeys| {
            let key = Key::from_bytes([8; 32]);
            cairndb_crypto::make_grant(&id, epoch, &key, to, signer, &OsRandom).unwrap()
        };
        let start = EpochStart {
            epoch,
            key_check: cairndb_crypto::database_key_check(&Key::from_bytes([9; 32]), &id, epoch),
            identity_grant: wrong(identity.public_keys()),
        };
        let current = list.state().current().iter();
        let grants = current.map(|d| wrong(list.public_keys(d).unwrap()));
        (Kind::Rotate(start), grants.collect())
    });
    assert_eq!(stored, 1);
    // With the key of a later epoch, the device can write.
    assert_eq!(world.rotate_as_thief(thief, None, 7), 1);
    world.pass(5);
    world.lose_network(a);
    let of_thief = world.devices[thief].db().device_id();
    upload_without_a_key(&mut world, thief, of_thief, 2, 16);
    world.lose(thief);
    world.write(a, 1);
    world.regain_network(a);
    world.pass(30);
    let status = world.devices[a].status().unwrap();
    assert!(status.pending_down > 0, "{status:?}");
    assert_eq!(status.pending_up, 0, "{status:?}");
    assert_eq!(status.state, State::Waiting, "{status:?}");
}

/// About 500 KB, compressed, of text that differs with `seed`.
fn long_text(seed: u64) -> String {
    let mut state = seed + 1;
    let mut text = String::new();
    while text.len() < 1_000_000 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        write!(text, "{:08x}", state >> 32).unwrap();
    }
    text
}

/// An honest device's batches take more than may wait for their key. It comes later, from that
/// device: all of them arrive.
#[test]
fn batches_that_fill_the_memory_arrive_once_their_key_comes() {
    let (mut world, [a, thief]) = with_a_thief(little_memory());
    assert_eq!(world.rotate_as_thief(thief, None, 8), 1);
    world.settle();
    for seed in 0..12 {
        let text = Value::from(long_text(seed).as_str());
        let db = world.devices[a].db();
        db.write(|tx| tx.update("items", "k1", &BTreeMap::from([("name".to_owned(), text)])))
            .unwrap();
        let now = world.now;
        host!(world, a, |h, db| h.local_writes(db, now)).unwrap();
        world.settle();
    }
    world.lose_network(a);
    world.lose(thief);
    let new = world.recover('N');
    world.pass(200);
    assert!(has_loaded(&world, new));
    assert!(world.devices[new].status().unwrap().pending_down > 0);

    world.regain_network(a);
    world.pass(200);
    assert_eq!(world.devices[new].records(), world.devices[a].records());
    let status = world.devices[new].status().unwrap();
    assert_eq!(status.pending_down, 0, "{status:?}");
}

/// The relay's copy of a removed device's batch below its cut-off is damaged, and a current device
/// built on it. The recovery ends without both, and the device does not call itself up to date
/// before both are in.
#[test]
fn a_join_that_ended_without_a_removed_devices_batch_is_not_up_to_date() {
    let (mut world, [a, b]) = with_a_thief(options());
    world.write(b, 1);
    world.settle();
    world.write(a, 1);
    world.settle();
    let id = world.devices[b].db().device_id();
    let last = *batches_under(&world, a, id).iter().max().unwrap();
    drop_the_others(&mut world, a, false);
    world.settle();
    let before = world.devices[a].records();
    let bytes = junk(&world, a, id, last);
    world.changed.borrow_mut().batches.insert((id, last), bytes);
    world.lose(a);
    world.lose(b);
    let new = recovers(&mut world);
    world.pass(1_000);
    assert!(has_loaded(&world, new));
    assert_ne!(world.devices[new].records(), before);
    let status = world.devices[new].status().unwrap();
    assert_eq!(status.state, State::Waiting, "{status:?}");
    world.pass(3_700);
    let status = world.devices[new].status().unwrap();
    assert_eq!(status.state, State::Waiting, "{status:?}");

    world.changed.borrow_mut().batches.clear();
    let now = world.now;
    host!(world, new, |h, db| h.sync_now(db, now)).unwrap();
    world.pass(5);
    assert_eq!(world.devices[new].records(), before);
    assert_up_to_date(&world, &[new]);
}
