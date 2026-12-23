//! Uploads that cannot succeed cost less and less (`spec/sync.md` section 7.10, "Uploading"):
//! content damaged on the device, and a relay that is wrong about content that is right.

use cairndb::attachments::{AttachmentWrites, ContentState, ReadTry, Unavailable};
use cairndb::sync::Notice;

use super::attachments::{content, photo_ref};
use super::downloading::Step;
use super::*;

const DAMAGED: ContentState = ContentState::Unavailable(Unavailable::Tampered);

/// A device that syncs, alone, with the first wait of 5 seconds and the longest of 40.
fn one_device() -> (World, usize) {
    let mut options = options();
    options.retry_later = 5_000;
    options.attachment_retry_max = 40_000;
    let mut world = World::new(options);
    let a = world.add('A');
    world.create(a);
    world.settle();
    (world, a)
}

impl World {
    /// Changes one byte of the last part of every content device `at` holds, while its database is
    /// closed, and makes it forget that the relay holds them; then its host starts.
    fn damage(&mut self, at: usize) {
        self.reopen(at, |path| {
            let conn = rusqlite::Connection::open(path.join("db.cairn")).unwrap();
            conn.execute_batch(
                "UPDATE cairn_content_parts AS p SET bytes = CAST(substr(bytes, 1, length(bytes) - 1)
                     || CASE substr(bytes, -1) WHEN x'00' THEN x'01' ELSE x'00' END AS BLOB)
                 WHERE offset = (SELECT MAX(offset) FROM cairn_content_parts WHERE content = p.content);
                 UPDATE cairn_contents SET remote = 0;",
            )
            .unwrap();
        });
        let now = self.now;
        host!(self, at, |h, db| h.start(db, now)).unwrap();
    }

    /// The bytes held of the photo of `k1` at device `at`, damaged or not.
    fn bytes_held(&mut self, at: usize) -> Vec<u8> {
        let address = self.address(at, "k1");
        let mut held = Vec::new();
        loop {
            let before = held.len();
            cairndb_core::attachments::read(
                self.devices[at].db(),
                &address,
                before as u64,
                &mut held,
            )
            .unwrap();
            if held.len() == before {
                return held;
            }
        }
    }

    fn ask_for_exchange(&mut self, at: usize) {
        let now = self.now;
        host!(self, at, |h, db| h.sync_now(db, now)).unwrap();
        self.turn();
    }

    fn not_uploaded(&self, at: usize) -> Vec<&'static str> {
        let notices = self.devices[at].status().unwrap().notices;
        notices
            .iter()
            .filter_map(|notice| match notice {
                Notice::AttachmentNotUploaded {
                    attachments,
                    reason,
                } if *attachments == photo_ref() => Some(*reason),
                _ => None,
            })
            .collect()
    }
}

/// Content damaged on the device is sent once, not twice a minute; the app hears of it, the bytes
/// stay, and other uploads go on.
#[test]
fn damaged_content_is_sent_once() {
    let (mut world, a) = one_device();
    world.pause(a);
    world.put_photo(a, "k1", &content(1, 1_500_000));
    world.devices[a].offline = false;
    world.damage(a);
    let before = world.bytes_held(a);
    world.pass(300);
    world.ask_for_exchange(a);
    world.pass(300);
    assert_eq!(world.put_offsets, [0, 1 << 20]);
    assert_eq!(world.not_uploaded(a), ["tampered"]);
    assert_eq!(world.photo_state(a, "k1"), DAMAGED);
    assert_eq!(world.bytes_held(a), before);
    // It still counts as one the relay does not have.
    let pending = world.devices[a].status().unwrap().pending_attachments;
    assert_eq!(pending.streams, 1);
    world.put_photo(a, "k2", &content(2, 3_000));
    world.pass(6);
    assert_eq!(world.photo_state(a, "k2"), ContentState::Local);
}

