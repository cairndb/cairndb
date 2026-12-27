//! Attachment content in an S3-compatible object storage (`spec/sync.md` section 10.1), against
//! the program and a storage in this process: moves, reads and deletions, each with the storage in
//! trouble and with the relay killed at each step.

mod common;
#[path = "common/storage.rs"]
mod storage;

use std::io::Write;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;
use cairndb_crypto::{Key, PrivateKeys};
use cairndb_relay::admission_token;
use cairndb_sync::protocol::{Body, ErrorCode, Message as Wire};
use sha2::{Digest, Sha256};

use common::{
    Folder, RelayProcess, SYNC_ID, connect, free_port, http, http_bytes, http_raw, now, request,
};
use storage::{Fault, Storage, wait_until};

const ACCOUNT_KEY: &str = "7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c";
const ADMISSION_KEY: &str = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";

/// A relay with token admission, so that the tests can delete the account, and one device.
struct World {
    port: u16,
    folder: Folder,
    endpoint: Option<String>,
    relay: Option<RelayProcess>,
    device: PrivateKeys,
    /// Open while its token is used.
    session: Option<Box<dyn std::any::Any>>,
    token: String,
}

impl World {
    /// `endpoint` is of the object storage; without one, the relay has none.
    fn new(name: &str, endpoint: Option<String>) -> Self {
        let folder = Folder::new(name);
        let port = free_port();
        let relay = start(port, &folder.0, endpoint.as_deref());
        let mut world = Self {
            port,
            folder,
            endpoint,
            relay: Some(relay),
            device: create(port),
            session: None,
            token: String::new(),
        };
        world.log_in();
        world
    }

    fn log_in(&mut self) {
        let (socket, token) = common::log_in_again(self.port, &self.device);
        self.session = Some(Box::new(socket));
        self.token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token);
    }

    /// Kills the relay, as a crash does.
    fn kill(&mut self) {
        self.relay = None;
    }

    fn start_again(&mut self) {
        self.kill();
        let relay = start(self.port, &self.folder.0, self.endpoint.as_deref());
        self.relay = Some(relay);
        self.log_in();
    }

    /// What the relay says when started without the storage's settings, which it must refuse; it
    /// is killed before.
    fn refusal_without_storage(&self) -> String {
        let mut relay = Command::new(env!("CARGO_BIN_EXE_cairndb-relay"))
            .env("CAIRNDB_RELAY_ORIGIN", common::origin(self.port))
            .env("CAIRNDB_RELAY_LISTEN", format!("127.0.0.1:{}", self.port))
            .env("CAIRNDB_RELAY_STORE", self.path())
            .envs(RELAY)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while relay.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                relay.kill().unwrap();
                panic!("the relay started without the storage: nothing was moved");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let output = relay.wait_with_output().unwrap();
        assert!(!output.status.success());
        String::from_utf8(output.stderr).unwrap()
    }

    fn request(&self, method: &str, blob: &[u8], headers: &str, body: &[u8]) -> Vec<u8> {
        let mut request = format!(
            "{method} /v1/blobs/{}/{} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {}\r\n\
             {headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
            hex(&SYNC_ID),
            hex(&Sha256::digest(blob)),
            self.token,
            body.len()
        )
        .into_bytes();
        request.extend_from_slice(body);
        request
    }

    /// A request for `blob`; its status and its answer, with the headers, as bytes.
    fn ask(&self, method: &str, blob: &[u8], headers: &str, body: &[u8]) -> (u16, Vec<u8>) {
        let request = self.request(method, blob, headers, body);
        let answer = http_raw(self.port, &[&request], Duration::ZERO).unwrap();
        let status = std::str::from_utf8(&answer[9..12]).unwrap();
        (status.parse().unwrap(), answer)
    }

    fn put(&self, blob: &[u8]) {
        assert_eq!(self.ask("PUT", blob, "", blob).0, 200);
    }

    /// Asserts that the relay gives all of `blob`, and a range of it.
    fn check(&self, blob: &[u8]) {
        let (status, answer) = self.ask("GET", blob, "", &[]);
        assert_eq!(status, 200);
        assert!(answer.ends_with(blob));
        let (status, answer) = self.ask("GET", blob, "Range: bytes=2-5\r\n", &[]);
        assert_eq!(status, 206);
        assert!(answer.ends_with(&[b"\r\n\r\n", &blob[2..6]].concat()));
        let answer = String::from_utf8_lossy(&answer).to_ascii_lowercase();
        let range = format!("content-range: bytes 2-5/{}", blob.len());
        assert!(answer.contains(&range), "{answer}");
        assert_eq!(self.ask("HEAD", blob, "", &[]).0, 200);
    }

    /// The status and the error of a refused `GET`.
    fn refusal(&self, blob: &[u8]) -> (u16, ErrorCode) {
        let (status, answer) = self.ask("GET", blob, "", &[]);
        let body = answer.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let Body::Error { code, .. } = Wire::decode(&answer[body..]).unwrap().body else {
            panic!("an error")
        };
        (status, ErrorCode::from_code(code).unwrap())
    }

    fn account(&self, method: &str) -> String {
        let request = format!(
            "{method} /v1/accounts/user HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {ACCOUNT_KEY}\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let answer = http(self.port, &request).unwrap();
        answer.split_once("\r\n\r\n").unwrap().1.to_owned()
    }

    fn path(&self) -> PathBuf {
        self.folder.0.join("relay.sqlite3")
    }

    /// Whether the store's file, with its log, holds `bytes`.
    fn stores(&self, bytes: &[u8]) -> bool {
        ["", "-wal"].iter().any(|end| {
            let path = format!("{}{end}", self.path().display());
            std::fs::read(path)
                .unwrap_or_default()
                .windows(bytes.len())
                .any(|window| window == bytes)
        })
    }
}

