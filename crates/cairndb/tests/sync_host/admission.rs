//! The admission value the app is asked for when a new database is about to be created on the
//! relay (`spec/sync.md` section 7.2 step 3), through the host.

use super::start_over::start_over;
use super::*;
use cairndb::sync::StartOverOptions;

fn asking() -> SyncOptions {
    let mut options = options();
    options.ask_admission = true;
    options
}

/// The database the app of `at` is asked for a value for.
fn asked(world: &mut World, at: usize) -> Option<SyncId> {
    world.pass(3);
    let updates = std::mem::take(&mut world.devices[at].updates);
    updates.into_iter().find_map(|update| match update {
        HostUpdate::AdmissionNeeded { sync_id, .. } => Some(sync_id),
        _ => None,
    })
}

fn give(world: &mut World, at: usize, sync_id: SyncId, value: Option<Vec<u8>>) {
    let now = world.now;
    host!(world, at, |h, db| h.give_admission(db, sync_id, value, now)).unwrap();
    world.pass(3);
}

fn state(world: &World, at: usize) -> (State, Option<&'static str>) {
    let status = world.devices[at].host.as_ref().unwrap().status().unwrap();
    (status.state, status.error.map(|error| error.name))
}

#[test]
fn a_new_database_is_created_with_the_value_the_app_gives() {
    let mut world = World::new(asking());
    let a = world.add('A');
    world.create(a);
    let first = asked(&mut world, a).unwrap();
    give(&mut world, a, first, None);
    assert_eq!(state(&world, a).1, Some("admissionUnavailable"));
    give(&mut world, a, first, Some(b"value".to_vec()));
    assert_eq!(state(&world, a), (State::UpToDate, None));

    // Starting over asks for the new database; an answer for the old one changes nothing.
    start_over(&mut world, a, &StartOverOptions::default());
    let second = asked(&mut world, a).unwrap();
    assert_ne!(first, second);
    give(&mut world, a, first, Some(b"value".to_vec()));
    assert_ne!(state(&world, a).0, State::UpToDate);
    give(&mut world, a, second, Some(b"value".to_vec()));
    assert_eq!(state(&world, a), (State::UpToDate, None));
}

#[test]
fn a_fixed_value_and_asking_for_one_exclude_each_other() {
    let mut world = World::new(asking());
    let a = world.add('A');
    let identity = PrivateKeys::from_seeds(&world.identity);
    let device = &mut world.devices[a];
    let new = device.new_sync(world.options);
    let value = Some(b"value".to_vec());
    let refused = SyncHost::create(device.db.as_mut().unwrap(), new, &identity, value);
    assert_eq!(refused.err().unwrap().kind(), ErrorKind::InvalidValue);
}
