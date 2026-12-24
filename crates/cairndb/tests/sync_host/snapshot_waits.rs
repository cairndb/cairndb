//! A relay whose current snapshot lies below what it deleted, or that has none: devices download
//! no snapshot again and again, say that they wait, and one that holds what was deleted makes
//! the next (`spec/sync.md` section 8.4).

use super::flows::started_from_a_snapshot;
use super::*;

/// The header of the relay's current snapshot.
pub(crate) fn current_header(world: &World, at: usize) -> Option<SnapshotHeader> {
    let sync_id = world.devices[at].host.as_ref().unwrap().sync_id().unwrap();
    let header = world.relay.store().inner.snapshot(&sync_id).unwrap();
    header.map(|header| SnapshotHeader::decode(&header).unwrap())
}

/// The relay deletes, for every id, the batches the current snapshot covers and `more`.
pub(crate) fn delete_covered_and(world: &World, at: usize, more: u64) {
    let header = current_header(world, at).expect("a snapshot is current");
    let frontier = &header.body().frontier;
    let deleted = frontier.iter().map(|(id, (n, _))| (*id, *n + more));
    *world.pruned.borrow_mut() = Some(deleted.collect());
}

/// A and B with a current snapshot, and C, not paired yet.
pub(crate) fn with_a_snapshot() -> (World, [usize; 3]) {
    with_a_snapshot_under(options())
}

fn with_a_snapshot_under(mut opts: SyncOptions) -> (World, [usize; 3]) {
    opts.snapshot_transactions = 1;
    let mut world = World::new(opts);
    let [a, b, c] = ['A', 'B', 'C'].map(|name| world.add(name));
    world.write(a, 3);
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.write(b, 2);
    world.settle();
    world.report();
    world.report();
    (world, [a, b, c])
}

/// Device `at` writes about 2 MB, which compress to a few kilobytes, in four transactions.
fn write_2_mb(world: &mut World, at: usize) {
    for key in KEYS.iter().take(4) {
        let name = Value::from("much of the same ".repeat(30_000).as_str());
        let name = ("name".to_owned(), name);
        let db = world.devices[at].db();
        if db.get("items", key).unwrap().is_some() {
            let change = BTreeMap::from([name]);
            db.write(|tx| tx.update("items", key, &change)).unwrap();
        } else {
            let id = ("id".to_owned(), Value::from(*key));
            let record = BTreeMap::from([id, name]);
            db.write(|tx| tx.insert("items", &record)).unwrap();
        }
    }
    let clock = world.clock(at);
    host!(world, at, |h, db| h.local_writes(db, clock)).unwrap();
}

pub(crate) fn assert_up_to_date(world: &World, devices: &[usize]) {
    for &at in devices {
        let status = world.devices[at].status().unwrap();
        assert_eq!(status.state, State::UpToDate, "{at}: {status:?}");
        assert_eq!(status.pending_up, 0, "{at}: {status:?}");
        assert_eq!(status.pending_down, 0, "{at}: {status:?}");
        assert_eq!(status.waiting_for.transactions, 0, "{at}: {status:?}");
    }
    assert_same_records(world, devices);
}

/// The relay names a snapshot below what it deleted, for every request: each device downloads
/// it once at most, and says that it waits.
#[test]
fn a_snapshot_below_what_the_relay_deleted_is_downloaded_once() {
    let (mut world, [a, b, c]) = with_a_snapshot();
    delete_covered_and(&world, a, 1);
    world.snapshots_asked = 0;
    world.pair(b, c, CodeKind::Scanned, false);
    world.pass(2 * 60 * 60);
    assert!(
        world.snapshots_asked <= 3,
        "{} downloads by three devices",
        world.snapshots_asked
    );
    for at in [a, b, c] {
        let status = world.devices[at].status().unwrap();
        assert!(
            matches!(status.state, State::Waiting | State::Joining),
            "{at}: {status:?}"
        );
        let error = status.error.expect("the app is told");
        assert_eq!(error.name, "snapshotRequired", "{at}");
        assert!(error.retry_at.is_some(), "{at}");
    }
}