/// When the relay holds the content whole, damaged bytes are replaced with good ones, but only
/// once those came and are right: until then the damaged ones stay.
#[test]
fn damaged_content_the_relay_holds_is_fetched_again() {
    let (mut world, a) = one_device();
    let photo = content(3, 1_500_000);
    world.stored(a, "k1", &photo);
    let good = world.bytes_held(a);
    world.put_offsets.clear();
    world.hostile = Hostile::WrongBytes;
    world.damage(a);
    let damaged = world.bytes_held(a);
    assert_ne!(damaged, good);
    world.pass(10);
    assert_eq!(world.parts_of(a), 2);
    assert_eq!(world.bytes_held(a), damaged);
    assert_eq!(world.photo_state(a, "k1"), DAMAGED);
    assert_eq!(
        world.read_photo(a, "k1").unwrap_err().0,
        ErrorKind::Tampered
    );
    // The next opening finds the same, and the relay is right now. A read found it tampered
    // meanwhile, which is over once the good bytes are there.
    world.hostile = Hostile::No;
    world.hold_parts_of = Some(a);
    world.restart(a);
    world.pass(2);
    let (kind, message) = world.read_photo(a, "k1").unwrap_err();
    assert_eq!(kind, ErrorKind::AttachmentUnavailable);
    assert!(message.contains("downloading"), "{message}");
    world.hold_parts_of = None;
    let held = world.held_part.take().expect("a part is asked for");
    let (id, now) = (held.id, world.now);
    let answer = world.blob(held);
    host!(world, a, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
    assert_eq!(world.bytes_held(a), damaged);
    world.pass(2);
    assert_eq!(world.bytes_held(a), good);
    assert_eq!(world.photo_state(a, "k1"), ContentState::Local);
    assert_eq!(world.read_photo(a, "k1").unwrap(), photo);
    assert!(world.put_offsets.is_empty(), "nothing was sent");
    let pending = world.devices[a].status().unwrap().pending_attachments;
    assert_eq!(pending.streams, 0);
}

/// A relay that refuses content that is right, and may refuse to delete what it holds, gets it less
/// and less often, whatever the app asks; once it is right it gets it by itself.
#[test]
fn a_relay_that_refuses_right_content_is_sent_it_less_and_less_often() {
    let conflict = BlobAnswer::Refused(ErrorCode::Conflict);
    for (deletes, puts, reason) in [
        (None, 2, "addressMismatch"),
        (Some(conflict), 1, "conflict"),
        (Some(BlobAnswer::Marked), 1, "conflict"),
    ] {
        refused_right_content(deletes, puts, reason);
    }
}

/// The relay refuses each part, and answers `deletes` to a `DELETE`: `puts` parts go each time.
fn refused_right_content(deletes: Option<BlobAnswer>, puts: usize, reason: &str) {
    let (mut world, a) = one_device();
    world.bad_deletes = deletes;
    world.pause(a);
    let photo = content(4, 3_000);
    world.put_photo(a, "k1", &photo);
    let address = world.address(a, "k1");
    let mismatch = BlobAnswer::Refused(ErrorCode::AddressMismatch);
    world.bad_puts.insert(address, mismatch);
    world.go_on(a);
    // After 0, 5, 15, 35, 75, 155 and 315 seconds: the wait grows past `attachmentRetryMax`.
    for _ in 0..50 {
        world.pass(6);
        world.ask_for_exchange(a);
    }
    assert_eq!(world.puts_refused, 6 * puts);
    assert_eq!(world.not_uploaded(a), [reason]);
    assert_eq!(world.photo_state(a, "k1"), ContentState::Uploading);
    // Sync that stops and starts sends nothing sooner.
    world.pause(a);
    world.go_on(a);
    assert_eq!(world.puts_refused, 6 * puts);
    // A database opened again tries at once.
    world.restart(a);
    world.settle();
    assert_eq!(world.puts_refused, 7 * puts);
    world.bad_puts.clear();
    world.bad_deletes = None;
    world.pass(7);
    assert_eq!(world.photo_state(a, "k1"), ContentState::Local);
}

/// So does a relay that takes the parts of an upload and then has none of them.
#[test]
fn a_relay_that_loses_parts_is_sent_them_less_and_less_often() {
    let (mut world, a) = one_device();
    world.hostile = Hostile::LosesParts;
    world.put_photo(a, "k1", &content(5, 1_500_000));
    for _ in 0..50 {
        world.pass(6);
        world.ask_for_exchange(a);
    }
    let started = world.put_offsets.iter().filter(|at| **at == 0).count();
    assert!((4..=8).contains(&started), "{started}");
    world.hostile = Hostile::No;
    world.pass(400);
    assert_eq!(world.photo_state(a, "k1"), ContentState::Local);
}

/// With every deletion accepted, a relay that then fails the last part, or refuses the content every
/// other time, is not sent the whole of it at every `retryLater`.
#[test]
fn a_relay_that_accepts_deletions_is_sent_content_less_and_less_often() {
    for hostile in [Hostile::OtherSizeAfter, Hostile::RefusesInTurn] {
        let (mut world, a) = one_device();
        world.hostile = hostile;
        world.bad_deletes = Some(BlobAnswer::Done);
        world.put_photo(a, "k1", &content(6, 3_000));
        for _ in 0..100 {
            world.pass(6);
            world.ask_for_exchange(a);
        }
        // Up to four sends for each wait of 5, 10, 20 ... seconds.
        let sent = world.put_offsets.len();
        assert!((4..=28).contains(&sent), "{hostile:?}: {sent}");
        world.hostile = Hostile::No;
        world.bad_deletes = None;
        world.pass(700);
        assert_eq!(world.photo_state(a, "k1"), ContentState::Local);
    }
}

/// A relay too busy to delete what it holds is not a wrong one: the content goes after
/// `retryLater`, and the app hears of nothing.
#[test]
fn a_relay_too_busy_to_delete_is_asked_again_soon() {
    for code in [ErrorCode::Unavailable, ErrorCode::RateLimited] {
        let (mut world, a) = one_device();
        world.pause(a);
        world.put_photo(a, "k1", &content(7, 3_000));
        // The relay holds other bytes, and is busy for a while.
        world.hostile = Hostile::OtherSizeAfter;
        world.bad_deletes = Some(BlobAnswer::Refused(code));
        world.go_on(a);
        world.pass(16);
        assert!(world.put_offsets.is_empty(), "nothing is sent meanwhile");
        world.hostile = Hostile::No;
        world.bad_deletes = None;
        world.pass(6);
        assert_eq!(world.photo_state(a, "k1"), ContentState::Local, "{code:?}");
        assert!(world.not_uploaded(a).is_empty(), "{code:?}");
    }
}

/// A repair that failed is tried again by itself, though files are downloaded on demand, and at
/// once when the app reads the file.
#[test]
fn a_repair_that_failed_is_tried_again() {
    for reads in [false, true] {
        let (mut world, a) = one_device();
        let photo = content(8, 1_500_000);
        world.stored(a, "k1", &photo);
        world.hostile = Hostile::WrongBytes;
        world.damage(a);
        world.pass(30);
        assert_eq!(world.parts_of(a), 2);
        world.hostile = Hostile::No;
        if reads {
            let error = world.look(a, "k1", ReadTry::First).unwrap();
            assert!(error.contains("downloading"), "{error}");
            world.pass(2);
        } else {
            world.pass(15);
        }
        assert_eq!(world.photo_state(a, "k1"), ContentState::Local);
        assert_eq!(world.read_photo(a, "k1").unwrap(), photo);
    }
}

/// Good bytes that came whole and that the storage cannot put in place stay, and do not come again.
#[test]
fn good_bytes_that_cannot_be_put_in_place_are_not_fetched_again() {
    let (mut world, a) = one_device();
    let photo = content(9, 1_500_000);
    let address = world.stored(a, "k1", &photo);
    world.give_switches(a);
    world.damage(a);
    let damaged = world.bytes_held(a);
    world.fail(a, Step::Uploaded, true);
    world.parts_asked.clear();
    world.pass(300);
    let asked = |world: &World| world.parts_asked.iter().filter(|p| p.1 == address).count();
    assert_eq!(asked(&world), 2);
    assert_eq!(world.bytes_held(a), damaged);
    world.fail(a, Step::Uploaded, false);
    world.pass(45);
    assert_eq!(world.photo_state(a, "k1"), ContentState::Local);
    assert_eq!(world.read_photo(a, "k1").unwrap(), photo);
    assert_eq!(asked(&world), 2);
}

/// What came of a repair goes when no record shows the attachment any more, and not before.
#[test]
fn a_repair_of_a_removed_attachment_leaves_nothing() {
    for removed in [false, true] {
        let (mut world, a) = one_device();
        world.stored(a, "k1", &content(10, 1_500_000));
        world.damage(a);
        world.hold_parts_of = Some(a);
        world.pass(1);
        let first = world.held_part.take().expect("the first part");
        let (id, now) = (first.id, world.now);
        let answer = world.blob(first);
        host!(world, a, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
        world.turn();
        let second = world.held_part.take().expect("the second part");
        let refused = BlobAnswer::Refused(ErrorCode::Internal);
        host!(world, a, |h, db| h.blob_answer(db, second.id, refused, now)).unwrap();
        if removed {
            let db = world.devices[a].db();
            db.write(|tx| tx.remove_attachment("items", "k1", "photo"))
                .unwrap();
        }
        world.pass(6);
        assert_eq!(rows_without_address(&mut world, a), i64::from(!removed));
    }
}

/// How many streams device `at` held that have no address, when its database closed.
fn rows_without_address(world: &mut World, at: usize) -> i64 {
    let mut rows = 0;
    world.reopen(at, |path| {
        rows = rusqlite::Connection::open(path.join("db.cairn"))
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM cairn_contents WHERE address IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
    });
    rows
}

/// A device that cannot read its own copy does not take the relay's for a second one.
#[test]
fn content_the_storage_cannot_check_does_not_count_as_uploaded() {
    let (mut world, a) = one_device();
    world.stored(a, "k1", &content(11, 3_000));
    let change = |world: &mut World, sql: &str| {
        world.reopen(a, |path| {
            let conn = rusqlite::Connection::open(path.join("db.cairn")).unwrap();
            conn.execute_batch(&format!("PRAGMA ignore_check_constraints = 1; {sql}"))
                .unwrap();
        });
        let now = world.now;
        host!(world, a, |h, db| h.start(db, now)).unwrap();
    };
    // SQLite gives a place no part can have, which is an error of the storage.
    world.storage_fails = true;
    change(
        &mut world,
        "UPDATE cairn_content_parts SET offset = -1; UPDATE cairn_contents SET remote = 0;",
    );
    world.pass(20);
    let uploads = |world: &World| world.devices[a].status().unwrap().pending_attachments;
    assert_eq!(uploads(&world).streams, 1);
    // The storage works again.
    change(&mut world, "UPDATE cairn_content_parts SET offset = 0;");
    world.pass(20);
    assert_eq!(uploads(&world).streams, 0);
}
