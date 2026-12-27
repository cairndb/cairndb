//! The limit of an app's account on the relay (`spec/sync.md` section 10.4), as its devices meet
//! it: they keep everything, go on reading, and send what waits once there is room (7.5).

use super::own_batch_cutoff::told_left_out;
use super::*;

const ACCOUNT: &[u8] = b"user-1";

fn error(world: &World, at: usize) -> Option<&'static str> {
    let status = world.devices[at].host.as_ref().unwrap().status().unwrap();
    status.error.map(|error| error.name)
}

/// A device of `ACCOUNT` that syncs, with one write on the relay.
fn synced() -> (World, usize) {
    let mut options = options();
    options.ask_admission = true;
    let mut world = World::new(options);
    let a = world.add('A');
    world.create(a);
    world.pass(3);
    let sync_id = std::mem::take(&mut world.devices[a].updates)
        .into_iter()
        .find_map(|update| match update {
            HostUpdate::AdmissionNeeded { sync_id, .. } => Some(sync_id),
            _ => None,
        })
        .unwrap();
    let now = world.now;
    let value = Some(ACCOUNT.to_vec());
    host!(world, a, |h, db| h.give_admission(db, sync_id, value, now)).unwrap();
    world.write(a, 1);
    world.pass(5);
    assert_eq!(error(&world, a), None);
    (world, a)
}

fn waiting(world: &World, at: usize) -> usize {
    let status = world.devices[at].host.as_ref().unwrap().status().unwrap();
    status.pending_up
}

#[test]
fn a_device_over_the_limit_sends_what_waits_once_there_is_room_and_the_app_asks() {
    let (mut world, a) = synced();
    let used = world.relay.account(ACCOUNT).unwrap().used;
    world.relay.set_account_limit(ACCOUNT, Some(0)).unwrap();
    world.write(a, 3);
    world.pass(5);
    assert_eq!(error(&world, a), Some("quotaExceeded"));
    assert_eq!(world.relay.account(ACCOUNT).unwrap().used, used);
    assert!(waiting(&world, a) > 0);

    // Asked while there is no room, it says so again.
    let now = world.now;
    host!(world, a, |h, db| h.sync_now(db, now)).unwrap();
    world.pass(5);
    assert_eq!(error(&world, a), Some("quotaExceeded"));

    world.relay.set_account_limit(ACCOUNT, None).unwrap();
    let now = world.now;
    host!(world, a, |h, db| h.sync_now(db, now)).unwrap();
    world.pass(5);
    let now_used = world.relay.account(ACCOUNT).unwrap().used;
    assert_eq!((waiting(&world, a), now_used > used), (0, true));
    assert_eq!(error(&world, a), None);
}

fn retry_at(world: &World, at: usize) -> Option<u64> {
    let status = world.devices[at].host.as_ref().unwrap().status().unwrap();
    status.error.and_then(|error| error.retry_at)
}

/// The `putBatches` that device `at` sent.
fn put(world: &World, at: usize) -> Count {
    let mut sent = world.traffic.of(at, Way::Up);
    let put = sent.find(|(name, _)| *name == "putBatches");
    put.map_or(Count::default(), |(_, count)| count)
}

fn puts(world: &World, at: usize) -> u64 {
    put(world, at).messages
}

/// A device that wrote with no room left on the relay, which refused it once.
fn refused() -> (World, usize) {
    let (mut world, a) = synced();
    world.relay.set_account_limit(ACCOUNT, Some(0)).unwrap();
    world.traffic.reset();
    world.write(a, 3);
    world.pass(5);
    assert_eq!(error(&world, a), Some("quotaExceeded"));
    assert_eq!(puts(&world, a), 1);
    (world, a)
}

#[test]
fn what_waits_goes_by_itself_once_there_is_room() {
    let (mut world, a) = refused();
    let again = retry_at(&world, a).expect("the time of the next try");
    assert!(again > world.now && again <= world.now + 60_000);
    // Written meanwhile: it waits as well.
    world.write(a, 2);
    world.relay.set_account_limit(ACCOUNT, None).unwrap();
    world.pass(30);
    assert_eq!(puts(&world, a), 1, "not before its time");
    world.pass(40);
    assert_eq!((waiting(&world, a), error(&world, a)), (0, None));
}

#[test]
fn a_relay_without_room_is_asked_less_and_less_often() {
    let (mut world, a) = refused();
    world.pass(6 * 60 * 60);
    // After 1, 3, 7, 15, 31, 63 and 123 minutes, then each hour.
    assert_eq!(puts(&world, a), 11);
    assert_eq!(error(&world, a), Some("quotaExceeded"));
    assert!(retry_at(&world, a).unwrap() > world.now);
    world.relay.set_account_limit(ACCOUNT, None).unwrap();
    world.pass(60 * 60);
    assert_eq!((waiting(&world, a), error(&world, a)), (0, None));
}

