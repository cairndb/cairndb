//! An epoch that a device removed meanwhile started is void, and devices that did not know yet
//! sealed under its key: every device opens what they sealed (`spec/sync.md` section 6.5).

use super::*;

/// A, offline, removes B. D leaves, so B starts an epoch, which is void once A's removal
/// arrives; C, offline while D leaves or not, writes under its key.
fn sealed_under_a_void_epoch(c_offline: bool) -> (World, [usize; 4]) {
    let mut world = World::new(options());
    let devices = ['A', 'B', 'C', 'D'].map(|name| world.add(name));
    let [a, b, c, d] = devices;
    world.write(a, 1);
    world.create(a);
    world.settle();
    for new in [b, c, d] {
        world.pair(a, new, CodeKind::Scanned, false);
    }
    world.settle();
    world.report();
    let (now, fb) = (world.now, fingerprint(&world, b));
    world.lose_network(a);
    host!(world, a, |h, db| h.remove_devices(db, &[fb], false, now)).unwrap();
    // B is the one that starts the epoch: C does not hear of the leaving before it did.
    world.lose_network(c);
    let now = world.now;
    host!(world, d, |h, db| h.leave(db, false, now)).unwrap();
    if c_offline {
        world.write(c, 1);
    }
    world.pass(200);
    world.regain_network(c);
    world.pass(30);
    for _ in 0..3 {
        world.write(c, 1);
        world.pass(5);
    }
    world.write(b, 1);
    world.pass(5);
    world.regain_network(a);
    (world, devices)
}

fn assert_up_to_date(world: &World, devices: &[usize]) {
    for &at in devices {
        let status = world.devices[at].status().unwrap();
        assert_eq!(status.state, State::UpToDate, "{at}: {status:?}");
        assert_eq!(status.pending_down, 0, "{at}: {status:?}");
        assert_eq!(status.waiting_for.transactions, 0, "{at}: {status:?}");
        let refused = |n: &Notice| matches!(n, Notice::BatchRefused { .. });
        assert!(!status.notices.iter().any(refused), "{at}: {status:?}");
    }
    assert_same_records(world, devices);
}

#[test]
fn what_was_sealed_under_a_void_epoch_is_taken_in_everywhere() {
    for (c_offline, restarts) in [(false, false), (true, false), (false, true)] {
        let (mut world, [a, _, c, _]) = sealed_under_a_void_epoch(c_offline);
        if restarts {
            world.pass(2);
            world.restart(a);
            world.restart(c);
        }
        world.pass(200);
        assert_up_to_date(&world, &[a, c]);
        let written = world.devices[a].records();
        assert!(
            written.iter().flatten().count() > 1,
            "C's writes: {written:?}"
        );
        // One that joins later, through A, and what comes after a restart.
        let e = world.add('E');
        world.pair(a, e, CodeKind::Scanned, false);
        world.pass(200);
        assert_up_to_date(&world, &[a, c, e]);
        for at in [a, c, e] {
            world.restart(at);
        }
        world.write(c, 1);
        world.pass(200);
        assert_up_to_date(&world, &[a, c, e]);
    }
}

/// B removes C and writes under the epoch it starts. The relay loses the epoch's grant to A,
/// which is offline, and B leaves without waiting for A's report (`anyway`). Only the recovery
/// words open what B wrote.
#[test]
fn a_key_only_a_device_that_left_held_comes_back_with_a_reset() {
    let mut world = World::new(options());
    let [a, b, c] = ['A', 'B', 'C'].map(|name| world.add(name));
    world.write(a, 1);
    world.create(a);
    world.settle();
    for new in [b, c] {
        world.pair(a, new, CodeKind::Scanned, false);
    }
    world.settle();
    world.report();
    world.lose_network(a);
    let (now, fc) = (world.now, fingerprint(&world, c));
    host!(world, b, |h, db| h.remove_devices(db, &[fc], false, now)).unwrap();
    world.pass(5);
    world.write(b, 1);
    let now = world.now;
    host!(world, b, |h, db| h.leave(db, true, now)).unwrap();
    world.pass(30);
    world.changed.borrow_mut().no_grants_to = Some(fingerprint(&world, a));
    world.regain_network(a);
    for _ in 0..3 {
        world.now += 24 * 60 * 60 * 1_000;
        world.pass(200);
    }
    let status = world.devices[a].status().unwrap();
    assert_eq!(status.state, State::Waiting, "{status:?}");
    assert!(status.notices.contains(&Notice::ResetAdvised), "{status:?}");

    world.changed.borrow_mut().no_grants_to = None;
    let clock = world.clock(a);
    let identity = PrivateKeys::from_seeds(&world.identity);
    let before = world.devices[a].records().into_iter().flatten().count();
    host!(world, a, |h, db| h.reset(db, identity, &[], false, clock)).unwrap();
    world.pass(200);
    let written = world.devices[a].records().into_iter().flatten().count();
    assert_eq!(written, before + 1, "B's write came");
    assert_up_to_date(&world, &[a]);
    world.restart(a);
    let e = world.add('E');
    world.pair(a, e, CodeKind::Scanned, false);
    world.pass(200);
    assert_up_to_date(&world, &[a, e]);
}
