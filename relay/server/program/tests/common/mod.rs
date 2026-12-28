//! What the program's end-to-end tests share: the `cairndb-relay` binary started on localhost
//! with its store in a folder of its own, raw HTTP requests, and WebSocket connections to it, one
//! of them logged in to a new database.

#![allow(dead_code, reason = "each test file uses part of it")]

pub mod attachments;
pub mod batches;
pub mod storage;

use std::fs::File;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cairndb_crypto::{Key, OsRandom, PrivateKeys, Seeds};
use cairndb_sync::protocol::{DatabaseSync, NewDatabase};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

pub const SYNC_ID: [u8; 16] = [9; 16];

/// The command that starts the relay: this crate's program, or the script that
/// `CAIRNDB_TEST_RELAY` names, run by Node, which takes its place with the same variables (the
/// relay on Cloudflare: `relay/server/cloudflare/test/host.js`).
pub fn relay_command() -> Command {
    std::env::var_os("CAIRNDB_TEST_RELAY").map_or_else(
        || Command::new(env!("CARGO_BIN_EXE_cairndb-relay")),
        |script| {
            let mut node = Command::new("node");
            node.arg(script);
            node
        },
    )
}

/// The relay program, killed when dropped.
pub struct RelayProcess {
    child: Child,
}

impl RelayProcess {
    pub fn start(port: u16, store: &Path) -> Self {
        Self::start_with(port, store, &[])
    }

    /// As [`RelayProcess::start`], with more environment variables.
    pub fn start_with(port: u16, store: &Path, variables: &[(&str, &str)]) -> Self {
        Self::start_writing(port, store, variables, Stdio::inherit())
    }

    /// As [`RelayProcess::start_with`], with its log added to the file `log`.
    pub fn start_logging(port: u16, store: &Path, variables: &[(&str, &str)], log: &Path) -> Self {
        let log = File::options().create(true).append(true).open(log).unwrap();
        Self::start_writing(port, store, variables, log.into())
    }

