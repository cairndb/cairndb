//! Recovery with the words after a thief had a device that is current: the thief removed the
//! person's devices, which are lost too. The new device loads what the thief's list still gives,
//! and its reset brings back what the thief cut off (`spec/sync.md` 7.3, 7.8, 8.4).

use super::flows::{delete_covered, started_from, started_from_a_snapshot};
use super::own_batch_cutoff::upload_junk;
use super::recovery::sync_id;
use super::snapshot_waits::{assert_up_to_date, current_header, with_a_snapshot};
use super::*;
use cairndb_sync::device_list::{EpochStart, LastBatch};

/// The thief at `thief`, offline, removes `at` on what it holds, connects, and is gone.
pub(crate) fn remove_and_go(world: &mut World, thief: usize, at: usize) {
    let (now, print) = (world.clock(thief), fingerprint(world, at));
    host!(world, thief, |h, db| h.remove_devices(
        db,
        &[print],
        true,
        now
    ))
    .unwrap();
    world.regain_network(thief);
    world.run_until(|w| is_removed(w, at));
    world.lose(thief);
}

fn is_removed(world: &World, at: usize) -> bool {
    world.devices[at].status().unwrap().state == State::Stopped
}

/// The app on the new device `at` drops every other device with the words.
pub(crate) fn reset(world: &mut World, at: usize, anyway: bool) {
    let now = world.clock(at);
    let identity = PrivateKeys::from_seeds(&world.identity);
    host!(world, at, |h, db| h.reset(db, identity, &[], anyway, now)).unwrap();
    world.pass(200);
    let status = world.devices[at].status().unwrap();
    assert_eq!(status.change, None, "{status:?}");
    assert_eq!(status.state, State::UpToDate, "{status:?}");
}

/// A further device gets everything from the recovered one.
pub(crate) fn assert_goes_on(world: &mut World, at: usize) {
    world.write(at, 1);
    let second = world.add('S');
    world.pair(at, second, CodeKind::Scanned, false);
    world.write(second, 1);
    world.pass(900);
    assert_up_to_date(world, &[at, second]);
    assert_same_records(world, &[at, second]);
    assert_no_fork(world, &[at, second]);
}

/// The thief removes the person's only other device, naming a batch far before its last.
#[test]
fn a_recovery_and_a_reset_bring_back_what_a_thief_cut_off() {
    for restarts in [false, true] {
        let mut world = World::new(options());
        let (a, thief) = (world.add('A'), world.add('T'));
        world.write(a, 3);
        world.create(a);
        world.settle();
        world.pair(a, thief, CodeKind::Scanned, false);
        world.settle();
        world.lose_network(thief);
        for _ in 0..3 {
            world.write(a, 1);
            world.settle();
        }
        let sent = world.devices[a].records();
        remove_and_go(&mut world, thief, a);
        world.lose(a);

        let new = world.recover('N');
        assert_ne!(world.devices[new].records(), sent, "the thief cut it off");
        if restarts {
            world.restart(new);
            world.pass(5);
        }
        reset(&mut world, new, false);
        assert_eq!(world.devices[new].records(), sent);
        assert_goes_on(&mut world, new);
    }
}

/// The person's device signed the last snapshot, and the relay deleted what it covers. Then the
/// thief removes the device: no snapshot is current, and no device is left to make one.
#[test]
fn the_last_snapshot_is_enough_after_its_signer_was_removed() {
    const DAY: u64 = 24 * 60 * 60 * 1000;
    for days in [0, 100] {
        let (mut world, [a, b, _]) = with_a_snapshot();
        delete_covered(&world, a);
        let header = current_header(&world, a).unwrap();
        let (signer, frontier) = (header.body().signer, &header.body().frontier);
        let (own, thief) = if fingerprint(&world, a) == signer {
            (a, b)
        } else {
            (b, a)
        };
        world.write(own, 2);
        world.settle();
        let sent = world.devices[own].records();
        let covered = |id: &DeviceId| {
            let (number, hash) = frontier[id];
            LastBatch {
                number,
                hash: Some(hash),
            }
        };
        // Gone before its app could make a snapshot of its own.
        assert!(try_naming(&mut world, thief, signer, covered));
        world.lose(thief);
        world.lose(own);
        // Longer than the relay keeps a snapshot that another took the place of.
        world.now += days * DAY;
        world.pass(5);
        let new = world.recover('N');
        assert!(started_from_a_snapshot(&world, new));
        let notice = Notice::SnapshotOfRemovedDevice { device: signer };
        let notices = world.devices[new].status().unwrap().notices;
        assert!(notices.contains(&notice), "{notices:?}");
        reset(&mut world, new, false);
        assert_eq!(world.devices[new].records(), sent);
        assert_goes_on(&mut world, new);
    }
}

