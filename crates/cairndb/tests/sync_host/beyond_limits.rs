//! A thief cut off more work than a device sets aside (`spec/sync.md` section 6.6): a reset
//! proves all of it before it is signed, and every device then fetches it (7.8).

use super::after_theft::{assert_goes_on, remove_and_go, reset};
use super::removed_work::write_repeated;
use super::snapshot_waits::assert_up_to_date;
use super::*;

/// The transactions of 3.6 MB: 16 MiB are set aside after five.
const TEXTS: usize = 9;

/// A device of the person's, and one that is a thief's.
fn person_and_thief() -> (World, usize, usize) {
    let mut opts = options();
    opts.catch_up_memory = 8 << 20;
    let mut world = World::new(opts);
    let (a, thief) = (world.add('A'), world.add('T'));
    world.write(a, 1);
    world.create(a);
    world.settle();
    world.pair(a, thief, CodeKind::Scanned, false);
    world.settle();
    (world, a, thief)
}

fn write_much(world: &mut World, at: usize) {
    for text in 0..TEXTS {
        write_repeated(world, at, text);
        world.pass(15);
    }
}

/// Whether device `at` holds `sent`; megabytes, so not shown when it does not.
fn holds(world: &World, at: usize, sent: &[Option<cairndb::Record>]) -> bool {
    world.devices[at].records() == sent
}

fn ask_for_reset(world: &mut World, at: usize, keep: &[usize], anyway: bool) {
    let keep: Vec<_> = keep.iter().map(|&at| fingerprint(world, at)).collect();
    let now = world.clock(at);
    let identity = PrivateKeys::from_seeds(&world.identity);
    host!(world, at, |h, db| h.reset(db, identity, &keep, anyway, now)).unwrap();
}

#[test]
fn a_reset_after_a_recovery_brings_back_more_than_a_device_sets_aside() {
    for restarts in [false, true] {
        let (mut world, a, thief) = person_and_thief();
        world.lose_network(thief);
        write_much(&mut world, a);
        let sent = world.devices[a].records();
        remove_and_go(&mut world, thief, a);
        world.lose(a);

        let new = world.recover('N');
        assert!(!holds(&world, new, &sent), "the thief cut it off");
        if restarts {
            world.restart(new);
            world.pass(5);
        }
        reset(&mut world, new, false);
        assert!(holds(&world, new, &sent));
        assert_goes_on(&mut world, new);
    }
}

/// The person's other devices are still in the list: one makes the reset, another one is kept.
#[test]
fn a_reset_brings_back_more_than_a_device_sets_aside_on_every_device_it_keeps() {
    let (mut world, a, thief) = person_and_thief();
    let (b, c) = (world.add('B'), world.add('C'));
    for new in [b, c] {
        world.pair(a, new, CodeKind::Scanned, false);
        world.settle();
    }
    for at in [thief, b, c] {
        world.lose_network(at);
    }
    write_much(&mut world, a);
    let sent = world.devices[a].records();
    remove_and_go(&mut world, thief, a);
    world.lose(a);
    world.regain_network(b);
    world.regain_network(c);
    world.pass(60);
    assert!(!holds(&world, b, &sent), "the thief cut it off");

    ask_for_reset(&mut world, b, &[c], false);
    world.pass(200);
    assert_up_to_date(&world, &[b, c]);
    for at in [b, c] {
        assert!(holds(&world, at, &sent));
    }
    assert_goes_on(&mut world, b);
}

/// The relay serves other bytes for one of the batches: what comes after it cannot be proven. The
/// reset is not signed, and the status says what would go; the person decides.
/// The thief at `thief` cuts off what A sent, which the relay then deletes, 90 days later. B took
/// all of it in before, and C, offline, did not.
fn cut_off_and_deleted(
    limits: (u64, u64),
) -> (World, [usize; 2], Vec<Option<cairndb::Record>>, Fingerprint) {
    let mut opts = options();
    opts.snapshot_transactions = 1;
    opts.removed_work = limits;
    let mut world = World::new(opts);
    let [a, thief, b, c] = ['A', 'T', 'B', 'C'].map(|name| world.add(name));
    world.write(a, 1);
    world.create(a);
    world.settle();
    for new in [thief, b, c] {
        world.pair(a, new, CodeKind::Scanned, false);
        world.settle();
    }
    world.lose_network(thief);
    world.lose_network(c);
    for _ in 0..4 {
        world.write(a, 1);
        world.settle();
    }
    let sent = world.devices[a].records();
    assert!(holds(&world, b, &sent));
    let gone = fingerprint(&world, a);
    remove_and_go(&mut world, thief, a);
    world.lose(a);
    world.pass(60);
    assert!(!holds(&world, b, &sent), "the thief cut it off");
    if limits.0 == 0 {
        world.regain_network(c);
    }
    for _ in 0..95 {
        world.now += 23 * 60 * 60 * 1000;
        world.pass(3);
    }
    let id = super::recovery::sync_id(&world, b);
    println!(
        "DBG heads {:?} last {:?} next {:?}",
        world.relay.store().inner.batch_heads(&id).unwrap().values(),
        world.relay.store().inner.last_sweep(),
        world.relay.store().inner.sweep_at(&id)
    );
    println!(
        "DBG {:?} snaps {}",
        world.now,
        world.relay.store().inner.snapshots(&id).unwrap().len()
    );
    (world, [b, c], sent, gone)
}

