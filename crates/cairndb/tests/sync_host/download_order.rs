//! Which transfer goes next when several fail (`spec/sync.md` section 7.10, "Order"), what one
//! host call may do, and one address at two lengths.

use cairndb::attachments::{AttachmentWrites, Attachments, ContentState, ReadTry};
use cairndb::sync::AttachmentDownload;
use cairndb_core::attachments::{self as core, stream_length};

use super::attachment_options::{devices_with, downloading};
use super::attachments::content;
use super::downloading::INTERNAL;
use super::random_downloads::longest_wait;
use super::*;

impl World {
    /// Device `at` puts, on record `to`, an attachment that names the content of `from` as that
    /// of `size` bytes, which it is not: no honest device does.
    pub(crate) fn name_at_another_length(&mut self, at: usize, from: &str, to: &str, size: u64) {
        let db = self.devices[at].db();
        let mut named = core::manifests(db, "items", from, "photo")
            .unwrap()
            .remove(0);
        named.size = size;
        named.length = stream_length(size, 0).unwrap();
        let record = BTreeMap::from([("id".to_owned(), Value::from(to))]);
        db.insert("items", &record).unwrap();
        db.write(|tx| core::put(tx, "items", to, Some("photo"), &named).map(|_| ()))
            .unwrap();
        let now = self.now;
        host!(self, at, |h, db| h.local_writes(db, now)).unwrap();
        self.settle();
    }

    /// The address of the photo of record `key`, as device `at` has it.
    pub(crate) fn address(&mut self, at: usize, key: &str) -> [u8; 32] {
        let db = self.devices[at].db();
        core::manifests(db, "items", key, "photo").unwrap()[0].address
    }

    /// How many bytes of the content at `address` device `at` holds.
    fn held(&mut self, at: usize, address: &[u8; 32]) -> u64 {
        let db = self.devices[at].db();
        core::content(db, address).unwrap().map_or(0, |c| c.stored)
    }

    /// `at` starts sync with files `k1` to `k{files}` to download, whose requests are all
    /// answered `answer`; returns how many it asks for in 50 seconds.
    fn asked_of_a_relay_that_always_answers(
        &mut self,
        (a, b): (usize, usize),
        files: u8,
        answer: &BlobAnswer,
    ) -> usize {
        self.pause(b);
        for n in 1..=files {
            let address = self.stored(a, &format!("k{n}"), &content(n, 3_000));
            self.bad_parts.insert(address, Some(answer.clone()));
        }
        self.parts_of(b);
        self.devices[b].offline = false;
        let now = self.now;
        host!(self, b, |h, db| h.start(db, now)).unwrap();
        self.pass(50);
        self.parts_of(b)
    }
}

/// A read's file fails once, then the relay has it, while two that the option wants keep
/// failing, each never answered: the read's comes.
#[test]
fn a_read_that_failed_once_comes_while_two_of_the_option_keep_failing() {
    let (mut world, a, b) = devices_with(downloading(AttachmentDownload::All));
    world.pause(b);
    let read = world.stored(a, "k1", &content(120, 3_000));
    for (n, key) in ["k2", "k3"].into_iter().enumerate() {
        let address = world.stored(a, key, &content(121 + n as u8, 3_000));
        world.bad_parts.insert(address, None);
    }
    // The first is asked for, a read waits for it, and its request fails.
    world.hold_parts_of = Some(b);
    world.go_on(b);
    let request = world.held_part.take().expect("the first file");
    assert_eq!(request.address, read);
    let said = world.look(b, "k1", ReadTry::First).unwrap();
    assert!(said.contains("downloading"), "{said}");
    world.hold_parts_of = None;
    let (id, now) = (request.id, world.now);
    host!(world, b, |h, db| h.blob_answer(
        db,
        id,
        BlobAnswer::Failed,
        now
    ))
    .unwrap();
    world.pass(longest_wait(2));
    assert_eq!(world.photo_state(b, "k1"), ContentState::Local);
}

