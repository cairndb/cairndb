//! A device that leaves while the relay does not hold all its files yet (`spec/sync.md` section
//! 7.7): it uploads them first, since nobody could get them afterwards.

use super::attachments::{content, two_devices};
use super::*;

use cairndb::sync::{AttachmentRef, NotUploaded};

fn leave(world: &mut World, at: usize, anyway: bool) {
    let now = world.now;
    host!(world, at, |h, db| h.leave(db, anyway, now)).unwrap();
}

fn has_left(world: &World, at: usize) -> bool {
    world.devices[at].status().unwrap().state == State::Stopped
}

/// The content of the photo on `key`, as the device that stays reads it.
fn assert_reads(world: &mut World, at: usize, key: &str, photo: &[u8]) {
    let _ = world.read_photo(at, key);
    world.transfer(at);
    world.pass(5);
    assert_eq!(world.read_photo(at, key).unwrap(), photo);
}

/// A photo is not at the relay yet when its device is asked to leave: the device stays until it is,
/// also when the app ends and starts again meanwhile, and the other device then reads it.
#[test]
fn a_leave_waits_for_the_files_to_upload() {
    for restarts in [false, true] {
        let (mut world, a, b) = two_devices();
        let photo = content(1, 1_500_000);
        world.hostile = Hostile::Down;
        world.put_photo(a, "k1", &photo);
        leave(&mut world, a, false);
        world.pass(200);
        assert!(!has_left(&world, a), "{restarts}");
        if restarts {
            world.restart(a);
            world.pass(200);
            assert!(!has_left(&world, a), "after a restart");
        }
        world.hostile = Hostile::No;
        world.pass(200);
        assert!(has_left(&world, a), "{restarts}");
        assert_reads(&mut world, b, "k1", &photo);
    }
}

/// What the leave of device `at` waits for, and the files the relay refused it names.
fn waiting(world: &World, at: usize) -> Option<(ChangeWait, Vec<NotUploaded>)> {
    let change = world.devices[at].status().unwrap().change?;
    assert_eq!(change.kind, ChangeKind::Leave);
    Some((change.waits_for, change.not_uploaded))
}

/// The photos on `keys`, refused with `tooLarge`.
fn too_large(keys: &[&str]) -> Vec<NotUploaded> {
    let photo = |key: &&str| AttachmentRef::new("items", *key, "photo");
    vec![NotUploaded::new(
        keys.iter().map(photo).collect(),
        "tooLarge",
    )]
}

/// A photo is too large for the relay. The leave names it for as long as it waits, also once the
/// app cleared the notices and after a restart. It ends when the person leaves without the photo,
/// or takes it off its record.
#[test]
fn a_file_the_relay_refuses_is_named_and_the_app_decides() {
    for anyway in [true, false] {
        let (mut world, a, b) = two_devices();
        world.hostile = Hostile::TooLarge;
        world.put_photo(a, "k1", &content(1, 100_000));
        world.put_photo(a, "k2", &content(2, 100_000));
        world.pass(5);
        let now = world.now;
        host!(world, a, |h, db| h.clear_notices(db, now)).unwrap();
        leave(&mut world, a, false);
        world.pass(1);
        let named = Some((ChangeWait::Attachments, too_large(&["k1", "k2"])));
        assert_eq!(waiting(&world, a), named, "at once");
        world.pass(200);
        assert_eq!(waiting(&world, a), named);
        world.restart(a);
        world.pass(200);
        assert_eq!(waiting(&world, a), named, "after a restart");
        if anyway {
            leave(&mut world, a, true);
        } else {
            let now = world.now;
            for (key, left) in [("k1", Some(too_large(&["k2"]))), ("k2", None)] {
                let write = world.devices[a].db().write(|tx| tx.delete("items", key));
                write.unwrap();
                host!(world, a, |h, db| h.local_writes(db, now)).unwrap();
                world.pass(1);
                let named = waiting(&world, a).map(|(_, named)| named);
                assert_eq!(named.filter(|named| !named.is_empty()), left, "{key}");
            }
        }
        world.pass(200);
        assert!(has_left(&world, a), "{anyway}");
        assert_eq!(world.devices[b].status().unwrap().change, None);
    }
}

