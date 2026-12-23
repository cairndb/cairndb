//! Encryption at rest on native targets (`spec/encryption.md` section 5): creating, opening and
//! refusing encrypted databases, the key file's repair, a torn page 1 and a dropped WAL frame,
//! the copies that turn encryption on and off and change the file key, a workload on an
//! encrypted database, and key material that never comes from the app's platform.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use cairndb::encryption::{
    Answer, Encryption, FileChange, Key, KeyStore, NewFile, PassphraseCost, Unlock, challenges,
    change_file_key, create_key_file, decrypt_database_file, encrypt_database_file,
    key_file_challenges, key_file_for_open, key_file_has_key_slot, unlock_key_file,
};
use cairndb::{
    Database, DeviceId, ErrorKind, Location, LogLevel, Logger, OpenOptions, Platform, Query,
    Schema, SystemPlatform, Value,
};
use serde_json::json;

/// A folder in the system's temporary folder, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "cairndb-encryption-{}-{tag}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// The names of the files in the folder, sorted.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn schema() -> Schema {
    Schema::from_json(&json!({"version": 1, "collections": {"notes": {
        "primaryKey": "id",
        "fields": {"id": {"type": "string"}, "title": {"type": "string"}, "n": {"type": "integer"}},
        "indexes": [["n"]]
    }}}))
    .unwrap()
}

fn note(id: &str, title: &str, n: i64) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("id".to_owned(), Value::from(id)),
        ("title".to_owned(), Value::from(title)),
        ("n".to_owned(), Value::Integer(n)),
    ])
}

fn key(byte: u8) -> Key {
    Key::from_bytes([byte; 32])
}

fn app_key(byte: u8) -> Encryption {
    Encryption::new(Unlock::app_key("main", key(byte)))
}

/// The log entries at warn and above, as `event: message`.
type Log = Arc<Mutex<Vec<String>>>;

fn platform(dir: &TempDir, log: &Log) -> SystemPlatform {
    let log = Arc::clone(log);
    SystemPlatform::new(dir.file("device"))
        .unwrap()
        .with_logger(Logger::new(LogLevel::Warn, move |entry| {
            log.lock()
                .unwrap()
                .push(format!("{}: {}", entry.event, entry.message));
        }))
}

fn open(
    dir: &TempDir,
    name: &str,
    encryption: Option<Encryption>,
    log: &Log,
) -> cairndb::Result<Database> {
    let mut options = OpenOptions::default();
    if let Some(encryption) = encryption {
        options = options.with_file_layer(Box::new(encryption));
    }
    Database::open_with(
        Location::File(&dir.file(name)),
        "notes",
        &[schema()],
        Box::new(platform(dir, log)),
        options,
    )
}

fn new_log() -> Log {
    Arc::new(Mutex::new(Vec::new()))
}

/// The events logged at warn and above, but `copied`: the tests copy open databases' files, as
/// a stop would leave them, and the copies open as copies.
fn events(log: &Log) -> Vec<String> {
    log.lock()
        .unwrap()
        .iter()
        .map(|line| line.split(':').next().unwrap().to_owned())
        .filter(|event| event != "copied")
        .collect()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn title(db: &Database, id: &str) -> Option<String> {
    db.get("notes", id)
        .unwrap()
        .map(|record| match &record.values["title"] {
            Value::String(text) => text.clone(),
            other => panic!("{other:?}"),
        })
}

/// Copies the database file, its WAL and its key file at `from` to `to`, while the database is
/// open: the state of its last commit, as a stop would leave it.
fn snapshot(dir: &TempDir, from: &str, to: &str) {
    for suffix in ["", "-wal", "-key"] {
        let source = dir.file(&format!("{from}{suffix}"));
        if source.exists() {
            std::fs::copy(&source, dir.file(&format!("{to}{suffix}"))).unwrap();
        }
    }
}

const MARKER: &str = "a title no disk byte may show";

#[test]
fn an_encrypted_database_is_created_reopened_and_shows_no_plaintext() {
    let dir = TempDir::new("create");
    let log = new_log();
    let mut db = open(&dir, "a.db", Some(app_key(1)), &log).unwrap();
    for i in 0..200 {
        db.insert(
            "notes",
            &note(&format!("n{i}"), &format!("{MARKER} {i}"), i),
        )
        .unwrap();
    }
    // While open: the database file, its WAL, the key file and the lock file; no shared memory
    // nor journal.
    assert_eq!(
        dir.names(),
        ["a.db", "a.db-key", "a.db-lock", "a.db-wal", "device"]
    );
    for name in ["a.db", "a.db-wal", "a.db-key"] {
        let bytes = std::fs::read(dir.file(name)).unwrap();
        assert!(!contains(&bytes, MARKER.as_bytes()), "{name}");
        assert!(!contains(&bytes, b"SQLite format 3"), "{name}");
        assert!(!contains(&bytes, b"cairn_meta"), "{name}");
    }
    db.close().unwrap();
    let bytes = std::fs::read(dir.file("a.db")).unwrap();
    assert_eq!(bytes.len() % 4096, 0);
    assert!(!contains(&bytes, MARKER.as_bytes()));

    let db = open(&dir, "a.db", Some(app_key(1)), &log).unwrap();
    assert_eq!(title(&db, "n7").unwrap(), format!("{MARKER} 7"));
    db.check_derived_tables().unwrap();
    db.close().unwrap();
    assert!(log.lock().unwrap().is_empty(), "{:?}", log.lock().unwrap());
}

#[test]
fn a_wrong_key_a_lost_key_file_and_the_wrong_options_are_refused() {
    let dir = TempDir::new("refuse");
    let log = new_log();
    let mut db = open(&dir, "a.db", Some(app_key(1)), &log).unwrap();
    db.insert("notes", &note("x", "y", 1)).unwrap();
    db.close().unwrap();
    let before = std::fs::read(dir.file("a.db")).unwrap();

    let wrong = open(&dir, "a.db", Some(app_key(2)), &log).unwrap_err();
    assert_eq!(wrong.kind(), ErrorKind::WrongKey, "{wrong}");
    // Another identifier has no slot.
    let other = Encryption::new(Unlock::app_key("other", key(1)));
    assert_eq!(
        open(&dir, "a.db", Some(other), &log).unwrap_err().kind(),
        ErrorKind::WrongKey
    );
    // Without the encryption options, the file is not SQLite.
    let plain = open(&dir, "a.db", None, &log).unwrap_err();
    assert_eq!(plain.kind(), ErrorKind::InvalidValue, "{plain}");
    assert!(plain.to_string().contains("encrypted"), "{plain}");
    // The open in progress holds the file: a second open is refused.
    let db = open(&dir, "a.db", Some(app_key(1)), &log).unwrap();
    let twice = open(&dir, "a.db", Some(app_key(1)), &log).unwrap_err();
    assert_eq!(twice.kind(), ErrorKind::DatabaseLocked, "{twice}");
    db.close().unwrap();

    // Without its key file, the database is refused and left as it is (decision 207).
    std::fs::rename(dir.file("a.db-key"), dir.file("kept-key")).unwrap();
    let lost = open(&dir, "a.db", Some(app_key(1)), &log).unwrap_err();
    assert_eq!(lost.kind(), ErrorKind::InvalidValue, "{lost}");
    assert!(!dir.file("a.db-key").exists());
    // An unreadable key file is refused too.
    std::fs::write(dir.file("a.db-key"), vec![0u8; 8192]).unwrap();
    let unreadable = open(&dir, "a.db", Some(app_key(1)), &log).unwrap_err();
    assert_eq!(unreadable.kind(), ErrorKind::Storage, "{unreadable}");
    std::fs::rename(dir.file("kept-key"), dir.file("a.db-key")).unwrap();
    let after = open(&dir, "a.db", Some(app_key(1)), &log).unwrap();
    assert_eq!(title(&after, "x").unwrap(), "y");
    after.close().unwrap();
    assert_eq!(before.len(), std::fs::read(dir.file("a.db")).unwrap().len());

    // A plain database given encryption options has no key file: refused, untouched.
    let mut plain = open(&dir, "plain.db", None, &log).unwrap();
    plain.insert("notes", &note("p", "q", 1)).unwrap();
    plain.close().unwrap();
    let refused = open(&dir, "plain.db", Some(app_key(1)), &log).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidValue, "{refused}");
    assert!(!dir.file("plain.db-key").exists());
}

