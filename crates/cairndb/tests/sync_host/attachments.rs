//! Attachment content through the relay (`spec/sync.md` section 7.10).

use super::*;

use cairndb::attachments::{AttachmentWrites, Attachments, ContentState, ReadTry, Unavailable};
use cairndb::sync::AttachmentRef;

/// The photo of record `k1`, as a host's update names it.
pub(crate) fn photo_ref() -> Vec<AttachmentRef> {
    vec![AttachmentRef::new("items", "k1", "photo")]
}

/// Content of `size` bytes, different for each `seed`.
pub(crate) fn content(seed: u8, size: usize) -> Vec<u8> {
    (0..size)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

impl World {
    /// Device `at` puts `bytes` on record `key` (made if missing) under attachment id
    /// `photo`, and hands the write to its host.
    pub(crate) fn put_photo(&mut self, at: usize, key: &str, bytes: &[u8]) {
        let db = self.devices[at].db();
        let prepared = db
            .prepare_attachment("items", "image/png", bytes.len() as u64, bytes)
            .unwrap();
        let exists = db.get("items", key).unwrap().is_some();
        db.write(|tx| {
            if !exists {
                let record = BTreeMap::from([("id".to_owned(), Value::from(key))]);
                tx.insert("items", &record)?;
            }
            tx.put_attachment("items", key, Some("photo"), &prepared)
        })
        .unwrap();
        let now = self.now;
        if self.devices[at].host.is_some() {
            host!(self, at, |h, db| h.local_writes(db, now)).unwrap();
        }
    }

    /// The content state of the photo on record `key` of device `at`.
    pub(crate) fn photo_state(&mut self, at: usize, key: &str) -> ContentState {
        self.devices[at].db().attachments("items", key).unwrap()[0].content
    }

    /// Device `at` reads the photo on record `key`: the content, or the error's kind and
    /// message.
    pub(crate) fn read_photo(
        &mut self,
        at: usize,
        key: &str,
    ) -> Result<Vec<u8>, (ErrorKind, String)> {
        let db = self.devices[at].db();
        let mut reader = db
            .read_attachment("items", key, "photo")
            .map_err(|e| (e.kind(), e.to_string()))?;
        let mut out = Vec::new();
        std::io::Read::read_to_end(&mut reader, &mut out).map_err(|e| {
            let inner = e
                .into_inner()
                .and_then(|e| e.downcast::<cairndb::Error>().ok())
                .expect("a CairnDB error");
            (inner.kind(), inner.to_string())
        })?;
        Ok(out)
    }

    /// Device `at` asks its host to start the transfers that wait, then the network runs
    /// until nothing moves.
    pub(crate) fn transfer(&mut self, at: usize) {
        let now = self.now;
        host!(self, at, |h, db| h.transfer(db, now)).unwrap();
        self.turn();
    }

    /// As [`World::transfer`], but the request the host sends is never answered.
    pub(crate) fn transfer_unanswered(&mut self, at: usize) -> BlobRequest {
        let now = self.now;
        host!(self, at, |h, db| h.transfer(db, now)).unwrap();
        let request = self.devices[at]
            .wire
            .borrow_mut()
            .blobs
            .pop_front()
            .unwrap();
        assert!(matches!(request.blob, Blob::GetPart { .. }), "{request:?}");
        request
    }

    /// Whether device `at` was told, since the last call, that the photo of `k1` was
    /// downloaded; forgets it.
    pub(crate) fn heard_downloaded(&mut self, at: usize) -> bool {
        let downloaded = |u: &HostUpdate| {
            matches!(u, HostUpdate::AttachmentDownloaded { attachments, .. }
                if *attachments == photo_ref())
        };
        let updates = &mut self.devices[at].updates;
        let found = updates.iter().any(downloaded);
        updates.retain(|u| !downloaded(u));
        found
    }

    /// Whether device `at`'s status shows `notice`; the notices are cleared.
    pub(crate) fn noticed(&mut self, at: usize, notice: &Notice) -> bool {
        let found = self.devices[at]
            .status()
            .is_some_and(|s| s.notices.contains(notice));
        let now = self.now;
        host!(self, at, |h, db| h.clear_notices(db, now)).unwrap();
        found
    }
}

/// Two devices that sync, A holding a record without an attachment yet.
pub(crate) fn two_devices() -> (World, usize, usize) {
    let mut world = World::new(options());
    let (a, b) = (world.add('A'), world.add('B'));
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.settle();
    (world, a, b)
}

/// A puts a photo of more than one part; it uploads beside the record, and B, which syncs the
/// record at once, downloads the content when a read asks for it, checked before it is read.
#[test]
fn attachment_content_uploads_and_downloads_between_two_devices() {
    let (mut world, a, b) = two_devices();
    let photo = content(1, 1_500_000);
    world.put_photo(a, "k1", &photo);
    assert_eq!(world.photo_state(a, "k1"), ContentState::Uploading);
    world.settle();
    assert_eq!(world.photo_state(a, "k1"), ContentState::Local);
    // B holds the record and its attachment, not its content.
    assert_eq!(world.photo_state(b, "k1"), ContentState::Remote);
    let (kind, message) = world.read_photo(b, "k1").unwrap_err();
    assert_eq!(kind, ErrorKind::AttachmentUnavailable);
    assert!(message.contains("downloading"), "{message}");
    world.transfer(b);
    assert!(world.heard_downloaded(b));
    assert_eq!(world.photo_state(b, "k1"), ContentState::Local);
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);
    // B may let its copy go: the relay holds it, and the next read downloads it again.
    assert!(
        world.devices[b]
            .db()
            .release_attachment("items", "k1", "photo")
            .unwrap()
    );
    assert_eq!(world.photo_state(b, "k1"), ContentState::Remote);
    assert!(world.read_photo(b, "k1").is_err());
    world.transfer(b);
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);
}