/// C is paired and loses the network before it loaded anything; a snapshot is current and the
/// relay deleted what it covers. A reset removes its signer, so the relay has none. C lacks what
/// was deleted, and makes none; the device that holds it does. D joins from it, and all end with
/// every record.
#[test]
fn a_device_that_lacks_deleted_batches_leaves_the_snapshot_to_one_that_holds_them() {
    for restarts in [false, true] {
        let (mut world, [a, b, c]) = with_a_snapshot();
        delete_covered_and(&world, a, 0);
        world.endless_snapshots_of = Some(c);
        world.pair(a, c, CodeKind::Scanned, false);
        world.lose_network(c);
        world.restart(c);
        world.endless_snapshots_of = None;
        let signer = current_header(&world, a).unwrap().body().signer;
        let stays = if fingerprint(&world, a) == signer {
            b
        } else {
            a
        };
        world.snapshots_asked = 0;
        let (now, fc) = (world.now, fingerprint(&world, c));
        let identity = PrivateKeys::from_seeds(&world.identity);
        host!(world, stays, |h, db| h.reset(
            db,
            identity,
            &[fc],
            false,
            now
        ))
        .unwrap();
        world.run_until(|world| current_header(world, stays).is_none());
        // C is alone for a while, and told that the relay has no snapshot to give.
        world.lose_network(stays);
        world.regain_network(c);
        if restarts {
            world.pass(2);
            world.restart(c);
            world.restart(stays);
        }
        world.write(c, 1);
        world.pass(400);
        assert!(current_header(&world, c).is_none(), "C makes none");
        let status = world.devices[c].status().unwrap();
        assert_ne!(status.state, State::UpToDate, "{status:?}");
        assert_eq!(status.error.unwrap().name, "snapshotRequired");
        world.regain_network(stays);
        world.pass(400);
        let d = world.add('D');
        world.pair(stays, d, CodeKind::Scanned, false);
        world.pass(200);
        assert_up_to_date(&world, &[stays, c, d]);
        assert!(
            world.snapshots_asked <= 2,
            "{} downloads by C and D",
            world.snapshots_asked
        );
    }
}

/// The relay deleted what a snapshot covers, and a reset leaves one device, not the snapshot's
/// signer, so the relay has none. The device goes on writing alone, and receives nothing. C
/// joins from the snapshot it then makes, and so does D after a restart, with every record.
#[test]
fn a_device_left_alone_makes_the_snapshot_a_new_one_joins_from() {
    for writes in [0, 1, 3] {
        let (mut world, [a, b, c]) = with_a_snapshot();
        delete_covered_and(&world, a, 0);
        let signer = current_header(&world, a).unwrap().body().signer;
        let stays = if fingerprint(&world, a) == signer {
            b
        } else {
            a
        };
        let (now, identity) = (world.now, PrivateKeys::from_seeds(&world.identity));
        host!(world, stays, |h, db| h.reset(db, identity, &[], false, now)).unwrap();
        world.run_until(|world| current_header(world, stays).is_none());
        for _ in 0..writes {
            world.write(stays, 2);
            world.pass(100);
        }
        world.pair(stays, c, CodeKind::Scanned, false);
        world.pass(600);
        assert_up_to_date(&world, &[stays, c]);
        assert!(started_from_a_snapshot(&world, c));
        for at in [stays, c] {
            world.restart(at);
        }
        world.write(stays, 1);
        world.write(c, 1);
        let d = world.add('D');
        world.pass(5);
        world.pair(c, d, CodeKind::Scanned, false);
        world.pass(600);
        assert_up_to_date(&world, &[stays, c, d]);
    }
}