#[test]
fn a_passphrase_opens_its_database_and_a_cost_outside_the_limits_is_refused() {
    let dir = TempDir::new("passphrase");
    let log = new_log();
    let passphrase = || Encryption::new(Unlock::passphrase("correct horse battery staple"));
    let mut db = open(&dir, "a.db", Some(passphrase()), &log).unwrap();
    db.insert("notes", &note("x", "y", 1)).unwrap();
    db.close().unwrap();
    let db = open(&dir, "a.db", Some(passphrase()), &log).unwrap();
    db.close().unwrap();
    let wrong = Encryption::new(Unlock::passphrase("wrong horse"));
    assert_eq!(
        open(&dir, "a.db", Some(wrong), &log).unwrap_err().kind(),
        ErrorKind::WrongKey
    );

    // A second way, tried after the first: the app key opens it when the passphrase is wrong.
    let both = || Encryption::new(Unlock::passphrase("p")).or(Unlock::app_key("k", key(9)));
    open(&dir, "b.db", Some(both()), &log)
        .unwrap()
        .close()
        .unwrap();
    let key_only = Encryption::new(Unlock::passphrase("not it")).or(Unlock::app_key("k", key(9)));
    open(&dir, "b.db", Some(key_only), &log)
        .unwrap()
        .close()
        .unwrap();
    let passphrase_only = Encryption::new(Unlock::passphrase("p"));
    open(&dir, "b.db", Some(passphrase_only), &log)
        .unwrap()
        .close()
        .unwrap();

    for cost in [
        PassphraseCost {
            memory_kib: 1024,
            ..PassphraseCost::MINIMUM
        },
        PassphraseCost {
            passes: 65,
            ..PassphraseCost::MINIMUM
        },
        PassphraseCost {
            lanes: 0,
            ..PassphraseCost::MINIMUM
        },
    ] {
        let encryption = passphrase().with_passphrase_cost(cost);
        let e = open(&dir, "c.db", Some(encryption), &log).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidValue, "{e}");
        assert!(e.to_string().contains("passphraseCost"), "{e}");
        assert!(!dir.file("c.db-key").exists());
    }
}

/// A key store in memory.
#[derive(Default)]
struct MemoryStore(Mutex<BTreeMap<Vec<u8>, [u8; 32]>>);

impl KeyStore for MemoryStore {
    fn get(&self, identifier: &[u8]) -> cairndb::Result<Option<Key>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .get(identifier)
            .map(|b| Key::from_bytes(*b)))
    }

    fn put(&self, identifier: &[u8], key: &Key) -> cairndb::Result<()> {
        self.0
            .lock()
            .unwrap()
            .insert(identifier.to_vec(), *key.as_bytes());
        Ok(())
    }

    fn remove(&self, identifier: &[u8]) -> cairndb::Result<()> {
        self.0.lock().unwrap().remove(identifier);
        Ok(())
    }
}

#[test]
fn a_key_store_keeps_the_wrapping_key_and_an_empty_one_is_key_unavailable() {
    let dir = TempDir::new("key-store");
    let log = new_log();
    let store = Arc::new(MemoryStore::default());
    let with = |store: &Arc<MemoryStore>| {
        Encryption::new(Unlock::key_store(
            "device key",
            Arc::clone(store) as Arc<dyn KeyStore>,
        ))
    };
    let mut db = open(&dir, "a.db", Some(with(&store)), &log).unwrap();
    db.insert("notes", &note("x", "y", 1)).unwrap();
    db.close().unwrap();
    assert_eq!(store.0.lock().unwrap().len(), 1);
    open(&dir, "a.db", Some(with(&store)), &log)
        .unwrap()
        .close()
        .unwrap();
    let empty = Arc::new(MemoryStore::default());
    let e = open(&dir, "a.db", Some(with(&empty)), &log).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::KeyUnavailable, "{e}");
}

/// A key the platform keeps and never hands out: its answer to a challenge, here the challenge
/// with every byte turned by `secret`.
fn answer(secret: u8, challenge: [u8; 32]) -> Answer {
    Answer::new(challenge, Key::from_bytes(challenge.map(|b| b ^ secret)))
}

/// Opens `name` with a challenge way whose key is `secret`, answering the challenges first.
fn open_with_challenge(
    dir: &TempDir,
    name: &str,
    secret: u8,
    log: &Log,
) -> cairndb::Result<Database> {
    let asked = challenges(&dir.file(name), &platform(dir, log), b"passkey")?;
    let answers = asked
        .challenges
        .iter()
        .map(|c| answer(secret, *c))
        .collect();
    let mut encryption = Encryption::new(Unlock::challenge("passkey", answers));
    if let Some(new_file) = asked.new_file {
        encryption = encryption.with_new_file(new_file);
    }
    open(dir, name, Some(encryption), log)
}

#[test]
fn a_challenge_answered_before_the_open_creates_and_opens_its_database() {
    let dir = TempDir::new("challenge");
    let log = new_log();
    let mut db = open_with_challenge(&dir, "a.db", 7, &log).unwrap();
    db.insert("notes", &note("x", MARKER, 1)).unwrap();
    db.close().unwrap();
    let db = open_with_challenge(&dir, "a.db", 7, &log).unwrap();
    assert_eq!(title(&db, "x").as_deref(), Some(MARKER));
    db.close().unwrap();
    // Another key's answers do not open it.
    let e = open_with_challenge(&dir, "a.db", 8, &log).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::WrongKey, "{e}");
    // A new database whose challenge was not answered is refused before anything is written.
    let e = open(
        &dir,
        "b.db",
        Some(Encryption::new(Unlock::challenge("passkey", Vec::new()))),
        &log,
    )
    .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidValue, "{e}");
    // Nor does an answer to another new file's challenge make one.
    let other = NewFile::from_parts([1; 16], [2; 8]);
    let e = open(
        &dir,
        "b.db",
        Some(
            Encryption::new(Unlock::challenge(
                "passkey",
                vec![answer(7, other.challenge())],
            ))
            .with_new_file(NewFile::from_parts([1; 16], [3; 8])),
        ),
        &log,
    )
    .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidValue, "{e}");
    assert!(!dir.file("b.db").exists());
}

