//! A backup of the database file put in place of the old one while the write-ahead log of a
//! crash is still beside it (`site/docs/core/copied-databases.md`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use cairndb::encryption::{
    Encryption, Key, Unlock, change_file_key, decrypt_database_file, encrypt_database_file,
};
use cairndb::{
    Checkpoint, Database, ErrorKind, Location, OpenOptions, Query, Schema, SystemPlatform, Value,
};
use serde_json::json;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "cairndb-restored-{}-{tag}-{}",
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
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn app_key(byte: u8) -> Encryption {
    Encryption::new(Unlock::app_key("main", Key::from_bytes([byte; 32])))
}

fn schema(version: u32) -> Schema {
    let mut fields = json!({
        "id": { "type": "string" }, "title": { "type": "string" }, "n": { "type": "integer" }
    });
    if version > 1 {
        fields["more"] = json!({ "type": "string" });
    }
    Schema::from_json(&json!({ "version": version, "collections": { "notes": {
        "primaryKey": "id", "fields": fields, "indexes": [["n"]]
    } } }))
    .unwrap()
}

fn open(dir: &TempDir, name: &str, encrypted: bool) -> cairndb::Result<Database> {
    open_at(dir, name, encrypted, 1)
}

/// Opens the database at a schema version, copying its log back every 50 pages.
fn open_at(dir: &TempDir, name: &str, encrypted: bool, version: u32) -> cairndb::Result<Database> {
    let schemas: Vec<Schema> = (1..=version).map(schema).collect();
    let mut options = OpenOptions::default().with_checkpoint(Checkpoint::new(50, None));
    if encrypted {
        options = options.with_file_layer(Box::new(app_key(1)));
    }
    Database::open_with(
        Location::File(&dir.file(name)),
        "notes",
        &schemas,
        Box::new(SystemPlatform::new(dir.file("device")).unwrap()),
        options,
    )
}

fn insert(db: &mut Database, from: i64, to: i64) {
    for n in from..to {
        insert_title(db, n, &"t".repeat(300));
    }
}

fn insert_title(db: &mut Database, n: i64, title: &str) {
    let note = BTreeMap::from([
        ("id".to_owned(), Value::from(format!("n{n:05}").as_str())),
        ("title".to_owned(), Value::from(title)),
        ("n".to_owned(), Value::Integer(n)),
    ]);
    db.insert("notes", &note).unwrap();
}

/// Copies the database's files at `from` to `to` while it is open, as a stop would leave them.
fn stop(dir: &TempDir, from: &str, to: &str) {
    for suffix in ["", "-wal", "-key"] {
        let source = dir.file(&format!("{from}{suffix}"));
        if source.exists() {
            std::fs::copy(&source, dir.file(&format!("{to}{suffix}"))).unwrap();
        }
    }
}

fn count(db: &Database) -> u64 {
    db.check_derived_tables().unwrap();
    db.count("notes", &Query::parse("{}").unwrap()).unwrap()
}

/// Leaves `b.db`, a backup of 50 notes, beside the log of a crash at 250 notes, and `c.db`, the
/// database as the crash left it. Returns the backup.
fn backup_beside_log(dir: &TempDir, encrypted: bool) -> Vec<u8> {
    let mut db = open(dir, "a.db", encrypted).unwrap();
    insert(&mut db, 0, 50);
    db.close().unwrap();
    let backup = std::fs::read(dir.file("a.db")).unwrap();
    let mut db = open(dir, "a.db", encrypted).unwrap();
    insert(&mut db, 50, 249);
    // It adds pages, so the log holds page 1, where the count of pages is.
    insert_title(&mut db, 249, &"t".repeat(20_000));
    stop(dir, "a.db", "b.db");
    stop(dir, "a.db", "c.db");
    db.close().unwrap();
    std::fs::write(dir.file("b.db"), &backup).unwrap();
    backup
}

/// The backup is refused while the crash's log is beside it, with every file left as it was, and
/// opens once the log is moved away.
#[test]
fn a_backup_beside_the_log_of_a_crash_is_refused() {
    for encrypted in [false, true] {
        let dir = TempDir::new("refused");
        let backup = backup_beside_log(&dir, encrypted);
        let log = std::fs::read(dir.file("b.db-wal")).unwrap();

        // The crashed database itself opens.
        let db = open(&dir, "c.db", encrypted).unwrap();
        assert_eq!(count(&db), 250);
        db.close().unwrap();

        for _ in 0..2 {
            let error = open(&dir, "b.db", encrypted).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Storage, "{error}");
            assert!(
                error.to_string().contains("do not belong together"),
                "{error}"
            );
            assert_eq!(std::fs::read(dir.file("b.db")).unwrap(), backup);
            assert_eq!(std::fs::read(dir.file("b.db-wal")).unwrap(), log);
        }
        std::fs::rename(dir.file("b.db-wal"), dir.file("moved")).unwrap();
        let db = open(&dir, "b.db", encrypted).unwrap();
        assert_eq!(count(&db), 50);
        db.close().unwrap();
    }
}