fn variables(endpoint: &str) -> [(&'static str, String); 5] {
    [
        ("CAIRNDB_RELAY_S3_ENDPOINT", endpoint.to_owned()),
        ("CAIRNDB_RELAY_S3_BUCKET", "attachments".to_owned()),
        ("CAIRNDB_RELAY_S3_PREFIX", "relay-1".to_owned()),
        ("CAIRNDB_RELAY_S3_KEY_ID", "test-key".to_owned()),
        ("CAIRNDB_RELAY_S3_SECRET", "test-secret".to_owned()),
    ]
}

const RELAY: [(&str, &str); 3] = [
    ("CAIRNDB_RELAY_ADMISSION", "token"),
    ("CAIRNDB_RELAY_ADMISSION_KEYS", ADMISSION_KEY),
    ("CAIRNDB_RELAY_ACCOUNT_KEYS", ACCOUNT_KEY),
];

fn start(port: u16, folder: &Path, endpoint: Option<&str>) -> RelayProcess {
    let storage = endpoint.map(variables);
    let mut all = RELAY.to_vec();
    all.extend(storage.iter().flatten().map(|(k, v)| (*k, v.as_str())));
    RelayProcess::start_with(port, &folder.join("relay.sqlite3"), &all)
}

/// Creates the database [`SYNC_ID`] for the account `user`; its device's keys.
fn create(port: u16) -> PrivateKeys {
    let mut socket = connect(port).unwrap();
    if let tungstenite::stream::MaybeTlsStream::Plain(stream) = socket.get_ref() {
        stream.set_nonblocking(false).unwrap();
    }
    let _challenge = socket.read().unwrap();
    let (body, keys) = common::new_database(SYNC_ID);
    let Body::CreateDatabase {
        sync_id,
        entry,
        grants,
        ..
    } = body
    else {
        unreachable!()
    };
    let key = Key::from_bytes([0x5a; 32]);
    let created = Body::CreateDatabase {
        sync_id,
        entry,
        grants,
        admission: admission_token(&key, &SYNC_ID, now() + 60_000, b"user"),
    };
    assert_eq!(request(&mut socket, 1, created), Body::Ok);
    keys
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::new(), |text, b| format!("{text}{b:02x}"))
}

/// The start of the path of every object that holds `blob`.
fn path_of(blob: &[u8]) -> String {
    let address = hex(&Sha256::digest(blob));
    format!("/attachments/relay-1/{}/{address}/", hex(&SYNC_ID))
}

const ONE: &[u8] = b"the first attachment of the test, 0123456789";
const TWO: &[u8] = b"another attachment, uploaded some time after";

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
    storage.wait("deleted", std::collections::BTreeMap::is_empty);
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
        wait_until("tried", || storage.count("PUT") > before + 1);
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
    storage.wait("deleted", std::collections::BTreeMap::is_empty);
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
        world.check(blob);
    }
    // A deletion done, whose answer the relay never saw: it is done again.
    storage.set("DELETE", Fault::DoneButSilent);
    let before = storage.count("DELETE");
    world.account("DELETE");
    wait_until("at the step", || storage.count("DELETE") > before);
    world.kill();
    storage.mend();
    let _relay = start(world.port, &world.folder.0, world.endpoint.as_deref());
    storage.wait("deleted", std::collections::BTreeMap::is_empty);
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