#[test]
fn the_challenges_asked_are_those_of_the_key_file_an_interrupted_change_leaves() {
    // A change of the file key to another challenge key, stopped after the old files moved
    // aside: the challenges are read once the change is finished, as the open will find it.
    let dir = TempDir::new("challenge-swap");
    let log = new_log();
    open_with_challenge(&dir, "a.db", 7, &log)
        .unwrap()
        .close()
        .unwrap();
    let mut copy = open_with_challenge(&dir, "copy.db", 8, &log).unwrap();
    copy.insert("notes", &note("x", "after", 1)).unwrap();
    copy.close().unwrap();
    let _ = std::fs::remove_file(dir.file("copy.db-lock"));
    std::fs::rename(dir.file("copy.db"), dir.file("a.db.next")).unwrap();
    std::fs::rename(dir.file("copy.db-key"), dir.file("a.db.next-key")).unwrap();
    std::fs::write(dir.file("a.db.swap"), [3]).unwrap();
    std::fs::rename(dir.file("a.db"), dir.file("a.db.old")).unwrap();
    std::fs::rename(dir.file("a.db-key"), dir.file("a.db.old-key")).unwrap();

    let db = open_with_challenge(&dir, "a.db", 8, &log).unwrap();
    assert_eq!(title(&db, "x").as_deref(), Some("after"));
    db.close().unwrap();
}

#[test]
fn a_damaged_or_older_copy_of_the_key_file_is_repaired_once_the_database_is_locked() {
    let dir = TempDir::new("repair");
    let log = new_log();
    open(&dir, "a.db", Some(app_key(1)), &log)
        .unwrap()
        .close()
        .unwrap();
    let path = dir.file("a.db-key");
    let mut bytes = std::fs::read(&path).unwrap();
    assert_eq!(bytes.len(), 8192);
    bytes[4096 + 100] ^= 1;
    std::fs::write(&path, &bytes).unwrap();

    open(&dir, "a.db", Some(app_key(1)), &log)
        .unwrap()
        .close()
        .unwrap();
    assert_eq!(events(&log), ["keyFileRepaired"]);
    let repaired = std::fs::read(&path).unwrap();
    assert_eq!(repaired[..4096], repaired[4096..]);
    open(&dir, "a.db", Some(app_key(1)), &log)
        .unwrap()
        .close()
        .unwrap();
    assert_eq!(events(&log), ["keyFileRepaired"]);
}

#[test]
fn page_one_torn_while_the_wal_holds_it_opens_from_the_wal() {
    let dir = TempDir::new("torn");
    let log = new_log();
    let mut db = open(&dir, "a.db", Some(app_key(1)), &log).unwrap();
    db.insert("notes", &note("x", "kept", 1)).unwrap();
    snapshot(&dir, "a.db", "b.db");
    db.close().unwrap();

    // Page 1 of the file does not open, and the WAL's valid part holds page 1.
    let mut bytes = std::fs::read(dir.file("b.db")).unwrap();
    bytes[50] ^= 1;
    std::fs::write(dir.file("b.db"), &bytes).unwrap();
    let db = open(&dir, "b.db", Some(app_key(1)), &log).unwrap();
    assert_eq!(title(&db, "x").unwrap(), "kept");
    db.check_derived_tables().unwrap();
    db.close().unwrap();
    assert_eq!(events(&log), ["pageOneHealed"]);
    open(&dir, "b.db", Some(app_key(1)), &log)
        .unwrap()
        .close()
        .unwrap();
    assert_eq!(events(&log), ["pageOneHealed"]);

    // Without a WAL that holds it, the open fails with a storage error, and nothing is deleted.
    let mut bytes = std::fs::read(dir.file("a.db")).unwrap();
    assert!(bytes.len() > 4096);
    bytes[50] ^= 1;
    std::fs::write(dir.file("a.db"), &bytes).unwrap();
    let e = open(&dir, "a.db", Some(app_key(1)), &log).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Storage, "{e}");
    assert_eq!(std::fs::read(dir.file("a.db")).unwrap(), bytes);
}

#[test]
fn a_changed_wal_frame_before_later_ones_is_dropped_and_logged() {
    let dir = TempDir::new("frame");
    let log = new_log();
    open(&dir, "a.db", Some(app_key(1)), &log)
        .unwrap()
        .close()
        .unwrap();
    let mut db = open(&dir, "a.db", Some(app_key(1)), &log).unwrap();
    db.insert("notes", &note("a", "first", 1)).unwrap();
    let frames_before = (std::fs::metadata(dir.file("a.db-wal")).unwrap().len() - 32) / (24 + 4096);
    db.insert("notes", &note("b", "second", 2)).unwrap();
    db.insert("notes", &note("c", "third", 3)).unwrap();
    snapshot(&dir, "a.db", "b.db");
    db.close().unwrap();

    let mut wal = std::fs::read(dir.file("b.db-wal")).unwrap();
    let at = usize::try_from(32 + frames_before * (24 + 4096) + 30).unwrap();
    wal[at] ^= 1;
    std::fs::write(dir.file("b.db-wal"), &wal).unwrap();
    let db = open(&dir, "b.db", Some(app_key(1)), &log).unwrap();
    assert_eq!(title(&db, "a").unwrap(), "first");
    assert_eq!(title(&db, "b"), None);
    assert_eq!(title(&db, "c"), None);
    db.close().unwrap();
    assert_eq!(events(&log), ["walFrameDropped"]);
}

#[test]
fn a_creation_that_did_not_finish_is_made_again() {
    let dir = TempDir::new("creation");
    let log = new_log();
    // A creation that stopped once its key file was there: the next open uses it.
    let system = platform(&dir, &log);
    create_key_file(&dir.file("a.db"), "a", &system, &app_key(1), 4096).unwrap();
    let file_id = || {
        let bytes = std::fs::read(dir.file("a.db-key")).unwrap();
        cairndb_crypto::KeyFile::read(&bytes).unwrap().file_id()
    };
    let left = file_id();
    open(&dir, "a.db", Some(app_key(1)), &log)
        .unwrap()
        .close()
        .unwrap();
    assert_eq!(file_id(), left);
    assert_eq!(events(&log), Vec::<String>::new());
    let mut db = open(&dir, "a.db", Some(app_key(1)), &log).unwrap();
    db.insert("notes", &note("m", "moved", 1)).unwrap();
    db.close().unwrap();
    // The database moves away from its key file: an open with another key keeps that key file
    // aside, under a new name, and makes a new one.
    let old_key = std::fs::read(dir.file("a.db-key")).unwrap();
    std::fs::rename(dir.file("a.db"), dir.file("moved.db")).unwrap();
    let mut db = open(&dir, "a.db", Some(app_key(2)), &log).unwrap();
    db.insert("notes", &note("x", "y", 1)).unwrap();
    db.close().unwrap();
    assert_eq!(events(&log), ["keyFileReplaced"]);
    assert_eq!(
        std::fs::read(dir.file("a.db-key.replaced-1")).unwrap(),
        old_key
    );
    log.lock().unwrap().clear();
    // Put back beside the moved database, it opens it.
    std::fs::rename(dir.file("a.db-key.replaced-1"), dir.file("moved.db-key")).unwrap();
    let db = open(&dir, "moved.db", Some(app_key(1)), &log).unwrap();
    assert_eq!(title(&db, "m").unwrap(), "moved");
    db.close().unwrap();
    // A key file that cannot be read fails the open, and stays as it is.
    std::fs::write(dir.file("d.db-key"), b"not a key file").unwrap();
    assert!(open(&dir, "d.db", Some(app_key(1)), &log).is_err());
    assert_eq!(
        std::fs::read(dir.file("d.db-key")).unwrap(),
        b"not a key file"
    );
    assert!(!dir.file("d.db-key.replaced-1").exists());
    assert_eq!(events(&log), Vec::<String>::new());

    // A first page that never opened, with no WAL frame, beside a key file never changed.
    create_key_file(&dir.file("b.db"), "b", &system, &app_key(1), 4096).unwrap();
    let as_created = std::fs::read(dir.file("b.db-key")).unwrap();
    std::fs::write(dir.file("b.db"), vec![7u8; 4096]).unwrap();
    let db = open(&dir, "b.db", Some(app_key(1)), &log).unwrap();
    db.close().unwrap();
    assert_eq!(events(&log), ["creationDiscarded"]);

    // Once its database was made, that same page is a damaged database, and so are two pages
    // beside a key file never changed: a storage error, nothing deleted.
    std::fs::write(dir.file("b.db"), vec![7u8; 4096]).unwrap();
    let e = open(&dir, "b.db", Some(app_key(1)), &log).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Storage, "{e}");
    assert_eq!(std::fs::read(dir.file("b.db")).unwrap().len(), 4096);
    std::fs::write(dir.file("b.db"), vec![7u8; 8192]).unwrap();
    std::fs::write(dir.file("b.db-key"), as_created).unwrap();
    let e = open(&dir, "b.db", Some(app_key(1)), &log).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Storage, "{e}");
    assert_eq!(std::fs::read(dir.file("b.db")).unwrap().len(), 8192);
}

