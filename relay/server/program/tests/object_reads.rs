//! Downloads of attachments that an object storage holds (`spec/sync.md` section 10.1), against
//! the program: what they hold up, what ends them, and what the relay's log says of them.

mod common;

use std::io::Write;
use std::net::TcpStream;
use std::time::{Duration, Instant};

use cairndb_sync::protocol::ErrorCode;

use common::attachments::{ONE, TWO, World};
use common::storage::{Fault, Storage, wait_for_reads, wait_until};

/// The least memory a relay takes: 8 MiB of it are for transfers. Each client has the address
/// that its request says, and so its own places among them.
const SMALL: [(&str, &str); 2] = [
    ("CAIRNDB_RELAY_BUFFER_BYTES", "20971520"),
    ("CAIRNDB_RELAY_CLIENT_ADDRESS_HEADER", "X-Forwarded-For"),
];

/// Opens a connection and asks for `blob` as the client at 192.0.2.`client`.
fn begin(world: &World, blob: &[u8], client: usize) -> TcpStream {
    let mut stream = TcpStream::connect(("127.0.0.1", world.port)).unwrap();
    let from = format!("X-Forwarded-For: 192.0.2.{client}\r\n");
    stream
        .write_all(&world.request("GET", blob, &from, &[]))
        .unwrap();
    stream
}

/// Waits until the storage has `blob` and the relay reads it from there.
fn moved(world: &World, storage: &Storage, blob: &[u8]) {
    storage.wait("moved", |objects| objects.values().any(|b| b == blob));
    let before = storage.count("GET");
    wait_for_reads(|| {
        assert_eq!(world.ask("GET", blob, "Range: bytes=0-0\r\n", &[]).0, 206);
        storage.count("GET") > before
    });
}

#[test]
fn a_silent_storage_holds_up_no_upload_and_no_other_download() {
    let storage = Storage::start();
    let mut world = World::with("reads-silent", Some(storage.endpoint()), &SMALL);
    let large = vec![b'x'; 9 << 20];
    world.put(&large);
    moved(&world, &storage, &large);
    storage.set("PUT", Fault::Refuse(503, "SlowDown"));
    world.put(TWO);
    storage.set("GET", Fault::Silent);
    let before = storage.count("GET");
    let mut waiting = Vec::new();
    for client in 1..=4 {
        // One session has two transfers at most.
        if client % 2 == 1 {
            waiting.push(world.keep_session());
        }
        waiting.push(Box::new(begin(&world, &large, client)));
    }
    let _session = world.keep_session();
    wait_until("reading", || storage.count("GET") >= before + 2);
    let started = Instant::now();
    world.put(ONE);
    world.check(ONE);
    world.check(TWO);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(5), "{took:?}");
}

#[test]
fn a_read_ends_when_its_client_has_gone() {
    let storage = Storage::start();
    let world = World::new("reads-gone", Some(storage.endpoint()));
    let large = vec![b'y'; 200 << 10];
    world.put(&large);
    moved(&world, &storage, &large);
    storage.set("GET", Fault::Trickle);
    let before = storage.count("GET");
    let client = begin(&world, &large, 1);
    wait_until("reading", || storage.count("GET") > before);
    drop(client);
    // The whole answer takes five seconds.
    std::thread::sleep(Duration::from_secs(8));
    assert_eq!(storage.trickled(), 0);
}

#[test]
fn a_device_whose_access_ended_during_the_read_gets_nothing() {
    let storage = Storage::start();
    let world = World::new("reads-access", Some(storage.endpoint()));
    world.put(ONE);
    moved(&world, &storage, ONE);
    storage.set("GET", Fault::Late(Duration::from_secs(2)));
    // So the read has the bytes to give.
    storage.set("DELETE", Fault::Refuse(403, "AccessDenied"));
    let before = storage.count("GET");
    std::thread::scope(|scope| {
        let request = world.request("GET", ONE, "", &[]);
        let port = world.port;
        let answer =
            scope.spawn(move || common::http_raw(port, &[&request], Duration::ZERO).unwrap());
        wait_until("reading", || storage.count("GET") > before);
        world.account("DELETE");
        let answer = answer.join().unwrap();
        assert!(answer.starts_with(b"HTTP/1.1 4"), "refused");
        assert!(!answer.ends_with(ONE));
    });
}

/// The log says that a file is gone though it told of other trouble just before, and does not say
/// that nothing is lost.
#[test]
fn a_file_gone_from_the_storage_is_told_by_itself() {
    let storage = Storage::start();
    let world = World::new("reads-log", Some(storage.endpoint()));
    world.put(ONE);
    moved(&world, &storage, ONE);
    storage.set("GET", Fault::Refuse(503, "SlowDown"));
    assert_eq!(world.refusal(ONE), (500, ErrorCode::Unavailable));
    storage.mend();
    let (path, _) = storage.objects().pop_first().unwrap();
    storage.replace(&path, None);
    for _ in 0..3 {
        assert_eq!(world.refusal(ONE), (500, ErrorCode::Internal));
    }
    let log = world.log();
    let gone: Vec<_> = log.lines().filter(|l| l.contains("is gone from")).collect();
    assert_eq!(gone.len(), 1, "{log}");
    assert!(!gone[0].contains("nothing is lost"), "{log}");
    assert_eq!(log.matches("SlowDown").count(), 1, "{log}");
}

/// SIGTERM ends the program after the few seconds its connections get, though a read from the
/// storage has not ended.
#[cfg(unix)]
#[test]
fn the_relay_stops_in_time_while_the_storage_is_silent() {
    let storage = Storage::start();
    let mut world = World::new("reads-stop", Some(storage.endpoint()));
    world.put(ONE);
    moved(&world, &storage, ONE);
    storage.set("GET", Fault::Silent);
    let before = storage.count("GET");
    let _client = begin(&world, ONE, 1);
    wait_until("reading", || storage.count("GET") > before);
    let relay = world.relay.as_mut().unwrap();
    let killed = std::process::Command::new("kill")
        .args(["-TERM", &relay.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let status = relay.wait_for_exit(Duration::from_secs(15));
    assert!(status.is_some_and(|s| s.success()), "{status:?}");
}
