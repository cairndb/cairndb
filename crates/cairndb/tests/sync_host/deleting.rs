//! Deleting content no record can show again (`spec/sync.md` section 7.10, "Deleting
//! content"): once its writes are stable, after a change of keys, around a quarantine, and
//! never for equal versions.

use cairndb::attachments::Attachments;

use super::attachments::{content, two_devices};
use super::*;

/// Content no record can show again is deleted (`spec/sync.md` section 7.10, "Deleting
/// content"): once the writes that put and replaced it are stable, each device asks the relay
/// to delete it, which marks it for after its grace period, and lets its own copy go. The
/// content the record shows now stays.
#[test]
fn content_no_record_can_show_again_is_deleted_once_its_writes_are_stable() {
    let (mut world, a, b) = two_devices();
    let first = content(9, 3_000);
    let second = content(10, 3_000);
    world.put_photo(a, "k1", &first);
    world.settle();
    let _ = world.read_photo(b, "k1");
    world.transfer(b);
    assert_eq!(world.read_photo(b, "k1").unwrap(), first);
    world.put_photo(a, "k1", &second);
    world.settle();
    let sync_id = world.devices[a].host.as_ref().unwrap().sync_id().unwrap();
    assert_eq!(world.relay.store().blob_marks(&sync_id).unwrap(), []);
    // Reports go round: the writes become stable, and both devices ask.
    world.report();
    world.settle();
    let marks = world.relay.store().blob_marks(&sync_id).unwrap();
    assert_eq!(marks.len(), 2, "{marks:?}");
    assert_eq!(marks[0].address, marks[1].address);
    assert!(
        world
            .relay
            .store()
            .blob(&sync_id, &marks[0].address)
            .unwrap()
            .is_some()
    );
    // Asked once: the next reports ask nothing more.
    world.report();
    assert_eq!(world.relay.store().blob_marks(&sync_id).unwrap(), marks);
    assert_eq!(world.read_photo(a, "k1").unwrap(), second);
    let _ = world.read_photo(b, "k1");
    world.transfer(b);
    assert_eq!(world.read_photo(b, "k1").unwrap(), second);
}

/// The addresses of the blobs device `at`'s keys have marked for deletion, in order.
fn marked_by(world: &World, at: usize) -> Vec<[u8; 32]> {
    let sync_id = world.devices[at].host.as_ref().unwrap().sync_id().unwrap();
    let keys = fingerprint(world, at);
    world
        .relay
        .store()
        .blob_marks(&sync_id)
        .unwrap()
        .into_iter()
        .filter(|mark| mark.device == keys)
        .map(|mark| mark.address)
        .collect()
}

/// Device `at` takes new keys (`spec/sync.md` section 7.9): its file is put back from a
/// backup taken while it held two writes it had not sealed, after it sealed them, so the file
/// takes a new id when it opens.
pub(super) fn take_new_keys(world: &mut World, at: usize) {
    let host = world.devices[at].host.take();
    world.write(at, 2);
    world.devices[at].host = host;
    let backup = world.backup(at);
    let now = world.now;
    host!(world, at, |h, db| h.start(db, now)).unwrap();
    world.settle();
    world.restore(at, &backup);
    let now = world.now;
    host!(world, at, |h, db| h.start(db, now)).unwrap();
    world.settle();
}

