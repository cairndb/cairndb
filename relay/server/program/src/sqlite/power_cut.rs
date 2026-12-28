//! Tests of what a power cut can take from the store: the newest sessions, and nothing else.

use std::path::{Path, PathBuf};

use cairndb_crypto::{Key, OsRandom, PrivateKeys, Seeds};
use cairndb_relay::{Output, Relay, Settings};
use cairndb_sync::protocol::{Body, DatabaseSync, Message, NewDatabase, login};

use super::*;

const ORIGIN: &str = "https://relay.example.org";
const ONE: SyncId = [1; 16];
const ACCOUNT: &[u8] = b"user";

/// A store in a folder of its own, removed at the end.
struct Folder(PathBuf);

impl Folder {
    fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("cairndb-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    fn store(&self) -> PathBuf {
        self.0.join("relay.sqlite3")
    }

    fn log_length(&self) -> usize {
        std::fs::read(log_of(&self.store())).unwrap().len()
    }

    /// The store as a power cut leaves it when `kept` bytes of its write-ahead log had reached
    /// the disk.
    fn after_power_cut(&self, kept: usize) -> SqliteStore {
        let copy = self.0.join(format!("cut-{kept}.sqlite3"));
        std::fs::copy(self.store(), &copy).unwrap();
        let log = std::fs::read(log_of(&self.store())).unwrap();
        std::fs::write(log_of(&copy), &log[..kept]).unwrap();
        SqliteStore::open(&copy).unwrap()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn log_of(store: &Path) -> PathBuf {
    let mut name = store.as_os_str().to_owned();
    name.push("-wal");
    name.into()
}

fn session(expires: u64) -> SessionRecord {
    SessionRecord {
        signers: BTreeMap::from([(ONE, [6; 32])]),
        identity: false,
        expires,
    }
}

/// Whether SQLite waits for the disk at each commit (`FULL`, 2) or only before it moves the
/// log into the file (`NORMAL`, 1).
fn synchronous(store: &SqliteStore) -> i64 {
    store
        .db
        .query_row("PRAGMA synchronous", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn a_power_cut_takes_only_the_newest_sessions_until_the_next_flush() {
    let folder = Folder::new("power-cut");
    let mut store = SqliteStore::open(&folder.store()).unwrap();
    store.begin().unwrap();
    assert_eq!(synchronous(&store), 2);
    store.put_session(&[1; 32], session(100)).unwrap();
    store.commit().unwrap();
    let flushed = folder.log_length();

    store.begin_sessions().unwrap();
    assert_eq!(synchronous(&store), 1);
    store.put_session(&[2; 32], session(100)).unwrap();
    store.commit().unwrap();
    assert_eq!(synchronous(&store), 2, "every other write waits again");
    let sessions = folder.log_length();
    assert!(sessions > flushed);
    // Nothing of the new session reached the disk, or half of it did.
    for kept in [flushed, flushed + (sessions - flushed) / 2] {
        let cut = folder.after_power_cut(kept);
        assert_eq!(cut.session(&[1; 32]).unwrap(), Some(session(100)));
        assert_eq!(cut.session(&[2; 32]).unwrap(), None);
    }

    // The next flush is of the whole log, so it keeps the session too: a log that holds the
    // later write holds the earlier one.
    store.begin().unwrap();
    store.put_mailbox_slot(&[1; 16], 1, b"later", 50).unwrap();
    store.commit().unwrap();
    let cut = folder.after_power_cut(folder.log_length());
    assert_eq!(cut.mailbox_created(&[1; 16]).unwrap(), Some(50));
    assert_eq!(cut.session(&[2; 32]).unwrap(), Some(session(100)));

    store.begin_sessions().unwrap();
    store.rollback();
    assert_eq!(synchronous(&store), 2, "after a rollback too");
}

/// Only a login and a dropped connection go without a flush: what creates, changes or deletes
/// a database, and what ends a session at once, waits for the disk.
#[test]
fn only_a_login_and_a_dropped_connection_are_not_flushed() {
    let folder = Folder::new("flushes");
    let store = SqliteStore::open(&folder.store()).unwrap();
    let mut relay = Relay::new(Settings::new(ORIGIN), store);
    let unflushed = |relay: &Relay<SqliteStore>| relay.store().unflushed;
    let seeds = Seeds::generate(&OsRandom).unwrap();
    let device = PrivateKeys::from_seeds(&seeds);
    let new = NewDatabase {
        sync_id: ONE,
        identity: &PrivateKeys::from_seeds(&Seeds::generate(&OsRandom).unwrap()),
        device: PrivateKeys::from_seeds(&seeds),
        device_ids: vec![[1; 16]],
        epoch_key: Key::from_bytes([1; 32]),
        admission: None,
    };
    let sync = DatabaseSync::create(new, &OsRandom).unwrap();
    let list = sync.device_list();
    let head = *list.state().heads().first().unwrap();
    let create = Body::CreateDatabase {
        sync_id: ONE,
        entry: list.entry(&head).unwrap().encode(),
        grants: Vec::new(),
        admission: Some(ACCOUNT.to_vec()),
    };
    let now = 1_000_000;
    let address = std::net::Ipv4Addr::LOCALHOST.into();
    for connection in 1..=4 {
        relay
            .connect(connection, address, None, now, &OsRandom)
            .unwrap();
    }
    assert_eq!(request(&mut relay, 1, create, now), Body::Ok);
    assert_eq!(unflushed(&relay), 0, "creating a database is flushed");

    let log_in = |relay: &mut Relay<SqliteStore>, connection| {
        let Body::Challenge { nonce, .. } = request(relay, connection, Body::GetChallenge, now)
        else {
            panic!("a challenge");
        };
        let body = login(&device, ORIGIN, &nonce, &[ONE], &OsRandom).unwrap();
        let reply = request(relay, connection, body, now);
        assert!(matches!(reply, Body::LoginResult { .. }), "{reply:?}");
    };
    for connection in 1..=3 {
        let before = unflushed(&relay);
        log_in(&mut relay, connection);
        assert_eq!(unflushed(&relay), before + 1, "a login");
    }
    relay.close(1, now);
    assert_eq!(unflushed(&relay), 4, "a dropped connection");
    relay.close(4, now);
    assert_eq!(unflushed(&relay), 4, "one with no login writes nothing");
    relay.end_sessions(&device.public_keys().fingerprint(), now);
    assert_eq!(unflushed(&relay), 4, "a sign-out is flushed");
    relay.delete_account(ACCOUNT, now).unwrap();
    assert_eq!(unflushed(&relay), 4, "an account's deletion is flushed");
}

/// Sends `body` from `connection` and returns the reply.
fn request(relay: &mut Relay<SqliteStore>, connection: u64, body: Body, now: u64) -> Body {
    let out = relay.receive(connection, &Message::new(1, body).encode(), now, &OsRandom);
    out.into_iter()
        .find_map(|output| match output {
            Output::Send { message, .. } => Message::decode(&message)
                .ok()
                .filter(|message| message.request_id == 1),
            Output::Close { .. } => None,
        })
        .expect("a reply")
        .body
}
