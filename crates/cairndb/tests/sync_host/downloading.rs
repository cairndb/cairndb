//! Where a download can be (`spec/sync.md` section 7.10, "Downloading"): one that keeps failing
//! waits on its own, the others go on, and a read that waits always has a request under way, a
//! wait with an end, or an error.

use cairndb::attachments::{AttachmentWrites, Attachments, ContentState, ReadTry};
use cairndb::sync::AttachmentDownload;

use super::attachment_options::{devices_with, downloading};
use super::attachments::{cairndb_deadline, content, two_devices};
use super::random_downloads::{Random, longest_wait};
use super::*;

impl World {
    /// Device `at` puts content on record `key`, and the relay holds it: its address.
    pub(crate) fn stored(&mut self, at: usize, key: &str, bytes: &[u8]) -> [u8; 32] {
        self.put_photo(at, key, bytes);
        self.settle();
        assert_eq!(self.photo_state(at, key), ContentState::Local);
        self.last_put
    }

    /// Device `at` makes a try of a read of the photo of `key`, and its host hears of it, as a
    /// binding whose reads wait does: `None` once the content can be read, or the error.
    pub(crate) fn look(&mut self, at: usize, key: &str, read_try: ReadTry) -> Option<String> {
        let db = self.devices[at].db();
        let error = db
            .open_attachment("items", key, "photo", read_try)
            .err()
            .map(|e| e.to_string());
        let now = self.now;
        let started = host!(self, at, |h, db| h.transfer(db, now));
        if !self.storage_fails {
            started.unwrap();
        }
        self.turn();
        error
    }

    /// Device `at` stops sync, until [`World::go_on`].
    pub(crate) fn pause(&mut self, at: usize) {
        let now = self.now;
        host!(self, at, |h, db| h.stop(db, now)).unwrap();
        self.turn();
        self.devices[at].offline = true;
    }

    pub(crate) fn go_on(&mut self, at: usize) {
        self.devices[at].offline = false;
        let now = self.now;
        host!(self, at, |h, db| h.start(db, now)).unwrap();
        self.settle();
    }

    /// How many parts of content device `at` asked for since the last call.
    pub(crate) fn parts_of(&mut self, at: usize) -> usize {
        let asked = self.parts_asked.iter().filter(|(by, _)| *by == at).count();
        self.parts_asked.clear();
        asked
    }

    /// `seconds` pass, and the network runs in each.
    pub(crate) fn pass(&mut self, seconds: u64) {
        for _ in 0..seconds {
            self.second();
            self.turn();
        }
    }
}

/// Steps of the device store that a test makes fail and work again: each fails while record
/// `switch` holds an attachment with its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    /// Starting to keep a stream.
    Begin,
    /// Keeping a part of one.
    Part,
    /// Keeping a part of more than 100,000 bytes.
    Large,
    /// Removing the parts of one.
    Drop,
    /// Noting that the relay holds an upload.
    Uploaded,
}

impl World {
    /// Makes the device store of device `at` one whose steps can fail ([`World::fail`]).
    pub(crate) fn give_switches(&mut self, at: usize) {
        self.put_photo(at, "switch", b"on");
        self.settle();
        self.reopen(at, |path| {
            let conn = rusqlite::Connection::open(path.join("db.cairn")).unwrap();
            for (name, when, and) in [
                ("Begin", "INSERT ON cairn_contents", "TRUE"),
                ("Part", "INSERT ON cairn_content_parts", "TRUE"),
                (
                    "Large",
                    "INSERT ON cairn_content_parts",
                    "length(NEW.bytes) > 100000",
                ),
                ("Drop", "DELETE ON cairn_contents", "TRUE"),
                ("Uploaded", "UPDATE OF remote ON cairn_contents", "TRUE"),
            ] {
                conn.execute_batch(&format!(
                    "CREATE TRIGGER fails{name} BEFORE {when}
                     WHEN {and} AND EXISTS (SELECT 1 FROM cairn_attachments
                                  WHERE id = '{name}' AND role = 2 AND address IS NOT NULL)
                     BEGIN SELECT RAISE(ABORT, 'no room: {name}'); END"
                ))
                .unwrap();
            }
        });
        let now = self.now;
        host!(self, at, |h, db| h.start(db, now)).unwrap();
        self.settle();
    }