/// A, the only device, asks the relay to delete content it dropped, which the relay marks with
/// A's keys. A then takes new keys and removes its old ones within the grace period: the old
/// keys' marks fall with them, so A asks again under the new keys, once.
#[test]
fn content_marked_under_keys_since_removed_is_asked_again_under_the_new_ones() {
    let mut world = World::new(options());
    let a = world.add('A');
    world.create(a);
    world.settle();
    world.put_photo(a, "k1", &content(30, 3_000));
    world.settle();
    world.put_photo(a, "k1", &content(31, 3_000));
    world.settle();
    world.report();
    let dropped = marked_by(&world, a);
    assert_eq!(dropped.len(), 1, "{dropped:?}");
    let old = fingerprint(&world, a);
    // The writes the backup holds go to another record.
    world.step = 1;
    take_new_keys(&mut world, a);
    let new = fingerprint(&world, a);
    assert_ne!(new, old, "A has new keys");
    let now = world.now;
    host!(world, a, |h, db| h.remove_devices(db, &[old], false, now)).unwrap();
    world.settle();
    world.report();
    let sync_id = world.devices[a].host.as_ref().unwrap().sync_id().unwrap();
    let marks = world.relay.store().blob_marks(&sync_id).unwrap();
    assert_eq!(
        marks
            .iter()
            .map(|mark| (mark.address, mark.device))
            .collect::<Vec<_>>(),
        [(dropped[0], new)]
    );
    // Asked once under the new keys: later reports ask nothing more.
    world.report();
    assert_eq!(world.relay.store().blob_marks(&sync_id).unwrap(), marks);
    assert!(
        world
            .relay
            .store()
            .blob(&sync_id, &dropped[0])
            .unwrap()
            .is_some()
    );
}

/// B's keys change while its host runs, over a connection whose session the old keys logged in.
/// A deletion asked in that session would be marked (202) under the old keys and recorded under
/// the new ones, so B asks for nothing until the new keys have logged in: once the old keys are
/// removed, and their marks with them, the content is still marked under the new ones.
#[test]
fn no_deletion_is_asked_in_a_session_of_the_old_keys() {
    let (mut world, a, b) = two_devices();
    world.put_photo(b, "k1", &content(36, 3_000));
    world.settle();
    world.put_photo(b, "k1", &content(37, 3_000));
    world.settle();
    world.report();
    let dropped = marked_by(&world, b);
    assert_eq!(dropped.len(), 1, "{dropped:?}");
    let old = fingerprint(&world, b);
    // A cut-off on B's own id, which sets nothing aside, moves it to a new id under new keys.
    let id = world.devices[b].db().device_id();
    let last = world.devices[b].db().version_vector().unwrap()[&id];
    world.devices[b].db().cutoff(id, Some(last)).unwrap();
    let now = world.now;
    host!(world, b, |h, db| h.local_writes(db, now)).unwrap();
    world.settle();
    world.report();
    assert_ne!(fingerprint(&world, b), old, "B has new keys");
    let now = world.now;
    host!(world, a, |h, db| h.remove_devices(db, &[old], false, now)).unwrap();
    world.settle();
    world.report();
    assert_eq!(marked_by(&world, b), dropped);
}

