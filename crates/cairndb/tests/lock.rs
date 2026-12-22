//! The lock of a database file on native platforms (ADR 0013): SQLite's own lock on the lock
//! file `<path>-lock`, held while the database is open. A second open is refused, whether it
//! comes from this process, another, or another program locking the file with its own SQLite;
//! and the system releases the lock when the process holding it is killed.
//!
//! The process that is killed is this test binary again, run with `CAIRNDB_LOCK_CHILD` set to
//! the database's path.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use cairndb::serde_json::json;
use cairndb::{Database, DeviceId, ErrorKind, Location, Platform, Schema, SystemPlatform};

/// A new, empty folder for one test.
fn folder(tag: &str) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let path = std::env::temp_dir().join(format!(
        "cairndb-lock-{}-{tag}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn open(path: &Path) -> cairndb::Result<Database> {
    let schema = Schema::from_json(&json!({ "version": 1, "collections": {
        "notes": { "primaryKey": "id", "fields": { "id": { "type": "string" } } }
    } }))
    .unwrap();
    let devices = path.with_file_name("devices");
    Database::open(
        Location::File(path),
        "locked",
        &[schema],
        Box::new(SystemPlatform::new(devices)?),
    )
}

fn lock_file(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-lock");
    PathBuf::from(name)
}

#[test]
fn a_second_open_is_refused_while_the_database_is_open() {
    let dir = folder("second");
    let path = dir.join("a.db");
    let db = open(&path).unwrap();
    assert!(lock_file(&path).exists());
    assert_eq!(
        open(&path).map(drop).map_err(|e| e.kind()),
        Err(ErrorKind::DatabaseLocked)
    );
    assert_eq!(
        Database::delete_database_file(&path, &SystemPlatform::new(dir.join("devices")).unwrap())
            .map_err(|e| e.kind()),
        Err(ErrorKind::DatabaseLocked)
    );
    db.close().unwrap();
    // Closed: the lock is free again, and its file stays.
    open(&path).unwrap().close().unwrap();
    assert!(lock_file(&path).exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn deleting_where_only_sqlites_files_are_takes_the_lock() {
    let dir = folder("leftovers");
    let path = dir.join("a.db");
    let wal = dir.join("a.db-wal");
    std::fs::write(&wal, b"left by a crash").unwrap();
    let platform = SystemPlatform::new(dir.join("devices")).unwrap();
    // While another connection holds the lock, nothing is removed.
    let other = rusqlite::Connection::open(lock_file(&path)).unwrap();
    other.execute_batch("BEGIN EXCLUSIVE").unwrap();
    assert_eq!(
        Database::delete_database_file(&path, &platform).map_err(|e| e.kind()),
        Err(ErrorKind::DatabaseLocked)
    );
    assert!(wal.exists());
    drop(other);
    Database::delete_database_file(&path, &platform).unwrap();
    assert!(!wal.exists());
    assert!(lock_file(&path).exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// The system platform, running `meanwhile` once when the delete first removes a file: by then
/// the delete has made up its mind about what is at the path.
struct Meanwhile {
    inner: SystemPlatform,
    meanwhile: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Platform for Meanwhile {
    fn now(&self) -> i64 {
        self.inner.now()
    }
    fn fill_random(&self, bytes: &mut [u8]) -> cairndb::Result<()> {
        self.inner.fill_random(bytes)
    }
    fn load_write_number(&self, device: &DeviceId) -> cairndb::Result<Option<u64>> {
        self.inner.load_write_number(device)
    }
    fn store_write_number(&self, device: &DeviceId, number: u64) -> cairndb::Result<()> {
        self.inner.store_write_number(device, number)
    }
    fn compare_and_set_write_number(
        &self,
        device: &DeviceId,
        expected: u64,
        number: u64,
    ) -> cairndb::Result<bool> {
        self.inner
            .compare_and_set_write_number(device, expected, number)
    }
    fn create_write_number(&self, device: &DeviceId, number: u64) -> cairndb::Result<bool> {
        self.inner.create_write_number(device, number)
    }
    fn remove_file(&self, path: &Path) -> cairndb::Result<()> {
        if let Some(meanwhile) = self.meanwhile.lock().unwrap().take() {
            meanwhile();
        }
        self.inner.remove_file(path)
    }
    fn file_exists(&self, path: &Path) -> cairndb::Result<bool> {
        self.inner.file_exists(path)
    }
    fn read_file(&self, path: &Path, limit: usize) -> cairndb::Result<Option<Vec<u8>>> {
        self.inner.read_file(path, limit)
    }
    fn lock_file(&self, path: &Path) -> cairndb::Result<Box<dyn std::any::Any + Send>> {
        self.inner.lock_file(path)
    }
}

#[test]
fn deleting_where_nothing_is_takes_the_lock_so_no_open_makes_a_database_meanwhile() {
    let dir = folder("nothing");
    let path = dir.join("a.db");
    let opened = std::sync::Arc::new(std::sync::Mutex::new(None));
    let platform = Meanwhile {
        inner: SystemPlatform::new(dir.join("devices")).unwrap(),
        meanwhile: std::sync::Mutex::new(Some(Box::new({
            let (path, opened) = (path.clone(), opened.clone());
            move || *opened.lock().unwrap() = Some(open(&path).map(drop).map_err(|e| e.kind()))
        }))),
    };
    Database::delete_database_file(&path, &platform).unwrap();
    // The open was refused, so the delete removed no file of a new database.
    assert_eq!(
        opened.lock().unwrap().take(),
        Some(Err(ErrorKind::DatabaseLocked))
    );
    assert!(!path.exists());
    // Only the empty lock file stays.
    assert_eq!(std::fs::metadata(lock_file(&path)).unwrap().len(), 0);
    open(&path).unwrap().close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_lock_file_with_something_in_it_is_left_as_it_is_and_named() {
    let dir = folder("planted");
    let path = dir.join("a.db");
    std::fs::write(lock_file(&path), b"not a lock").unwrap();
    let error = open(&path).map(drop).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Storage);
    assert!(error.to_string().contains("a.db-lock"), "{error}");
    assert!(error.to_string().contains("delete it"), "{error}");
    assert_eq!(std::fs::read(lock_file(&path)).unwrap(), b"not a lock");
    assert!(!path.exists());
    // A folder in its place is refused the same way.
    std::fs::remove_file(lock_file(&path)).unwrap();
    std::fs::create_dir(lock_file(&path)).unwrap();
    assert_eq!(
        open(&path).map(drop).map_err(|e| e.kind()),
        Err(ErrorKind::Storage)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A link in the folders above the database is followed, as macOS's `/var` is a link to
/// `/private/var`; a link in place of the lock file is not, and what it points to is left as
/// it is.
#[cfg(unix)]
#[test]
fn a_link_above_the_database_is_followed_and_one_in_place_of_the_lock_file_is_not() {
    let dir = folder("links");
    let real = dir.join("real");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, dir.join("through")).unwrap();
    let path = dir.join("through").join("a.db");
    let db = open(&path).unwrap();
    assert!(real.join("a.db-lock").exists());
    // The lock is the same whichever way the path goes.
    assert_eq!(
        open(&real.join("a.db")).map(drop).map_err(|e| e.kind()),
        Err(ErrorKind::DatabaseLocked)
    );
    db.close().unwrap();
    let elsewhere = dir.join("elsewhere");
    std::fs::write(&elsewhere, b"").unwrap();
    let path = dir.join("b.db");
    std::os::unix::fs::symlink(&elsewhere, lock_file(&path)).unwrap();
    let error = open(&path).map(drop).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Storage, "{error}");
    assert!(error.to_string().contains("b.db-lock"), "{error}");
    assert!(!path.exists());
    assert_eq!(std::fs::read(&elsewhere).unwrap(), b"");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn another_program_holding_the_lock_with_its_own_sqlite_refuses_the_open() {
    let dir = folder("other");
    let path = dir.join("a.db");
    open(&path).unwrap().close().unwrap();
    // As another program would take it: an exclusive transaction on the lock file.
    let other = rusqlite::Connection::open(lock_file(&path)).unwrap();
    other
        .query_row("PRAGMA locking_mode = EXCLUSIVE", [], |_| Ok(()))
        .unwrap();
    other.execute_batch("BEGIN EXCLUSIVE").unwrap();
    assert_eq!(
        open(&path).map(drop).map_err(|e| e.kind()),
        Err(ErrorKind::DatabaseLocked)
    );
    drop(other);
    open(&path).unwrap().close().unwrap();
    // The lock file is never written: it stays empty.
    assert_eq!(std::fs::metadata(lock_file(&path)).unwrap().len(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn of_opens_at_the_same_moment_exactly_one_succeeds() {
    for round in 0..10 {
        let dir = folder(&format!("race-{round}"));
        let path = dir.join("a.db");
        let start = std::sync::Arc::new(std::sync::Barrier::new(4));
        let tried = std::sync::Arc::new(std::sync::Barrier::new(4));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let path = path.clone();
                let (start, tried) = (std::sync::Arc::clone(&start), std::sync::Arc::clone(&tried));
                std::thread::spawn(move || {
                    start.wait();
                    let opened = open(&path);
                    // Held until every thread has tried, so none can open after it closes.
                    tried.wait();
                    opened.map(drop).map_err(|e| e.kind())
                })
            })
            .collect();
        let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        let won = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(won, 1, "round {round}: {results:?}");
        assert!(
            results
                .iter()
                .all(|r| r.is_ok() || *r == Err(ErrorKind::DatabaseLocked)),
            "{results:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Kills the child process when dropped, so a failing test leaves none behind.
struct Killed(std::process::Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn the_lock_of_a_killed_process_is_released() {
    let dir = folder("killed");
    let path = dir.join("a.db");
    let mut child = Killed(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "lock_child", "--nocapture", "--test-threads=1"])
            .env("CAIRNDB_LOCK_CHILD", &path)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let stdout = child.0.stdout.take().unwrap();
    let opened = BufReader::new(stdout)
        .lines()
        .map_while(Result::ok)
        // The test harness writes its own text before it on the line.
        .any(|line| line.ends_with("opened"));
    assert!(opened, "the child never opened the database");
    assert_eq!(
        open(&path).map(drop).map_err(|e| e.kind()),
        Err(ErrorKind::DatabaseLocked)
    );
    drop(child);
    // Nothing to delete by hand: the next open takes the lock.
    open(&path).unwrap().close().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The child of [`the_lock_of_a_killed_process_is_released`]: opens the database, says so, and
/// waits to be killed. Does nothing when run as a test.
#[test]
fn lock_child() {
    let Some(path) = std::env::var_os("CAIRNDB_LOCK_CHILD") else {
        return;
    };
    let _db = open(Path::new(&path)).unwrap();
    println!("opened");
    std::thread::sleep(std::time::Duration::from_secs(120));
}