    /// The device store of device `at` fails at `step` from now on, or no more. Its host does
    /// not hear of the write.
    pub(crate) fn fail(&mut self, at: usize, step: Step, fails: bool) {
        self.storage_fails |= fails;
        let name = format!("{step:?}");
        let db = self.devices[at].db();
        if fails {
            let prepared = db
                .prepare_attachment("items", "image/png", 2, &b"on"[..])
                .unwrap();
            db.write(|tx| tx.put_attachment("items", "switch", Some(&name), &prepared))
                .unwrap();
        } else {
            db.write(|tx| tx.remove_attachment("items", "switch", &name))
                .unwrap();
        }
    }
}

pub(crate) const INTERNAL: BlobAnswer = BlobAnswer::Refused(ErrorCode::Internal);

/// The relay answers one blob with a fault, or never: reads of the others go on, and the one
/// that fails comes once the relay gives it, while its read waits.
#[test]
fn one_download_that_keeps_failing_holds_back_no_other() {
    for (fault, wait) in [
        (Some(INTERNAL), 0),
        (Some(BlobAnswer::Failed), 61),
        (None, cairndb_deadline() / 1_000 + 61),
    ] {
        let (mut world, a, b) = two_devices();
        let bad = world.stored(a, "k1", &content(70, 3_000));
        world.stored(a, "k2", &content(71, 3_000));
        world.bad_parts.insert(bad, fault.clone());
        let first = world.look(b, "k1", ReadTry::First).unwrap();
        assert!(first.contains("downloading"), "{fault:?}: {first}");
        world.look(b, "k2", ReadTry::First).unwrap();
        world.pass(wait);
        assert_eq!(world.look(b, "k2", ReadTry::Again), None, "{fault:?}");
        // The one that failed is asked again by itself, once the request out is answered or
        // forgotten.
        world.bad_parts.clear();
        world.pass(wait + 2 * 61);
        assert_eq!(world.look(b, "k1", ReadTry::Again), None, "{fault:?}");
    }
}

/// The same for what `attachmentDownload` asks for: the later files come, and so does a read's.
#[test]
fn one_download_that_keeps_failing_holds_back_no_other_with_all() {
    for (fault, wait) in [
        (Some(INTERNAL), 2),
        (Some(BlobAnswer::Failed), 61),
        (None, cairndb_deadline() / 1_000 + 61),
    ] {
        let (mut world, a, b) = devices_with(downloading(AttachmentDownload::All));
        world.pause(b);
        let bad = world.stored(a, "k1", &content(72, 3_000));
        world.stored(a, "k2", &content(73, 3_000));
        world.stored(a, "k3", &content(74, 3_000));
        world.bad_parts.insert(bad, fault.clone());
        world.go_on(b);
        world.pass(wait);
        for key in ["k2", "k3"] {
            assert_eq!(world.photo_state(b, key), ContentState::Local, "{fault:?}");
        }
        assert_ne!(world.photo_state(b, "k1"), ContentState::Local);
        world.bad_parts.clear();
        world.pass(wait + 2 * 61);
        assert_eq!(world.photo_state(b, "k1"), ContentState::Local, "{fault:?}");
    }
}