/// An upload cut off by the network goes on, after A restarts, from the bytes the relay
/// holds; a download asked for before the content is uploaded finds it missing, and the next
/// read finds it.
#[test]
fn an_upload_goes_on_after_a_restart_and_a_download_waits_for_it() {
    let (mut world, a, b) = two_devices();
    let photo = content(2, 2_500_000);
    world.hostile = Hostile::Down;
    world.put_photo(a, "k1", &photo);
    world.settle();
    // The record synced; the content did not.
    assert_eq!(world.photo_state(a, "k1"), ContentState::Uploading);
    assert!(world.read_photo(b, "k1").is_err());
    world.hostile = Hostile::No;
    world.transfer(b);
    let (kind, message) = world.read_photo(b, "k1").unwrap_err();
    assert_eq!(kind, ErrorKind::AttachmentUnavailable);
    assert!(message.contains("notFound"), "{message}");
    assert_eq!(
        world.photo_state(b, "k1"),
        ContentState::Unavailable(Unavailable::NotFound)
    );
    // Part of the upload, then the network fails again and A restarts.
    let now = world.now;
    host!(world, a, |h, db| h.sync_now(db, now)).unwrap();
    let request = world.devices[a]
        .wire
        .borrow_mut()
        .blobs
        .pop_front()
        .unwrap();
    assert!(matches!(request.blob, Blob::Head), "{request:?}");
    let id = request.id;
    let answer = world.blob(request);
    host!(world, a, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
    let request = world.devices[a]
        .wire
        .borrow_mut()
        .blobs
        .pop_front()
        .unwrap();
    assert!(
        matches!(request.blob, Blob::PutPart { offset: 0, .. }),
        "{request:?}"
    );
    let id = request.id;
    let answer = world.blob(request);
    assert_eq!(answer, BlobAnswer::Stored(1 << 20));
    host!(world, a, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
    world.restart(a);
    world.put_offsets.clear();
    world.settle();
    // After the restart A asked what the relay holds, and went on from there.
    assert_eq!(world.put_offsets.first(), Some(&(1 << 20)));
    assert_eq!(world.photo_state(a, "k1"), ContentState::Local);
    world.transfer(b);
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);
}

/// A store of the app's that gives wrong bytes, another size, a stream with a part missing,
/// or more bytes than asked: the download is dropped and counts as missing, never as
/// tampered, and a read once the store is right gets the content. Only another size raises
/// no `addressMismatch`, since it may be another attachment's stream.
#[test]
fn a_hostile_store_never_makes_content_readable_or_tampered() {
    let (mut world, a, b) = two_devices();
    let photo = content(3, 1_500_000);
    world.put_photo(a, "k1", &photo);
    world.settle();
    for hostile in [
        Hostile::WrongBytes,
        Hostile::WrongSize,
        Hostile::MissingPart,
        Hostile::TooMany,
    ] {
        world.hostile = hostile;
        assert!(world.read_photo(b, "k1").is_err());
        world.transfer(b);
        // Another size may be another attachment's stream: the store is not blamed.
        let blamed = world.noticed(
            b,
            &Notice::AttachmentNotDownloaded {
                attachments: photo_ref(),
                reason: "addressMismatch",
            },
        );
        assert_eq!(blamed, hostile != Hostile::WrongSize, "{hostile:?}");
        assert_eq!(
            world.photo_state(b, "k1"),
            ContentState::Unavailable(Unavailable::NotFound),
            "{hostile:?}"
        );
        let (kind, _) = world.read_photo(b, "k1").unwrap_err();
        assert_eq!(kind, ErrorKind::AttachmentUnavailable, "{hostile:?}");
    }
    world.hostile = Hostile::No;
    world.transfer(b);
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);
}

