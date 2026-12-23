//! The options `attachmentDownload` and `attachmentStore` (`spec/sync.md` sections 7.10 and
//! 16): what is downloaded without a read asking, and content that stays on its device.

use cairndb::attachments::{Attachments, ContentState, Unavailable};
use cairndb::sync::{AttachmentDownload, AttachmentStore};

use super::attachments::{content, two_devices};
use super::*;

/// Two devices that sync with these options.
pub(crate) fn devices_with(options: SyncOptions) -> (World, usize, usize) {
    let mut world = World::new(options);
    let (a, b) = (world.add('A'), world.add('B'));
    world.create(a);
    world.settle();
    world.pair(a, b, CodeKind::Scanned, false);
    world.settle();
    (world, a, b)
}

pub(crate) fn downloading(download: AttachmentDownload) -> SyncOptions {
    let mut options = options();
    options.attachment_download = download;
    options
}

/// With `all`, B holds what A put without a read, the latest of a record's; content the relay
/// lacked at first comes at a later look.
#[test]
fn with_all_content_comes_without_a_read() {
    let (mut world, a, b) = devices_with(downloading(AttachmentDownload::All));
    let photo = content(40, 1_500_000);
    world.put_photo(a, "k1", &photo);
    world.put_photo(a, "k2", &content(41, 3_000));
    world.settle();
    for _ in 0..61 {
        world.second();
        world.turn();
    }
    assert!(world.heard_downloaded(b));
    assert_eq!(world.photo_state(b, "k1"), ContentState::Local);
    assert_eq!(world.read_photo(b, "k1").unwrap(), photo);
    assert_eq!(world.photo_state(b, "k2"), ContentState::Local);
    // B took the record while A could not upload.
    world.hostile = Hostile::Down;
    world.put_photo(a, "k3", &content(42, 3_000));
    world.settle();
    world.hostile = Hostile::No;
    assert_ne!(world.photo_state(b, "k3"), ContentState::Local);
    for _ in 0..200 {
        world.second();
        world.turn();
    }
    assert_eq!(world.photo_state(b, "k3"), ContentState::Local);
}

/// With `upTo`, content of at most that many bytes comes; a larger one waits for a read.
#[test]
fn with_up_to_only_small_content_comes_without_a_read() {
    let (mut world, a, b) = devices_with(downloading(AttachmentDownload::UpTo(3_000)));
    world.put_photo(a, "k1", &content(43, 3_000));
    world.put_photo(a, "k2", &content(44, 3_001));
    world.settle();
    for _ in 0..200 {
        world.second();
        world.turn();
    }
    assert_eq!(world.photo_state(b, "k1"), ContentState::Local);
    assert_eq!(world.photo_state(b, "k2"), ContentState::Remote);
    assert!(world.read_photo(b, "k2").is_err());
    world.transfer(b);
    assert_eq!(world.read_photo(b, "k2").unwrap(), content(44, 3_001));
}

/// A read's download goes before the ones the option asks for, also while one is under way,
/// which goes on from its bytes held.
#[test]
fn a_read_goes_before_what_the_option_downloads() {
    let (mut world, a, b) = two_devices();
    world.put_photo(a, "k1", &content(45, 2_500_000));
    world.put_photo(a, "k2", &content(46, 3_000));
    world.settle();
    world.options = downloading(AttachmentDownload::All);
    world.hold_parts_of = Some(b);
    world.restart(b);
    world.settle();
    // B asks for k1's content, the first in the order of the records.
    let first = world.held_part.take().expect("a download without a read");
    assert!(matches!(first.blob, Blob::GetPart { offset: 0, .. }));
    let address = first.address;
    assert!(world.read_photo(b, "k2").is_err());
    let second = answer_part(&mut world, b, first);
    assert_ne!(second.address, address, "the read goes first");
    let third = answer_part(&mut world, b, second);
    assert_eq!(world.read_photo(b, "k2").unwrap(), content(46, 3_000));
    assert_eq!(third.address, address);
    assert!(matches!(third.blob, Blob::GetPart { offset, .. } if offset == 1 << 20));
}

