//! Another database's key file is never lost (`spec/encryption.md` sections 5.7 and 5.8,
//! `spec/data-model.md` section 2): a database moved away from its key file still opens with it
//! after encryption is turned on, or a database deleted, at the place it was moved from, wherever
//! a stop cuts these off.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use cairndb::encryption::{
    Encryption, FileChange, Key, KeyFileAtOpen, Unlock, change_file_key, create_key_file,
    decrypt_database_file, encrypt_database_file, key_file_for_open,
};
use cairndb::{
    Database, DeviceId, Error, ErrorKind, Location, LogLevel, Logger, OpenOptions, Platform,
    Result, Schema, SystemPlatform, Value,
};
use serde_json::json;

/// A folder in the system's temporary folder, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "cairndb-key-files-{}-{tag}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    /// A new folder with copies of this one's files (but the device folder, never copied).
    fn copy(&self, tag: &str) -> Self {
        let copy = Self::new(tag);
        for name in self.names() {
            std::fs::copy(self.file(&name), copy.file(&name)).unwrap();
        }
        copy
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// The names of the files in the folder, sorted, without the lock files and the device
    /// folder.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != "device" && !name.ends_with("-lock"))
            .collect();
        names.sort();
        names
    }

    fn system(&self) -> SystemPlatform {
        SystemPlatform::new(self.file("device")).unwrap()
    }

    /// Whether `bytes` are still under the name of `a.db`'s key file, or one it was kept aside
    /// under.
    fn keeps(&self, bytes: &[u8]) -> bool {
        self.names()
            .iter()
            .filter(|name| *name == "a.db-key" || name.starts_with("a.db-key.replaced-"))
            .any(|name| std::fs::read(self.file(name)).unwrap() == bytes)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// How a platform renames a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rename {
    /// In one step, as a file system does.
    Whole,
    /// By a copy, as the browser's file pool does: the target removed, the copy made under its
    /// name, the source removed.
    Copied,
}

/// The system platform, stopped after a number of changes to the files: from then on every
/// change fails and does nothing, as if the program had ended there.
struct Stopping {
    system: SystemPlatform,
    left: Arc<AtomicUsize>,
    rename: Rename,
}

impl Stopping {
    fn new(dir: &TempDir, changes: usize, rename: Rename) -> Self {
        Self {
            system: dir.system(),
            left: Arc::new(AtomicUsize::new(changes)),
            rename,
        }
    }

    fn change(&self) -> Result<()> {
        let left = self.left.load(Ordering::SeqCst);
        if left == 0 {
            return Err(Error::new(ErrorKind::Storage, "stopped"));
        }
        self.left.store(left - 1, Ordering::SeqCst);
        Ok(())
    }
}

impl Platform for Stopping {
    fn now(&self) -> i64 {
        self.system.now()
    }
    fn fill_random(&self, bytes: &mut [u8]) -> Result<()> {
        self.system.fill_random(bytes)
    }
    fn load_write_number(&self, device: &DeviceId) -> Result<Option<u64>> {
        self.system.load_write_number(device)
    }
    fn store_write_number(&self, device: &DeviceId, number: u64) -> Result<()> {
        self.system.store_write_number(device, number)
    }
    fn compare_and_set_write_number(
        &self,
        device: &DeviceId,
        expected: u64,
        number: u64,
    ) -> Result<bool> {
        self.system
            .compare_and_set_write_number(device, expected, number)
    }
    fn remove_file(&self, path: &Path) -> Result<()> {
        if !self.system.file_exists(path)? {
            return Ok(());
        }
        self.change()?;
        self.system.remove_file(path)
    }
    fn file_exists(&self, path: &Path) -> Result<bool> {
        self.system.file_exists(path)
    }
    fn read_file(&self, path: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
        self.system.read_file(path, limit)
    }
    fn create_file(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        if self.rename == Rename::Copied {
            self.remove_file(path)?;
        }
        self.change()?;
        self.system.create_file(path, bytes)
    }
    fn write_file_at(&self, path: &Path, offset: u64, bytes: &[u8]) -> Result<()> {
        self.change()?;
        self.system.write_file_at(path, offset, bytes)
    }
    fn rename_file(&self, from: &Path, to: &Path) -> Result<()> {
        if self.rename == Rename::Copied {
            self.remove_file(to)?;
            self.change()?;
            std::fs::copy(from, to).unwrap();
            return self.remove_file(from);
        }
        self.change()?;
        self.system.rename_file(from, to)
    }
    fn sync_file(&self, path: &Path) -> Result<()> {
        self.system.sync_file(path)
    }
    fn lock_file(&self, path: &Path) -> Result<Box<dyn std::any::Any + Send>> {
        self.system.lock_file(path)
    }
    fn make_private_file(&self, path: &Path) -> Result<()> {
        self.system.make_private_file(path)
    }
}