/// Turning encryption on or off and changing the file key refuse such a backup too, before the
/// log is copied into it, and leave every file as it was.
#[test]
fn a_change_of_encryption_refuses_a_backup_beside_the_log_of_a_crash() {
    for change in ["on", "off", "key"] {
        let encrypted = change != "on";
        let dir = TempDir::new("change");
        backup_beside_log(&dir, encrypted);
        let read = |suffix: &str| std::fs::read(dir.file(&format!("b.db{suffix}"))).ok();
        let files = || ["", "-wal", "-key"].map(read);
        let before = files();
        let path = dir.file("b.db");
        let platform = SystemPlatform::new(dir.file("device")).unwrap();
        let error = match change {
            "on" => encrypt_database_file(&path, "notes", &platform, &app_key(1)),
            "off" => decrypt_database_file(&path, &platform, &app_key(1)),
            _ => change_file_key(&path, &platform, &app_key(1), &app_key(2)),
        }
        .unwrap_err();
        assert!(files() == before, "{change}: a file changed ({error})");
        assert_eq!(error.kind(), ErrorKind::Storage, "{change}: {error}");
        assert!(
            error.to_string().contains("do not belong together"),
            "{change}: {error}"
        );
        assert!(!dir.file("b.db.next").exists() && !dir.file("b.db.next-key").exists());
    }
}

/// A database file cut to nothing beside a log with writes, which may be the only copy of the
/// data: SQLite deletes such a log at its first read. Opening, deleting and every change of
/// encryption refuse before that, and leave every file as it was.
#[test]
fn an_empty_file_beside_a_log_with_writes_is_refused_and_keeps_the_log() {
    for call in [
        "open",
        "open sealed",
        "delete",
        "delete sealed",
        "on",
        "off",
        "key",
    ] {
        let encrypted = !["on", "open", "delete"].contains(&call);
        let dir = TempDir::new("empty");
        backup_beside_log(&dir, encrypted);
        let path = dir.file("b.db");
        std::fs::write(&path, b"").unwrap();
        let read = |suffix: &str| std::fs::read(dir.file(&format!("b.db{suffix}"))).ok();
        let files = || ["", "-wal", "-key"].map(read);
        let before = files();
        assert!(before[1].as_ref().is_some_and(|log| log.len() > 4096));
        let platform = SystemPlatform::new(dir.file("device")).unwrap();
        let result = match call {
            "on" => encrypt_database_file(&path, "notes", &platform, &app_key(1)),
            "off" => decrypt_database_file(&path, &platform, &app_key(1)),
            "key" => change_file_key(&path, &platform, &app_key(1), &app_key(2)),
            "open" | "open sealed" => open(&dir, "b.db", encrypted).map(drop),
            _ => Database::delete_database_file(&path, &platform),
        };
        assert!(files() == before, "{call}: a file changed ({result:?})");
        let error = result.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidValue, "{call}: {error}");
    }
}

/// A database that cannot be opened can still be deleted.
#[test]
fn a_backup_beside_the_log_of_a_crash_is_deleted() {
    for encrypted in [false, true] {
        let dir = TempDir::new("delete");
        backup_beside_log(&dir, encrypted);
        let platform = SystemPlatform::new(dir.file("device")).unwrap();
        Database::delete_database_file(&dir.file("b.db"), &platform).unwrap();
        for suffix in ["", "-wal", "-key"] {
            assert!(!dir.file(&format!("b.db{suffix}")).exists(), "{suffix}");
        }
    }
}

/// A stop after any commit, from the first on, leaves files that open: with checkpoints every
/// few pages, and across a schema move.
#[test]
fn a_stop_after_any_commit_leaves_a_database_that_opens() {
    for encrypted in [false, true] {
        let dir = TempDir::new("stops");
        let mut notes = 0;
        for session in 0..4 {
            let mut db = open_at(&dir, "a.db", encrypted, 1 + session / 2).unwrap();
            for step in 0..15 {
                insert(&mut db, notes, notes + 1 + step % 3);
                notes += 1 + step % 3;
                stop(&dir, "a.db", "b.db");
                let stopped = open_at(&dir, "b.db", encrypted, 2).unwrap();
                assert_eq!(i64::try_from(count(&stopped)).unwrap(), notes);
                stopped.close().unwrap();
            }
            db.close().unwrap();
        }
    }
}