/// The person reset the list once, long before, and paired the signer of the last snapshot after
/// that. The old reset did not keep it, but did not remove it either.
#[test]
fn a_reset_from_before_the_signer_was_added_does_not_keep_its_snapshot_out() {
    let mut opts = options();
    opts.snapshot_transactions = 1;
    let signed_by_the_second = || {
        let mut world = World::new(opts);
        let [a, old, b] = ['A', 'O', 'B'].map(|name| world.add(name));
        world.write(a, 3);
        world.create(a);
        world.settle();
        world.pair(a, old, CodeKind::Scanned, false);
        world.settle();
        reset(&mut world, a, false);
        world.pair(a, b, CodeKind::Scanned, false);
        world.write(b, 2);
        world.settle();
        for _ in 0..3 {
            world.report();
        }
        let header = current_header(&world, a)?;
        (header.body().signer == fingerprint(&world, b)).then_some((world, a, b, header))
    };
    let (mut world, a, b, header) = (0..40).find_map(|_| signed_by_the_second()).unwrap();
    delete_covered(&world, a);
    let sent = world.devices[a].records();
    let covered = |id: &DeviceId| {
        let batch = header.body().frontier.get(id);
        LastBatch {
            number: batch.map_or(0, |(number, _)| *number),
            hash: batch.map(|(_, hash)| *hash),
        }
    };
    let gone = fingerprint(&world, b);
    assert!(try_naming(&mut world, a, gone, covered));
    world.lose(a);
    world.lose(b);
    world.pass(5);

    let new = world.recover('N');
    let status = world.devices[new].status().unwrap();
    assert_eq!(status.state, State::UpToDate, "{status:?}");
    assert_eq!(world.devices[new].records(), sent);
}

/// The same, but the removed signer signs its header again and names the list as it is after the
/// removal. That was made later for certain: it is not taken.
#[test]
fn a_snapshot_whose_signer_knew_of_its_removal_is_not_taken() {
    let (mut world, [a, b, _]) = with_a_snapshot();
    delete_covered(&world, a);
    let header = current_header(&world, a).unwrap();
    let signer = header.body().signer;
    let (own, thief) = if fingerprint(&world, a) == signer {
        (a, b)
    } else {
        (b, a)
    };
    let keys = world.device_keys(own);
    remove_naming_nothing(&mut world, thief, own);
    let id = sync_id(&world, thief);
    let mut list = DeviceList::new(id, header_identity(&world));
    for entry in world.relay.store().inner.entries(&id).unwrap() {
        list.receive(&entry.bytes).unwrap();
    }
    let mut body = header.body().clone();
    body.heads = list.state().heads().iter().copied().collect();
    let later = SnapshotHeader::sign(body, &keys, &OsRandom).unwrap();
    world.changed.borrow_mut().last_snapshot = Some(later.encode());
    world.lose(own);
    world.lose(thief);

    let new = world.add('N');
    let identity = PrivateKeys::from_seeds(&world.identity);
    world.start_recovery(new, identity, None);
    world.pass(300);
    assert!(!started_from_a_snapshot(&world, new));
    let status = world.devices[new].status().unwrap();
    assert_eq!(status.state, State::Joining, "{status:?}");
    let fork = Notice::ForkSuspected { device: signer };
    assert!(status.notices.contains(&fork), "{status:?}");
}