#[test]
fn encryption_is_turned_on_the_key_changed_and_encryption_turned_off_by_copies() {
    let dir = TempDir::new("copies");
    let log = new_log();
    let path = dir.file("a.db");
    let platform = platform(&dir, &log);
    let mut db = open(&dir, "a.db", None, &log).unwrap();
    for i in 0..300 {
        db.insert(
            "notes",
            &note(&format!("n{i}"), &format!("{MARKER} {i}"), i),
        )
        .unwrap();
    }
    db.close().unwrap();

    encrypt_database_file(&path, "a", &platform, &app_key(1)).unwrap();
    assert_eq!(dir.names(), ["a.db", "a.db-key", "a.db-lock", "device"]);
    assert!(!contains(&std::fs::read(&path).unwrap(), MARKER.as_bytes()));
    let db = open(&dir, "a.db", Some(app_key(1)), &log).unwrap();
    assert_eq!(title(&db, "n299").unwrap(), format!("{MARKER} 299"));
    // Open: a copy is refused.
    let e = encrypt_database_file(&path, "a", &platform, &app_key(3)).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::DatabaseLocked, "{e}");
    db.close().unwrap();
    assert_eq!(dir.names(), ["a.db", "a.db-key", "a.db-lock", "device"]);

    // A wrong key changes nothing.
    let e = change_file_key(&path, &platform, &app_key(9), &app_key(2)).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::WrongKey, "{e}");
    let old_key_file = std::fs::read(dir.file("a.db-key")).unwrap();
    change_file_key(&path, &platform, &app_key(1), &app_key(2)).unwrap();
    assert_ne!(std::fs::read(dir.file("a.db-key")).unwrap(), old_key_file);
    assert_eq!(
        open(&dir, "a.db", Some(app_key(1)), &log)
            .unwrap_err()
            .kind(),
        ErrorKind::WrongKey
    );
    let db = open(&dir, "a.db", Some(app_key(2)), &log).unwrap();
    assert_eq!(title(&db, "n0").unwrap(), format!("{MARKER} 0"));
    db.check_derived_tables().unwrap();
    db.close().unwrap();

    decrypt_database_file(&path, &platform, &app_key(2)).unwrap();
    assert_eq!(dir.names(), ["a.db", "a.db-lock", "device"]);
    let mut db = open(&dir, "a.db", None, &log).unwrap();
    assert_eq!(title(&db, "n150").unwrap(), format!("{MARKER} 150"));
    db.insert("notes", &note("new", "after", 1)).unwrap();
    db.check_derived_tables().unwrap();
    db.close().unwrap();
    assert!(log.lock().unwrap().is_empty(), "{:?}", log.lock().unwrap());

    // Not a database: refused, nothing made but the lock file.
    std::fs::write(dir.file("other"), b"not a database at all").unwrap();
    let e = encrypt_database_file(&dir.file("other"), "a", &platform, &app_key(1)).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidValue, "{e}");
    assert_eq!(
        dir.names(),
        ["a.db", "a.db-lock", "device", "other", "other-lock"]
    );
}

#[test]
fn a_change_of_files_stopped_after_its_marker_is_finished_at_the_next_open() {
    let dir = TempDir::new("swap");
    let log = new_log();
    // The plain database, and an encrypted one standing for its copy.
    let mut plain = open(&dir, "a.db", None, &log).unwrap();
    plain.insert("notes", &note("x", "plain", 1)).unwrap();
    plain.close().unwrap();
    let mut copy = open(&dir, "copy.db", Some(app_key(1)), &log).unwrap();
    copy.insert("notes", &note("x", "encrypted", 1)).unwrap();
    copy.close().unwrap();
    std::fs::remove_file(dir.file("copy.db-lock")).unwrap();
    std::fs::rename(dir.file("copy.db"), dir.file("a.db.next")).unwrap();
    std::fs::rename(dir.file("copy.db-key"), dir.file("a.db.next-key")).unwrap();
    // Stopped after the marker and the first rename.
    std::fs::write(dir.file("a.db.swap"), [1]).unwrap();
    std::fs::rename(dir.file("a.db"), dir.file("a.db.old")).unwrap();

    let db = open(&dir, "a.db", Some(app_key(1)), &log).unwrap();
    assert_eq!(title(&db, "x").unwrap(), "encrypted");
    db.close().unwrap();
    assert_eq!(dir.names(), ["a.db", "a.db-key", "a.db-lock", "device"]);

    // Files a copy left before its marker are removed, the database kept.
    std::fs::write(dir.file("a.db.next"), b"partial").unwrap();
    std::fs::write(dir.file("a.db.next-key"), b"partial").unwrap();
    let db = open(&dir, "a.db", Some(app_key(1)), &log).unwrap();
    assert_eq!(title(&db, "x").unwrap(), "encrypted");
    db.close().unwrap();
    assert_eq!(dir.names(), ["a.db", "a.db-key", "a.db-lock", "device"]);

    // Without a marker, `.old` files are not CairnDB's: an app's own backup stays.
    std::fs::write(dir.file("a.db.old"), b"the app's backup").unwrap();
    open(&dir, "a.db", Some(app_key(1)), &log)
        .unwrap()
        .close()
        .unwrap();
    assert_eq!(
        std::fs::read(dir.file("a.db.old")).unwrap(),
        b"the app's backup"
    );
    let mut plain = open(&dir, "b.db", None, &log).unwrap();
    plain.insert("notes", &note("x", "y", 1)).unwrap();
    plain.close().unwrap();
    std::fs::write(dir.file("b.db.old"), b"the app's backup").unwrap();
    open(&dir, "b.db", None, &log).unwrap().close().unwrap();
    assert!(dir.file("b.db.old").exists());
    // A plain database has its lock file too (ADR 0013).
    assert!(dir.file("b.db-lock").exists());
    // A change would rename over it: refused, nothing changed.
    let platform = platform(&dir, &log);
    let e = encrypt_database_file(&dir.file("b.db"), "a", &platform, &app_key(1)).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidValue, "{e}");
    assert_eq!(
        std::fs::read(dir.file("b.db.old")).unwrap(),
        b"the app's backup"
    );
    assert!(!dir.file("b.db-key").exists());
}

