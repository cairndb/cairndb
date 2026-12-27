//! The limit of an app's account on the relay (`spec/sync.md` section 10.4), as its devices meet
//! it: they keep everything, go on reading, and send what waits once there is room.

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