/// An attachment that names someone's file with a false length costs nothing of what the
/// device holds of the file, however often the downloads fail.
#[test]
fn a_false_length_never_drops_the_bytes_of_a_download() {
    let (mut world, a, b) = devices_with(downloading(AttachmentDownload::All));
    world.pause(b);
    let photo = content(123, 2_500_000);
    let address = world.stored(a, "k1", &photo);
    world.name_at_another_length(a, "k1", "k2", 5_000_000);
    world.hold_parts_of = Some(b);
    world.go_on(b);
    let first = world.held_part.take().expect("the first part");
    let (id, now) = (first.id, world.now);
    let answer = world.blob(first);
    host!(world, b, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
    // From here on the relay fails for both.
    world.hold_parts_of = None;
    world.bad_parts.insert(address, Some(INTERNAL));
    world.turn();
    assert_eq!(world.held(b, &address), 1 << 20);
    for _ in 0..5 {
        world.pass(61);
        assert_eq!(world.held(b, &address), 1 << 20);
    }
    world.bad_parts.clear();
    world.parts_of(b);
    world.pass(2 * 61);
    assert_eq!(world.photo_state(b, "k1"), ContentState::Local);
    assert_ne!(world.photo_state(b, "k2"), ContentState::Local);
    // Its two last parts, and at most one try of the other.
    assert!(world.parts_of(b) <= 3);
}

/// A relay that gives the first part of one address at every length asked, so that each length
/// throws away what came of the other, is asked for it no more often than one that gives wrong
/// bytes.
#[test]
fn two_lengths_at_one_address_are_no_way_round_the_wait_after_a_discard() {
    let mut options = downloading(AttachmentDownload::All);
    options.retry_later = 5_000;
    options.attachment_retry_max = 40_000;
    let (mut world, a, b) = devices_with(options);
    world.pause(b);
    let photo = content(124, 2_500_000);
    world.stored(a, "k1", &photo);
    world.name_at_another_length(a, "k1", "k2", 5_000_000);
    world.hostile = Hostile::AnySize;
    world.go_on(b);
    world.pass(620);
    // One of each at first, and one after 40, 120, 280 and 600 seconds.
    assert!(world.first_parts <= 7, "{}", world.first_parts);
    assert!(world.first_parts >= 3, "{}", world.first_parts);
    // A read still gets the file, once the relay is right.
    world.hostile = Hostile::No;
    world.look(b, "k1", ReadTry::First);
    world.pass(6);
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);
}

/// A relay that refuses every file, each for a reason of its own, is not asked for all of them
/// every time; one that says this device has no part in the database is asked once.
#[test]
fn a_relay_that_refuses_every_file_is_not_asked_for_each() {
    for (code, asked) in [
        (ErrorCode::Internal, 8),
        (ErrorCode::DeviceRemoved, 1),
        (ErrorCode::NotDevice, 1),
        (ErrorCode::UnknownDatabase, 1),
    ] {
        let (mut world, a, b) = devices_with(downloading(AttachmentDownload::All));
        let answer = BlobAnswer::Refused(code);
        let asks = world.asked_of_a_relay_that_always_answers((a, b), 12, &answer);
        assert_eq!(asks, asked, "{code:?}");
        world.bad_parts.clear();
        world.pass(2 * 61);
        for n in 1..=12 {
            let state = world.photo_state(b, &format!("k{n}"));
            assert_eq!(state, ContentState::Local, "{code:?}: k{n}");
        }
    }
}

/// Files the option found, and no record shows any more, are let go a few in each host call,
/// and the host is called again at once until all are.
#[test]
fn one_host_call_tries_a_bounded_number_of_downloads() {
    let (mut world, a, b) = devices_with(downloading(AttachmentDownload::All));
    let asked = world.asked_of_a_relay_that_always_answers((a, b), 40, &BlobAnswer::Failed);
    assert_eq!(asked, 1);
    for n in 1..=40 {
        let key = format!("k{n}");
        let db = world.devices[a].db();
        db.write(|tx| tx.remove_attachment("items", &key, "photo"))
            .unwrap();
    }
    let now = world.now;
    host!(world, a, |h, db| h.local_writes(db, now)).unwrap();
    world.pass(9);
    // The wait after the failure ends within these seconds. The calls after which the host asks
    // for the next at once:
    let mut goes_on = 0;
    for _ in 0..12 {
        world.now += 1_000;
        let now = world.now;
        loop {
            host!(world, b, |h, db| h.transfer(db, now)).unwrap();
            let wakes = world.devices[b].host.as_ref().unwrap().wakes_at();
            if wakes != Some(0) {
                break;
            }
            goes_on += 1;
            assert!(goes_on < 10, "the host never rests");
        }
    }
    assert_eq!(goes_on, 2);
    assert_eq!(world.parts_of(b), 0);
}

