//! Deleting a whole database (`spec/data-model.md` section 2): its files and its write-number
//! record, and what is left alone when the path holds something else.

#![allow(
    clippy::too_many_lines,
    reason = "scenario tests check many steps in a row"
)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use cairndb_core::{Database, ErrorKind, Location, Platform, TestPlatform};
use serde_json::json;

mod support;

use support::shop::{open_shop, open_with, v1};
use support::{kind, record, remove_file, temp_dir};

fn exists(path: &Path) -> bool {
    std::fs::metadata(path).is_ok()
}

/// A test platform that removes files, recording each, and tells whether one is there.
fn recording_platform() -> (TestPlatform, Arc<Mutex<Vec<PathBuf>>>) {
    let removed: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let record_removal = Arc::clone(&removed);
    let platform = TestPlatform::new(1_000, 5)
        .with_file_remover(move |file: &Path| {
            record_removal.lock().unwrap().push(file.to_owned());
            remove_file(file)
        })
        .with_file_checker(|file: &Path| Ok(std::fs::symlink_metadata(file).is_ok()));
    (platform, removed)
}

/// Deleting at `path`, where something is that SQLite cannot open, fails with `storage` and
/// removes nothing, the log beside it included.
fn deleting_is_refused_and_removes_nothing(dir: &Path, path: &Path) {
    let log = PathBuf::from(format!("{}-wal", path.display()));
    std::fs::write(&log, b"another app's log").unwrap();
    let (platform, removed) = recording_platform();
    let error = Database::delete_database_file(path, &platform).expect_err("refused");
    assert_eq!(error.kind(), ErrorKind::Storage);
    assert!(error.to_string().contains("left as it is"), "{error}");
    assert!(removed.lock().unwrap().is_empty());
    assert_eq!(std::fs::read(&log).unwrap(), b"another app's log");
    assert!(exists(dir));
}

#[test]
fn deleting_at_a_folder_fails_and_removes_nothing() {
    let dir = temp_dir("delete-folder");
    let path = dir.join("folder.sqlite");
    std::fs::create_dir(&path).unwrap();
    deleting_is_refused_and_removes_nothing(&dir, &path);
    assert!(path.is_dir());
}

#[cfg(unix)]
#[test]
fn deleting_a_file_this_device_may_not_read_fails_and_removes_nothing() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = temp_dir("delete-unreadable");
    let path = dir.join("unreadable.sqlite");
    std::fs::write(&path, b"SQLite format 3\0").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&path).is_ok() {
        // Run as a user that reads every file: nothing here cannot be opened.
        return;
    }
    deleting_is_refused_and_removes_nothing(&dir, &path);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"SQLite format 3\0");
}

#[test]
fn deleting_where_there_is_no_database_removes_the_files_a_crash_left() {
    let dir = temp_dir("delete-leftovers");
    let path = dir.join("gone.sqlite");
    for suffix in ["-wal", "-shm", "-journal"] {
        std::fs::write(format!("{}{suffix}", path.display()), b"old").unwrap();
    }
    std::fs::write(format!("{}.next", path.display()), b"a copy left").unwrap();
    let (platform, removed) = recording_platform();
    Database::delete_database_file(&path, &platform).unwrap();
    // The side files, and the files an interrupted change of encryption may leave.
    let removed = removed.lock().unwrap();
    for suffix in ["-wal", "-shm", "-journal", ".next", ".next-key", ".swap"] {
        let file = PathBuf::from(format!("{}{suffix}", path.display()));
        assert!(removed.contains(&file), "{suffix} not removed");
    }
    // With no swap marker, a key file may be that of a database moved away.
    assert!(!removed.contains(&PathBuf::from(format!("{}-key", path.display()))));
    assert!(!removed.contains(&path));
    assert!(!exists(Path::new(&format!("{}.next", path.display()))));
    for suffix in ["-wal", "-shm", "-journal"] {
        assert!(!exists(Path::new(&format!("{}{suffix}", path.display()))));
    }
}

