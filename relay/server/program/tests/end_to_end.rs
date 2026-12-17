//! The relay as a program, end to end: the `cairndb-relay` binary on localhost, with its store
//! on disk, and two devices whose state machines (`cairndb-sync`) sync real databases through
//! it over WebSocket. Device A creates the database and adds B; each writes, and both end with
//! the same records. Then the relay is stopped in the middle of a sync and started again on
//! the same store: the devices reconnect and finish. A blob goes up in two parts and comes
//! back by ranges over HTTP with a real session, and hostile input (bad paths, tokens and
//! ranges, a body longer than it says, a WebSocket text message or one over 6 MiB, a client
//! that never sends its headers) is refused.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cairndb_core::{Database, Entry as CoreEntry, Location, Platform, Schema, TestPlatform, Value};
use cairndb_crypto::{Key, OsRandom, PrivateKeys, Seeds, make_grant};
use cairndb_sync::device_list::{Body, DeviceId, Entry, KeyBytes, Kind, device_id};
use cairndb_sync::protocol::{
    Action, Connection, DatabaseSync, Event, Joining, NewDatabase, State, SyncOptions,
};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

const SYNC_ID: [u8; 16] = [9; 16];

/// The relay program, killed when dropped.
struct RelayProcess {
    child: Child,
}

impl RelayProcess {
    fn start(port: u16, store: &Path) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_cairndb-relay"))
            .env("CAIRNDB_RELAY_ORIGIN", origin(port))
            .env("CAIRNDB_RELAY_ADMISSION", "open")
            .env("CAIRNDB_RELAY_LISTEN", format!("127.0.0.1:{port}"))
            .env("CAIRNDB_RELAY_STORE", store)
            .spawn()
            .expect("the relay starts");
        let relay = Self { child };
        let deadline = Instant::now() + Duration::from_secs(20);
        while http(port, "GET /v1/health HTTP/1.1\r\nHost: x\r\n\r\n").is_none() {
            assert!(Instant::now() < deadline, "the relay never answered");
            std::thread::sleep(Duration::from_millis(50));
        }
        relay
    }
}

impl Drop for RelayProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn origin(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn now() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// A folder for one test's store, removed at the end.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("cairndb-e2e-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// One raw HTTP request; the response's text, or `None` if the relay is not there.
fn http(port: u16, request: &str) -> Option<String> {
    http_bytes(port, request.as_bytes())
}

/// As [`http`], with a request of any bytes.
fn http_bytes(port: u16, request: &[u8]) -> Option<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream.write_all(request).ok()?;
    let mut response = Vec::new();
    let mut buffer = [0; 4096];
    // Up to the end of the headers and the body that `Content-Length` gives, or the close.
    loop {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(n) => response.extend_from_slice(&buffer[..n]),
        }
        let text = String::from_utf8_lossy(&response);
        if let Some(end) = text.find("\r\n\r\n") {
            let length = text[..end]
                .lines()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length: ")
                        .map(str::to_owned)
                })
                .and_then(|l| l.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let head = text[..end].to_ascii_uppercase();
            if response.len() >= end + 4 + length || head.starts_with("HEAD") {
                break;
            }
        }
    }
    Some(String::from_utf8_lossy(&response).into_owned())
}

/// A test platform that gives a new database the device id the device's keys derive.
struct WithDeviceId {
    inner: TestPlatform,
    id: Mutex<Option<DeviceId>>,
}

impl Platform for WithDeviceId {
    fn now(&self) -> i64 {
        self.inner.now()
    }

    fn fill_random(&self, bytes: &mut [u8]) -> cairndb_core::Result<()> {
        if bytes.len() == 16
            && let Some(id) = self.id.lock().unwrap().take()
        {
            bytes.copy_from_slice(&id);
            return Ok(());
        }
        self.inner.fill_random(bytes)
    }

    fn load_write_number(&self, device: &DeviceId) -> cairndb_core::Result<Option<u64>> {
        self.inner.load_write_number(device)
    }

    fn store_write_number(&self, device: &DeviceId, number: u64) -> cairndb_core::Result<()> {
        self.inner.store_write_number(device, number)
    }

    fn compare_and_set_write_number(
        &self,
        device: &DeviceId,
        expected: u64,
        number: u64,
    ) -> cairndb_core::Result<bool> {
        self.inner
            .compare_and_set_write_number(device, expected, number)
    }