/// A read while sync is stopped says `offline`; once sync runs it says `downloading`; a read
/// waits for no upload, and the host's wake-up time never stays in the past.
#[test]
fn a_read_says_offline_while_sync_cannot_run_and_its_download_goes_before_an_upload() {
    let (mut world, a, b) = two_devices();
    let photo = content(4, 3_000);
    world.put_photo(a, "k1", &photo);
    world.settle();
    // B stops: its read cannot be downloaded now.
    let now = world.now;
    host!(world, b, |h, db| h.stop(db, now)).unwrap();
    let (_, message) = world.read_photo(b, "k1").unwrap_err();
    assert!(message.contains("offline"), "{message}");
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.settle();
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);

    // B starts a large upload; a read of A's other content goes first, between its parts.
    let other = content(5, 2_000);
    world.put_photo(a, "k2", &other);
    world.settle();
    let big = content(6, 3 << 20);
    world.put_photo(b, "k3", &big);
    world.turn();
    let (_, message) = world.read_photo(b, "k2").unwrap_err();
    assert!(message.contains("downloading"), "{message}");
    world.transfer(b);
    world.settle();
    assert_eq!(world.read_photo(b, "k2").unwrap(), other);
    assert_eq!(world.photo_state(b, "k3"), ContentState::Local);
    let wakes = host!(world, b, |h, _db| Ok::<_, cairndb::Error>(h.wakes_at())).unwrap();
    assert!(
        wakes.is_none_or(|at| at > world.now),
        "{wakes:?} {}",
        world.now
    );
}

/// A read says `offline` once a download could not reach the relay, and again
/// `downloading` once the relay answers; a broken or resumed host makes reads say `offline`.
#[test]
fn a_read_says_offline_after_a_download_could_not_reach_the_relay() {
    let (mut world, a, b) = two_devices();
    let photo = content(7, 3_000);
    world.put_photo(a, "k1", &photo);
    world.settle();
    world.hostile = Hostile::Down;
    assert!(world.read_photo(b, "k1").is_err());
    world.settle();
    let (_, message) = world.read_photo(b, "k1").unwrap_err();
    assert!(message.contains("offline"), "{message}");
    world.hostile = Hostile::No;
    world.transfer(b);
    world.settle();
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);
    assert!(
        world.devices[b]
            .db()
            .release_attachment("items", "k1", "photo")
            .unwrap()
    );
    world.restart(b);
    let (_, message) = world.read_photo(b, "k1").unwrap_err();
    assert!(message.contains("offline"), "{message}");
}