/// The leave waits for the other device when a photo is put, whose upload does not get through:
/// it waits for that too. Given up and asked for again, it still does.
#[test]
fn a_file_put_while_the_leave_waits_is_waited_for() {
    let (mut world, a, b) = two_devices();
    world.write(a, 1);
    world.settle();
    world.lose_network(b);
    world.write(a, 1);
    leave(&mut world, a, false);
    world.pass(10);
    assert_eq!(waiting(&world, a), Some((ChangeWait::OtherDevice, vec![])));
    world.hostile = Hostile::Down;
    let photo = content(3, 100_000);
    world.put_photo(a, "k1", &photo);
    world.pass(10);
    let attachments = Some((ChangeWait::Attachments, vec![]));
    assert_eq!(waiting(&world, a), attachments);
    let now = world.now;
    host!(world, a, |h, db| h.cancel_change(db, now)).unwrap();
    leave(&mut world, a, false);
    world.regain_network(b);
    world.pass(300);
    assert_eq!(waiting(&world, a), attachments);
    world.hostile = Hostile::No;
    world.pass(200);
    assert!(has_left(&world, a));
    assert_reads(&mut world, b, "k1", &photo);
}

/// The bytes of a photo were damaged on the device that leaves: the relay refuses them, and the
/// leave names the photo.
#[test]
fn a_damaged_file_is_named_while_the_leave_waits() {
    let (mut world, a, _) = two_devices();
    world.hostile = Hostile::Down;
    world.put_photo(a, "k1", &content(1, 100_000));
    leave(&mut world, a, false);
    world.damage(a);
    world.hostile = Hostile::No;
    world.pass(200);
    let photo = vec![AttachmentRef::new("items", "k1", "photo")];
    let named = vec![NotUploaded::new(photo, "tampered")];
    assert_eq!(waiting(&world, a), Some((ChangeWait::Attachments, named)));
    leave(&mut world, a, true);
    world.pass(200);
    assert!(has_left(&world, a));
}

/// The device that leaves cannot read a photo: a part of it is gone, or its storage fails. The
/// leave names it after a few tries, not at the first, and goes on once the photo can be read.
#[test]
fn a_file_that_cannot_be_read_is_named_while_the_leave_waits() {
    let cases = [
        (
            "CREATE TABLE kept AS SELECT * FROM cairn_content_parts WHERE offset > 0;
             DELETE FROM cairn_content_parts WHERE offset > 0",
            "INSERT INTO cairn_content_parts SELECT * FROM kept; DROP TABLE kept",
        ),
        (
            "UPDATE cairn_content_parts SET offset = -1 WHERE offset = 0",
            "UPDATE cairn_content_parts SET offset = 0 WHERE offset = -1",
        ),
    ];
    for (breaks, mends) in cases {
        let (mut world, a, b) = two_devices();
        let photo = content(1, 1_500_000);
        world.hostile = Hostile::Down;
        world.put_photo(a, "k1", &photo);
        leave(&mut world, a, false);
        world.storage_fails = true;
        world.change_file(a, breaks);
        world.hostile = Hostile::No;
        world.pass(5);
        let unnamed = Some((ChangeWait::Attachments, vec![]));
        assert_eq!(waiting(&world, a), unnamed, "{breaks}");
        world.pass(200);
        let attachments = vec![AttachmentRef::new("items", "k1", "photo")];
        let named = vec![NotUploaded::new(attachments, "storage")];
        let named = Some((ChangeWait::Attachments, named));
        assert_eq!(waiting(&world, a), named, "{breaks}");
        world.change_file(a, mends);
        world.pass(200);
        assert!(has_left(&world, a), "{breaks}");
        assert_reads(&mut world, b, "k1", &photo);
    }
}