    fn remove_file(&self, path: &Path) -> cairndb_core::Result<()> {
        self.inner.remove_file(path)
    }

    fn file_exists(&self, path: &Path) -> cairndb_core::Result<bool> {
        self.inner.file_exists(path)
    }
}

fn open(seed: u64, id: Option<DeviceId>) -> Database {
    let schema = Schema::from_json(&serde_json::json!({
        "version": 1,
        "collections": { "items": {
            "primaryKey": "id",
            "fields": { "id": { "type": "string" }, "n": { "type": "number" } }
        } }
    }))
    .unwrap();
    let platform = WithDeviceId {
        inner: TestPlatform::new(1_000, seed),
        id: Mutex::new(id),
    };
    Database::open(Location::Memory, "test", &[schema], Box::new(platform)).unwrap()
}

/// A device: its database, its sync machine, and its WebSocket to the relay, if open.
struct Device {
    db: Database,
    machine: Connection,
    socket: Option<WebSocket<MaybeTlsStream<TcpStream>>>,
    wants_socket: bool,
    handed_to: u64,
}

impl Device {
    fn handle(&mut self, port: u16, event: Event<'_>) {
        let actions = self.machine.handle(event, now(), &OsRandom).unwrap();
        self.carry(port, actions);
    }

    fn carry(&mut self, port: u16, actions: Vec<Action>) {
        let mut queue = std::collections::VecDeque::from(actions);
        while let Some(action) = queue.pop_front() {
            match action {
                Action::Connect => self.wants_socket = true,
                Action::Close => {
                    self.socket = None;
                    self.wants_socket = false;
                }
                Action::Send(bytes) => {
                    if let Some(socket) = &mut self.socket
                        && send(socket, bytes).is_err()
                    {
                        self.socket = None;
                        queue.extend(
                            self.machine
                                .handle(Event::Closed, now(), &OsRandom)
                                .unwrap(),
                        );
                    }
                }
                Action::Apply {
                    sync_id,
                    transactions,
                } => {
                    let entries: Vec<CoreEntry> = transactions
                        .into_iter()
                        .map(CoreEntry::from_bytes)
                        .collect();
                    let report = self.db.apply(&entries).unwrap();
                    assert_eq!(report.refused, []);
                    let event = Event::Applied {
                        sync_id,
                        version_vector: self.db.version_vector().unwrap(),
                        refused: Vec::new(),
                    };
                    queue.extend(self.machine.handle(event, now(), &OsRandom).unwrap());
                }
                _ => {}
            }
        }
        let _ = port;
    }

    /// One turn: open the socket the machine asked for, take in what arrived, fire timers.
    fn turn(&mut self, port: u16) {
        if self.wants_socket && self.socket.is_none() {
            self.wants_socket = false;
            match connect(port) {
                Some(socket) => {
                    self.socket = Some(socket);
                    self.handle(port, Event::Connected);
                }
                None => self.handle(port, Event::Closed),
            }
        }
        while let Some(socket) = &mut self.socket {
            match socket.read() {
                Ok(Message::Binary(bytes)) => self.handle(port, Event::Received(&bytes)),
                Ok(_) => {}
                Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => {
                    let _ = socket.flush();
                    break;
                }
                Err(_) => {
                    self.socket = None;
                    self.handle(port, Event::Closed);
                }
            }
        }
        if self.machine.wakes_at().is_some_and(|t| t <= now()) {
            self.handle(port, Event::Timer);
        }
    }