fn app_key(byte: u8) -> Encryption {
    Encryption::new(Unlock::app_key("main", Key::from_bytes([byte; 32])))
}

fn open_with(path: &Path, platform: Box<dyn Platform>, key: Option<u8>) -> Result<Database> {
    let schema = Schema::from_json(&json!({"version": 1, "collections": {"notes": {
        "primaryKey": "id",
        "fields": {"id": {"type": "string"}}
    }}}))
    .unwrap();
    let mut options = OpenOptions::default();
    if let Some(key) = key {
        options = options.with_file_layer(Box::new(app_key(key)));
    }
    Database::open_with(Location::File(path), "notes", &[schema], platform, options)
}

/// Makes the database `name` in `dir`, encrypted with the app key `key` if given, that holds the
/// note `id`.
fn make(dir: &TempDir, name: &str, key: Option<u8>, id: &str) {
    let mut db = open_with(&dir.file(name), Box::new(dir.system()), key).unwrap();
    db.insert(
        "notes",
        &BTreeMap::from([("id".to_owned(), Value::from(id))]),
    )
    .unwrap();
    db.close().unwrap();
}

/// Whether the database `name` in `dir` opens with `key` and holds the note `id`.
#[track_caller]
fn holds(dir: &TempDir, name: &str, key: Option<u8>, id: &str) -> bool {
    let db = open_with(&dir.file(name), Box::new(dir.system()), key).unwrap();
    let found = db.get("notes", id).unwrap().is_some();
    db.close().unwrap();
    found
}

const MOVED: u8 = 9;

/// The encrypted database `a.db` moved to `moved.db`, without its key file, whose bytes this
/// gives.
fn move_a_database_away(dir: &TempDir) -> Vec<u8> {
    make(dir, "a.db", Some(MOVED), "moved");
    std::fs::rename(dir.file("a.db"), dir.file("moved.db")).unwrap();
    let _ = std::fs::remove_file(dir.file("a.db-wal"));
    std::fs::read(dir.file("a.db-key")).unwrap()
}

/// As [`move_a_database_away`], with a plain database made in its place.
fn plain_beside_another_key_file(dir: &TempDir) -> Vec<u8> {
    let key_file = move_a_database_away(dir);
    make(dir, "a.db", None, "plain");
    assert_eq!(std::fs::read(dir.file("a.db-key")).unwrap(), key_file);
    key_file
}

/// The database moved away opens once its key file is put beside it.
#[track_caller]
fn moved_opens(dir: &TempDir, key_file: &[u8]) {
    std::fs::write(dir.file("moved.db-key"), key_file).unwrap();
    assert!(holds(dir, "moved.db", Some(MOVED), "moved"));
}

#[test]
fn turning_encryption_on_keeps_another_databases_key_file_aside_and_says_so() {
    let dir = TempDir::new("on");
    let key_file = plain_beside_another_key_file(&dir);
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&log);
    let platform = dir
        .system()
        .with_logger(Logger::new(LogLevel::Warn, move |entry| {
            seen.lock().unwrap().push((
                entry.event.to_owned(),
                entry.database.to_owned(),
                entry.message.to_owned(),
            ));
        }));
    // A copy that fails leaves the key file where it was.
    let refused = encrypt_database_file(
        &dir.file("a.db"),
        "notes",
        &platform,
        &Encryption::new(Unlock::challenge("unanswered", Vec::new())),
    );
    assert_eq!(refused.unwrap_err().kind(), ErrorKind::InvalidValue);
    assert_eq!(std::fs::read(dir.file("a.db-key")).unwrap(), key_file);
    assert!(log.lock().unwrap().is_empty());

    encrypt_database_file(&dir.file("a.db"), "notes", &platform, &app_key(1)).unwrap();
    assert_eq!(
        std::fs::read(dir.file("a.db-key.replaced-1")).unwrap(),
        key_file
    );
    {
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 1, "{log:?}");
        assert_eq!((&*log[0].0, &*log[0].1), ("keyFileReplaced", "notes"));
        assert!(log[0].2.contains("a.db-key.replaced-1"), "{log:?}");
    }
    assert!(holds(&dir, "a.db", Some(1), "plain"));
    moved_opens(&dir, &key_file);
}