#[test]
fn a_swap_whose_copy_is_gone_fails_and_changes_nothing() {
    let dir = TempDir::new("swap-gone");
    let log = new_log();
    let platform = platform(&dir, &log);
    let path = dir.file("a.db");
    let mut plain = open(&dir, "a.db", None, &log).unwrap();
    plain.insert("notes", &note("x", "plain", 1)).unwrap();
    plain.close().unwrap();
    let e = FileChange::EncryptionOn.swap(&path, &platform).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Storage, "{e}");
    assert!(!dir.file("a.db.swap").exists());
    let db = open(&dir, "a.db", None, &log).unwrap();
    assert_eq!(title(&db, "x").unwrap(), "plain");
    db.close().unwrap();
}

#[test]
fn deleting_an_encrypted_database_removes_its_key_file_and_keeps_its_lock_file() {
    let dir = TempDir::new("delete");
    let log = new_log();
    let mut db = open(&dir, "a.db", Some(app_key(1)), &log).unwrap();
    db.insert("notes", &note("x", "y", 1)).unwrap();
    db.delete_database().unwrap();
    // The lock file stays: a new one at its name would let two connections each hold a lock.
    assert_eq!(dir.names(), ["a.db-lock", "device"]);
}

#[test]
fn a_closed_encrypted_database_is_deleted_by_its_location_without_its_key() {
    let dir = TempDir::new("delete-closed");
    let log = new_log();
    let mut db = open(&dir, "a.db", Some(app_key(1)), &log).unwrap();
    db.insert("notes", &note("x", "y", 1)).unwrap();
    // While it is open, deleting it by location is refused and changes nothing.
    let e = Database::delete_database_file(&dir.file("a.db"), &platform(&dir, &log)).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::DatabaseLocked, "{e}");
    db.close().unwrap();
    // What an interrupted change of the files can leave beside it goes too.
    for leftover in [
        "a.db.next",
        "a.db.next-key",
        "a.db.old",
        "a.db.old-key",
        "a.db.swap",
    ] {
        std::fs::write(dir.file(leftover), b"left").unwrap();
    }
    Database::delete_database_file(&dir.file("a.db"), &platform(&dir, &log)).unwrap();
    // The device folder keeps the record: its device id is inside the sealed file.
    assert_eq!(dir.names(), ["a.db-lock", "device"]);
    // Without a swap marker, `.old` files are not the database's: an app's own backup stays.
    std::fs::write(dir.file("a.db.old"), b"backup").unwrap();
    std::fs::write(dir.file("a.db.old-key"), b"backup").unwrap();
    Database::delete_database_file(&dir.file("a.db"), &platform(&dir, &log)).unwrap();
    assert_eq!(
        dir.names(),
        ["a.db-lock", "a.db.old", "a.db.old-key", "device"]
    );
    std::fs::remove_file(dir.file("a.db.old")).unwrap();
    std::fs::remove_file(dir.file("a.db.old-key")).unwrap();
    // A file that is not SQLite, with no key file, is still another app's.
    std::fs::write(dir.file("b.db"), [7u8; 4096]).unwrap();
    let e = Database::delete_database_file(&dir.file("b.db"), &platform(&dir, &log)).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidValue, "{e}");
    assert!(dir.file("b.db").exists());
}

#[test]
fn a_key_file_is_unlocked_ahead_of_the_open_one_way_at_a_time() {
    let dir = TempDir::new("ahead");
    let log = new_log();
    let path = dir.file("a.db");
    // No database yet: nothing to read, and the open makes one.
    let at = key_file_for_open(&path, &platform(&dir, &log)).unwrap();
    assert_eq!((at.database, at.key_file), (false, None));
    let made = open_with_challenge(&dir, "a.db", 7, &log).unwrap();
    made.close().unwrap();
    let at = key_file_for_open(&path, &platform(&dir, &log)).unwrap();
    assert!(at.database);
    let key_file = at.key_file.unwrap();
    let asked = key_file_challenges(&key_file, b"passkey").unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(key_file_challenges(&key_file, b"other").unwrap().len(), 0);
    // A wrong answer is wrong, the right one gives a way to open with, and that way opens it.
    let wrong = Encryption::new(Unlock::challenge("passkey", vec![answer(8, asked[0])]));
    let e = unlock_key_file(&key_file, &wrong).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::WrongKey, "{e}");
    let right = Encryption::new(Unlock::challenge("passkey", vec![answer(7, asked[0])]));
    let unlocked = unlock_key_file(&key_file, &right).unwrap();
    let db = open(&dir, "a.db", Some(Encryption::new(unlocked.unlock())), &log).unwrap();
    db.close().unwrap();
    // A database with no key file is refused as the open refuses it.
    let e = unlock_key_file(&[], &right).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidValue, "{e}");
}

#[test]
fn a_key_file_made_ahead_of_the_database_opens_it_and_is_not_made_twice() {
    let dir = TempDir::new("made-ahead");
    let log = new_log();
    let path = dir.file("a.db");
    let made = create_key_file(&path, "a", &platform(&dir, &log), &app_key(1), 4096).unwrap();
    // The key file is there before the database, and has a place for the key it was made with.
    let key_file = std::fs::read(dir.file("a.db-key")).unwrap();
    assert!(key_file_has_key_slot(&key_file, b"main").unwrap());
    assert!(!key_file_has_key_slot(&key_file, b"other").unwrap());
    let mut db = open(&dir, "a.db", Some(Encryption::new(made.unlock())), &log).unwrap();
    db.insert("notes", &note("x", "y", 1)).unwrap();
    db.close().unwrap();
    // The way it was made with opens the database; a second key file is refused.
    open(&dir, "a.db", Some(app_key(1)), &log)
        .unwrap()
        .close()
        .unwrap();
    let e = create_key_file(&path, "a", &platform(&dir, &log), &app_key(2), 4096).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidValue, "{e}");
    // A file key unlocked ahead never makes a key file in place of one gone meanwhile.
    let other = dir.file("b.db");
    let made = create_key_file(&other, "a", &platform(&dir, &log), &app_key(1), 4096).unwrap();
    std::fs::remove_file(dir.file("b.db-key")).unwrap();
    let only = Encryption::new(made.unlock()).only_existing_key_file();
    let e = open(&dir, "b.db", Some(only), &log).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Storage, "{e}");
    assert!(!dir.file("b.db-key").exists());
}

