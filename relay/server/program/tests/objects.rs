//! Attachment content in an S3-compatible object storage (`spec/sync.md` section 10.1), against
//! the program and a storage in this process: moves, reads and deletions, each with the storage in
//! trouble and with the relay killed at each step.

mod common;

use std::collections::BTreeMap;
use std::io::Write;
use std::net::TcpStream;
use std::time::{Duration, Instant};

use cairndb_sync::protocol::ErrorCode;
use sha2::{Digest, Sha256};

use common::attachments::{ONE, TWO, World, hex, path_of};
use common::storage::{Fault, Storage, wait_until};
use common::{SYNC_ID, http_bytes};

#[test]
fn an_attachment_moves_and_is_read_and_goes_with_its_account() {
    let storage = Storage::start();
    let mut world = World::new("objects", Some(storage.endpoint()));
    let empty = world.account("GET");
    world.put(ONE);
    world.check(ONE);
    let used = world.account("GET");
    assert_ne!(used, empty);
    storage.wait("moved", |objects| objects.len() == 1);
    let (path, bytes) = storage.objects().pop_first().unwrap();
    assert!(path.starts_with(&path_of(ONE)), "{path}");
    assert_eq!(bytes, ONE);
    // Reads come from the storage once the row names the object.
    wait_until("read from there", || {
        world.check(ONE);
        storage.count("GET") >= 2
    });
    assert_eq!(world.account("GET"), used, "the same use after the move");
    // Uploaded again, it is there already.
    world.put(ONE);
    // Snapshot content stays in the relay's store.
    let snapshot = b"snapshot content, which stays with the relay";
    let address = hex(&Sha256::digest(snapshot));
    let mut put = format!(
        "PUT /v1/blobs/{}/{address}?snapshot=1 HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        hex(&SYNC_ID),
        world.token,
        snapshot.len()
    )
    .into_bytes();
    put.extend_from_slice(snapshot);
    assert!(
        http_bytes(world.port, &put)
            .unwrap()
            .starts_with("HTTP/1.1 200")
    );
    // One uploaded later moves too, and after a restart both are read.
    world.put(TWO);
    storage.wait("both moved", |objects| objects.len() == 2);
    world.start_again();
    world.check(ONE);
    world.check(TWO);
    assert_eq!(world.ask("DELETE", ONE, "", &[]).0, 202, "marked");
    world.check(ONE);
    assert_eq!(storage.objects().len(), 2, "until the grace has passed");
    world.account("DELETE");
    storage.wait("deleted", BTreeMap::is_empty);
}

#[test]
fn a_storage_in_trouble_loses_and_misreports_nothing() {
    let storage = Storage::start();
    let world = World::new("objects-trouble", Some(storage.endpoint()));
    let (unavailable, internal) = (ErrorCode::Unavailable, ErrorCode::Internal);
    // Refused, and then cut short: the relay keeps the bytes and serves them.
    for fault in [
        Fault::Refuse(500, "InternalError"),
        Fault::Refuse(403, "AccessDenied"),
        Fault::Refuse(404, "NoSuchBucket"),
    ] {
        storage.set("PUT", fault);
        let before = storage.count("PUT");
        if before == 0 {
            world.put(ONE);
        }
        wait_until("tried", || storage.count("PUT") > before);
        world.check(ONE);
        assert!(world.stores(ONE));
    }
    storage.mend();
    storage.wait("moved in the end", |objects| {
        objects.values().any(|b| b == ONE)
    });
    wait_until("read from there", || {
        world.check(ONE);
        storage.count("GET") > 0
    });
    // Each trouble with a read is told as one to try again, never as a blob that is missing.
    for (fault, expected) in [
        (Fault::Refuse(500, "InternalError"), unavailable),
        (Fault::Refuse(503, "SlowDown"), unavailable),
        (Fault::Refuse(403, "AccessDenied"), internal),
        (Fault::Refuse(404, "NoSuchKey"), internal),
        (Fault::CutShort, unavailable),
    ] {
        storage.set("GET", fault);
        assert_eq!(world.refusal(ONE), (500, expected), "{fault:?}");
        assert_eq!(world.ask("HEAD", ONE, "", &[]).0, 200, "{fault:?}");
    }
    storage.mend();
    let (path, _) = storage.objects().pop_first().unwrap();
    for wrong in [Some(&ONE[1..]), Some(&[ONE, b"!"].concat()[..]), None] {
        storage.replace(&path, wrong);
        assert_eq!(world.refusal(ONE), (500, internal), "{wrong:?}");
    }
    storage.replace(&path, Some(ONE));
    world.check(ONE);
    // What is not on the relay is still told as that.
    assert_eq!(world.refusal(TWO), (404, ErrorCode::BlobNotFound));
    // A deletion that fails is tried until it is done.
    storage.set("DELETE", Fault::Refuse(403, "AccessDenied"));
    world.account("DELETE");
    let before = storage.count("DELETE");
    wait_until("tried twice", || storage.count("DELETE") > before + 1);
    assert_eq!(storage.objects().len(), 1);
    storage.mend();
    storage.wait("deleted", BTreeMap::is_empty);
}