#[test]
fn turning_encryption_on_loses_no_key_file_wherever_it_stops() {
    let start = TempDir::new("on-stops");
    let key_file = plain_beside_another_key_file(&start);
    for rename in [Rename::Whole, Rename::Copied] {
        for changes in 0.. {
            let dir = start.copy("on-stop");
            let path = dir.file("a.db");
            let stopping = Stopping::new(&dir, changes, rename);
            let done = encrypt_database_file(&path, "notes", &stopping, &app_key(1)).is_ok();
            assert!(dir.keeps(&key_file), "{rename:?} {changes}");
            // The next run starts as any does, by finishing or cleaning up; a database still
            // plain is encrypted then.
            key_file_for_open(&path, &dir.system()).unwrap();
            if std::fs::read(&path)
                .unwrap()
                .starts_with(b"SQLite format 3")
            {
                assert!(!done);
                encrypt_database_file(&path, "notes", &dir.system(), &app_key(1)).unwrap();
            }
            assert!(dir.keeps(&key_file), "{rename:?} {changes}");
            assert!(holds(&dir, "a.db", Some(1), "plain"));
            moved_opens(&dir, &key_file);
            if done {
                assert!(changes > 5);
                break;
            }
        }
    }
}

#[test]
fn a_swap_never_replaces_a_key_file_beside_a_plain_database() {
    let dir = TempDir::new("swap");
    let key_file = plain_beside_another_key_file(&dir);
    let path = dir.file("a.db");
    std::fs::write(FileChange::next_file(&path), b"a copy").unwrap();
    std::fs::write(FileChange::next_key_file(&path), b"its key file").unwrap();
    let refused = FileChange::EncryptionOn.swap(&path, &dir.system());
    assert_eq!(refused.unwrap_err().kind(), ErrorKind::Storage);
    assert_eq!(std::fs::read(dir.file("a.db-key")).unwrap(), key_file);
    assert!(holds(&dir, "a.db", None, "plain"));
}

/// Deletes `a.db` in copies of `start`, stopped after each number of changes in turn, then again
/// with no stop, and checks after each delete that `check` holds.
fn delete_with_stops(start: &TempDir, check: impl Fn(&TempDir, &str)) {
    for rename in [Rename::Whole, Rename::Copied] {
        for changes in 0.. {
            let dir = start.copy("delete-stop");
            let path = dir.file("a.db");
            let stopping = Stopping::new(&dir, changes, rename);
            let done = Database::delete_database_file(&path, &stopping).is_ok();
            let at = format!("{rename:?}, {changes} changes");
            if done {
                check(&dir, &at);
            }
            // Deleted again, twice: what a stop left goes, and nothing else does.
            for _ in 0..2 {
                Database::delete_database_file(&path, &dir.system()).unwrap();
                check(&dir, &at);
            }
            if done {
                break;
            }
        }
    }
}

#[test]
fn deleting_a_plain_database_keeps_another_databases_key_file() {
    let start = TempDir::new("delete-plain");
    let key_file = plain_beside_another_key_file(&start);
    delete_with_stops(&start, |dir, at| {
        assert_eq!(dir.names(), ["a.db-key", "moved.db"], "{at}");
        assert!(dir.keeps(&key_file), "{at}");
    });
    // An open one keeps it too.
    let db = open_with(&start.file("a.db"), Box::new(start.system()), None).unwrap();
    db.delete_database().unwrap();
    assert_eq!(start.names(), ["a.db-key", "moved.db"]);
    moved_opens(&start, &key_file);
}