/// What the app releases while a read downloads it is still what the option wants: it comes,
/// though no read asks again and nothing new came.
#[test]
fn a_download_released_under_way_comes_again_with_all() {
    let (mut world, a, b) = devices_with(downloading(AttachmentDownload::All));
    world.stored(a, "k1", &content(124, 2_500_000));
    world.pass(5);
    assert_eq!(world.photo_state(b, "k1"), ContentState::Local);
    let release = |world: &mut World| {
        let db = world.devices[b].db();
        assert!(db.release_attachment("items", "k1", "photo").unwrap());
    };
    release(&mut world);
    world.hold_parts_of = Some(b);
    world.look(b, "k1", ReadTry::First).unwrap();
    for part in 0..2 {
        if part == 1 {
            release(&mut world);
        }
        let held = world.held_part.take().expect("a part");
        let (id, now) = (held.id, world.now);
        let answer = world.blob(held);
        world.hold_parts_of = (part == 0).then_some(b);
        host!(world, b, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
        world.turn();
    }
    world.pass(5);
    assert_eq!(world.photo_state(b, "k1"), ContentState::Local);
}

/// Two uploads that keep failing as if every other would never keep a later one away, also when
/// the app asks for an exchange again and again.
#[test]
fn uploads_that_keep_failing_never_keep_a_later_one_away() {
    for answer in [
        BlobAnswer::Failed,
        BlobAnswer::Refused(ErrorCode::QuotaExceeded),
    ] {
        for asks in [false, true] {
            let (mut world, a, _) = devices_with(downloading(AttachmentDownload::OnDemand));
            world.pause(a);
            for (n, key) in ["k1", "k2", "k3"].into_iter().enumerate() {
                world.put_photo(a, key, &content(125 + n as u8, 3_000));
                if key != "k3" {
                    let address = world.address(a, key);
                    world.bad_blobs.insert(address, answer.clone());
                }
            }
            world.go_on(a);
            for _ in 0..5 {
                world.pass(if asks { 5 } else { 61 });
                if asks {
                    let now = world.now;
                    host!(world, a, |h, db| h.sync_now(db, now)).unwrap();
                }
            }
            let state = world.photo_state(a, "k3");
            assert_eq!(state, ContentState::Local, "{answer:?}, asks: {asks}");
            world.bad_blobs.clear();
            world.pass(3 * 61);
            assert_eq!(world.photo_state(a, "k1"), ContentState::Local);
        }
    }
}

/// Sync that stops and starts before a request that is never answered is given up does not send
/// that one first each time.
#[test]
fn a_silent_download_never_goes_first_after_every_stop() {
    let (mut world, a, b) = devices_with(downloading(AttachmentDownload::OnDemand));
    let silent = world.stored(a, "k1", &content(128, 3_000));
    world.pass(2);
    world.bad_parts.insert(silent, None);
    world.look(b, "k1", ReadTry::First).unwrap();
    world.pass(2);
    world.put_photo(b, "k2", &content(129, 3_000));
    for _ in 0..3 {
        world.pass(20);
        world.pause(b);
        world.go_on(b);
    }
    assert_eq!(world.photo_state(b, "k2"), ContentState::Local);
}

/// Files the relay does not have, or has at another size, are asked for less and less often, at
/// the least every `attachmentRetryMax`, whether the option or a read found it out; one uploaded
/// late comes on its own within that time.
#[test]
fn a_file_the_relay_lacks_is_asked_for_less_and_less_often() {
    let photo = content(130, 1_500_000);
    let gone = BlobAnswer::Refused(ErrorCode::BlobNotFound);
    for (hostile, answer) in [(Hostile::No, Some(gone)), (Hostile::WrongSize, None)] {
        let mut options = downloading(AttachmentDownload::All);
        options.retry_later = 5_000;
        options.attachment_retry_max = 40_000;
        let (mut world, a, b) = devices_with(options);
        world.pause(b);
        let address = world.stored(a, "k1", &photo);
        world.hostile = hostile;
        if answer.is_some() {
            world.bad_parts.insert(address, answer);
        }
        world.go_on(b);
        // After 0, 5, 15, 35, 75, 115 and 155 seconds.
        world.parts_of(b);
        world.pass(160);
        let asked = world.parts_of(b);
        assert!((5..=7).contains(&asked), "{hostile:?}: {asked}");
        // The app asks for an exchange: at once, and the waits start again from the first.
        let now = world.now;
        host!(world, b, |h, db| h.sync_now(db, now)).unwrap();
        world.turn();
        assert_eq!(world.parts_of(b), 1, "{hostile:?}");
        world.pass(10);
        assert_eq!(world.parts_of(b), 1, "{hostile:?}");
        world.pass(150);
        // A read asks at once too, and hears what came of it.
        world.parts_of(b);
        world.look(b, "k1", ReadTry::First).unwrap();
        assert_eq!(world.parts_of(b), 1, "{hostile:?}");
        let missing = world.look(b, "k1", ReadTry::Again).unwrap();
        assert!(missing.contains("notFound"), "{hostile:?}: {missing}");
        world.pass(7);
        assert_eq!(world.parts_of(b), 1, "{hostile:?}");
        // The relay has it, late.
        world.pass(150);
        world.bad_parts.clear();
        world.hostile = Hostile::No;
        world.pass(42);
        assert_eq!(world.photo_state(b, "k1"), ContentState::Local);
    }
}

/// Bytes that come and are thrown away cost a download each time: whether they are wrong, or the
/// relay says after some that it has no such blob, the file is asked for after
/// `attachmentRetryMax`, and then after twice as long each time. Neither `syncNow` nor sync that
/// stops and starts asks sooner; a read does, once, and however many there are, the wait after
/// them is as long as it was.
#[test]
fn a_download_whose_bytes_are_thrown_away_is_hardly_made_again() {
    let photo = content(133, 1_500_000);
    for hostile in [Hostile::WrongBytes, Hostile::GoneAfterOne] {
        let mut options = downloading(AttachmentDownload::All);
        options.retry_later = 5_000;
        options.attachment_retry_max = 40_000;
        let (mut world, a, b) = devices_with(options);
        world.pause(b);
        world.stored(a, "k1", &photo);
        world.hostile = hostile;
        world.parts_of(b);
        world.go_on(b);
        // Each download takes two requests: after 0, 40, 120, 280 and 600 seconds.
        world.pass(620);
        assert_eq!(world.parts_of(b), 5 * 2, "{hostile:?}");
        for _ in 0..20 {
            let now = world.now;
            host!(world, b, |h, db| h.sync_now(db, now)).unwrap();
            world.turn();
            world.pass(6);
            world.pause(b);
            world.go_on(b);
            world.pass(6);
        }
        assert_eq!(world.parts_of(b), 0, "{hostile:?}");
        // A read asks at once, and hears what came of it.
        for _ in 0..20 {
            world.look(b, "k1", ReadTry::First).unwrap();
            world.turn();
            assert_eq!(world.parts_of(b), 2, "{hostile:?}");
            let missing = world.look(b, "k1", ReadTry::Again).unwrap();
            assert!(missing.contains("notFound"), "{hostile:?}: {missing}");
        }
        // The last wait was 640 seconds, and the one after the reads is the same.
        world.pass(630);
        assert_eq!(world.parts_of(b), 0, "{hostile:?}");
        // The relay has it again: it comes on its own at the end of the wait.
        world.hostile = Hostile::No;
        world.pass(20);
        assert_eq!(world.photo_state(b, "k1"), ContentState::Local);
    }
}

/// A relay that gives a few bytes at a time is asked for so many parts, and then less and less
/// often; a read that waits for the file is not kept longer than `retryLater`.
#[test]
fn a_relay_that_gives_a_few_bytes_at_a_time_is_asked_less_and_less_often() {
    let mut options = downloading(AttachmentDownload::All);
    options.retry_later = 5_000;
    options.attachment_retry_max = 40_000;
    let (mut world, a, b) = devices_with(options);
    world.pause(b);
    let address = world.stored(a, "k1", &content(134, 1_500_000));
    world.hostile = Hostile::FewBytes;
    world.go_on(b);
    world.parts_of(b);
    let held = world.held(b, &address);
    // Each time 23 parts, as if of 64 KiB, 16 more, and the one that is too many: 5, 15, 35, 75,
    // 115 and 155 seconds after the first.
    let each = 40;
    world.pass(160);
    assert_eq!(world.parts_of(b), 6 * each);
    let came = world.held(b, &address) - held;
    assert_eq!(
        came,
        6 * each as u64 * 100,
        "it goes on from the bytes held"
    );
    // A read that waits: after 0, 5, 10, 15 and 20 seconds.
    world.look(b, "k1", ReadTry::First).unwrap();
    world.pass(22);
    assert_eq!(world.parts_of(b), 5 * each);
    world.hostile = Hostile::No;
    world.pass(6);
    assert_eq!(world.photo_state(b, "k1"), ContentState::Local);
}

/// A relay that refuses every upload, each for a reason of its own (its disk is full, say), is
/// not sent all of them every time; one it takes goes however many it refuses, and one that is
/// too large does not count.
#[test]
fn a_relay_that_refuses_every_upload_is_not_sent_each() {
    let (mut world, a, _) = devices_with(downloading(AttachmentDownload::OnDemand));
    world.pause(a);
    let files = 20;
    for n in 1..=files {
        let key = format!("k{n}");
        world.put_photo(a, &key, &content(n, 3_000));
        let address = world.address(a, &key);
        // `HEAD` finds nothing, and the part is refused.
        world.bad_puts.insert(address, INTERNAL);
    }
    world.devices[a].offline = false;
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.pass(50);
    assert_eq!(std::mem::take(&mut world.puts_refused), 8);
    world.pass(61);
    assert_eq!(std::mem::take(&mut world.puts_refused), 8);
    // The relay takes the last of them again, which goes at its turn.
    let last = world.address(a, "k20");
    world.bad_puts.remove(&last);
    world.pass(2 * 61);
    assert_eq!(world.photo_state(a, "k20"), ContentState::Local);
    world.bad_puts.clear();
    world.pass(3 * 61);
    for n in 1..=files {
        let state = world.photo_state(a, &format!("k{n}"));
        assert_eq!(state, ContentState::Local, "k{n}");
    }
    // Ten that are too large, and one that is not, in one go.
    world.pause(a);
    for n in 1..=11 {
        let key = format!("l{n}");
        world.put_photo(a, &key, &content(200 + n, 3_000));
        if n < 11 {
            let address = world.address(a, &key);
            let too_large = BlobAnswer::Refused(ErrorCode::TooLarge);
            world.bad_puts.insert(address, too_large);
        }
    }
    world.devices[a].offline = false;
    let now = world.now;
    host!(world, a, |h, db| h.start(db, now)).unwrap();
    world.pass(5);
    assert_eq!(world.photo_state(a, "l11"), ContentState::Local);
    assert_eq!(world.photo_state(a, "l1"), ContentState::Uploading);
}

/// One upload that the relay keeps refusing never makes a new one wait, however often it was
/// refused.
#[test]
fn one_upload_refused_many_times_never_holds_a_new_one() {
    let (mut world, a, _) = devices_with(downloading(AttachmentDownload::OnDemand));
    world.put_photo(a, "k1", &content(131, 3_000));
    let refused = world.address(a, "k1");
    world.bad_puts.insert(refused, INTERNAL);
    while world.puts_refused < 8 {
        world.pass(1);
    }
    // Just after the eighth refusal, with no other upload taken between them.
    world.put_photo(a, "k2", &content(132, 3_000));
    world.pass(5);
    assert_eq!(world.photo_state(a, "k2"), ContentState::Local);
}

/// `attachmentRetryMax` below `retryLater` counts as that: a file the relay lacks is not asked
/// for more often.
#[test]
fn the_longest_wait_is_never_shorter_than_the_first() {
    let mut options = downloading(AttachmentDownload::All);
    options.attachment_retry_max = 1_000;
    let (mut world, a, b) = devices_with(options);
    world.pause(b);
    let address = world.stored(a, "k1", &content(150, 3_000));
    let gone = BlobAnswer::Refused(ErrorCode::BlobNotFound);
    world.bad_parts.insert(address, Some(gone));
    world.go_on(b);
    world.parts_of(b);
    world.pass(180);
    assert_eq!(world.parts_of(b), 3);
}