    /// Hands the machine the device's own transactions not handed yet.
    fn hand_own(&mut self, port: u16) {
        let own = self.db.device_id();
        let vector: BTreeMap<DeviceId, u64> = self
            .db
            .version_vector()
            .unwrap()
            .into_keys()
            .map(|id| (id, if id == own { self.handed_to } else { u64::MAX }))
            .chain([(own, self.handed_to)])
            .collect();
        let latest = self.db.version_vector().unwrap().get(&own).copied();
        let mut after = None;
        loop {
            let page = self.db.entries_page(&vector, after, 1 << 20).unwrap();
            if !page.entries.is_empty() {
                let transactions = page
                    .entries
                    .into_iter()
                    .map(CoreEntry::into_bytes)
                    .collect();
                self.handle(
                    port,
                    Event::Transactions {
                        sync_id: SYNC_ID,
                        transactions,
                    },
                );
            }
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        if let Some(latest) = latest {
            self.handed_to = latest;
        }
    }

    fn write(&mut self, port: u16, key: &str, n: i64) {
        self.db
            .write(|tx| {
                let record = BTreeMap::from([
                    ("id".to_owned(), Value::from(key)),
                    ("n".to_owned(), Value::Integer(n)),
                ]);
                tx.insert("items", &record)?;
                Ok(())
            })
            .unwrap();
        self.hand_own(port);
    }

    fn up_to_date(&self) -> bool {
        let status = self.machine.status(&SYNC_ID).unwrap();
        self.socket.is_some()
            && status.state == State::UpToDate
            && status.pending_up == 0
            && status.pending_down == 0
    }

    fn records(&self) -> Vec<cairndb_core::Record> {
        (1..=21)
            .map(|i| format!("a{i}"))
            .chain(["b1".to_owned()])
            .filter_map(|key| self.db.get("items", &key).unwrap())
            .collect()
    }
}

fn connect(port: u16) -> Option<WebSocket<MaybeTlsStream<TcpStream>>> {
    let (socket, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}/v1/sync")).ok()?;
    if let MaybeTlsStream::Plain(stream) = socket.get_ref() {
        stream.set_nonblocking(true).unwrap();
    }
    Some(socket)
}

fn send(
    socket: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    bytes: Vec<u8>,
) -> tungstenite::Result<()> {
    match socket.send(Message::Binary(bytes.into())) {
        Err(tungstenite::Error::Io(e)) if e.kind() == ErrorKind::WouldBlock => Ok(()),
        other => other,
    }
}

/// Device A creates the database and adds B; B joins with an empty database.
fn devices(port: u16) -> [Device; 2] {
    let identity = PrivateKeys::from_seeds(&Seeds::generate(&OsRandom).unwrap());
    let a_seeds = Seeds::generate(&OsRandom).unwrap();
    let a_device_keys = PrivateKeys::from_seeds(&a_seeds);
    let b_seeds = Seeds::generate(&OsRandom).unwrap();
    let b_keys = PrivateKeys::from_seeds(&b_seeds);
    let epoch_key = Key::from_bytes([1; 32]);
    let a_db = open(1, None);
    let a_sync = DatabaseSync::create(
        NewDatabase {
            sync_id: SYNC_ID,
            identity: &identity,
            device: PrivateKeys::from_seeds(&a_seeds),
            device_ids: vec![a_db.device_id()],
            epoch_key: Key::from_bytes([1; 32]),
            admission: None,
        },
        &OsRandom,
    )
    .unwrap();
    let create = *a_sync.device_list().state().heads().first().unwrap();
    let body = Body {
        sync_id: SYNC_ID,
        number: 2,
        parents: vec![create],
        signer: a_device_keys.public_keys().fingerprint(),
        kind: Kind::AddDevice {
            device_keys: KeyBytes::of(b_keys.public_keys()),
        },
    };
    let add_b = Entry::sign(body, &a_device_keys, &OsRandom)
        .unwrap()
        .encode();
    let grant_b = make_grant(
        &SYNC_ID,
        1,
        &epoch_key,
        b_keys.public_keys(),
        &a_device_keys,
        &OsRandom,
    )
    .unwrap();
    let options = SyncOptions::default();
    let mut a_machine = Connection::new(&origin(port), options).unwrap();
    a_machine.add(a_sync);
    let mut b_machine = Connection::new(&origin(port), options).unwrap();
    b_machine.add(DatabaseSync::join(Joining {
        sync_id: SYNC_ID,
        identity: identity.public_keys().fingerprint(),
        device: PrivateKeys::from_seeds(&b_seeds),
        target: BTreeMap::new(),
        added_by: None,
        added_before: None,
    }));
    let b_fingerprint = b_keys.public_keys().fingerprint();
    let mut devices = [a_db, open(2, Some(device_id(&SYNC_ID, &b_fingerprint)))]
        .into_iter()
        .zip([a_machine, b_machine])
        .map(|(db, machine)| Device {
            db,
            machine,
            socket: None,
            wants_socket: false,
            handed_to: 0,
        })
        .collect::<Vec<_>>();
    devices[0].handle(
        port,
        Event::AppendEntries {
            sync_id: SYNC_ID,
            entries: vec![add_b],
            grants: vec![grant_b],
        },
    );
    for device in &mut devices {
        let core = Event::CoreState {
            sync_id: SYNC_ID,
            schema: 1,
            quarantined: 0,
            schema_mismatch: 0,
            refused: Vec::new(),
        };
        device.handle(port, core);
        device.handle(port, Event::Start);
    }
    devices.try_into().ok().unwrap()
}

/// Turns of both devices until `done`, for at most `seconds`.
fn run_until(
    devices: &mut [Device; 2],
    port: u16,
    seconds: u64,
    done: impl Fn(&[Device; 2]) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut turns: u64 = 0;
    while !done(devices) {
        turns += 1;
        if Instant::now() >= deadline {
            for device in devices.iter() {
                eprintln!(
                    "socket {}, {} records, {:?}, {:?}",
                    device.socket.is_some(),
                    device.records().len(),
                    device.machine.state(),
                    device.machine.status(&SYNC_ID)
                );
            }
            panic!("the devices did not get there in time");
        }
        for device in devices.iter_mut() {
            device.turn(port);
            // Now and then the app asks for an exchange, as after a push it missed.
            if device.socket.is_some() && turns.is_multiple_of(200) {
                device.handle(port, Event::SyncNow);
                device.handle(port, Event::Flush { sync_id: SYNC_ID });
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn in_sync(devices: &[Device; 2], records: usize) -> bool {
    devices.iter().all(Device::up_to_date)
        && devices[0].records().len() == records
        && devices[0].records() == devices[1].records()
}

#[test]
fn two_devices_sync_through_the_relay_across_a_restart() {
    let folder = Folder::new("sync");
    let store = folder.0.join("relay.sqlite3");
    let port = free_port();
    let relay = RelayProcess::start(port, &store);
    let mut devices = devices(port);
    devices[0].write(port, "a1", 1);
    run_until(&mut devices, port, 60, |d| in_sync(d, 1));
    devices[1].write(port, "b1", 2);
    run_until(&mut devices, port, 60, |d| in_sync(d, 2));

    // A writes, and the relay stops while the batches are on their way.
    for i in 0..20 {
        devices[0].write(port, &format!("a{}", i + 2), i);
    }
    for device in &mut devices {
        device.handle(port, Event::Flush { sync_id: SYNC_ID });
        device.turn(port);
    }
    drop(relay);
    let _relay = RelayProcess::start(port, &store);
    run_until(&mut devices, port, 120, |d| in_sync(d, 22));
}

#[test]
fn hostile_http_input_is_refused() {
    let folder = Folder::new("hostile");
    let port = free_port();
    let _relay = RelayProcess::start(port, &folder.0.join("relay.sqlite3"));
    let path = format!("/v1/blobs/{}/{}", "09".repeat(16), "ab".repeat(32));
    let status = |request: String| {
        let response = http(port, &request).expect("an answer");
        response.split(' ').nth(1).unwrap_or_default().to_owned()
    };
    // No token, a token that is not one, a path that is not hexadecimal, a version not served.
    assert_eq!(
        status(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n")),
        "401"
    );
    let bad = "Bearer AAAA";
    assert_eq!(
        status(format!(
            "GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: {bad}\r\n\r\n"
        )),
        "401"
    );
    let token = format!("Bearer {}", "A".repeat(43));
    assert_eq!(
        status(format!(
            "GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: {token}\r\n\r\n"
        )),
        "401",
        "a token no session has"
    );
    assert_eq!(
        status(format!(
            "GET /v1/blobs/XX/YY HTTP/1.1\r\nHost: x\r\nAuthorization: {token}\r\n\r\n"
        )),
        "400"
    );
    assert_eq!(
        status("GET /v2/sync HTTP/1.1\r\nHost: x\r\n\r\n".to_owned()),
        "404"
    );
    // A range of two spans, and an upload whose Content-Range does not fit its size.
    assert_eq!(
        status(format!(
            "GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: {token}\r\nRange: bytes=0-1,4-5\r\n\r\n"
        )),
        "400"
    );
    assert_eq!(
        status(format!(
            "PUT {path} HTTP/1.1\r\nHost: x\r\nAuthorization: {token}\r\nContent-Range: bytes 5-1/10\r\nContent-Length: 0\r\n\r\n"
        )),
        "400"
    );
    // A WebSocket text message is malformed: an error, then close code 1002.
    let mut socket = connect(port).unwrap();
    if let MaybeTlsStream::Plain(stream) = socket.get_ref() {
        stream.set_nonblocking(false).unwrap();
    }
    let _challenge = socket.read().unwrap();
    socket.send(Message::Text("hello".into())).unwrap();
    let error = socket.read().unwrap();
    assert!(matches!(error, Message::Binary(_)));
    match socket.read() {
        Ok(Message::Close(Some(frame))) => assert_eq!(u16::from(frame.code), 1002),
        other => panic!("a close, not {other:?}"),
    }
    // A client that never finishes its headers is dropped after 10 seconds.
    let mut slow = TcpStream::connect(("127.0.0.1", port)).unwrap();
    slow.write_all(b"GET /v1/health HTTP/1.1\r\n").unwrap();
    slow.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let started = Instant::now();
    let mut buffer = [0; 64];
    let read = slow.read(&mut buffer);
    let dropped = matches!(read, Ok(0))
        || read
            .as_ref()
            .is_err_and(|e| e.kind() != ErrorKind::WouldBlock && e.kind() != ErrorKind::TimedOut);
    let waited = started.elapsed();
    assert!(dropped, "the relay closed the connection: {read:?}");
    assert!(
        waited < Duration::from_secs(19),
        "dropped before the client's timeout"
    );
}

/// Sends one request on a blocking WebSocket and returns the reply's body.
fn request(
    socket: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    id: u32,
    body: cairndb_sync::protocol::Body,
) -> cairndb_sync::protocol::Body {
    use cairndb_sync::protocol::Message as Wire;
    socket
        .send(Message::Binary(Wire::new(id, body).encode().into()))
        .unwrap();
    loop {
        if let Message::Binary(bytes) = socket.read().unwrap() {
            let reply = Wire::decode(&bytes).unwrap();
            if reply.request_id == id {
                return reply.body;
            }
        }
    }
}

#[test]
fn a_blob_goes_up_in_parts_and_comes_back_by_ranges() {
    use base64::Engine;
    use sha2::{Digest, Sha256};

    let folder = Folder::new("blobs");
    let port = free_port();
    let _relay = RelayProcess::start(port, &folder.0.join("relay.sqlite3"));
    let (mut socket, token) = logged_in(port);
    let bearer = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token);
    let blob: Vec<u8> = (0..100u8).collect();
    let address: [u8; 32] = Sha256::digest(&blob).into();
    let hex = |bytes: &[u8]| {
        bytes.iter().fold(String::new(), |mut text, b| {
            use std::fmt::Write as _;
            let _ = write!(text, "{b:02x}");
            text
        })
    };
    let path = format!("/v1/blobs/{}/{}", hex(&SYNC_ID), hex(&address));
    let auth = format!("Host: x\r\nAuthorization: Bearer {bearer}\r\n");
    let put = |range: &str, bytes: &[u8]| {
        let mut request = format!(
            "PUT {path}?snapshot=1 HTTP/1.1\r\n{auth}Content-Range: {range}\r\nContent-Length: {}\r\n\r\n",
            bytes.len()
        )
        .into_bytes();
        request.extend_from_slice(bytes);
        http_bytes(port, &request).unwrap()
    };
    let status = |response: &str| response.split(' ').nth(1).unwrap_or_default().to_owned();
    let get =
        |extra: &str| http(port, &format!("GET {path} HTTP/1.1\r\n{auth}{extra}\r\n")).unwrap();

    assert_eq!(
        status(&http(port, &format!("HEAD {path} HTTP/1.1\r\n{auth}\r\n")).unwrap()),
        "404"
    );
    assert_eq!(status(&put("bytes 0-39/100", &blob[..40])), "202");
    let head = http(port, &format!("HEAD {path} HTTP/1.1\r\n{auth}\r\n")).unwrap();
    assert!(
        head.to_ascii_lowercase()
            .contains("content-range: bytes 0-39/100"),
        "{head}"
    );
    assert!(
        head.to_ascii_lowercase().contains("content-length: 100"),
        "{head}"
    );
    assert_eq!(status(&get("")), "404", "not all there yet");
    // A part that does not start where the stored bytes end is refused.
    assert_eq!(status(&put("bytes 50-99/100", &blob[50..])), "400");
    assert_eq!(status(&put("bytes 40-99/100", &blob[40..])), "200");
    let whole = get("");
    assert_eq!(status(&whole), "200");
    assert!(whole.ends_with(&String::from_utf8_lossy(&blob).into_owned()));
    let span = get("Range: bytes=10-19\r\n");
    assert_eq!(status(&span), "206");
    assert!(
        span.to_ascii_lowercase()
            .contains("content-range: bytes 10-19/100"),
        "{span}"
    );
    let open = get("Range: bytes=90-\r\n");
    assert!(
        open.to_ascii_lowercase()
            .contains("content-range: bytes 90-99/100"),
        "{open}"
    );
    let past = get("Range: bytes=95-500\r\n");
    assert!(
        past.to_ascii_lowercase()
            .contains("content-range: bytes 95-99/100"),
        "{past}"
    );
    assert_eq!(status(&get("Range: bytes=100-\r\n")), "416");
    // A body longer than its Content-Range says is refused, and stores nothing new.
    let other: Vec<u8> = vec![7; 20];
    let other_address: [u8; 32] = Sha256::digest(&other).into();
    let other_path = format!("/v1/blobs/{}/{}", hex(&SYNC_ID), hex(&other_address));
    let mut long = format!(
        "PUT {other_path} HTTP/1.1\r\n{auth}Content-Range: bytes 0-9/20\r\nContent-Length: 20\r\n\r\n"
    )
    .into_bytes();
    long.extend_from_slice(&other);
    assert_eq!(status(&http_bytes(port, &long).unwrap()), "400");
    // A WebSocket message over 6 MiB: `tooLarge`, then close code 1009.
    let huge = vec![0; (6 << 20) + 1];
    let _ = socket.send(Message::Binary(huge.into()));
    let mut closed = None;
    while closed.is_none() {
        match socket.read() {
            Ok(Message::Close(frame)) => closed = Some(frame.map(|f| u16::from(f.code))),
            Ok(_) => {}
            Err(_) => break,
        }
    }
    assert_eq!(closed, Some(Some(1009)));
}

/// A WebSocket on which A created the database and logged in, and A's session token.
fn logged_in(port: u16) -> (WebSocket<MaybeTlsStream<TcpStream>>, [u8; 32]) {
    use cairndb_sync::protocol::{Body as Wire, login};

    let identity = PrivateKeys::from_seeds(&Seeds::generate(&OsRandom).unwrap());
    let a_seeds = Seeds::generate(&OsRandom).unwrap();
    let a_keys = PrivateKeys::from_seeds(&a_seeds);
    let sync = DatabaseSync::create(
        NewDatabase {
            sync_id: SYNC_ID,
            identity: &identity,
            device: PrivateKeys::from_seeds(&a_seeds),
            device_ids: vec![[1; 16]],
            epoch_key: Key::from_bytes([1; 32]),
            admission: None,
        },
        &OsRandom,
    )
    .unwrap();
    let list = sync.device_list();
    let create = list
        .entry(list.state().heads().first().unwrap())
        .unwrap()
        .encode();
    let mut socket = connect(port).unwrap();
    if let MaybeTlsStream::Plain(stream) = socket.get_ref() {
        stream.set_nonblocking(false).unwrap();
    }
    let Message::Binary(first) = socket.read().unwrap() else {
        panic!("a challenge")
    };
    let Wire::Challenge { nonce, .. } = cairndb_sync::protocol::Message::decode(&first)
        .unwrap()
        .body
    else {
        panic!("a challenge")
    };
    let created = Wire::CreateDatabase {
        sync_id: SYNC_ID,
        entry: create,
        grants: Vec::new(),
        admission: None,
    };
    assert_eq!(request(&mut socket, 1, created), Wire::Ok);
    let body = login(&a_keys, &origin(port), &nonce, SYNC_ID, &OsRandom).unwrap();
    let Wire::LoginResult { token, .. } = request(&mut socket, 2, body) else {
        panic!("a login")
    };
    (socket, token)
}