#[test]
fn deleting_where_there_is_no_database_keeps_a_moved_databases_key_file() {
    let start = TempDir::new("delete-missing");
    let key_file = move_a_database_away(&start);
    delete_with_stops(&start, |dir, at| {
        assert_eq!(dir.names(), ["a.db-key", "moved.db"], "{at}");
        assert!(dir.keeps(&key_file), "{at}");
    });
    moved_opens(&start, &key_file);
}

#[test]
fn deleting_an_encrypted_database_leaves_no_key_file_wherever_it_stops() {
    let start = TempDir::new("delete-encrypted");
    make(&start, "a.db", Some(1), "encrypted");
    delete_with_stops(&start, |dir, at| {
        assert_eq!(dir.names(), Vec::<String>::new(), "{at}");
    });
    // A plain delete's marker, or an app's own files, are not taken for a change's old files.
    std::fs::write(start.file("a.db.old"), b"the app's").unwrap();
    std::fs::write(start.file("a.db.old-key"), b"the app's").unwrap();
    delete_with_stops(&start, |dir, at| {
        assert_eq!(dir.names(), ["a.db.old", "a.db.old-key"], "{at}");
    });
}

#[test]
fn a_delete_of_an_open_encrypted_database_that_stops_is_finished_or_undone_by_the_next_open() {
    for rename in [Rename::Whole, Rename::Copied] {
        for changes in 0.. {
            let dir = TempDir::new("delete-open");
            let path = dir.file("a.db");
            make(&dir, "a.db", Some(1), "encrypted");
            let stopping = Stopping::new(&dir, usize::MAX, rename);
            let left = Arc::clone(&stopping.left);
            let db = open_with(&path, Box::new(stopping), Some(1)).unwrap();
            left.store(changes, Ordering::SeqCst);
            let done = db.delete_database().is_ok();
            let at = format!("{rename:?}, {changes} changes");
            let there = path.exists();
            assert!(!(done && there), "{at}");
            let found = key_file_for_open(&path, &dir.system()).unwrap();
            assert_eq!(found.database, there, "{at}");
            // With its main file, the database is whole; without it, nothing is left.
            if there {
                assert!(holds(&dir, "a.db", Some(1), "encrypted"), "{at}");
            } else {
                assert_eq!(dir.names(), Vec::<String>::new(), "{at}");
            }
            if done {
                break;
            }
        }
    }
}

#[test]
fn deleting_after_a_stopped_change_of_encryption_keeps_another_databases_key_file() {
    let start = TempDir::new("delete-change");
    let key_file = plain_beside_another_key_file(&start);
    for rename in [Rename::Whole, Rename::Copied] {
        for changes in 0.. {
            let dir = start.copy("change-stop");
            let stopping = Stopping::new(&dir, changes, rename);
            let done =
                encrypt_database_file(&dir.file("a.db"), "notes", &stopping, &app_key(1)).is_ok();
            delete_with_stops(&dir, |dir, at| {
                assert!(dir.keeps(&key_file), "{changes} changes, then {at}");
                // Nothing else of the database is left.
                for name in dir.names() {
                    assert!(
                        name == "moved.db" || std::fs::read(dir.file(&name)).unwrap() == key_file,
                        "{changes} changes, then {at}: {name}"
                    );
                }
            });
            if done {
                break;
            }
        }
    }
}

/// Where a copy of a key file holds its sequence number.
const SEQUENCE_AT: usize = 8 + 2 + 2 + 2;

/// The sequence numbers of copies A and B of the key file `name` (`spec/encryption.md` section
/// 5.1: a `u64` after the magic, the version, the suite and the body's length).
fn sequences(dir: &TempDir, name: &str) -> [u64; 2] {
    let bytes = std::fs::read(dir.file(name)).unwrap();
    [0, 4096].map(|copy| {
        let at = copy + SEQUENCE_AT;
        u64::from_be_bytes(bytes[at..at + 8].try_into().unwrap())
    })
}