fn header_identity(world: &World) -> Fingerprint {
    let identity = PrivateKeys::from_seeds(&world.identity);
    identity.public_keys().fingerprint()
}

/// The software of the device `by` removes `gone` as if it had never written anything, until the
/// relay takes that, after ten minutes.
pub(crate) fn remove_naming_nothing(world: &mut World, by: usize, gone: usize) {
    let mut tries = 0;
    while !try_naming_nothing(world, by, fingerprint(world, gone)) {
        tries += 1;
        assert!(tries < 30, "the relay takes it after ten minutes");
        world.pass(60);
    }
}

/// Tries once; tells whether the relay took it.
pub(crate) fn try_naming_nothing(world: &mut World, by: usize, gone: [u8; 32]) -> bool {
    let nothing = |_: &DeviceId| LastBatch {
        number: 0,
        hash: None,
    };
    try_naming(world, by, gone, nothing)
}

/// The software of the device `by` removes `gone`, naming the batches `last` gives.
pub(crate) fn try_naming(
    world: &mut World,
    by: usize,
    gone: [u8; 32],
    last: impl Fn(&DeviceId) -> LastBatch,
) -> bool {
    let id = sync_id(world, by);
    let identity = PrivateKeys::from_seeds(&world.identity);
    let stored = world.sign_as_thief(by, |list, epoch, signer| {
        let key = Key::from_bytes([7; 32]);
        let to = identity.public_keys();
        let start = EpochStart {
            epoch,
            key_check: cairndb_crypto::database_key_check(&key, &id, epoch),
            identity_grant: cairndb_crypto::make_grant(&id, epoch, &key, to, signer, &OsRandom)
                .unwrap(),
        };
        let ids = &list.state().known_device_ids()[&gone];
        let kind = Kind::RemoveDevice {
            device: gone,
            cutoffs: ids.iter().map(|id| (*id, last(id))).collect(),
            epoch: Some(start),
        };
        (kind, Vec::new())
    });
    stored == 1
}

/// The thief's own software removes the person's device as if it had never written anything, which
/// the relay takes after ten minutes of trying, below what it deleted.
#[test]
fn a_removal_that_names_nothing_takes_nothing_for_good() {
    let (mut world, [a, b, _]) = with_a_snapshot();
    delete_covered(&world, a);
    let signer = current_header(&world, a).unwrap().body().signer;
    let (own, thief) = if fingerprint(&world, a) == signer {
        (a, b)
    } else {
        (b, a)
    };
    world.write(own, 2);
    world.write(thief, 1);
    world.settle();
    let sent = world.devices[own].records();
    remove_naming_nothing(&mut world, thief, own);
    world.lose(own);
    world.lose(thief);
    let new = world.recover('N');
    reset(&mut world, new, true);
    assert_eq!(world.devices[new].records(), sent);
    assert_goes_on(&mut world, new);
}