    fn start_writing(port: u16, store: &Path, variables: &[(&str, &str)], log: Stdio) -> Self {
        let child = relay_command()
            .env("CAIRNDB_RELAY_ORIGIN", origin(port))
            .env("CAIRNDB_RELAY_ADMISSION", "open")
            .env("CAIRNDB_RELAY_LISTEN", format!("127.0.0.1:{port}"))
            .env("CAIRNDB_RELAY_STORE", store)
            .envs(variables.iter().copied())
            .stderr(log)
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

    /// The process's id.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Waits up to `timeout` for the process to end by itself; its exit status, if it did.
    pub fn wait_for_exit(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }
}

impl Drop for RelayProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn origin(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// A port nothing listens on, which no other test takes while this process runs: a port only found
/// free may be given to another test too before the relay listens on it. Each port has a file
/// whose lock says that it is taken; the system gives the lock back when the process ends. The
/// ports lie below those that systems choose from by themselves.
pub fn free_port() -> u16 {
    static TAKEN: Mutex<Vec<File>> = Mutex::new(Vec::new());
    let folder = std::env::temp_dir().join("cairndb-relay-test-ports");
    std::fs::create_dir_all(&folder).unwrap();
    // Not all from the same port on, so that few are tried in vain.
    let first = 10_000 + u16::try_from(std::process::id() % 20_000).unwrap();
    for port in (first..32_000).chain(10_000..first) {
        let file = File::create(folder.join(port.to_string())).unwrap();
        if file.try_lock().is_ok() && TcpListener::bind(("127.0.0.1", port)).is_ok() {
            TAKEN.lock().unwrap().push(file);
            return port;
        }
    }
    panic!("no free port")
}

pub fn now() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// A folder for one test's store, removed at the end.
pub struct Folder(pub PathBuf);

impl Folder {
    pub fn new(name: &str) -> Self {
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
pub fn http(port: u16, request: &str) -> Option<String> {
    http_bytes(port, request.as_bytes())
}

/// As [`http`], with a request of any bytes.
pub fn http_bytes(port: u16, request: &[u8]) -> Option<String> {
    http_pieces(port, &[request], Duration::ZERO)
}

/// As [`http_bytes`], with the request written in `pieces`, `pause` apart, as a slower network
/// brings it. The answer is read only once every piece is written; `None` also when a piece
/// could not be.
pub fn http_pieces(port: u16, pieces: &[&[u8]], pause: Duration) -> Option<String> {
    let response = http_raw(port, pieces, pause)?;
    Some(String::from_utf8_lossy(&response).into_owned())
}

/// As [`http_pieces`], the response as its bytes.
pub fn http_raw(port: u16, pieces: &[&[u8]], pause: Duration) -> Option<Vec<u8>> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    for (n, piece) in pieces.iter().enumerate() {
        if n > 0 {
            std::thread::sleep(pause);
        }
        stream.write_all(piece).ok()?;
    }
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
    Some(response)
}

pub fn connect(port: u16) -> Option<WebSocket<MaybeTlsStream<TcpStream>>> {
    let (socket, _) = tungstenite::connect(format!("ws://127.0.0.1:{port}/v1/sync")).ok()?;
    if let MaybeTlsStream::Plain(stream) = socket.get_ref() {
        stream.set_nonblocking(true).unwrap();
    }
    Some(socket)
}

/// Sends one request on a blocking WebSocket and returns the reply's body.
pub fn request(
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
            // As a device does: a relay may ask whether what it sent was read.
            if reply.body == cairndb_sync::protocol::Body::Ping {
                let pong = Wire::new(reply.request_id, cairndb_sync::protocol::Body::Pong);
                socket.send(Message::Binary(pong.encode().into())).unwrap();
            }
        }
    }
}

/// A `createDatabase` for `sync_id` from a new identity, with no admission value.
pub fn create_body(sync_id: [u8; 16]) -> cairndb_sync::protocol::Body {
    new_database(sync_id).0
}

/// As [`create_body`], with the keys of the device the `create` names.
pub fn new_database(sync_id: [u8; 16]) -> (cairndb_sync::protocol::Body, PrivateKeys) {
    let identity = PrivateKeys::from_seeds(&Seeds::generate(&OsRandom).unwrap());
    let seeds = Seeds::generate(&OsRandom).unwrap();
    let sync = DatabaseSync::create(
        NewDatabase {
            sync_id,
            identity: &identity,
            device: PrivateKeys::from_seeds(&seeds),
            device_ids: vec![[1; 16]],
            epoch_key: Key::from_bytes([1; 32]),
            admission: None,
        },
        &OsRandom,
    )
    .unwrap();
    let list = sync.device_list();
    let entry = list
        .entry(list.state().heads().first().unwrap())
        .unwrap()
        .encode();
    let created = cairndb_sync::protocol::Body::CreateDatabase {
        sync_id,
        entry,
        grants: Vec::new(),
        admission: None,
    };
    (created, PrivateKeys::from_seeds(&seeds))
}

/// A WebSocket on which A created the database and logged in, and A's session token.
pub fn logged_in(port: u16) -> (WebSocket<MaybeTlsStream<TcpStream>>, [u8; 32]) {
    let (socket, token, _) = logged_in_as_a(port);
    (socket, token)
}

/// A new WebSocket on which the device of `keys` logged in again, with a session of its own, and
/// that session's token.
pub fn log_in_again(
    port: u16,
    keys: &PrivateKeys,
) -> (WebSocket<MaybeTlsStream<TcpStream>>, [u8; 32]) {
    log_in_on(connect(port).unwrap(), port, keys)
}

/// As [`log_in_again`], on a WebSocket just opened.
pub fn log_in_on(
    mut socket: WebSocket<MaybeTlsStream<TcpStream>>,
    port: u16,
    keys: &PrivateKeys,
) -> (WebSocket<MaybeTlsStream<TcpStream>>, [u8; 32]) {
    use cairndb_sync::protocol::{Body as Wire, login};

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
    let body = login(keys, &origin(port), &nonce, &[SYNC_ID], &OsRandom).unwrap();
    let Wire::LoginResult { token, .. } = request(&mut socket, 1, body) else {
        panic!("a login")
    };
    (socket, token)
}

/// As [`logged_in`], with A's keys.
pub fn logged_in_as_a(port: u16) -> (WebSocket<MaybeTlsStream<TcpStream>>, [u8; 32], PrivateKeys) {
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
    let body = login(&a_keys, &origin(port), &nonce, &[SYNC_ID], &OsRandom).unwrap();
    let Wire::LoginResult { token, .. } = request(&mut socket, 2, body) else {
        panic!("a login")
    };
    (socket, token, a_keys)
}