/// With storage that is full, `all` asks for one part in a while, not a part of every file
/// again and again; once there is room, everything comes. A read is told the storage's error.
#[test]
fn full_storage_stops_what_the_option_downloads_until_later() {
    let (mut world, a, b) = devices_with(downloading(AttachmentDownload::All));
    world.give_switches(b);
    world.pause(b);
    for n in 1..=5 {
        world.stored(a, &format!("k{n}"), &content(80 + n, 3_000));
    }
    world.fail(b, Step::Part, true);
    world.parts_of(b);
    world.devices[b].offline = false;
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.pass(50);
    assert_eq!(world.parts_of(b), 1);
    let first = world.look(b, "k3", ReadTry::First).unwrap();
    assert!(first.contains("downloading"), "{first}");
    let failed = world.look(b, "k3", ReadTry::Again).unwrap();
    assert!(failed.contains("no room"), "{failed}");
    assert_eq!(world.parts_of(b), 1);
    // The option's own next try, for one file.
    world.pass(50);
    assert_eq!(world.parts_of(b), 1);
    world.fail(b, Step::Part, false);
    world.pass(61);
    for n in 1..=5 {
        let state = world.photo_state(b, &format!("k{n}"));
        assert_eq!(state, ContentState::Local, "k{n}");
    }
}

/// A download the device cannot start to keep: a read hears why, and what the option asks for
/// comes once it can.
#[test]
fn a_download_the_storage_cannot_start_is_told_or_comes_later() {
    let (mut world, a, b) = devices_with(downloading(AttachmentDownload::All));
    world.give_switches(b);
    world.fail(b, Step::Begin, true);
    world.parts_of(b);
    world.put_photo(a, "k1", &content(90, 3_000));
    world.put_photo(a, "k2", &content(91, 3_000));
    world.pass(10);
    let _ = world.look(b, "k1", ReadTry::First);
    let failed = world.look(b, "k1", ReadTry::Again).unwrap();
    assert!(failed.contains("no room"), "{failed}");
    assert_eq!(world.parts_of(b), 0);
    world.fail(b, Step::Begin, false);
    world.pass(62);
    assert_eq!(world.photo_state(b, "k1"), ContentState::Local);
    assert_eq!(world.photo_state(b, "k2"), ContentState::Local);
}

/// A read hears that the relay lacks its content even if what the device held of it cannot be
/// dropped.
#[test]
fn a_read_hears_of_missing_content_that_cannot_be_dropped() {
    let (mut world, a, b) = two_devices();
    world.give_switches(b);
    let address = world.stored(a, "k1", &content(92, 3_000));
    let gone = BlobAnswer::Refused(ErrorCode::BlobNotFound);
    world.bad_parts.insert(address, Some(gone));
    world.fail(b, Step::Drop, true);
    world.look(b, "k1", ReadTry::First).unwrap();
    let missing = world.look(b, "k1", ReadTry::Again).unwrap();
    assert!(missing.contains("notFound"), "{missing}");
}

/// Content a read's own download found missing is still what the option wants: it comes
/// without another read once the relay has it, though the option never asked for it since it
/// was released, and started another file last.
#[test]
fn content_a_read_found_missing_comes_later_with_all() {
    let (mut world, a, b) = devices_with(downloading(AttachmentDownload::All));
    let address = world.stored(a, "k1", &content(95, 3_000));
    world.pass(1);
    world.stored(a, "k2", &content(96, 3_000));
    world.pass(1);
    assert_eq!(world.photo_state(b, "k2"), ContentState::Local);
    let released = world.devices[b]
        .db()
        .release_attachment("items", "k1", "photo");
    assert!(released.unwrap());
    let gone = BlobAnswer::Refused(ErrorCode::BlobNotFound);
    world.bad_parts.insert(address, Some(gone));
    world.look(b, "k1", ReadTry::First).unwrap();
    let missing = world.look(b, "k1", ReadTry::Again).unwrap();
    assert!(missing.contains("notFound"), "{missing}");
    world.bad_parts.clear();
    world.pass(130);
    assert_eq!(world.photo_state(b, "k1"), ContentState::Local);
}