#[test]
fn a_key_file_made_ahead_is_kept_when_the_ways_open_it_and_a_lone_wal_is_refused() {
    let dir = TempDir::new("made-ahead-kept");
    let log = new_log();
    let path = dir.file("a.db");
    let first = create_key_file(&path, "a", &platform(&dir, &log), &app_key(1), 4096).unwrap();
    let bytes = std::fs::read(dir.file("a.db-key")).unwrap();
    // Another tab that takes the files with ways that open it keeps it: the first tab's file key
    // still opens the database.
    create_key_file(&path, "a", &platform(&dir, &log), &app_key(1), 4096).unwrap();
    assert_eq!(std::fs::read(dir.file("a.db-key")).unwrap(), bytes);
    let only = Encryption::new(first.unlock()).only_existing_key_file();
    open(&dir, "a.db", Some(only), &log)
        .unwrap()
        .close()
        .unwrap();
    // An empty main file beside a WAL that holds writes is no CairnDB database: it is refused
    // and left as it is, ahead of the open and by the open, with the right key or a wrong one.
    let other = dir.file("b.db");
    create_key_file(&other, "a", &platform(&dir, &log), &app_key(1), 4096).unwrap();
    let key_file = std::fs::read(dir.file("b.db-key")).unwrap();
    std::fs::write(dir.file("b.db"), b"").unwrap();
    std::fs::write(dir.file("b.db-wal"), [1u8; 64]).unwrap();
    let e = key_file_for_open(&other, &platform(&dir, &log)).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidValue, "{e}");
    let e = create_key_file(&other, "a", &platform(&dir, &log), &app_key(2), 4096).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidValue, "{e}");
    for byte in [1, 2] {
        let e = open(&dir, "b.db", Some(app_key(byte)), &log).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidValue, "{e}");
    }
    assert_eq!(std::fs::read(dir.file("b.db")).unwrap(), b"");
    assert_eq!(std::fs::read(dir.file("b.db-wal")).unwrap(), [1u8; 64]);
    assert_eq!(std::fs::read(dir.file("b.db-key")).unwrap(), key_file);
}

#[test]
fn a_key_file_made_ahead_that_does_not_unlock_is_kept_aside_and_a_damaged_one_is_left() {
    let dir = TempDir::new("made-ahead-replaced");
    let log = new_log();
    let path = dir.file("a.db");
    create_key_file(&path, "a", &platform(&dir, &log), &app_key(1), 4096).unwrap();
    let first = std::fs::read(dir.file("a.db-key")).unwrap();
    // Another tab whose ways do not open it, with still no database: the key file is kept aside
    // under a new name, never overwritten, and this is logged.
    let names = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&names);
    let naming = SystemPlatform::new(dir.file("device"))
        .unwrap()
        .with_logger(Logger::new(LogLevel::Warn, move |entry| {
            seen.lock().unwrap().push(entry.database.to_owned());
        }));
    create_key_file(&dir.file("n.db"), "n", &naming, &app_key(1), 4096).unwrap();
    create_key_file(&dir.file("n.db"), "n", &naming, &app_key(2), 4096).unwrap();
    // Logged under the database's name, as the open logs it.
    assert_eq!(*names.lock().unwrap(), ["n"]);
    let e = create_key_file(&dir.file("n.db"), "n.db", &naming, &app_key(2), 4096).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidValue, "{e}");
    let made = create_key_file(&path, "a", &platform(&dir, &log), &app_key(2), 4096).unwrap();
    assert_eq!(events(&log), ["keyFileReplaced"]);
    assert!(log.lock().unwrap()[0].contains("a.db-key.replaced-1"));
    assert_eq!(
        std::fs::read(dir.file("a.db-key.replaced-1")).unwrap(),
        first
    );
    assert_ne!(std::fs::read(dir.file("a.db-key")).unwrap(), first);
    log.lock().unwrap().clear();
    // The new key file opens the database it is made for; the old one, put back, opens with the
    // first way.
    let only = Encryption::new(made.unlock()).only_existing_key_file();
    open(&dir, "a.db", Some(only), &log)
        .unwrap()
        .close()
        .unwrap();
    std::fs::rename(dir.file("a.db-key.replaced-1"), dir.file("b.db-key")).unwrap();
    create_key_file(
        &dir.file("b.db"),
        "a",
        &platform(&dir, &log),
        &app_key(1),
        4096,
    )
    .unwrap();
    assert_eq!(std::fs::read(dir.file("b.db-key")).unwrap(), first);
    assert_eq!(events(&log), Vec::<String>::new());
    // A key file that cannot be read fails with its error, and stays as it is, with no copy.
    std::fs::write(dir.file("c.db-key"), b"not a key file").unwrap();
    for byte in [1, 2] {
        let e = create_key_file(
            &dir.file("c.db"),
            "a",
            &platform(&dir, &log),
            &app_key(byte),
            4096,
        )
        .unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Storage, "{e}");
    }
    assert_eq!(
        std::fs::read(dir.file("c.db-key")).unwrap(),
        b"not a key file"
    );
    assert!(!dir.file("c.db-key.replaced-1").exists());
    assert_eq!(events(&log), Vec::<String>::new());
}

/// The workload of the core's tests, in brief, on an encrypted database: inserts, updates,
/// deletes, queries over an index, a reopen, history and an export.
#[test]
fn a_workload_runs_on_an_encrypted_database() {
    let dir = TempDir::new("workload");
    let log = new_log();
    let mut db = open(&dir, "a.db", Some(app_key(1)), &log).unwrap();
    let records: Vec<_> = (0..3000)
        .map(|i| note(&format!("n{i:05}"), &format!("title {i}"), i % 100))
        .collect();
    for result in db.bulk_insert("notes", &records).unwrap() {
        result.unwrap();
    }
    for i in (0..3000).step_by(7) {
        db.update(
            "notes",
            &format!("n{i:05}"),
            &BTreeMap::from([("title".to_owned(), Value::from("changed"))]),
        )
        .unwrap();
    }
    for i in (0..3000).step_by(11) {
        db.delete("notes", &format!("n{i:05}")).unwrap();
    }
    let query = |json| Query::from_json(&json).unwrap();
    let in_forty_two = query(json!({"where": {"n": 42}}));
    let expected = (0..3000).filter(|i| i % 100 == 42 && i % 11 != 0).count() as u64;
    assert_eq!(db.count("notes", &in_forty_two).unwrap(), expected);
    db.close().unwrap();

    let db = open(&dir, "a.db", Some(app_key(1)), &log).unwrap();
    assert_eq!(db.count("notes", &in_forty_two).unwrap(), expected);
    let changed = db
        .count("notes", &query(json!({"where": {"title": "changed"}})))
        .unwrap();
    let expected_changed = (0..3000).filter(|i| i % 7 == 0 && i % 11 != 0).count() as u64;
    assert_eq!(changed, expected_changed);
    let found = db
        .find(
            "notes",
            &query(json!({"where": {"n": {"$gte": 98}}, "sort": [{"n": "desc"}], "limit": 5})),
        )
        .unwrap();
    assert_eq!(found.records.len(), 5);
    assert_ne!(db.history("notes", "n00007").unwrap().len(), 0);
    let mut export = Vec::new();
    db.export(None, &mut export).unwrap();
    assert!(contains(&export, b"title 1"));
    db.check_derived_tables().unwrap();
    db.close().unwrap();
    assert!(log.lock().unwrap().is_empty(), "{:?}", log.lock().unwrap());
}