/// The same, but the person removes the thief's device where a reset was needed: the cut-off stays.
/// The recovered device holds more than it accepts, so it can put no snapshot, and a device
/// paired later waits. The app is told that a reset helps, and it does.
#[test]
fn a_removal_in_place_of_the_reset_leaves_a_device_paired_later_waiting() {
    let (mut world, [a, b, _]) = with_a_snapshot();
    delete_covered(&world, a);
    let signer = current_header(&world, a).unwrap().body().signer;
    let (own, thief) = if fingerprint(&world, a) == signer {
        (a, b)
    } else {
        (b, a)
    };
    let sent = world.devices[own].records();
    let gone = fingerprint(&world, thief);
    remove_naming_nothing(&mut world, thief, own);
    world.lose(own);
    world.lose(thief);
    let new = world.recover('N');
    let advised = |world: &World| {
        let notices = world.devices[new].status().unwrap().notices;
        notices.contains(&Notice::ResetAdvised)
    };
    assert!(advised(&world), "before the person does anything");
    let now = world.clock(new);
    host!(world, new, |h, db| h.clear_notices(db, now)).unwrap();
    host!(world, new, |h, db| h.remove_devices(db, &[gone], true, now)).unwrap();
    world.pass(900);
    assert_eq!(world.devices[new].status().unwrap().change, None);
    assert!(advised(&world), "again");
    let now = world.clock(new);
    host!(world, new, |h, db| h.clear_notices(db, now)).unwrap();
    assert!(advised(&world), "as long as its cause is there");
    world.restart(new);
    world.pass(5);
    assert!(advised(&world), "after a restart");

    let later = world.add('D');
    world.pair(new, later, CodeKind::Scanned, false);
    world.pass(900);
    let status = world.devices[later].status().unwrap();
    assert_eq!(status.state, State::Joining, "{status:?}");

    let (now, keep) = (world.clock(new), [fingerprint(&world, later)]);
    let identity = PrivateKeys::from_seeds(&world.identity);
    host!(world, new, |h, db| h.reset(db, identity, &keep, false, now)).unwrap();
    world.pass(900);
    assert_up_to_date(&world, &[new, later]);
    assert_eq!(world.devices[new].records(), sent);
    assert_same_records(&world, &[new, later]);
    let now = world.clock(new);
    host!(world, new, |h, db| h.clear_notices(db, now)).unwrap();
    assert!(!advised(&world), "the reset ended the cause");
}

/// The thief fills the list: epochs without end, and as many heads as the relay allows. The words
/// still add the new device, and its reset ends it.
#[test]
fn a_list_that_a_thief_filled_does_not_keep_the_words_out() {
    let mut world = World::new(options());
    let (a, thief) = (world.add('A'), world.add('T'));
    world.write(a, 3);
    world.create(a);
    world.settle();
    world.pair(a, thief, CodeKind::Scanned, false);
    world.settle();
    let sent = world.devices[a].records();
    world.lose(a);
    let id = sync_id(&world, thief);
    let entries = |world: &World| world.relay.store().inner.entries(&id).unwrap();
    let first = entries(&world);
    let list = |world: &World| {
        let identity = PrivateKeys::from_seeds(&world.identity);
        let mut list = DeviceList::new(id, identity.public_keys().fingerprint());
        for entry in entries(world) {
            list.receive(&entry.bytes).unwrap();
        }
        list
    };
    let parents: Vec<Hash> = list(&world).state().heads().iter().copied().collect();
    let mut refused = 0;
    for turn in 0..90 {
        // In turn on the first heads, which adds one, and on all of them.
        let on = (turn % 8 != 7).then_some(parents.as_slice());
        refused += usize::from(world.rotate_as_thief(thief, on, 7) == 0);
    }
    assert!(
        entries(&world).len() > first.len() + 60,
        "{refused} refused"
    );
    world.lose(thief);
    let new = world.recover('N');
    reset(&mut world, new, false);
    assert_eq!(world.devices[new].records(), sent);
    assert_eq!(list(&world).state().heads().len(), 1);
    assert_goes_on(&mut world, new);
}

/// Only a recovery takes the last snapshot: one that reaches past a cut-off would leave a device
/// that joins without records for good. It waits instead, for a next one or for the reset that
/// brings back what the cut-off set aside.
#[test]
fn a_device_that_joins_does_not_take_a_snapshot_that_is_not_current() {
    let (mut world, [a, b, thief]) = with_a_snapshot();
    delete_covered(&world, a);
    let last = current_header(&world, a).unwrap();
    let signer = last.body().signer;
    let (own, other) = if fingerprint(&world, a) == signer {
        (a, b)
    } else {
        (b, a)
    };
    world.pair(own, thief, CodeKind::Scanned, false);
    world.settle();
    let sent = world.devices[own].records();
    remove_naming_nothing(&mut world, thief, other);
    world.lose(thief);
    let new = world.add('D');
    world.pair(own, new, CodeKind::Scanned, false);
    world.pass(900);
    let started = started_from(&world, new);
    assert_ne!(started, Some(last.body().snapshot_id));

    let keep = [fingerprint(&world, new)];
    let now = world.clock(own);
    let identity = PrivateKeys::from_seeds(&world.identity);
    host!(world, own, |h, db| h.reset(db, identity, &keep, false, now)).unwrap();
    world.pass(900);
    assert_up_to_date(&world, &[own, new]);
    assert_eq!(world.devices[own].records(), sent);
    assert_same_records(&world, &[own, new]);
    assert_no_fork(&world, &[own, new]);
}