/// What a read found missing is not fetched later when the option does not want it.
#[test]
fn content_a_read_found_missing_stays_away_when_the_option_does_not_want_it() {
    let (mut world, a, b) = devices_with(downloading(AttachmentDownload::UpTo(2_999)));
    let address = world.stored(a, "k1", &content(97, 3_000));
    let gone = BlobAnswer::Refused(ErrorCode::BlobNotFound);
    world.bad_parts.insert(address, Some(gone));
    world.look(b, "k1", ReadTry::First).unwrap();
    assert_eq!(world.parts_of(b), 1);
    world.pass(130);
    assert_eq!(world.parts_of(b), 0);
}

/// A read's own download of what the option started before it does not go behind uploads, and
/// the option's goes on after it.
#[test]
fn a_read_takes_over_what_the_option_started() {
    let (mut world, a, b) = devices_with(downloading(AttachmentDownload::All));
    world.hold_parts_of = Some(b);
    let first = world.stored(a, "k1", &content(93, 2_500_000));
    world.pass(1);
    let held = world.held_part.take().expect("the option's download");
    assert_eq!(held.address, first);
    // B has an upload to make, and its app reads the file under way.
    world.put_photo(b, "k9", &content(94, 3_000));
    let db = world.devices[b].db();
    db.open_attachment("items", "k1", "photo", ReadTry::First)
        .unwrap_err();
    let (id, now) = (held.id, world.now);
    let answer = world.blob(held);
    host!(world, b, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
    let next = world.devices[b].wire.borrow_mut().blobs.pop_front();
    let next = next.expect("the read's next part");
    assert_eq!(next.address, first);
    assert!(matches!(next.blob, Blob::GetPart { offset, .. } if offset == 1 << 20));
}

/// A read's own download of what the option once fetched is the read's: with another read
/// waiting and an upload to make, both reads' files are fetched before the upload starts.
#[test]
fn a_read_of_what_the_option_once_fetched_goes_before_uploads() {
    let (mut world, a, b) = devices_with(downloading(AttachmentDownload::All));
    world.stored(a, "k2", &content(103, 3_000));
    world.pass(1);
    // The last the option started.
    world.stored(a, "k1", &content(102, 2_500_000));
    world.pass(1);
    for key in ["k1", "k2"] {
        let released = world.devices[b]
            .db()
            .release_attachment("items", key, "photo");
        assert!(released.unwrap(), "{key}");
    }
    let db = world.devices[b].db();
    db.open_attachment("items", "k1", "photo", ReadTry::First)
        .unwrap_err();
    let first = world.transfer_unanswered(b);
    let db = world.devices[b].db();
    db.open_attachment("items", "k2", "photo", ReadTry::First)
        .unwrap_err();
    world.put_photo(b, "k9", &content(104, 3_000));
    let mut request = first;
    for part in 0..4 {
        assert!(
            matches!(request.blob, Blob::GetPart { .. }),
            "{part}: {request:?}"
        );
        let (id, now) = (request.id, world.now);
        let answer = world.blob(request);
        host!(world, b, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
        let next = world.devices[b].wire.borrow_mut().blobs.pop_front();
        request = next.expect("the next transfer");
    }
    assert!(matches!(request.blob, Blob::Head), "{request:?}");
    for key in ["k1", "k2"] {
        assert_eq!(world.photo_state(b, key), ContentState::Local, "{key}");
    }
}

/// Files that keep failing, as many as there are, never keep the option from what it has not
/// found yet: a file put after them comes, also when reads asked for the ones that fail.
#[test]
fn files_that_keep_failing_never_keep_a_later_file_away_with_all() {
    for (fault, read) in [
        (Some(BlobAnswer::Failed), false),
        (Some(BlobAnswer::Failed), true),
        (None, false),
        (None, true),
        (Some(BlobAnswer::Refused(ErrorCode::RateLimited)), true),
    ] {
        let (mut world, a, b) = devices_with(downloading(AttachmentDownload::All));
        world.pause(b);
        for (n, key) in ["k1", "k2", "k3"].into_iter().enumerate() {
            let address = world.stored(a, key, &content(105 + n as u8, 3_000));
            world.bad_parts.insert(address, fault.clone());
        }
        world.go_on(b);
        if read {
            for key in ["k1", "k2", "k3"] {
                let _ = world.look(b, key, ReadTry::First);
            }
        }
        // All of them failed, some more than once.
        world.pass(3 * (cairndb_deadline() / 1_000 + 61));
        world.stored(a, "k4", &content(108, 3_000));
        world.pass(longest_wait(3));
        let state = world.photo_state(b, "k4");
        assert_eq!(state, ContentState::Local, "{fault:?}, read: {read}");
    }
}

/// A file this device has no room for does not keep away one that fits.
#[test]
fn a_file_too_large_to_store_never_keeps_a_later_one_away_with_all() {
    let (mut world, a, b) = devices_with(downloading(AttachmentDownload::All));
    world.give_switches(b);
    world.fail(b, Step::Large, true);
    world.put_photo(a, "k1", &content(109, 1_500_000));
    world.pass(200);
    assert_ne!(world.photo_state(b, "k1"), ContentState::Local);
    world.put_photo(a, "k2", &content(110, 3_000));
    world.pass(130);
    assert_eq!(world.photo_state(b, "k2"), ContentState::Local);
    world.fail(b, Step::Large, false);
    world.pass(62);
    assert_eq!(world.photo_state(b, "k1"), ContentState::Local);
}

/// A relay that says it is too busy, not that one file is bad, is asked for no other file
/// until later.
#[test]
fn a_busy_relay_is_not_asked_for_every_file() {
    let (mut world, a, b) = devices_with(downloading(AttachmentDownload::All));
    world.pause(b);
    for n in 1..=5 {
        let address = world.stored(a, &format!("k{n}"), &content(110 + n, 3_000));
        let busy = BlobAnswer::Refused(ErrorCode::RateLimited);
        world.bad_parts.insert(address, Some(busy));
    }
    world.parts_of(b);
    world.devices[b].offline = false;
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.pass(50);
    assert_eq!(world.parts_of(b), 1);
    world.bad_parts.clear();
    world.pass(130);
    for n in 1..=5 {
        let state = world.photo_state(b, &format!("k{n}"));
        assert_eq!(state, ContentState::Local, "k{n}");
    }
}

/// An upload the device cannot note as done is tried again later, not at once again and again.
#[test]
fn an_upload_that_cannot_be_noted_waits() {
    let (mut world, _, b) = two_devices();
    world.give_switches(b);
    world.fail(b, Step::Uploaded, true);
    let now = world.now;
    let _ = host!(world, b, |h, db| h.transfer(db, now));
    let mut requests = 0;
    for _ in 0..20 {
        let request = world.devices[b].wire.borrow_mut().blobs.pop_front();
        let Some(request) = request else { break };
        requests += 1;
        let id = request.id;
        let answer = world.blob(request);
        let _ = host!(world, b, |h, db| h.blob_answer(db, id, answer, now));
    }
    // What the relay holds of the switch's content, and its part.
    assert_eq!(requests, 2);
}

/// While a device joins, a read's download goes on to its end, and the host does not wake
/// again and again for a wait that is over.
#[test]
fn a_joining_device_downloads_and_its_waits_end() {
    let mut world = World::new(options());
    let (a, b) = (world.add('A'), world.add('B'));
    world.create(a);
    let photo = content(116, 2_500_000);
    let address = world.stored(a, "k1", &photo);
    // More than the relay sends in one answer.
    let mut random = Random(1);
    for n in 0..8 {
        let name: String = (0..900_000)
            .map(|_| char::from(b'a' + random.below(26) as u8))
            .collect();
        let record = BTreeMap::from([
            ("id".to_owned(), Value::from(format!("big{n}").as_str())),
            ("name".to_owned(), Value::from(name.as_str())),
        ]);
        world.devices[a].db().insert("items", &record).unwrap();
        let now = world.now;
        host!(world, a, |h, db| h.local_writes(db, now)).unwrap();
        world.settle();
    }
    world.stop_joining = Some(b);
    world.pair(a, b, CodeKind::Scanned, false);
    assert!(world.stopped_joining(b), "B joined in one step");
    let db = world.devices[b].db();
    db.open_attachment("items", "k1", "photo", ReadTry::First)
        .unwrap_err();
    let mut request = world.transfer_unanswered(b);
    assert_eq!(request.address, address);
    let now = world.now;
    for part in 0..3 {
        assert!(world.stopped_joining(b));
        let id = request.id;
        let answer = world.blob(request.clone());
        host!(world, b, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
        let next = world.devices[b].wire.borrow_mut().blobs.pop_front();
        match next {
            Some(next) => request = next,
            None => assert_eq!(part, 2, "the next part was not asked for"),
        }
    }
    assert_eq!(world.photo_state(b, "k1"), ContentState::Local);
    // The network goes while B downloads it again: once the wait is over, it is over.
    let released = world.devices[b]
        .db()
        .release_attachment("items", "k1", "photo");
    assert!(released.unwrap());
    let db = world.devices[b].db();
    db.open_attachment("items", "k1", "photo", ReadTry::First)
        .unwrap_err();
    let id = world.transfer_unanswered(b).id;
    let failed = BlobAnswer::Failed;
    host!(world, b, |h, db| h.blob_answer(db, id, failed, now)).unwrap();
    let now = now + 130_000;
    host!(world, b, |h, db| h.tick(db, now)).unwrap();
    assert!(world.stopped_joining(b));
    let mut wakes = world.devices[b].host.as_ref().unwrap().wakes_at();
    if wakes == Some(now) {
        // The connection was given up at this tick, and the random wait before the next one
        // (from 0 to 1,000 ms) is 0: it ends with one tick more.
        host!(world, b, |h, db| h.tick(db, now)).unwrap();
        assert!(world.stopped_joining(b));
        wakes = world.devices[b].host.as_ref().unwrap().wakes_at();
    }
    assert!(wakes.is_none_or(|at| at > now), "{wakes:?} {now}");
}

/// A read of an attachment two devices put alike asks for both contents: while one may come,
/// an error of the other's download does not end it.
#[test]
fn a_read_goes_on_while_an_equal_version_may_come() {
    let (mut world, a, b) = two_devices();
    let c = world.add('C');
    world.pair(a, c, CodeKind::Scanned, false);
    world.settle();
    world.give_switches(c);
    world.put_photo(a, "k1", b"other");
    world.settle();
    world.pause(b);
    let same = content(98, 3_000);
    let by_a = world.stored(a, "k1", &same);
    world.put_photo(b, "k1", &same);
    world.go_on(b);
    world.pass(5);
    let by_b = world.last_put;
    assert_ne!(by_a, by_b);
    // Neither is there at first.
    let gone = BlobAnswer::Refused(ErrorCode::BlobNotFound);
    world.bad_parts.insert(by_a, Some(gone.clone()));
    world.bad_parts.insert(by_b, Some(gone));
    let mut said = world.look(c, "k1", ReadTry::First);
    while said.as_ref().is_some_and(|e| e.contains("downloading")) {
        said = world.look(c, "k1", ReadTry::Again);
    }
    assert!(said.unwrap().contains("notFound"));
    // The next read asks for both, in the order of their addresses: C cannot store the first,
    // and the relay does not answer for the second yet.
    world.bad_parts.clear();
    world.bad_parts.insert(by_a.max(by_b), None);
    world.fail(c, Step::Part, true);
    world.parts_of(c);
    world.look(c, "k1", ReadTry::First).unwrap();
    assert_eq!(world.parts_of(c), 2);
    let goes_on = world.look(c, "k1", ReadTry::Again).unwrap();
    assert!(goes_on.contains("downloading"), "{goes_on}");
}