/// Answers a held request of device `at`, and gives the next one it makes.
fn answer_part(world: &mut World, at: usize, request: BlobRequest) -> BlobRequest {
    let (id, now) = (request.id, world.now);
    let answer = world.blob(request);
    host!(world, at, |h, db| h.blob_answer(db, id, answer, now)).unwrap();
    world.turn();
    world.held_part.take().expect("another request")
}

/// With `attachmentStore: none`, records sync and content does not: nothing goes to the relay
/// or is asked of it, B says `noStore`, and content no record can show again leaves A. The
/// database keeps the choice for a later opening without a host.
#[test]
fn with_no_store_content_stays_on_its_device() {
    let mut options = downloading(AttachmentDownload::All);
    options.attachment_store = AttachmentStore::None;
    let (mut world, a, b) = devices_with(options);
    let first = content(47, 3_000);
    world.put_photo(a, "k1", &first);
    assert_eq!(world.photo_state(a, "k1"), ContentState::Local);
    world.settle();
    let no_store = ContentState::Unavailable(Unavailable::NoStore);
    assert_eq!(world.photo_state(b, "k1"), no_store);
    let (kind, message) = world.read_photo(b, "k1").unwrap_err();
    assert_eq!(kind, ErrorKind::AttachmentUnavailable);
    assert!(message.contains("noStore"), "{message}");
    assert_eq!(
        world.devices[a]
            .status()
            .unwrap()
            .pending_attachments
            .streams,
        0
    );
    assert!(
        !world.devices[a]
            .db()
            .release_attachment("items", "k1", "photo")
            .unwrap()
    );
    // Replaced, it goes once its writes are stable, and the new one stays.
    world.put_photo(a, "k1", &content(48, 3_000));
    world.settle();
    world.report();
    assert_eq!(contents(&mut world, a), 1);
    assert_eq!(world.read_photo(a, "k1").unwrap(), content(48, 3_000));
    assert_eq!(world.last_put_size, 0, "nothing was put");
    let sync_id = world.devices[a].host.as_ref().unwrap().sync_id().unwrap();
    assert_eq!(world.relay.store().blob_marks(&sync_id).unwrap(), []);
    let device = &mut world.devices[b];
    device.host = None;
    device.db.take().unwrap().close().unwrap();
    device.db = Some(open(
        &device.dir,
        &device.record,
        device.zeros,
        &device.schemas,
    ));
    assert_eq!(world.photo_state(b, "k1"), no_store);
}

/// How many contents the device store of device `at` holds, counted while its file is closed.
fn contents(world: &mut World, at: usize) -> i64 {
    let mut count = 0;
    world.reopen(at, |path| {
        count = rusqlite::Connection::open(path.join("db.cairn"))
            .unwrap()
            .query_row("SELECT COUNT(*) FROM cairn_contents", [], |r| r.get(0))
            .unwrap();
    });
    let now = world.now;
    host!(world, at, |h, db| h.start(db, now)).unwrap();
    world.settle();
    count
}

/// A read asked for content before the host that syncs with `attachmentStore: none` was made:
/// that host asks the relay for nothing.
#[test]
fn with_no_store_a_download_asked_for_before_is_dropped() {
    let (mut world, a, b) = two_devices();
    world.put_photo(a, "k1", &content(49, 3_000));
    world.settle();
    world.hold_parts_of = Some(b);
    world.reopen(b, |_| {});
    world.devices[b].host = None;
    assert!(world.read_photo(b, "k1").is_err());
    let mut options = options();
    options.attachment_store = AttachmentStore::None;
    let device = &mut world.devices[b];
    let transport = Box::new(Pipe(device.wire.clone()));
    let keys = device.keys.clone();
    let host = SyncHost::resume(device.db(), options, keys, transport, true).unwrap();
    device.host = host;
    let now = world.now;
    host!(world, b, |h, db| h.start(db, now)).unwrap();
    world.settle();
    assert!(world.held_part.is_none(), "{:?}", world.held_part);
    let (_, message) = world.read_photo(b, "k1").unwrap_err();
    assert!(message.contains("noStore"), "{message}");
}