#[test]
fn two_opens_of_one_new_database_never_lose_its_key_file() {
    // The same key (both may open, one after the other) and different keys (only one may).
    for (round, keys) in [[1u8, 1], [1, 2]].into_iter().cycle().take(20).enumerate() {
        let dir = Arc::new(TempDir::new(&format!("race-{round}")));
        let log = new_log();
        let threads: Vec<_> = keys
            .into_iter()
            .enumerate()
            .map(|(thread, byte)| {
                let dir = Arc::clone(&dir);
                let log = Arc::clone(&log);
                std::thread::spawn(move || {
                    let mut db = open(&dir, "a.db", Some(app_key(byte)), &log)?;
                    db.insert("notes", &note(&format!("t{thread}"), "kept", 1))?;
                    db.close().map(|()| (thread, byte))
                })
            })
            .collect();
        let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        let winners: Vec<(usize, u8)> = results
            .iter()
            .filter_map(|r| r.as_ref().ok().copied())
            .collect();
        assert!(!winners.is_empty(), "{results:?}");
        for result in &results {
            if let Err(e) = result {
                assert!(
                    matches!(e.kind(), ErrorKind::WrongKey | ErrorKind::DatabaseLocked),
                    "{e}"
                );
            }
        }
        // Every open that succeeded wrote data that opens again.
        let db = open(&dir, "a.db", Some(app_key(winners[0].1)), &log).unwrap();
        for (thread, _) in &winners {
            assert_eq!(title(&db, &format!("t{thread}")).unwrap(), "kept");
        }
        db.close().unwrap();
    }
}

/// One transaction larger than SQLite's page cache: SQLite spills pages to the WAL before the
/// commit, writes some again in place, and rewrites frame checksums, all through the layer.
#[test]
fn a_transaction_larger_than_the_page_cache_commits_and_reopens() {
    let dir = TempDir::new("spill");
    let log = new_log();
    let mut db = open(&dir, "a.db", Some(app_key(1)), &log).unwrap();
    let title = "x".repeat(300);
    let records: Vec<_> = (0..9_000)
        .map(|i| note(&format!("n{i:05}"), &title, i % 100))
        .collect();
    for result in db.bulk_insert("notes", &records).unwrap() {
        result.unwrap();
    }
    let wal = std::fs::metadata(dir.file("a.db-wal")).unwrap().len();
    assert!(wal > 4 * 1024 * 1024, "{wal}");
    db.close().unwrap();
    let db = open(&dir, "a.db", Some(app_key(1)), &log).unwrap();
    let all = Query::from_json(&json!({})).unwrap();
    assert_eq!(db.count("notes", &all).unwrap(), 9_000);
    db.check_derived_tables().unwrap();
    db.close().unwrap();
}

/// Sets up a stopped change of `a.db`'s files: `from` is the database before the change (or
/// none), `to` the copy as `a.db.next` with its key file `a.db.next-key` (or none).
fn stopped_change(dir: &TempDir, from: Option<u8>, to: Option<u8>, log: &Log) {
    let mut db = open(dir, "a.db", from.map(app_key), log).unwrap();
    db.insert("notes", &note("x", "before", 1)).unwrap();
    db.close().unwrap();
    let mut copy = open(dir, "copy.db", to.map(app_key), log).unwrap();
    copy.insert("notes", &note("x", "after", 1)).unwrap();
    copy.close().unwrap();
    let _ = std::fs::remove_file(dir.file("copy.db-lock"));
    std::fs::rename(dir.file("copy.db"), dir.file("a.db.next")).unwrap();
    if to.is_some() {
        std::fs::rename(dir.file("copy.db-key"), dir.file("a.db.next-key")).unwrap();
    }
}

#[test]
fn a_new_file_key_stopped_after_the_old_key_file_moved_is_finished() {
    let dir = TempDir::new("swap-3");
    let log = new_log();
    stopped_change(&dir, Some(1), Some(2), &log);
    std::fs::write(dir.file("a.db.swap"), [3]).unwrap();
    std::fs::rename(dir.file("a.db"), dir.file("a.db.old")).unwrap();
    std::fs::rename(dir.file("a.db-key"), dir.file("a.db.old-key")).unwrap();
    let db = open(&dir, "a.db", Some(app_key(2)), &log).unwrap();
    assert_eq!(title(&db, "x").unwrap(), "after");
    db.close().unwrap();
    assert_eq!(dir.names(), ["a.db", "a.db-key", "a.db-lock", "device"]);
}

#[test]
fn encryption_off_stopped_after_the_copy_took_the_name_is_finished() {
    let dir = TempDir::new("swap-2");
    let log = new_log();
    stopped_change(&dir, Some(1), None, &log);
    std::fs::write(dir.file("a.db.swap"), [2]).unwrap();
    std::fs::rename(dir.file("a.db"), dir.file("a.db.old")).unwrap();
    std::fs::rename(dir.file("a.db-key"), dir.file("a.db.old-key")).unwrap();
    std::fs::rename(dir.file("a.db.next"), dir.file("a.db")).unwrap();
    let db = open(&dir, "a.db", None, &log).unwrap();
    assert_eq!(title(&db, "x").unwrap(), "after");
    db.close().unwrap();
    assert_eq!(dir.names(), ["a.db", "a.db-lock", "device"]);
}

#[test]
fn a_change_whose_copy_is_gone_while_only_the_old_file_holds_the_database_deletes_nothing() {
    let dir = TempDir::new("swap-lost");
    let log = new_log();
    stopped_change(&dir, None, Some(1), &log);
    std::fs::write(dir.file("a.db.swap"), [1]).unwrap();
    std::fs::rename(dir.file("a.db"), dir.file("a.db.old")).unwrap();
    std::fs::remove_file(dir.file("a.db.next")).unwrap();
    let e = open(&dir, "a.db", Some(app_key(1)), &log).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Storage, "{e}");
    assert!(dir.file("a.db.old").exists());
    assert!(dir.file("a.db.swap").exists());
}

#[test]
fn a_new_encrypted_file_takes_the_page_size_and_512_is_refused() {
    let dir = TempDir::new("page-size");
    let log = new_log();
    let open_sized = |name: &str, page_size: u32, byte: u8| {
        Database::open_with(
            Location::File(&dir.file(name)),
            "notes",
            &[schema()],
            Box::new(platform(&dir, &log)),
            OpenOptions::default()
                .with_page_size(page_size)
                .with_file_layer(Box::new(app_key(byte))),
        )
    };
    let mut db = open_sized("big.db", 16_384, 1).unwrap();
    db.insert("notes", &note("a", MARKER, 1)).unwrap();
    db.close().unwrap();
    assert!(!contains(
        &std::fs::read(dir.file("big.db")).unwrap(),
        MARKER.as_bytes()
    ));
    // An existing file keeps its page size, whatever the options say.
    let db = open_sized("big.db", 4096, 1).unwrap();
    assert_eq!(title(&db, "a").as_deref(), Some(MARKER));
    db.close().unwrap();
    // Turned back into a plain file, its pages are still those it was made with.
    decrypt_database_file(&dir.file("big.db"), &platform(&dir, &log), &app_key(1)).unwrap();
    let page_size: i64 = rusqlite::Connection::open(dir.file("big.db"))
        .unwrap()
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .unwrap();
    assert_eq!(page_size, 16_384);

    let error = open_sized("small.db", 512, 2).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue, "{error}");
    assert!(!dir.file("small.db-key").exists());

    // A plain file of 512-byte pages cannot be encrypted, and is left as it was.
    let mut plain = Database::open_with(
        Location::File(&dir.file("plain.db")),
        "notes",
        &[schema()],
        Box::new(platform(&dir, &log)),
        OpenOptions::default().with_page_size(512),
    )
    .unwrap();
    plain.insert("notes", &note("b", "plain", 2)).unwrap();
    plain.close().unwrap();
    let error = encrypt_database_file(
        &dir.file("plain.db"),
        "plain",
        &platform(&dir, &log),
        &app_key(3),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue, "{error}");
    let db = open(&dir, "plain.db", None, &log).unwrap();
    assert_eq!(title(&db, "b").as_deref(), Some("plain"));
    db.close().unwrap();
}