/// Killed at each step of a move, the relay has the content afterwards, and the storage has one
/// object of it.
#[test]
fn a_relay_killed_at_any_step_of_a_move_keeps_the_content() {
    let storage = Storage::start();
    let mut world = World::new("objects-crash", Some(storage.endpoint()));
    for (n, (method, fault)) in [
        // The object is not made; it is made, but the relay does not know; the relay knows of
        // the `PUT` but has not confirmed it.
        ("PUT", Fault::Silent),
        ("PUT", Fault::DoneButSilent),
        ("HEAD", Fault::Silent),
    ]
    .into_iter()
    .enumerate()
    {
        let blob = format!("attachment {n} of the relay that is killed");
        let blob = blob.as_bytes();
        storage.set(method, fault);
        let before = storage.count(method);
        world.put(blob);
        wait_until("at the step", || storage.count(method) > before);
        world.check(blob);
        world.kill();
        assert!(world.stores(blob));
        storage.mend();
        world.start_again();
        world.check(blob);
        storage.wait("one object of each", |objects| {
            let of = |n: usize| {
                let blob = format!("attachment {n} of the relay that is killed");
                let path = path_of(blob.as_bytes());
                objects
                    .iter()
                    .filter(|(p, b)| p.starts_with(&path) && **b == blob.as_bytes())
                    .count()
            };
            objects.len() == n + 1 && (0..=n).all(|n| of(n) == 1)
        });
        // Read from the storage, the blob has moved again, after the deletion of the object that the
        // killed relay left: until then, the requests below may be that deletion's.
        let before = storage.count("GET");
        wait_until("read from there", || {
            world.check(blob);
            storage.count("GET") > before
        });
    }
    // A deletion done, whose answer the relay never saw: it is done again.
    storage.set("DELETE", Fault::DoneButSilent);
    let before = storage.count("DELETE");
    world.account("DELETE");
    wait_until("at the step", || storage.count("DELETE") > before);
    world.kill();
    storage.mend();
    world.start_without_login();
    storage.wait("deleted", BTreeMap::is_empty);
}

/// Killed right after it answered that an account is deleted, the relay goes on with its content as
/// soon as it starts again.
#[test]
fn a_relay_killed_after_an_accounts_deletion_deletes_its_objects() {
    let storage = Storage::start();
    let mut world = World::new("objects-account", Some(storage.endpoint()));
    world.put(ONE);
    wait_until("read from there", || {
        world.check(ONE);
        storage.count("GET") > 0
    });
    world.account("DELETE");
    world.kill();
    world.start_without_login();
    storage.wait("deleted", BTreeMap::is_empty);
}

/// Turned on for a relay with attachments, the storage gets them; from then on the relay needs it.
#[test]
fn a_relay_with_content_moves_it_and_then_needs_the_storage() {
    let storage = Storage::start();
    let mut world = World::new("objects-later", None);
    world.put(ONE);
    world.put(TWO);
    world.start_again();
    world.check(ONE);
    world.endpoint = Some(storage.endpoint());
    world.start_again();
    storage.wait("moved", |objects| objects.len() == 2);
    wait_until("read from there", || {
        world.check(ONE);
        world.check(TWO);
        storage.count("GET") >= 4
    });
    // A storage that does not answer one read holds nothing else up.
    storage.set("GET", Fault::Silent);
    let before = storage.count("GET");
    let mut waiting = TcpStream::connect(("127.0.0.1", world.port)).unwrap();
    waiting
        .write_all(&world.request("GET", ONE, "", &[]))
        .unwrap();
    wait_until("reading", || storage.count("GET") > before);
    let started = Instant::now();
    world.put(b"uploaded while the storage is silent");
    assert_eq!(world.ask("HEAD", TWO, "", &[]).0, 200);
    assert!(started.elapsed() < Duration::from_secs(5));
    world.kill();
    let message = world.refusal_without_storage();
    assert!(message.contains("CAIRNDB_RELAY_S3_"), "{message}");
}

/// Against another S3-compatible server, with the bucket `attachments` and the keys `test-key`
/// and `test-secret`: `CAIRNDB_TEST_S3_ENDPOINT` says where. README.md says how to run it.
#[test]
#[ignore = "needs an S3-compatible server"]
fn another_server_takes_gives_and_deletes_attachments() {
    let endpoint = std::env::var("CAIRNDB_TEST_S3_ENDPOINT").expect("CAIRNDB_TEST_S3_ENDPOINT");
    let mut world = World::new("objects-other", Some(endpoint));
    // Over the 4 MiB the relay reads from its store at once.
    let large: Vec<u8> = (0..9_000_000_u32).map(|n| b'a' + (n % 23) as u8).collect();
    world.put(ONE);
    world.put(&large);
    // The log holds the bytes until it is written over: what says that they moved is that the
    // relay no longer starts without the storage.
    std::thread::sleep(Duration::from_secs(8));
    world.start_again();
    world.check(ONE);
    let (status, answer) = world.ask("GET", &large, "Range: bytes=8000000-8000999\r\n", &[]);
    assert_eq!(status, 206);
    assert!(answer.ends_with(&large[8_000_000..8_001_000]));
    world.kill();
    world.refusal_without_storage();
    world.start_again();
    world.account("DELETE");
    std::thread::sleep(Duration::from_secs(8));
}

/// A file whose move is refused is sent less and less often, though the deletion of the objects
/// it may have left behind works each time.
#[test]
fn a_refused_move_is_tried_less_and_less_often() {
    let tries = |name: &str, method: &'static str| {
        let storage = Storage::start();
        let world = World::new(name, Some(storage.endpoint()));
        storage.set(method, Fault::Refuse(403, "AccessDenied"));
        world.put(ONE);
        wait_until("tried", || storage.count("PUT") > 0);
        std::thread::sleep(Duration::from_secs(12));
        world.check(ONE);
        (storage.count("PUT"), storage.count("DELETE"))
    };
    std::thread::scope(|scope| {
        let put = scope.spawn(|| tries("objects-pace-put", "PUT"));
        let head = scope.spawn(|| tries("objects-pace-head", "HEAD"));
        for (method, tried) in [("PUT", put), ("HEAD", head)] {
            let (puts, deletions) = tried.join().unwrap();
            assert!((2..=4).contains(&puts), "{method} refused: {puts} tries");
            assert!(deletions >= puts - 1, "the objects are deleted");
        }
    });
}