#[test]
fn a_reset_keeps_what_this_device_holds_and_the_relay_deleted() {
    for keeps in [false, true] {
        let (mut world, [b, c], sent, gone) = cut_off_and_deleted((1 << 24, 1 << 26));
        world.regain_network(c);
        world.pass(60);
        let keep: &[usize] = if keeps { &[c] } else { &[] };
        ask_for_reset(&mut world, b, keep, false);
        world.pass(900);
        let status = world.devices[b].status().unwrap();
        assert_eq!(status.change, None, "{status:?}");
        assert!(holds(&world, b, &sent), "keeps {keeps}");
        let undone = |notice: &&Notice| matches!(notice, Notice::RemovalUndone { device, .. } if *device == gone);
        assert_eq!(status.notices.iter().filter(undone).count(), 1);
        let new = world.add('D');
        world.pair(b, new, CodeKind::Scanned, false);
        for _ in 0..3 {
            world.now += 24 * 60 * 60 * 1000;
            world.pass(900);
        }
        let all = if keeps { vec![b, c, new] } else { vec![b, new] };
        assert_up_to_date(&world, &all);
        assert_same_records(&world, &all);
        assert!(holds(&world, b, &sent), "keeps {keeps}");
    }
}

/// C saw that the relay held more than C sets aside, before the relay deleted it: the reset leaves
/// it out, and says so.
#[test]
fn a_reset_tells_what_the_relay_deleted_before_it() {
    let (mut world, [b, c], sent, gone) = cut_off_and_deleted((0, 0));
    world.lose(b);
    ask_for_reset(&mut world, c, &[], false);
    world.pass(600);
    let status = world.devices[c].status().unwrap();
    assert_eq!(status.change, None, "{status:?}");
    assert!(!holds(&world, c, &sent));
    let told = Notice::BatchesLeftOut {
        device: gone,
        batches: 4,
    };
    assert!(status.notices.contains(&told), "{:?}", status.notices);
}

#[test]
fn a_reset_that_cannot_prove_everything_waits_for_the_person() {
    a_batch_is_damaged(false);
}

#[test]
fn a_reset_goes_on_when_what_it_waits_for_comes_after_all() {
    a_batch_is_damaged(true);
}

fn a_batch_is_damaged(comes_back: bool) {
    let (mut world, a, thief) = person_and_thief();
    world.lose_network(thief);
    write_much(&mut world, a);
    let sent = world.devices[a].records();
    let gone = fingerprint(&world, a);
    let id = world.devices[a].status().unwrap().devices;
    let id = id
        .iter()
        .find(|device| device.this_device)
        .unwrap()
        .device_ids[0];
    let sync_id = super::recovery::sync_id(&world, a);
    remove_and_go(&mut world, thief, a);
    world.lose(a);
    let last = world.relay.store().inner.batch_heads(&sync_id).unwrap()[&id];
    let bad = last - 1;
    let good = world.relay.store().inner.batch(&sync_id, &id, bad).unwrap();
    let mut good = good.unwrap();
    let end = good.len() - 1;
    good[end] ^= 1;
    world.changed.borrow_mut().batches.insert((id, bad), good);

    let new = world.recover('N');
    world.devices[new].peak = 0;
    ask_for_reset(&mut world, new, &[], false);
    world.pass(600);
    // What is only proven is not kept.
    let peak = world.devices[new].peak;
    println!("{peak} bytes at the peak");
    assert!(peak < 20 << 20, "{peak} bytes at the peak");
    let status = world.devices[new].status().unwrap();
    let change = status.change.expect("the reset waits");
    assert_eq!(change.waits_for, ChangeWait::Unproven);
    assert_eq!(change.missing, [(gone, 2)]);

    // The relay has the good one again: nobody has to do anything.
    let bad_one = world
        .changed
        .borrow_mut()
        .batches
        .remove(&(id, bad))
        .unwrap();
    if comes_back {
        world.pass(2 * 60 * 60);
        let status = world.devices[new].status().unwrap();
        assert_eq!(status.change, None, "{status:?}");
        assert!(holds(&world, new, &sent));
        assert_goes_on(&mut world, new);
        return;
    }
    world
        .changed
        .borrow_mut()
        .batches
        .insert((id, bad), bad_one);

    ask_for_reset(&mut world, new, &[], true);
    world.pass(200);
    let status = world.devices[new].status().unwrap();
    assert_eq!(status.change, None, "{status:?}");
    let told = Notice::BatchesLeftOut {
        device: gone,
        batches: 2,
    };
    assert!(status.notices.contains(&told), "{status:?}");
    assert_goes_on(&mut world, new);
}
