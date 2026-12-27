//! What the tests of attachments in an object storage share: a relay with one device and the
//! blob requests it makes.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine;
use cairndb_crypto::{Key, PrivateKeys};
use cairndb_relay::admission_token;
use cairndb_sync::protocol::{Body, ErrorCode, Message as Wire};
use sha2::{Digest, Sha256};

use super::{Folder, RelayProcess, SYNC_ID, connect, free_port, http, http_raw, now, request};

pub const ONE: &[u8] = b"the first attachment of the test, 0123456789";
pub const TWO: &[u8] = b"another attachment, uploaded some time after";

const ACCOUNT_KEY: &str = "7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c";
const ADMISSION_KEY: &str = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";

/// A relay with token admission, so that the tests can delete the account, and one device.
pub struct World {
    pub port: u16,
    pub folder: Folder,
    pub endpoint: Option<String>,
    /// More variables of the relay.
    pub variables: Vec<(&'static str, String)>,
    pub relay: Option<RelayProcess>,
    device: PrivateKeys,
    /// Open while its token is used.
    session: Option<Box<dyn std::any::Any>>,
    pub token: String,
}

impl World {
    /// `endpoint` is of the object storage; without one, the relay has none.
    pub fn new(name: &str, endpoint: Option<String>) -> Self {
        Self::with(name, endpoint, &[])
    }

    /// As [`World::new`], with more `variables` of the relay.
    pub fn with(name: &str, endpoint: Option<String>, variables: &[(&'static str, &str)]) -> Self {
        let folder = Folder::new(name);
        let port = free_port();
        let variables: Vec<_> = variables
            .iter()
            .map(|(k, v)| (*k, (*v).to_owned()))
            .collect();
        let relay = start(port, &folder.0, endpoint.as_deref(), &variables);
        let mut world = Self {
            port,
            folder,
            endpoint,
            variables,
            relay: Some(relay),
            device: create(port),
            session: None,
            token: String::new(),
        };
        world.log_in();
        world
    }

    pub fn log_in(&mut self) {
        let (socket, token) = super::log_in_again(self.port, &self.device);
        self.session = Some(Box::new(socket));
        self.token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token);
    }

    /// Logs in once more, for the requests from now on, and returns the session before, whose
    /// token holds while it is kept.
    pub fn keep_session(&mut self) -> Box<dyn std::any::Any> {
        let before = self.session.take().unwrap();
        self.log_in();
        before
    }

    /// Kills the relay, as a crash does.
    pub fn kill(&mut self) {
        self.relay = None;
    }

    pub fn start_again(&mut self) {
        self.kill();
        self.start_without_login();
        self.log_in();
    }

    /// Starts the relay, killed before, when no device is left that could log in.
    pub fn start_without_login(&mut self) {
        let endpoint = self.endpoint.as_deref();
        let relay = start(self.port, &self.folder.0, endpoint, &self.variables);
        self.relay = Some(relay);
    }

    /// What the relay wrote to its log.
    pub fn log(&self) -> String {
        std::fs::read_to_string(self.folder.0.join("log")).unwrap()
    }

    /// What the relay says when started without the storage's settings, which it must refuse; it
    /// is killed before.
    pub fn refusal_without_storage(&self) -> String {
        let mut relay = Command::new(env!("CARGO_BIN_EXE_cairndb-relay"))
            .env("CAIRNDB_RELAY_ORIGIN", super::origin(self.port))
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

    pub fn request(&self, method: &str, blob: &[u8], headers: &str, body: &[u8]) -> Vec<u8> {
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
    pub fn ask(&self, method: &str, blob: &[u8], headers: &str, body: &[u8]) -> (u16, Vec<u8>) {
        let request = self.request(method, blob, headers, body);
        let answer = http_raw(self.port, &[&request], Duration::ZERO).unwrap();
        let status = std::str::from_utf8(&answer[9..12]).unwrap();
        (status.parse().unwrap(), answer)
    }

    pub fn put(&self, blob: &[u8]) {
        assert_eq!(self.ask("PUT", blob, "", blob).0, 200);
    }

    /// Asserts that the relay gives all of `blob`, and a range of it.
    pub fn check(&self, blob: &[u8]) {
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
    pub fn refusal(&self, blob: &[u8]) -> (u16, ErrorCode) {
        let (status, answer) = self.ask("GET", blob, "", &[]);
        let body = answer.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let Body::Error { code, .. } = Wire::decode(&answer[body..]).unwrap().body else {
            panic!("an error")
        };
        (status, ErrorCode::from_code(code).unwrap())
    }

    pub fn account(&self, method: &str) -> String {
        let request = format!(
            "{method} /v1/accounts/user HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {ACCOUNT_KEY}\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let answer = http(self.port, &request).unwrap();
        answer.split_once("\r\n\r\n").unwrap().1.to_owned()
    }

    pub fn path(&self) -> PathBuf {
        self.folder.0.join("relay.sqlite3")
    }

    /// Whether the store's file, with its log, holds `bytes`.
    pub fn stores(&self, bytes: &[u8]) -> bool {
        ["", "-wal"].iter().any(|end| {
            let path = format!("{}{end}", self.path().display());
            std::fs::read(path)
                .unwrap_or_default()
                .windows(bytes.len())
                .any(|window| window == bytes)
        })
    }
}

/// The settings of the storage at `endpoint`.
fn settings(endpoint: &str) -> [(&'static str, String); 4] {
    [
        ("CAIRNDB_RELAY_S3_ENDPOINT", endpoint.to_owned()),
        ("CAIRNDB_RELAY_S3_BUCKET", "attachments".to_owned()),
        ("CAIRNDB_RELAY_S3_KEY_ID", "test-key".to_owned()),
        ("CAIRNDB_RELAY_S3_SECRET", "test-secret".to_owned()),
    ]
}

const RELAY: [(&str, &str); 3] = [
    ("CAIRNDB_RELAY_ADMISSION", "token"),
    ("CAIRNDB_RELAY_ADMISSION_KEYS", ADMISSION_KEY),
    ("CAIRNDB_RELAY_ACCOUNT_KEYS", ACCOUNT_KEY),
];

fn start(
    port: u16,
    folder: &Path,
    endpoint: Option<&str>,
    more: &[(&'static str, String)],
) -> RelayProcess {
    let storage = endpoint.map(settings);
    let mut all = RELAY.to_vec();
    all.extend(storage.iter().flatten().map(|(k, v)| (*k, v.as_str())));
    all.extend(more.iter().map(|(k, v)| (*k, v.as_str())));
    RelayProcess::start_logging(
        port,
        &folder.join("relay.sqlite3"),
        &all,
        &folder.join("log"),
    )
}

/// Creates the database [`SYNC_ID`] for the account `user`; its device's keys.
fn create(port: u16) -> PrivateKeys {
    let mut socket = connect(port).unwrap();
    if let tungstenite::stream::MaybeTlsStream::Plain(stream) = socket.get_ref() {
        stream.set_nonblocking(false).unwrap();
    }
    let _challenge = socket.read().unwrap();
    let (body, keys) = super::new_database(SYNC_ID);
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

pub fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::new(), |text, b| format!("{text}{b:02x}"))
}

/// The start of the path of every object that holds `blob`.
pub fn path_of(blob: &[u8]) -> String {
    let address = hex(&Sha256::digest(blob));
    format!("/attachments/{}/{address}/", hex(&SYNC_ID))
}