#[test]
fn a_database_made_where_another_was_moved_away_never_shares_its_key_file() {
    // With the same key, and with the key file made ahead of the open or by it.
    for ahead in [false, true] {
        let start = TempDir::new("same-key");
        let key_file = move_a_database_away(&start);
        for rename in [Rename::Whole, Rename::Copied] {
            for changes in 0.. {
                let dir = start.copy("same-key-stop");
                let path = dir.file("a.db");
                let at = format!("{ahead} {rename:?}, {changes} changes");
                assert_eq!(
                    key_file_for_open(&path, &dir.system()).unwrap(),
                    KeyFileAtOpen {
                        database: false,
                        key_file: None
                    }
                );
                let stopping = Stopping::new(&dir, changes, rename);
                let done = if ahead {
                    create_key_file(&path, "notes", &stopping, &app_key(MOVED), 4096).is_ok()
                } else {
                    open_with(&path, Box::new(stopping), Some(MOVED))
                        .and_then(Database::close)
                        .is_ok()
                };
                assert!(dir.keeps(&key_file), "{at}");
                make(&dir, "a.db", Some(MOVED), "new");
                Database::delete_database_file(&path, &dir.system()).unwrap();
                assert!(dir.keeps(&key_file), "{at}");
                assert!(!dir.file("a.db-key").exists(), "{at}");
                moved_opens(&dir, &key_file);
                // Raising the sequence number may fail without failing the open.
                if done && changes > 12 {
                    break;
                }
            }
        }
    }
}

#[test]
fn a_key_file_says_whether_its_database_was_made() {
    let dir = TempDir::new("raise");
    let path = dir.file("a.db");
    create_key_file(&path, "notes", &dir.system(), &app_key(1), 4096).unwrap();
    assert_eq!(sequences(&dir, "a.db-key"), [1, 1]);
    let created = std::fs::read(dir.file("a.db-key")).unwrap();
    // A creation that stopped here: its key file is used, not kept aside.
    make(&dir, "a.db", Some(1), "x");
    assert_eq!(sequences(&dir, "a.db-key"), [2, 2]);
    assert_eq!(dir.names(), ["a.db", "a.db-key"]);
    // Opened again, it is not written again.
    assert!(holds(&dir, "a.db", Some(1), "x"));
    assert_eq!(sequences(&dir, "a.db-key"), [2, 2]);
    // A key file still at 1 beside its database (made by an older version, or put back from a
    // backup) is raised by the next open, wherever a stop cuts that off; an open that cannot
    // write it goes on without.
    for changes in 0..=2 {
        std::fs::write(dir.file("a.db-key"), &created).unwrap();
        let stopping = Stopping::new(&dir, changes, Rename::Whole);
        let db = open_with(&path, Box::new(stopping), Some(1)).unwrap();
        assert!(db.get("notes", "x").unwrap().is_some());
        db.close().unwrap();
        let expected = [[1, 1], [1, 2], [2, 2]][changes];
        assert_eq!(sequences(&dir, "a.db-key"), expected);
        // Nor does an open need the write that finishes a raise cut off in the middle.
        let stopping = Stopping::new(&dir, 0, Rename::Whole);
        let db = open_with(&path, Box::new(stopping), Some(1)).unwrap();
        assert!(db.get("notes", "x").unwrap().is_some());
        db.close().unwrap();
        assert_eq!(sequences(&dir, "a.db-key"), expected);
        assert!(holds(&dir, "a.db", Some(1), "x"));
        assert!(sequences(&dir, "a.db-key").iter().all(|n| *n >= 2));
    }
    // The key file of a copy belongs to a whole database from the start.
    change_file_key(&path, &dir.system(), &app_key(1), &app_key(2)).unwrap();
    assert_eq!(sequences(&dir, "a.db-key"), [2, 2]);
    make(&dir, "b.db", None, "x");
    encrypt_database_file(&dir.file("b.db"), "notes", &dir.system(), &app_key(2)).unwrap();
    assert_eq!(sequences(&dir, "b.db-key"), [2, 2]);
}

#[test]
fn a_key_file_with_one_copy_torn_is_not_one_a_creation_left() {
    // A creation gives the key file its name once it is whole: a torn copy was torn by a change,
    // such as the raise a stop cut off, so the database was made.
    let start = TempDir::new("torn");
    create_key_file(
        &start.file("a.db"),
        "notes",
        &start.system(),
        &app_key(1),
        4096,
    )
    .unwrap();
    for at in [0, 4096] {
        let dir = start.copy("torn-copy");
        let mut bytes = std::fs::read(dir.file("a.db-key")).unwrap();
        bytes[at] ^= 1;
        std::fs::write(dir.file("a.db-key"), &bytes).unwrap();
        make(&dir, "a.db", Some(1), "new");
        assert!(dir.keeps(&bytes));
        assert_eq!(dir.names(), ["a.db", "a.db-key", "a.db-key.replaced-1"]);
    }
}