/// The database grows larger than the devices take as a snapshot: none that large is put,
/// compressed or not. The relay deletes what the last one covers, and C joins all the same, from
/// that one and the batches after it.
#[test]
fn no_snapshot_is_made_that_the_devices_would_refuse() {
    for compresses in [true, false] {
        let mut opts = options();
        opts.snapshot_transactions = 1;
        opts.max_snapshot_bytes = 1 << 20;
        opts.compress_before_encryption = compresses;
        let mut world = World::new(opts);
        let [a, b, c] = ['A', 'B', 'C'].map(|name| world.add(name));
        world.create(a);
        world.settle();
        world.pair(a, b, CodeKind::Scanned, false);
        write_2_mb(&mut world, a);
        world.settle();
        for _ in 0..3 {
            world.report();
            world.pass(400);
        }
        let header = current_header(&world, a).expect("one while it was smaller");
        let size = header.body().content.size;
        assert!(size <= 1 << 20, "{compresses}: {size} bytes");
        assert_up_to_date(&world, &[a, b]);
        delete_covered_and(&world, a, 0);
        world.pair(b, c, CodeKind::Scanned, false);
        world.pass(200);
        assert_up_to_date(&world, &[a, b, c]);
    }
}

/// The relay deleted what a small snapshot covers, the database grew past what the devices take
/// as a snapshot, and the small one's signer goes. Nobody can make the next, so C, new, cannot
/// join, and the device left says that it waits, whatever it writes. Both go on once they are
/// opened with a higher `maxSnapshotBytes`.
#[test]
fn a_device_that_cannot_make_a_snapshot_so_large_waits_until_the_option_is_raised() {
    for leaves in [false, true] {
        let mut opts = options();
        opts.max_snapshot_bytes = 1 << 20;
        let (mut world, [a, b, c]) = with_a_snapshot_under(opts);
        delete_covered_and(&world, a, 0);
        let signer = current_header(&world, a).unwrap().body().signer;
        let (stays, goes) = if fingerprint(&world, a) == signer {
            (b, a)
        } else {
            (a, b)
        };
        write_2_mb(&mut world, stays);
        world.settle();
        world.report();
        world.report();
        let current = current_header(&world, a).expect("the small one");
        assert_eq!(current.body().signer, signer);
        let now = world.now;
        if leaves {
            host!(world, goes, |h, db| h.leave(db, false, now)).unwrap();
        } else {
            host!(world, stays, |h, db| h.remove_devices(
                db,
                &[signer],
                false,
                now
            ))
            .unwrap();
        }
        world.pass(5);
        assert!(current_header(&world, stays).is_none(), "its signer went");
        world.pair(stays, c, CodeKind::Scanned, false);
        for _ in 0..2 {
            world.pass(2 * 60 * 60);
            let joining = world.devices[c].status().unwrap();
            assert_eq!(joining.state, State::Joining, "{leaves}: {joining:?}");
            assert_eq!(joining.error.unwrap().name, "snapshotRequired");
            let status = world.devices[stays].status().unwrap();
            assert_eq!(status.state, State::Waiting, "{leaves}: {status:?}");
            world.write(stays, 1);
        }
        world.options.max_snapshot_bytes = 8 << 20;
        world.restart(stays);
        world.restart(c);
        world.pass(600);
        assert_up_to_date(&world, &[stays, c]);
        assert!(started_from_a_snapshot(&world, c));
    }
}

/// A device stops reading the database for a snapshot once the content is larger than the
/// option allows: it never holds much more than that of it.
#[test]
fn a_snapshot_too_large_is_not_read_to_its_end() {
    let mut opts = options();
    opts.max_snapshot_bytes = 1 << 20;
    opts.compress_before_encryption = false;
    let (mut world, [a, b, _]) = with_a_snapshot_under(opts);
    // About 8 MB, in more transactions than one message holds.
    for _ in 0..4 {
        write_2_mb(&mut world, a);
    }
    world.settle();
    for at in [a, b] {
        world.devices[at].peak = 0;
    }
    world.report();
    world.report();
    let peak = world.devices[a].peak.max(world.devices[b].peak);
    assert!(peak < 4 << 20, "{peak} bytes");
    assert_up_to_date(&world, &[a, b]);
}