#[test]
fn deleting_where_the_platform_cannot_say_what_is_there_removes_nothing() {
    let dir = temp_dir("delete-no-checker");
    let path = dir.join("unknown.sqlite");
    std::fs::write(dir.join("unknown.sqlite-wal"), b"old").unwrap();
    let removed: Arc<Mutex<Vec<PathBuf>>> = Arc::default();
    let record_removal = Arc::clone(&removed);
    let platform = TestPlatform::new(1_000, 5).with_file_remover(move |file: &Path| {
        record_removal.lock().unwrap().push(file.to_owned());
        remove_file(file)
    });
    let error = Database::delete_database_file(&path, &platform).expect_err("refused");
    assert_eq!(error.kind(), ErrorKind::NotSupported);
    assert!(removed.lock().unwrap().is_empty());
    assert!(exists(&dir.join("unknown.sqlite-wal")));
}

#[test]
fn deleting_where_a_database_is_made_meanwhile_says_so() {
    let dir = temp_dir("delete-race");
    let path = dir.join("new.sqlite");
    // Nothing is there when asked first; a database is there by the second time.
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&asked);
    let main = path.clone();
    let platform = TestPlatform::new(1_000, 5)
        .with_file_remover(remove_file)
        .with_file_checker(move |file: &Path| {
            // Only the main file is made meanwhile.
            Ok(file == main && counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0)
        });
    let error = Database::delete_database_file(&path, &platform).expect_err("refused");
    assert_eq!(error.kind(), ErrorKind::Storage);
    assert!(error.to_string().contains("made at the path"), "{error}");
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2);
}

#[test]
fn deleting_a_database_removes_its_files_and_record() {
    let dir = temp_dir("delete");
    let path = dir.join("doomed.sqlite");
    // The platform records the order it removes files in.
    let (platform, removed) = recording_platform();
    let platform = Arc::new(platform);
    let mut db = open_with(&platform, Location::File(&path));
    db.insert("items", &record(&json!({ "id": "a", "name": "A" })))
        .unwrap();
    let device = db.device_id();
    assert_eq!(
        kind(Database::delete_database_file(&path, platform.as_ref())),
        ErrorKind::DatabaseLocked
    );
    db.delete_database().unwrap();
    assert!(!exists(&path));
    assert!(!exists(&dir.join("doomed.sqlite-wal")));
    // The journal files go first: a journal left after a failed removal must not sit beside
    // a new database made at the path.
    assert_eq!(removed.lock().unwrap().last(), Some(&path));
    assert_eq!(removed.lock().unwrap().len(), 4);
    assert_eq!(platform.load_write_number(&device).unwrap(), None);
    // Opening the path again makes a new, empty database.
    let db = open_with(&platform, Location::File(&path));
    assert_ne!(db.device_id(), device);
    assert!(db.get("items", "a").unwrap().is_none());
    let device = db.device_id();
    db.close().unwrap();
    // A closed database is deleted by its path.
    Database::delete_database_file(&path, platform.as_ref()).unwrap();
    assert!(!exists(&path));
    assert_eq!(platform.load_write_number(&device).unwrap(), None);
    // No file is nothing to do; a file that is not a CairnDB database is left alone.
    Database::delete_database_file(&path, platform.as_ref()).unwrap();
    let other = dir.join("other.sqlite");
    let conn = rusqlite::Connection::open(&other).unwrap();
    conn.execute_batch("CREATE TABLE t (x)").unwrap();
    drop(conn);
    assert_eq!(
        kind(Database::delete_database_file(&other, platform.as_ref())),
        ErrorKind::InvalidValue
    );
    assert!(exists(&other));
    // Opening it is refused too, and adds nothing to it: deleting the database would
    // otherwise delete the other app's tables.
    assert_eq!(
        kind(Database::open(
            Location::File(&other),
            "test",
            &[v1()],
            Box::new(Arc::clone(&platform)),
        )),
        ErrorKind::InvalidValue
    );
    let conn = rusqlite::Connection::open(&other).unwrap();
    let tables: i64 = conn
        .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
        .unwrap();
    let journal: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    drop(conn);
    assert_eq!((tables, journal.as_str()), (1, "delete"));
    let text = dir.join("notes.txt");
    std::fs::write(&text, "not a database at all, just some words in a file").unwrap();
    assert_eq!(
        kind(Database::delete_database_file(&text, platform.as_ref())),
        ErrorKind::InvalidValue
    );
    assert!(exists(&text));
    assert_eq!(
        kind(Database::open(
            Location::File(&text),
            "test",
            &[v1()],
            Box::new(Arc::clone(&platform)),
        )),
        ErrorKind::InvalidValue
    );
    // A database in memory is just closed.
    let (db, _) = open_shop();
    db.delete_database().unwrap();
}