/// The relay lost the snapshot's content, so a recovering device cannot load. A reset waits,
/// until the person says `anyway`: then the device goes on, with what it has.
#[test]
fn a_reset_goes_on_without_a_database_that_cannot_be_loaded() {
    let (mut world, [a, b, _]) = with_a_snapshot();
    delete_covered(&world, a);
    world.lose(a);
    world.lose(b);
    world.hostile = Hostile::WrongBytes;
    let new = world.add('N');
    let identity = PrivateKeys::from_seeds(&world.identity);
    world.start_recovery(new, identity, None);
    world.pass(300);
    let status = world.devices[new].status().unwrap();
    assert_eq!(status.state, State::Joining, "{status:?}");
    let ask = |world: &mut World, anyway| {
        let now = world.clock(new);
        let identity = PrivateKeys::from_seeds(&world.identity);
        host!(world, new, |h, db| h.reset(db, identity, &[], anyway, now)).unwrap();
        // The relay takes a cut-off below what it deleted after ten minutes (6.7).
        world.pass(900);
        world.devices[new].status().unwrap()
    };
    let status = ask(&mut world, false);
    let waits = status.change.map(|change| change.waits_for);
    assert_eq!(waits, Some(ChangeWait::Loading));
    let status = ask(&mut world, true);
    assert_eq!(status.change, None, "{status:?}");
    assert_eq!(status.state, State::UpToDate, "{status:?}");
    assert_goes_on(&mut world, new);
}

/// The cut-off of `device_id` in the last reset the relay has.
fn last_reset(world: &World, id: &SyncId, device_id: &DeviceId) -> u64 {
    let entries = world.relay.store().inner.entries(id).unwrap();
    let entries = entries.iter().rev();
    let mut resets =
        entries.filter_map(
            |entry| match &Entry::decode(&entry.bytes).unwrap().body().kind {
                Kind::Reset { cutoffs, .. } => Some(cutoffs[device_id].number),
                _ => None,
            },
        );
    resets.next().unwrap()
}

/// A reset named A's last batch. Then the relay holds back its last three, and a device that
/// recovers cannot tell whether they exist. Its reset does not lower the number by itself: it
/// waits, and names it again if they come. Lowered with `anyway`, the app is told.
#[test]
fn a_reset_lowers_a_real_cut_off_only_when_the_person_says_so() {
    for comes in [true, false] {
        let mut world = World::new(options());
        let (a, b) = (world.add('A'), world.add('B'));
        world.write(a, 1);
        world.create(a);
        world.settle();
        world.pair(a, b, CodeKind::Scanned, false);
        world.settle();
        for _ in 0..6 {
            world.write(a, 1);
            world.settle();
        }
        let (id, gone) = (sync_id(&world, a), fingerprint(&world, a));
        let own_id = world.devices[a].db().device_id();
        world.lose(a);
        reset(&mut world, b, false);
        let sent = world.devices[b].records();
        world.lose(b);
        let named = last_reset(&world, &id, &own_id);
        assert_eq!(named, 7);
        world.changed.borrow_mut().lost_from = Some((own_id, named - 2));

        let new = world.recover('N');
        let now = world.clock(new);
        let identity = PrivateKeys::from_seeds(&world.identity);
        host!(world, new, |h, db| h.reset(db, identity, &[], false, now)).unwrap();
        world.pass(400);
        let status = world.devices[new].status().unwrap();
        let change = status.change.expect("it waits");
        assert_eq!(change.waits_for, ChangeWait::Unproven);
        assert_eq!(change.missing, [(gone, 3)]);
        let told = Notice::BatchesLeftOut {
            device: gone,
            batches: 3,
        };
        if comes {
            world.changed.borrow_mut().lost_from = None;
            world.pass(2 * 60 * 60);
            let status = world.devices[new].status().unwrap();
            assert_eq!(status.change, None, "{status:?}");
            assert!(!status.notices.contains(&told));
            assert_eq!(last_reset(&world, &id, &own_id), named);
            assert_eq!(world.devices[new].records(), sent);
        } else {
            reset(&mut world, new, true);
            assert!(world.devices[new].status().unwrap().notices.contains(&told));
            assert_eq!(last_reset(&world, &id, &own_id), named - 3);
        }
        assert_goes_on(&mut world, new);
    }
}