/// C is paired and cut off before anything of its own reaches the others, and writes. The others
/// make a snapshot without it, which C's write saw nothing of. The write is sent as it is, under
/// the same keys, and every device shows it, a new one and after C's removal of the snapshot's
/// signer too (8.4).
#[test]
fn a_write_that_saw_nothing_of_a_snapshot_is_sent_as_it_is() {
    let (mut world, [a, b, c]) = with_a_snapshot();
    world.endless_snapshots_of = Some(c);
    world.pair(a, c, CodeKind::Scanned, false);
    world.lose_network(c);
    world.restart(c);
    world.endless_snapshots_of = None;
    let signer = current_header(&world, a).unwrap().body().signer;
    let stays = if fingerprint(&world, a) == signer {
        b
    } else {
        a
    };
    let (now, fc) = (world.now, fingerprint(&world, c));
    let identity = PrivateKeys::from_seeds(&world.identity);
    host!(world, stays, |h, db| h.reset(
        db,
        identity,
        &[fc],
        false,
        now
    ))
    .unwrap();
    delete_covered_and(&world, stays, 0);
    world.run_until(|world| current_header(world, stays).is_none());
    world.write(stays, 1);
    world.pass(400);
    let signer = current_header(&world, stays).expect("made without C");
    let signer = signer.body().signer;
    assert_eq!(signer, fingerprint(&world, stays));
    // The relay still has every batch: C fetches them, and does not start from the snapshot.
    *world.pruned.borrow_mut() = None;
    let record = BTreeMap::from([("id".to_owned(), Value::from("own"))]);
    let db = world.devices[c].db();
    db.write(|tx| tx.insert("items", &record)).unwrap();
    world.regain_network(c);
    world.pass(200);
    let shows = |world: &World, at: usize| {
        let db = world.devices[at].db.as_ref().unwrap();
        db.get("items", "own").unwrap().is_some()
    };
    assert_eq!(fingerprint(&world, c), fc);
    assert!(!started_from_a_snapshot(&world, c));
    assert!(shows(&world, c), "C shows its own write");
    assert!(shows(&world, stays), "and so does the other device");
    let now = world.now;
    host!(world, c, |h, db| h.remove_devices(
        db,
        &[signer],
        false,
        now
    ))
    .unwrap();
    world.pass(200);
    world.write(c, 1);
    world.pass(5);
    world.pass(400);
    let d = world.add('D');
    world.pair(c, d, CodeKind::Scanned, false);
    world.pass(400);
    assert_up_to_date(&world, &[c, d]);
    assert!(shows(&world, d));
}

/// C's write that was never sent saw one of B's that a cut-off leaves out: it stays set aside
/// when C takes new keys. The earlier keys are removed meanwhile, which changes nothing for it.
/// It comes back once the cut-off is gone, under an id no key seals for: C takes new keys once
/// more, and the write goes to the others (7.9).
#[test]
fn an_unsent_write_that_comes_back_under_an_earlier_id_is_sent() {
    let (mut world, [a, b, c]) = with_a_snapshot();
    world.pair(a, c, CodeKind::Scanned, false);
    world.write(c, 1);
    world.settle();
    let b_id = world.devices[b].db().device_id();
    let accepted = world.devices[c].db().version_vector().unwrap()[&b_id];
    world.write(b, 1);
    world.settle();
    world.lose_network(c);
    let record = BTreeMap::from([("id".to_owned(), Value::from("own"))]);
    let db = world.devices[c].db();
    db.write(|tx| tx.insert("items", &record)).unwrap();
    assert!(db.cutoff(b_id, Some(accepted)).unwrap().own);
    let first = fingerprint(&world, c);
    let clock = world.clock(c);
    host!(world, c, |h, db| h.local_writes(db, clock)).unwrap();
    world.regain_network(c);
    world.pass(30);
    let second = fingerprint(&world, c);
    assert_ne!(second, first, "new keys for the write set aside");
    let now = world.now;
    host!(world, c, |h, db| h.remove_devices(db, &[first], false, now)).unwrap();
    world.pass(30);
    let second = fingerprint(&world, c);
    let db = world.devices[c].db();
    assert!(db.get("items", "own").unwrap().is_none());
    assert_eq!(db.cutoff(b_id, None).unwrap().taken_back, 2);
    world.write(c, 1);
    world.pass(200);
    let third = fingerprint(&world, c);
    assert_ne!(third, second, "new keys to send it under");
    for at in [a, b, c] {
        let db = world.devices[at].db();
        assert!(db.get("items", "own").unwrap().is_some(), "{at}");
    }
    assert_up_to_date(&world, &[a, b, c]);
}