/// The system platform but for its random source, which gives only zeros: an app's platform
/// that is weak without knowing it. Encryption at rest never takes its random bytes from it.
struct ZeroRandom(SystemPlatform);

impl Platform for ZeroRandom {
    fn now(&self) -> i64 {
        self.0.now()
    }
    fn fill_random(&self, bytes: &mut [u8]) -> cairndb::Result<()> {
        bytes.fill(0);
        Ok(())
    }
    fn load_write_number(&self, device: &DeviceId) -> cairndb::Result<Option<u64>> {
        self.0.load_write_number(device)
    }
    fn store_write_number(&self, device: &DeviceId, number: u64) -> cairndb::Result<()> {
        self.0.store_write_number(device, number)
    }
    fn compare_and_set_write_number(
        &self,
        device: &DeviceId,
        expected: u64,
        number: u64,
    ) -> cairndb::Result<bool> {
        self.0
            .compare_and_set_write_number(device, expected, number)
    }
    fn create_write_number(&self, device: &DeviceId, number: u64) -> cairndb::Result<bool> {
        self.0.create_write_number(device, number)
    }
    fn remove_write_number(&self, device: &DeviceId) -> cairndb::Result<()> {
        self.0.remove_write_number(device)
    }
    fn remove_file(&self, path: &Path) -> cairndb::Result<()> {
        self.0.remove_file(path)
    }
    fn file_exists(&self, path: &Path) -> cairndb::Result<bool> {
        self.0.file_exists(path)
    }
    fn logger(&self) -> Option<&Logger> {
        self.0.logger()
    }
    fn read_file(&self, path: &Path, limit: usize) -> cairndb::Result<Option<Vec<u8>>> {
        self.0.read_file(path, limit)
    }
    fn create_file(&self, path: &Path, bytes: &[u8]) -> cairndb::Result<()> {
        self.0.create_file(path, bytes)
    }
    fn write_file_at(&self, path: &Path, offset: u64, bytes: &[u8]) -> cairndb::Result<()> {
        self.0.write_file_at(path, offset, bytes)
    }
    fn rename_file(&self, from: &Path, to: &Path) -> cairndb::Result<()> {
        self.0.rename_file(from, to)
    }
    fn sync_file(&self, path: &Path) -> cairndb::Result<()> {
        self.0.sync_file(path)
    }
    fn lock_file(&self, path: &Path) -> cairndb::Result<Box<dyn std::any::Any + Send>> {
        self.0.lock_file(path)
    }
}

/// What a passphrase key file holds that must be random: its file id, its slot's id, salt and
/// seal nonce, and the file key the passphrase unlocks.
#[derive(Debug, PartialEq, Eq)]
struct Drawn {
    file_id: [u8; 16],
    slot_id: [u8; 8],
    salt: [u8; 16],
    nonce: [u8; 24],
    file_key: [u8; 32],
}

/// The random parts of the key file at `path`, whose one slot is the passphrase `passphrase`.
fn drawn(path: &Path, passphrase: &str) -> Drawn {
    let bytes = std::fs::read(path).unwrap();
    let key_file = cairndb_crypto::KeyFile::read(&bytes).unwrap();
    let slots = key_file.slots();
    assert_eq!(slots.len(), 1);
    let slot_id = slots[0].id();
    let unlocked = key_file
        .unlock(cairndb_crypto::Unlock::Passphrase {
            slot_id,
            passphrase,
        })
        .unwrap();
    // Copy A, `spec/encryption.md` section 5.1: a 14-byte header, a 62-byte body before the
    // slots, then the slot's kind, id and length of its parameters; a passphrase slot's
    // parameters are its memory, passes and lanes, then its salt; the sealed file key after them
    // starts with the seal's nonce (section 4.2).
    let slot = 14 + 62;
    assert_eq!(bytes[slot], 2, "a passphrase slot");
    assert_eq!(bytes[slot + 1..slot + 9], slot_id);
    let salt = slot + 1 + 8 + 2 + 4 + 4 + 1;
    let nonce = salt + 16;
    Drawn {
        file_id: key_file.file_id(),
        slot_id,
        salt: bytes[salt..salt + 16].try_into().unwrap(),
        nonce: bytes[nonce..nonce + 24].try_into().unwrap(),
        file_key: *unlocked.file_key().as_bytes(),
    }
}

#[test]
fn key_material_never_comes_from_the_platform_random_source() {
    let dir = TempDir::new("zero-random");
    let log = new_log();
    let passphrase = "the same passphrase for both";
    let zeros = || Box::new(ZeroRandom(platform(&dir, &log)));
    let mut made = Vec::new();
    for name in ["a.db", "b.db"] {
        // The key file is made as an open makes it. A database cannot open on zeros itself: its
        // device id would be its local id.
        let encryption = || Encryption::new(Unlock::passphrase(passphrase));
        create_key_file(&dir.file(name), "a", &*zeros(), &encryption(), 4096).unwrap();
        let key_path = dir.file(&format!("{name}-key"));
        let before = drawn(&key_path, passphrase);
        let mut db = open(&dir, name, Some(encryption()), &log).unwrap();
        db.insert("notes", &note("x", MARKER, 1)).unwrap();
        db.close().unwrap();
        assert_eq!(drawn(&key_path, passphrase), before, "the key file is kept");
        made.push(before);
    }
    // Neither key file has a part the platform's zeros made, and no two parts are the same:
    // with the platform's random bytes, the two would be the same file.
    for drawn in &made {
        assert_ne!(drawn.file_id, [0; 16]);
        assert_ne!(drawn.slot_id, [0; 8]);
        assert_ne!(drawn.salt, [0; 16]);
        assert_ne!(drawn.nonce, [0; 24]);
        assert_ne!(drawn.file_key, [0; 32]);
    }
    let [a, b] = &made[..] else { unreachable!() };
    assert_ne!(a.file_id, b.file_id);
    assert_ne!(a.slot_id, b.slot_id);
    assert_ne!(a.salt, b.salt);
    assert_ne!(a.nonce, b.nonce);
    assert_ne!(a.file_key, b.file_key);
    // Nor does a wrapping key the engine makes for a key store.
    let store = Arc::new(MemoryStore::default());
    for name in ["d.db", "e.db"] {
        let way = Unlock::key_store(name, Arc::clone(&store) as Arc<dyn KeyStore>);
        create_key_file(&dir.file(name), "a", &*zeros(), &Encryption::new(way), 4096).unwrap();
    }
    let made: Vec<[u8; 32]> = store.0.lock().unwrap().values().copied().collect();
    assert_eq!(made.len(), 2);
    assert!(made.iter().all(|key| *key != [0; 32]));
    assert_ne!(made[0], made[1]);
    // Nor does a new file's id and challenge slot id, drawn before a challenge is answered.
    let first = challenges(&dir.file("c.db"), &*zeros(), b"passkey").unwrap();
    let second = challenges(&dir.file("c.db"), &*zeros(), b"passkey").unwrap();
    let (first, second) = (first.new_file.unwrap(), second.new_file.unwrap());
    assert_ne!(first.file_id(), [0; 16]);
    assert_ne!(first.slot_id(), [0; 8]);
    assert_ne!(first.file_id(), second.file_id());
    assert_ne!(first.slot_id(), second.slot_id());
}