/// A thief's device removes the person's, naming a batch far above its last, and the person keeps
/// the thief's device in a reset, which names that number again; only then they remove it. Nobody
/// can show the batch it names, so a device paired later sets the person's work aside. A reset
/// that keeps no other device names the last batch there is, once the person says so, and that ends
/// it. A number that no batch can have is refused at once.
#[test]
fn a_reset_that_keeps_no_other_device_lowers_a_number_nobody_holds() {
    for junk in [false, true] {
        lowers_a_number_nobody_holds(junk);
    }
}

/// With `junk`, the thief's device put bytes that mean nothing after the person's last batch.
fn lowers_a_number_nobody_holds(junk: bool) {
    let mut world = World::new(options());
    let [a, thief, b, c] = ['A', 'T', 'B', 'C'].map(|name| world.add(name));
    world.write(a, 1);
    world.create(a);
    world.settle();
    for new in [thief, b, c] {
        world.pair(a, new, CodeKind::Scanned, false);
        world.settle();
    }
    let gone = fingerprint(&world, a);
    let own_id = world.devices[a].db().device_id();
    let naming = |number| {
        move |_: &DeviceId| LastBatch {
            number,
            hash: Some([9; 32]),
        }
    };
    let above = u64::try_from(i64::MAX).unwrap() + 1;
    assert!(!try_naming(&mut world, thief, gone, naming(above)));
    if junk {
        world.lose_network(a);
        upload_junk(&mut world, thief, own_id);
    }
    assert!(try_naming(&mut world, thief, gone, naming(1_000_000)));
    world.lose(a);
    world.pass(60);
    let keep = [thief, c].map(|at| fingerprint(&world, at));
    let now = world.clock(b);
    let identity = PrivateKeys::from_seeds(&world.identity);
    host!(world, b, |h, db| h.reset(db, identity, &keep, true, now)).unwrap();
    world.pass(200);
    let id = sync_id(&world, b);
    assert_eq!(last_reset(&world, &id, &own_id), 1_000_000, "C may hold it");
    let (now, print) = (world.clock(b), fingerprint(&world, thief));
    host!(world, b, |h, db| h.remove_devices(db, &[print], true, now)).unwrap();
    world.pass(60);
    world.lose(thief);

    world.lose_network(c);
    for _ in 0..4 {
        world.write(b, 1);
        world.write(c, 1);
        world.pass(600);
    }
    world.regain_network(c);
    world.pass(900);
    if !junk {
        // The junk waits below the cut-off until the last reset.
        assert_up_to_date(&world, &[b, c]);
    }
    let sent = world.devices[b].records();
    let now = world.clock(b);
    let identity = PrivateKeys::from_seeds(&world.identity);
    host!(world, b, |h, db| h.reset(db, identity, &[], false, now)).unwrap();
    world.pass(200);
    let change = world.devices[b].status().unwrap().change.unwrap();
    assert_eq!(change.waits_for, ChangeWait::Unproven);
    reset(&mut world, b, true);
    let heads = world.relay.store().inner.batch_heads(&id).unwrap();
    let last = last_reset(&world, &id, &own_id);
    assert_eq!(last, heads[&own_id] - u64::from(junk));
    let told = |notice: &Notice| matches!(notice, Notice::BatchesLeftOut { device, .. } if *device == gone);
    assert!(world.devices[b].status().unwrap().notices.iter().any(told));
    assert_eq!(world.devices[b].records(), sent);
    assert_goes_on(&mut world, b);
}