/// A's deletions wait in turn; a transaction set aside on A (a cut-off of B's id) before the
/// second goes stops them: no deletion goes while it is, and the answer to the one out keeps
/// the content's address. Once the transaction is taken back, A asks for both.
#[test]
fn a_quarantine_while_deletions_wait_stops_them_until_it_is_taken_back() {
    let (mut world, a, b) = two_devices();
    world.put_photo(a, "k1", &content(32, 3_000));
    world.settle();
    world.put_photo(a, "k1", &content(33, 3_000));
    world.settle();
    world.put_photo(a, "k1", &content(34, 3_000));
    world.settle();
    // B's write, which none of A's depends on, to another record.
    world.step = 1;
    world.write(b, 1);
    world.settle();
    world.hold_deletes_of = Some(a);
    world.report();
    // A asked for the first deletion; the second waits for its answer.
    assert_eq!(world.held_deletes.len(), 1, "{:?}", world.held_deletes);
    let b_id = world.devices[b].db().device_id();
    let set_aside = world.devices[a].db().cutoff(b_id, Some(0)).unwrap();
    assert!(set_aside.quarantined > 0, "{set_aside:?}");
    let request = world.held_deletes.pop().unwrap();
    let first = request.address;
    let id = request.id;
    let now = world.now;
    let answer = world.blob(request);
    assert_eq!(answer, BlobAnswer::Marked);
    host!(world, a, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
    world.settle();
    world.report();
    assert!(world.held_deletes.is_empty(), "{:?}", world.held_deletes);
    assert_eq!(marked_by(&world, a), [first]);
    // Taken back, A asks for both once stability moves again: the first again, since it kept
    // its address.
    world.devices[a].db().cutoff(b_id, None).unwrap();
    world.write(b, 1);
    world.settle();
    world.report();
    assert_eq!(world.held_deletes.len(), 1, "{:?}", world.held_deletes);
    world.hold_deletes_of = None;
    let request = world.held_deletes.pop().unwrap();
    assert_eq!(request.address, first);
    let id = request.id;
    let now = world.now;
    let answer = world.blob(request);
    host!(world, a, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
    world.settle();
    world.report();
    let mut marked = marked_by(&world, a);
    marked.sort_unstable();
    assert_eq!(marked.len(), 2, "{marked:?}");
    assert!(marked.contains(&first));
}

/// The same file put on two devices at the same time gives equal versions, not a conflict
/// (`spec/merge-rules.md` section 10): each device reads it, and both contents stay in use, so
/// neither is deleted however stable their writes.
#[test]
fn equal_versions_through_sync_keep_both_contents() {
    let (mut world, a, b) = two_devices();
    let photo = content(35, 3_000);
    world.put_photo(a, "k1", &photo);
    world.put_photo(b, "k1", &photo);
    world.settle();
    world.report();
    for at in [a, b] {
        let db = world.devices[at].db();
        assert!(
            db.attachment_conflicts("items", "k1").unwrap().is_empty(),
            "device {at}"
        );
        assert_eq!(db.attachments("items", "k1").unwrap().len(), 1);
        let _ = world.read_photo(at, "k1");
        world.transfer(at);
        assert_eq!(world.read_photo(at, "k1").unwrap(), photo, "device {at}");
    }
    let sync_id = world.devices[a].host.as_ref().unwrap().sync_id().unwrap();
    assert_eq!(world.relay.store().blob_marks(&sync_id).unwrap(), []);
}

/// A deletion that keeps failing goes behind the others: they are done meanwhile, and it is once
/// the relay answers.
#[test]
fn a_deletion_that_keeps_failing_holds_back_no_other() {
    let (mut world, a, _) = two_devices();
    let mut dropped = Vec::new();
    for seed in [36, 37] {
        world.put_photo(a, "k1", &content(seed, 3_000));
        world.settle();
        dropped.push(world.address(a, "k1"));
    }
    world.put_photo(a, "k1", &content(38, 3_000));
    world.settle();
    // The first in the order they are asked in.
    dropped.sort_unstable();
    world.bad_blobs.insert(dropped[0], BlobAnswer::Failed);
    world.report();
    world.pass(3 * 61);
    assert_eq!(marked_by(&world, a), [dropped[1]]);
    world.bad_blobs.clear();
    world.pass(2 * 61);
    assert_eq!(marked_by(&world, a), dropped);
}

/// Content dropped after several deletions that keep failing is asked for next, not after all of
/// them.
#[test]
fn newly_dropped_content_does_not_wait_for_every_failed_deletion() {
    let (mut world, a, _) = two_devices();
    for seed in 40..52 {
        world.put_photo(a, "k1", &content(seed, 3_000));
        world.settle();
        let address = world.address(a, "k1");
        world.bad_blobs.insert(address, BlobAnswer::Failed);
    }
    world.put_photo(a, "k1", &content(52, 3_000));
    world.settle();
    let good = world.address(a, "k1");
    world.report();
    // Each of the twelve failed, one after another, and the first ones again.
    world.pass(13 * 61);
    assert_eq!(marked_by(&world, a), [[0; 32]; 0]);
    world.put_photo(a, "k1", &content(53, 3_000));
    world.settle();
    world.report();
    world.pass(2 * 61);
    assert_eq!(marked_by(&world, a), [good]);
    world.bad_blobs.clear();
    world.pass(61);
    assert_eq!(marked_by(&world, a).len(), 13);
}