/// A download begun, and never checked, for an attachment that names the same address with
/// another length (as a device that writes a false length would cause) never makes an honest
/// attachment tampered: not while the relay is down, not after a restart, and its download
/// starts again at the honest length.
#[test]
fn an_unchecked_download_at_another_length_never_makes_an_attachment_tampered() {
    let (mut world, a, b) = two_devices();
    let photo = content(8, 5_000);
    world.put_photo(a, "k1", &photo);
    world.settle();
    world.reopen(b, |dir| {
        let conn = rusqlite::Connection::open(dir.join("db.cairn")).unwrap();
        conn.execute_batch(
            "INSERT INTO cairn_contents (address, length, stored, own, remote)
             SELECT address, 1048630, 0, 0, 1 FROM cairn_attachments LIMIT 1",
        )
        .unwrap();
    });
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.hostile = Hostile::Down;
    world.settle();
    assert_ne!(
        world.photo_state(b, "k1"),
        ContentState::Unavailable(Unavailable::Tampered)
    );
    let (kind, message) = world.read_photo(b, "k1").unwrap_err();
    assert_eq!(kind, ErrorKind::AttachmentUnavailable, "{message}");
    world.settle();
    world.restart(b);
    assert_ne!(
        world.photo_state(b, "k1"),
        ContentState::Unavailable(Unavailable::Tampered)
    );
    world.hostile = Hostile::No;
    world.settle();
    assert!(world.read_photo(b, "k1").is_err());
    world.transfer(b);
    world.settle();
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);
}

/// A relay whose `HEAD` says it holds more bytes than the blob's size is not asked again at
/// once, so it cannot keep the device busy; a request never answered is forgotten after its
/// deadline, reads say `offline` meanwhile, and a late answer is ignored.
#[test]
fn a_relay_that_answers_wrong_or_never_cannot_keep_transfers_busy_or_stuck() {
    let (mut world, a, b) = two_devices();
    let photo = content(9, 4_000);
    world.hostile = Hostile::PastEnd;
    world.put_photo(a, "k1", &photo);
    world.settle();
    // Past `retryLater`, A asks again, and waits again: a few `HEAD`s, not one per call.
    for _ in 0..130 {
        world.second();
    }
    world.settle();
    assert!(world.past_end_size > 0);
    assert!((1..=4).contains(&world.heads), "{}", world.heads);
    // A `HEAD` past the blob's end is not believed: no part is sent after it.
    assert_eq!(world.past_end_puts, 1);
    assert_eq!(world.photo_state(a, "k1"), ContentState::Uploading);
    world.hostile = Hostile::No;
    world.settle();
    assert_eq!(world.photo_state(a, "k1"), ContentState::Local);

    // B's download request goes unanswered.
    assert!(world.read_photo(b, "k1").is_err());
    let late = world.transfer_unanswered(b);
    let now = world.now + cairndb_deadline() + 1;
    world.now = now;
    host!(world, b, |h, db| h.tick(db, now)).unwrap();
    let (_, message) = world.read_photo(b, "k1").unwrap_err();
    assert!(message.contains("offline"), "{message}");
    // The answer that comes after the deadline is ignored.
    let id = late.id;
    let answer = world.blob(late);
    host!(world, b, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
    assert_ne!(world.photo_state(b, "k1"), ContentState::Local);
    let (_, message) = world.read_photo(b, "k1").unwrap_err();
    assert!(message.contains("offline"), "{message}");
    let wakes = host!(world, b, |h, _db| Ok::<_, cairndb::Error>(h.wakes_at())).unwrap();
    // The deadline ended before `now`; the random wait of a connection given up may be 0.
    assert!(wakes.is_some_and(|at| at >= now), "{wakes:?}");
    world.transfer(b);
    world.settle();
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);
}

/// The host's deadline for a transfer's request, from `Transport::blob`'s docs.
pub(crate) fn cairndb_deadline() -> u64 {
    300_000
}

/// A transfer's request is forgotten once `transferTimeout`, as the app set it, has passed with
/// no answer, and not before (`spec/sync.md` section 7.10, "Bounded").
#[test]
fn a_request_is_forgotten_after_the_transfer_timeout_the_app_sets() {
    let mut options = options();
    options.transfer_timeout = 10_000;
    let mut world = World::new(options);
    let (a, b) = (world.add('A'), world.add('B'));
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.settle();
    let photo = content(36, 3_000);
    world.put_photo(a, "k1", &photo);
    world.settle();
    assert!(world.read_photo(b, "k1").is_err());
    let unanswered = world.transfer_unanswered(b);
    let asked = world.now;
    let wakes = host!(world, b, |h, _db| Ok::<_, cairndb::Error>(h.wakes_at())).unwrap();
    assert!(wakes.is_some_and(|at| at <= asked + 10_000), "{wakes:?}");
    for (after, said) in [(9_999, "downloading"), (10_000, "offline")] {
        let now = asked + after;
        world.now = now;
        host!(world, b, |h, db| h.tick(db, now)).unwrap();
        let (_, message) = world.read_photo(b, "k1").unwrap_err();
        assert!(message.contains(said), "{after}: {message}");
    }
    drop(unanswered);
    world.transfer(b);
    world.settle();
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);
}