#[test]
fn a_restart_tries_at_once_and_then_waits_again() {
    let (mut world, a) = refused();
    world.restart(a);
    world.pass(30);
    assert_eq!(puts(&world, a), 2);
    assert_eq!(error(&world, a), Some("quotaExceeded"));
    assert!(waiting(&world, a) > 0);
    world.relay.set_account_limit(ACCOUNT, None).unwrap();
    world.pass(40);
    assert_eq!((waiting(&world, a), error(&world, a)), (0, None));
}

#[test]
fn with_room_for_a_part_that_goes_and_the_rest_later() {
    let (mut world, a) = refused();
    // These go in a batch of their own, after the first.
    world.write(a, 200);
    let all = waiting(&world, a);
    let used = world.relay.account(ACCOUNT).unwrap().used;
    let limit = used + put(&world, a).bytes;
    world.relay.set_account_limit(ACCOUNT, Some(limit)).unwrap();
    world.pass(70);
    let left = waiting(&world, a);
    assert!(left > 0 && left < all, "{left} of {all}");
    assert_eq!(error(&world, a), Some("quotaExceeded"));
    world.relay.set_account_limit(ACCOUNT, None).unwrap();
    world.pass(70);
    assert_eq!((waiting(&world, a), error(&world, a)), (0, None));
}

#[test]
fn others_changes_arrive_while_own_ones_wait_for_room() {
    let (mut world, a) = synced();
    let b = world.add('B');
    world.pair(a, b, CodeKind::Scanned, false);
    world.settle();
    world.relay.set_account_limit(ACCOUNT, Some(0)).unwrap();
    world.write(a, 3);
    world.pass(5);
    assert_eq!(error(&world, a), Some("quotaExceeded"));
    // There is room again, which only B knows yet.
    world.relay.set_account_limit(ACCOUNT, None).unwrap();
    world.write(b, 1);
    world.pass(5);
    assert!(waiting(&world, a) > 0);
    let own = world.devices[a].db().version_vector().unwrap();
    let theirs = world.devices[b].db().version_vector().unwrap();
    assert!(theirs.iter().all(|(id, last)| own.get(id) >= Some(last)));
    assert_eq!(waiting(&world, b), 0);
    world.pass(70);
    world.settle();
    assert_eq!(error(&world, a), None);
}

/// The files of a device whose batch the relay had no room for are copied, and the copy takes keys
/// of its own. The person removes the earlier keys, which a thief may have filled the quota with:
/// it does not wait for room. Another copy may still send the batch, so the device says that it is
/// left out, and what it wrote since reaches the relay once there is room (7.5, 7.7 step 5).
#[test]
fn the_earlier_keys_are_removed_while_there_is_no_room() {
    for anyway in [false, true] {
        let (mut world, a) = refused();
        let old = fingerprint(&world, a);
        let b = world.copy(a, 'B');
        world.lose(a);
        let now = world.clock(b);
        host!(world, b, |h, db| h.start(db, now)).unwrap();
        world.write(b, 1);
        world.pass(10);
        assert_ne!(fingerprint(&world, b), old, "B has keys of its own");
        assert_eq!(error(&world, b), Some("quotaExceeded"));

        let now = world.clock(b);
        host!(world, b, |h, db| h.remove_devices(db, &[old], anyway, now)).unwrap();
        world.pass(10);
        let status = world.devices[b].status().unwrap();
        assert_eq!(status.change, None, "anyway {anyway}: {status:?}");
        let gone = status.devices.iter().find(|d| d.fingerprint == old);
        assert!(!gone.unwrap().current, "anyway {anyway}");
        assert_eq!(told_left_out(&world, b, old), 1, "anyway {anyway}");

        world.relay.set_account_limit(ACCOUNT, None).unwrap();
        world.pass(60 * 60);
        assert_eq!((waiting(&world, b), error(&world, b)), (0, None));
    }
}

#[test]
fn a_device_of_a_deleted_account_stops_and_keeps_its_data() {
    let (mut world, a) = synced();
    let before = world.devices[a].db().version_vector().unwrap();
    let out = world.relay.delete_account(ACCOUNT, world.now).unwrap();
    world.deliver(out);
    world.pass(20);
    assert_eq!(error(&world, a), Some("unknownDatabase"));
    assert_eq!(world.devices[a].db().version_vector().unwrap(), before);
    world.write(a, 1);
}