#[test]
fn a_delete_after_a_stopped_change_leaves_no_key_file_with_an_open_in_between() {
    // Each change of encryption stopped, the delete after it stopped, an open, then a delete.
    for kind in 1..=3 {
        let start = TempDir::new("change-delete-open");
        make(&start, "a.db", (kind != 1).then_some(1), "own");
        for rename in [Rename::Whole, Rename::Copied] {
            for changed in 0.. {
                let stopped = start.copy("change-stop");
                let path = stopped.file("a.db");
                let stopping = Stopping::new(&stopped, changed, rename);
                let change = match kind {
                    1 => encrypt_database_file(&path, "notes", &stopping, &app_key(1)),
                    2 => decrypt_database_file(&path, &stopping, &app_key(1)),
                    _ => change_file_key(&path, &stopping, &app_key(1), &app_key(2)),
                };
                for deleted in 0.. {
                    let dir = stopped.copy("delete-stop");
                    let path = dir.file("a.db");
                    let stopping = Stopping::new(&dir, deleted, rename);
                    let delete = Database::delete_database_file(&path, &stopping);
                    // With a key that opens nothing here, and with none: a new database may be
                    // made, or the open fails.
                    let key = (deleted % 2 == 0).then_some(9);
                    if let Ok(db) = open_with(&path, Box::new(dir.system()), key) {
                        db.close().unwrap();
                    }
                    Database::delete_database_file(&path, &dir.system()).unwrap();
                    assert_eq!(
                        dir.names(),
                        Vec::<String>::new(),
                        "kind {kind}, {rename:?}: {changed} changes, then {deleted} of the delete"
                    );
                    if delete.is_ok() {
                        break;
                    }
                }
                if change.is_ok() {
                    break;
                }
            }
        }
    }
}

#[test]
fn a_database_moved_away_after_a_stopped_change_keeps_its_key_file() {
    // The change stopped with its files in place and its marker left; then the database moved.
    let start = TempDir::new("change-moved");
    make(&start, "a.db", Some(1), "own");
    let mut tried = 0;
    for changed in 0.. {
        let dir = start.copy("change-moved-stop");
        let path = dir.file("a.db");
        let stopping = Stopping::new(&dir, changed, Rename::Whole);
        let done = change_file_key(&path, &stopping, &app_key(1), &app_key(2)).is_ok();
        if path.exists() && !dir.file("a.db.next").exists() && dir.file("a.db.swap").exists() {
            tried += 1;
            let key_file = std::fs::read(dir.file("a.db-key")).unwrap();
            std::fs::rename(&path, dir.file("moved.db")).unwrap();
            Database::delete_database_file(&path, &dir.system()).unwrap();
            assert!(dir.keeps(&key_file), "{changed} changes");
            std::fs::rename(dir.file("a.db-key"), dir.file("moved.db-key")).unwrap();
            assert!(holds(&dir, "moved.db", Some(2), "own"));
        }
        if done {
            break;
        }
    }
    assert!(tried > 0);
}

#[test]
fn a_change_made_again_after_it_was_finished_says_so() {
    let start = TempDir::new("change-again");
    make(&start, "a.db", None, "own");
    let mut said = 0;
    for changed in 0.. {
        let dir = start.copy("change-again-stop");
        let path = dir.file("a.db");
        let stopping = Stopping::new(&dir, changed, Rename::Whole);
        if encrypt_database_file(&path, "notes", &stopping, &app_key(1)).is_ok() {
            break;
        }
        if let Err(e) = encrypt_database_file(&path, "notes", &dir.system(), &app_key(1)) {
            assert!(e.message().contains("was finished now"), "{changed}: {e}");
            said += 1;
        }
        assert!(holds(&dir, "a.db", Some(1), "own"));
    }
    assert!(said > 0);
}