/// A host dropped without `stop` downloads nothing more: reads say `offline`, not
/// `downloading`.
#[test]
fn a_read_says_offline_once_its_host_is_dropped() {
    let (mut world, a, b) = two_devices();
    world.put_photo(a, "k1", &content(13, 3_000));
    world.settle();
    let (_, message) = world.read_photo(b, "k1").unwrap_err();
    assert!(message.contains("downloading"), "{message}");
    world.devices[b].host = None;
    let (_, message) = world.read_photo(b, "k1").unwrap_err();
    assert!(message.contains("offline"), "{message}");
}

/// An upload yields between its parts to a download a read asks for, and goes on from the
/// bytes the relay holds once the download is done.
#[test]
fn an_upload_yields_between_parts_to_a_download_and_goes_on() {
    let (mut world, a, b) = two_devices();
    let other = content(14, 2_000);
    world.put_photo(a, "k1", &other);
    world.settle();
    let big = content(15, 3 << 20);
    world.put_photo(b, "k2", &big);
    world.put_offsets.clear();
    let now = world.now;
    host!(world, b, |h, db| h.sync_now(db, now)).unwrap();
    let mut first_part = None;
    // B's messages go; its `HEAD` is answered, then its first part is out.
    while first_part.is_none() {
        let request = world.devices[b].wire.borrow_mut().blobs.pop_front();
        let Some(request) = request else {
            world.turn();
            continue;
        };
        if matches!(request.blob, Blob::PutPart { .. }) {
            first_part = Some(request);
        } else {
            let id = request.id;
            let answer = world.blob(request);
            host!(world, b, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
        }
    }
    // A read asks for A's photo while the part is out.
    assert!(world.read_photo(b, "k1").is_err());
    let request = first_part.unwrap();
    let id = request.id;
    let answer = world.blob(request);
    host!(world, b, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
    let next = world.devices[b]
        .wire
        .borrow_mut()
        .blobs
        .pop_front()
        .unwrap();
    assert!(matches!(next.blob, Blob::GetPart { .. }), "{next:?}");
    let id = next.id;
    let answer = world.blob(next);
    host!(world, b, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
    assert_eq!(world.read_photo(b, "k1").unwrap(), other);
    world.settle();
    // Each part went once, in order: the upload went on from the relay's bytes.
    let parts: Vec<u64> = (0..4).map(|i| i << 20).collect();
    assert_eq!(world.put_offsets, parts);
    assert_eq!(world.photo_state(b, "k2"), ContentState::Local);
}

/// A download's wait that ends while an upload's request is out is forgotten: the host's
/// wake-up time does not stay in the past.
#[test]
fn a_wait_that_ends_while_a_transfer_is_out_moves_the_wake_up_on() {
    let (mut world, a, b) = two_devices();
    world.put_photo(a, "k1", &content(16, 3_000));
    world.settle();
    world.hostile = Hostile::Down;
    assert!(world.read_photo(b, "k1").is_err());
    world.transfer(b);
    world.hostile = Hostile::No;
    // B's upload starts and its request stays out.
    let photo = content(17, 3_000);
    let db = world.devices[b].db();
    let prepared = db
        .prepare_attachment("items", "image/png", photo.len() as u64, photo.as_slice())
        .unwrap();
    db.write(|tx| tx.put_attachment("items", "k1", Some("other"), &prepared))
        .unwrap();
    let now = world.now;
    host!(world, b, |h, db| h.tick(db, now)).unwrap();
    let out = world.devices[b].wire.borrow_mut().blobs.pop_front();
    assert!(matches!(out.map(|r| r.blob), Some(Blob::Head)));
    let now = world.now + 61_000;
    world.now = now;
    host!(world, b, |h, db| h.tick(db, now)).unwrap();
    let wakes = host!(world, b, |h, _db| Ok::<_, cairndb::Error>(h.wakes_at())).unwrap();
    // The old wait ended before `now`. The connection was given up at this tick, and the random
    // wait before the next one (from 0 to 1,000 ms) may be 0.
    assert!(wakes.is_some_and(|at| at >= now), "{wakes:?} {now}");
}

/// An upload whose `HEAD` the relay keeps refusing waits on its own: a newer upload goes on
/// meanwhile, and the refused one goes once the relay answers.
#[test]
fn an_upload_the_relay_keeps_refusing_holds_back_no_newer_one() {
    let (mut world, a, _) = two_devices();
    world.hostile = Hostile::RefuseOneHead;
    world.put_photo(a, "k1", &content(18, 3_000));
    world.settle();
    world.put_photo(a, "k2", &content(19, 3_000));
    world.settle();
    assert_eq!(world.photo_state(a, "k1"), ContentState::Uploading);
    assert_eq!(world.photo_state(a, "k2"), ContentState::Local);
    world.hostile = Hostile::No;
    for _ in 0..61 {
        world.second();
    }
    world.settle();
    assert_eq!(world.photo_state(a, "k1"), ContentState::Local);
}

/// Content prepared while a host syncs the database is padded at least to sync's
/// `paddingMinimum`, whatever the prepare's own (`spec/encryption.md` section 11).
#[test]
fn content_prepared_while_syncing_is_padded_at_least_as_sync_says() {
    let mut options = options();
    options.padding_minimum = 1 << 16;
    let mut world = World::new(options);
    let a = world.add('A');
    world.create(a);
    world.settle();
    world.put_photo(a, "k1", b"abc");
    world.settle();
    assert_eq!(world.photo_state(a, "k1"), ContentState::Local);
    assert!(world.last_put_size >= 1 << 16, "{}", world.last_put_size);
    // In a later opening, content prepared before a host is made is padded the same way:
    // the file keeps the minimum.
    {
        let device = &mut world.devices[a];
        device.host = None;
        device.db.take().unwrap().close().unwrap();
        device.db = Some(open(
            &device.dir,
            &device.record,
            device.zeros,
            &device.schemas,
        ));
    }
    world.put_photo(a, "k2", b"de");
    world.restart(a);
    world.settle();
    assert_eq!(world.photo_state(a, "k2"), ContentState::Local);
    assert!(world.last_put_size >= 1 << 16, "{}", world.last_put_size);
}

/// The status counts the content this device must still upload (`pendingAttachments`).
#[test]
fn the_status_counts_the_uploads_left() {
    let (mut world, a, _) = two_devices();
    world.hostile = Hostile::Down;
    world.put_photo(a, "k1", &content(20, 3_000));
    world.settle();
    let pending = world.devices[a].status().unwrap().pending_attachments;
    assert_eq!(pending.streams, 1);
    assert!(pending.bytes > 3_000, "{pending:?}");
    world.hostile = Hostile::No;
    let now = world.now;
    host!(world, a, |h, db| h.sync_now(db, now)).unwrap();
    world.settle();
    let status = world.devices[a].status().unwrap();
    assert_eq!(status.pending_attachments.streams, 0);
    assert_eq!(status.pending_attachments.bytes, 0);
}

/// Refusals for the same reason make one notice naming every attachment, until the app
/// clears it.
#[test]
fn refusals_for_one_reason_make_one_notice() {
    let (mut world, a, _) = two_devices();
    world.hostile = Hostile::TooLarge;
    world.put_photo(a, "k1", &content(21, 3_000));
    world.settle();
    world.put_photo(a, "k2", &content(22, 3_000));
    world.settle();
    let notices = world.devices[a].status().unwrap().notices;
    let refused: Vec<_> = notices
        .iter()
        .filter(|n| matches!(n, Notice::AttachmentNotUploaded { .. }))
        .collect();
    assert_eq!(
        refused,
        [&Notice::AttachmentNotUploaded {
            attachments: vec![
                AttachmentRef::new("items", "k1", "photo"),
                AttachmentRef::new("items", "k2", "photo"),
            ],
            reason: "tooLarge",
        }]
    );
    let now = world.now;
    host!(world, a, |h, db| h.clear_notices(db, now)).unwrap();
    let notices = world.devices[a].status().unwrap().notices;
    assert!(
        !notices
            .iter()
            .any(|n| matches!(n, Notice::AttachmentNotUploaded { .. }))
    );
}

/// Device `at` makes a try of a read of the photo of `k1` that waits: `None` once its content
/// can be read, or the error's message.
fn waiting(world: &mut World, at: usize, read_try: ReadTry) -> Option<String> {
    let db = world.devices[at].db();
    db.open_attachment("items", "k1", "photo", read_try)
        .err()
        .map(|e| e.to_string())
}

/// A read that waits for a photo another device replaces meanwhile gets the new one: its next
/// try asks for what the record shows then. So does one whose host was made again.
#[test]
fn a_waiting_read_asks_again_when_what_it_asked_for_is_gone() {
    let (mut world, a, b) = two_devices();
    world.put_photo(a, "k1", &content(60, 3_000));
    world.settle();
    let first = waiting(&mut world, b, ReadTry::First).unwrap();
    assert!(first.contains("downloading"), "{first}");
    // The request is never answered, and B learns that the photo was replaced.
    world.transfer_unanswered(b);
    world.put_photo(a, "k1", &content(61, 3_000));
    world.settle();
    let next = waiting(&mut world, b, ReadTry::Again).unwrap();
    assert!(next.contains("downloading"), "{next}");
    for _ in 0..400 {
        world.second();
        world.turn();
    }
    assert_eq!(waiting(&mut world, b, ReadTry::Again), None);
    assert_eq!(world.read_photo(b, "k1").unwrap(), content(61, 3_000));

    // Asked of a host that is then made again: the later try asks the new one.
    assert!(
        world.devices[b]
            .db()
            .release_attachment("items", "k1", "photo")
            .unwrap()
    );
    waiting(&mut world, b, ReadTry::First).unwrap();
    world.restart(b);
    world.settle();
    waiting(&mut world, b, ReadTry::Again).unwrap();
    world.transfer(b);
    assert_eq!(waiting(&mut world, b, ReadTry::Again), None);
}

/// A read that waits is told `notFound` once its own download found nothing, and one made
/// after the content came to the relay finds it, though an earlier one did not.
#[test]
fn a_waiting_read_hears_of_its_own_download() {
    let (mut world, a, b) = two_devices();
    world.hostile = Hostile::Down;
    world.put_photo(a, "k1", &content(62, 3_000));
    world.settle();
    world.hostile = Hostile::No;
    let _ = waiting(&mut world, b, ReadTry::First);
    world.transfer(b);
    let missing = waiting(&mut world, b, ReadTry::Again).unwrap();
    assert!(missing.contains("notFound"), "{missing}");
    let now = world.now;
    host!(world, a, |h, db| h.sync_now(db, now)).unwrap();
    world.settle();
    let first = waiting(&mut world, b, ReadTry::First).unwrap();
    assert!(first.contains("downloading"), "{first}");
    world.transfer(b);
    assert_eq!(waiting(&mut world, b, ReadTry::Again), None);
}

/// A read that waits fails with the storage's error when the device could not store the
/// content, and the next read asks for it again.
#[test]
fn a_waiting_read_hears_that_its_content_could_not_be_stored() {
    let (mut world, a, b) = two_devices();
    world.put_photo(a, "k1", &content(63, 3_000));
    world.settle();
    world.reopen(b, |path| {
        rusqlite::Connection::open(path.join("db.cairn"))
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER no_room BEFORE INSERT ON cairn_content_parts
                 BEGIN SELECT RAISE(ABORT, 'no room'); END",
            )
            .unwrap();
    });
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.settle();
    let first = waiting(&mut world, b, ReadTry::First).unwrap();
    assert!(first.contains("downloading"), "{first}");
    let request = world.transfer_unanswered(b);
    let (id, now) = (request.id, world.now);
    let answer = world.blob(request);
    assert!(host!(world, b, |h, db| h.blob_answer(db, id, answer, now)).is_err());
    let failed = waiting(&mut world, b, ReadTry::Again).unwrap();
    assert!(failed.contains("no room"), "{failed}");
    let next = waiting(&mut world, b, ReadTry::First).unwrap();
    assert!(next.contains("downloading"), "{next}");
}
