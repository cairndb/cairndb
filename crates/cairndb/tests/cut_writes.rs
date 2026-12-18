//! A database whose files a kill left part-way through a write, made again exactly, step by
//! step, instead of by random kills: a checkpoint cut off part-way after a schema move, and a
//! create cut off while it commits. SQLite repairs both when it opens the database: from the
//! write-ahead log, or by rolling back the journal. The check that the file is a CairnDB
//! database, which runs before that, must not refuse it (`spec/data-model.md` section 2), and
//! deleting it must work too.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use cairndb::serde_json::json;
use cairndb::{
    Database, ErrorKind, Location, Query, Record, Schema, SystemPlatform, TestPlatform, Value,
};

/// A folder in the system's temporary folder, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "cairndb-cut-{}-{tag}-{}",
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

/// Version `version` of the schema: each version from 2 on adds a field with an index and a
/// collection, so each move changes SQLite's list of tables.
fn schema(version: u32) -> Schema {
    let mut fields = json!({ "id": { "type": "string" }, "title": { "type": "string" } });
    let mut indexes = vec![json!(["title"])];
    let mut collections = serde_json::Map::new();
    for v in 2..=version {
        fields[format!("f{v}")] = json!({ "type": "string" });
        indexes.push(json!([format!("f{v}")]));
        collections.insert(
            format!("more{v}"),
            json!({ "primaryKey": "id", "fields": { "id": { "type": "string" } } }),
        );
    }
    collections.insert(
        "notes".to_owned(),
        json!({ "primaryKey": "id", "fields": fields, "indexes": indexes }),
    );
    Schema::from_json(&json!({ "version": version, "collections": collections })).unwrap()
}

fn schemas(newest: u32) -> Vec<Schema> {
    (1..=newest).map(schema).collect()
}

fn open(path: &Path, devices: &Path, newest: u32) -> cairndb::Result<Database> {
    Database::open(
        Location::File(path),
        "cut",
        &schemas(newest),
        Box::new(SystemPlatform::new(devices)?),
    )
}

fn notes(db: &Database) -> Vec<Record> {
    db.find("notes", &Query::parse("{}").unwrap())
        .unwrap()
        .records
}

/// `path` with `suffix` added to its name.
fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}{suffix}", path.display()))
}

fn copy_folder(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            copy_folder(&entry.path(), &to.join(entry.file_name()));
        } else {
            std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }
}

/// Writes `pages` (page number, bytes) into the file at `path`, as a checkpoint does.
fn write_pages(path: &Path, page_size: usize, pages: &[(u32, Vec<u8>)]) {
    use std::io::{Seek, SeekFrom, Write};
    let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    for (page, bytes) in pages {
        let offset = u64::from(page - 1) * page_size as u64;
        file.seek(SeekFrom::Start(offset)).unwrap();
        file.write_all(bytes).unwrap();
    }
    file.sync_all().unwrap();
}

/// The pages of the last commit in the write-ahead log `wal`, in page order, with its page
/// size. Frames of an earlier generation of the log (other salts) are skipped.
fn committed_pages(wal: &[u8]) -> (usize, Vec<(u32, Vec<u8>)>) {
    let word = |at: usize| u32::from_be_bytes(wal[at..at + 4].try_into().unwrap());
    let page_size = word(8) as usize;
    let salts = &wal[16..24];
    let mut frames = BTreeMap::new();
    let mut committed = BTreeMap::new();
    let mut at = 32;
    while at + 24 + page_size <= wal.len() && &wal[at + 8..at + 16] == salts {
        frames.insert(word(at), wal[at + 24..at + 24 + page_size].to_vec());
        if word(at + 4) != 0 {
            committed.clone_from(&frames);
        }
        at += 24 + page_size;
    }
    (page_size, committed.into_iter().collect())
}

/// Whether the main file at `path`, read alone as an immutable read does (its log and journal
/// ignored), shows the table `table`.
fn shows_alone(path: &Path, table: &str) -> bool {
    let uri = format!(
        "file:{}?immutable=1",
        path.display().to_string().replace('\\', "/")
    );
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        uri,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    ) else {
        return false;
    };
    conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE name = ?1",
        [table],
        |r| r.get::<_, i64>(0),
    )
    .is_ok_and(|n| n == 1)
}

#[test]
fn a_checkpoint_cut_off_after_a_schema_move_opens_and_deletes() {
    let dir = TempDir::new("checkpoint");
    let base = dir.file("base");
    std::fs::create_dir_all(&base).unwrap();
    let path = base.join("db.sqlite");
    let devices = base.join("devices");
    let mut db = open(&path, &devices, 1).unwrap();
    for i in 0..40 {
        let note = BTreeMap::from([
            ("id".to_owned(), Value::from(format!("n{i:02}"))),
            ("title".to_owned(), Value::from("x".repeat(300))),
        ]);
        db.insert("notes", &note).unwrap();
    }
    db.close().unwrap();
    // The move to version 4 stays in the log: the files are copied while the database is open,
    // as a kill right after the move leaves them.
    let db = open(&path, &devices, 4).unwrap();
    let expected = notes(&db);
    assert_eq!(expected.len(), 40);
    let left = dir.file("left");
    std::fs::create_dir_all(&left).unwrap();
    for name in ["db.sqlite", "db.sqlite-wal"] {
        std::fs::copy(base.join(name), left.join(name)).unwrap();
    }
    db.close().unwrap();
    copy_folder(&devices, &left.join("devices"));
    let wal = std::fs::read(suffixed(&left.join("db.sqlite"), "-wal")).unwrap();
    let (page_size, pages) = committed_pages(&wal);
    assert!(pages.len() > 2, "the move is in the log");

    // A checkpoint cut off after each of its page writes.
    let mut unreadable = 0;
    for cut in 1..pages.len() {
        for delete in [false, true] {
            let torn = dir.file(&format!("torn-{cut}-{delete}"));
            copy_folder(&left, &torn);
            let path = torn.join("db.sqlite");
            write_pages(&path, page_size, &pages[..cut]);
            if !delete && !shows_alone(&path, "cairn_meta") {
                unreadable += 1;
            }
            let devices = torn.join("devices");
            if delete {
                Database::delete_database_file(&path, &SystemPlatform::new(&devices).unwrap())
                    .unwrap_or_else(|e| panic!("cut after {cut} pages: deleting: {e}"));
                assert!(!path.exists() && !suffixed(&path, "-wal").exists());
            } else {
                let db = open(&path, &devices, 4)
                    .unwrap_or_else(|e| panic!("cut after {cut} pages: opening: {e}"));
                assert_eq!(notes(&db), expected, "cut after {cut} pages");
                db.close().unwrap();
                // A platform that reads no file, but says whether one is there, too.
                std::fs::copy(left.join("db.sqlite"), &path).unwrap();
                std::fs::copy(left.join("db.sqlite-wal"), suffixed(&path, "-wal")).unwrap();
                write_pages(&path, page_size, &pages[..cut]);
                assert!(suffixed(&path, "-wal").exists());
                let db = Database::open(
                    Location::File(&path),
                    "cut",
                    &schemas(4),
                    Box::new(
                        TestPlatform::new(1_000, 9)
                            .with_file_checker(|file: &Path| Ok(file.exists())),
                    ),
                )
                .unwrap_or_else(|e| {
                    panic!("cut after {cut} pages: opening on a test platform: {e}")
                });
                assert_eq!(notes(&db), expected, "cut after {cut} pages");
                db.close().unwrap();
            }
            let _ = std::fs::remove_dir_all(&torn);
        }
    }
    // The cuts include main files that SQLite cannot read without their log.
    assert!(unreadable > 0, "no cut left a main file unreadable alone");
}

/// A rollback journal's header, one sector long, as SQLite has synced it before it writes the
/// database file: no page records (`nRec` 0), and the file's size in pages when the
/// transaction began. A transaction on an empty file (a create) has size 0 and puts no page back.
fn journal(page_size: u32, pages_before: u32) -> Vec<u8> {
    let mut journal = vec![0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
    for word in [0, 0x5eed_1234, pages_before, 512, page_size] {
        journal.extend_from_slice(&u32::to_be_bytes(word));
    }
    journal.resize(512, 0);
    journal
}

#[test]
fn a_create_cut_off_while_it_commits_opens_and_deletes() {
    let dir = TempDir::new("create");
    let whole = dir.file("whole.sqlite");
    let devices = dir.file("devices");
    open(&whole, &devices, 4).unwrap().close().unwrap();
    // The file as the create's commit writes it: in rollback-journal mode.
    let conn = rusqlite::Connection::open(&whole).unwrap();
    conn.query_row("PRAGMA journal_mode = DELETE", [], |_| Ok(()))
        .unwrap();
    drop(conn);
    let bytes = std::fs::read(&whole).unwrap();
    let page_size = match u16::from_be_bytes([bytes[16], bytes[17]]) {
        1 => 65_536,
        size => usize::from(size),
    };
    let pages = bytes.len() / page_size;
    assert!(pages > 2);

    let mut unreadable = 0;
    // From nothing of the main file written to all of it: the journal is there in each.
    for cut in 0..=pages {
        for delete in [false, true] {
            let torn = TempDir::new("create-torn");
            let path = torn.file("db.sqlite");
            std::fs::write(&path, &bytes[..cut * page_size]).unwrap();
            std::fs::write(
                suffixed(&path, "-journal"),
                journal(u32::try_from(page_size).unwrap(), 0),
            )
            .unwrap();
            if !delete && !shows_alone(&path, "cairn_meta") {
                unreadable += 1;
            }
            let devices = torn.file("devices");
            if delete && cut == 0 {
                // Nothing of the database reached the file: it cannot be told from another
                // app's empty file, so deleting refuses it and changes nothing.
                let before = contents(&torn.0);
                let deleted =
                    Database::delete_database_file(&path, &SystemPlatform::new(&devices).unwrap());
                assert_eq!(deleted.map_err(|e| e.kind()), Err(ErrorKind::InvalidValue));
                assert!(contents(&torn.0) == before, "the files changed");
            } else if delete {
                Database::delete_database_file(&path, &SystemPlatform::new(&devices).unwrap())
                    .unwrap_or_else(|e| panic!("cut after {cut} pages: deleting: {e}"));
                // The lock file stays (`spec/encryption.md` section 5.6).
                assert_eq!(
                    torn.names(),
                    ["db.sqlite-lock", "devices"],
                    "cut after {cut} pages"
                );
            } else {
                // Nothing was committed: a new, empty database.
                let db = open(&path, &devices, 4)
                    .unwrap_or_else(|e| panic!("cut after {cut} pages: opening: {e}"));
                assert_eq!(notes(&db), Vec::<Record>::new(), "cut after {cut} pages");
                db.close().unwrap();
            }
        }
    }
    assert!(unreadable > 0, "no cut left a main file unreadable alone");
}

/// The bytes of every file in the folder, by name (folders left out).
/// The files in `dir` and their bytes, but for lock files: opening or deleting a database file
/// takes its lock first, which makes an empty `<name>-lock` beside it (ADR 0013).
fn contents(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(Result::unwrap)
        .filter(|e| e.file_type().unwrap().is_file())
        .filter(|e| !e.file_name().to_string_lossy().ends_with("-lock"))
        .map(|e| {
            (
                e.file_name().into_string().unwrap(),
                std::fs::read(e.path()).unwrap(),
            )
        })
        .collect()
}

#[test]
fn another_apps_database_cut_off_part_way_is_refused_and_left_as_it_is() {
    let dir = TempDir::new("foreign");
    let live = dir.file("live.sqlite");
    let conn = rusqlite::Connection::open(&live).unwrap();
    conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
        .unwrap();
    conn.execute_batch(
        "PRAGMA wal_autocheckpoint = 0;
         CREATE TABLE notes (body TEXT);
         INSERT INTO notes VALUES ('kept');",
    )
    .unwrap();
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    // Enough new tables that the list of tables takes more pages, all in the log.
    for i in 0..60 {
        conn.execute_batch(&format!(
            "CREATE TABLE t{i} (a TEXT, b TEXT, c TEXT); CREATE INDEX t{i}_a ON t{i} (a, b, c);"
        ))
        .unwrap();
    }
    let left = dir.file("left");
    std::fs::create_dir_all(&left).unwrap();
    for suffix in ["", "-wal"] {
        std::fs::copy(
            suffixed(&live, suffix),
            suffixed(&left.join("db.sqlite"), suffix),
        )
        .unwrap();
    }
    drop(conn);
    let wal = std::fs::read(left.join("db.sqlite-wal")).unwrap();
    let (page_size, pages) = committed_pages(&wal);

    let mut unreadable = 0;
    for cut in 1..pages.len() {
        let torn = dir.file(&format!("torn-{cut}"));
        copy_folder(&left, &torn);
        let path = torn.join("db.sqlite");
        write_pages(&path, page_size, &pages[..cut]);
        if !shows_alone(&path, "notes") {
            unreadable += 1;
        }
        let before = contents(&torn);
        let devices = dir.file("devices");
        let opened = open(&path, &devices, 1).map(drop);
        assert_eq!(
            opened.map_err(|e| e.kind()),
            Err(ErrorKind::InvalidValue),
            "cut after {cut} pages: opening"
        );
        let deleted =
            Database::delete_database_file(&path, &SystemPlatform::new(&devices).unwrap());
        assert_eq!(
            deleted.map_err(|e| e.kind()),
            Err(ErrorKind::InvalidValue),
            "cut after {cut} pages: deleting"
        );
        assert!(
            contents(&torn) == before,
            "cut after {cut} pages: the files changed"
        );
        // Journals beside it: one that would put pages back, a create's beside a log (CairnDB
        // creates before it turns WAL mode on), and a create's header cut short, which SQLite
        // does not play back. None makes the log be read, or the file be taken; and the
        // connections that refuse it do not copy its log into it as they close.
        let size = u32::try_from(page_size).unwrap();
        for (name, bytes) in [
            ("puts pages back", journal(size, 1)),
            ("a create's", journal(size, 0)),
            ("cut short", journal(size, 0)[..20].to_vec()),
            ("a sector SQLite reads no header from", {
                let mut bytes = journal(size, 0);
                bytes[20..24].copy_from_slice(&256_u32.to_be_bytes());
                bytes.truncate(256);
                bytes
            }),
        ] {
            std::fs::write(torn.join("db.sqlite-journal"), bytes).unwrap();
            let before = contents(&torn);
            assert!(open(&path, &devices, 1).is_err(), "{name}: cut after {cut}");
            let deleted =
                Database::delete_database_file(&path, &SystemPlatform::new(&devices).unwrap());
            assert!(deleted.is_err(), "{name}: cut after {cut}");
            assert!(
                contents(&torn) == before,
                "{name}: cut after {cut} pages: the files changed"
            );
        }
        let _ = std::fs::remove_dir_all(&torn);
    }
    assert!(unreadable > 0, "no cut left a main file unreadable alone");
}

#[test]
fn an_empty_file_is_not_deleted() {
    let dir = TempDir::new("empty");
    let path = dir.file("app.lock");
    std::fs::write(&path, b"").unwrap();
    // With an empty journal beside it, the journal stays too.
    std::fs::write(suffixed(&path, "-journal"), b"").unwrap();
    let deleted =
        Database::delete_database_file(&path, &SystemPlatform::new(dir.file("devices")).unwrap());
    assert_eq!(deleted.map_err(|e| e.kind()), Err(ErrorKind::InvalidValue));
    assert!(path.exists() && suffixed(&path, "-journal").exists());
}

#[test]
fn another_apps_database_open_in_that_app_is_refused_as_not_cairndb() {
    let dir = TempDir::new("live");
    let path = dir.file("other.sqlite");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
        .unwrap();
    conn.execute_batch("CREATE TABLE notes (body TEXT); INSERT INTO notes VALUES ('kept');")
        .unwrap();
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    conn.execute("INSERT INTO notes VALUES ('in the log')", [])
        .unwrap();
    // The other app keeps its connection open, so its log holds writes and the file its lock.
    let devices = dir.file("devices");
    assert_eq!(
        open(&path, &devices, 1).map(drop).map_err(|e| e.kind()),
        Err(ErrorKind::InvalidValue)
    );
    assert_eq!(
        Database::delete_database_file(&path, &SystemPlatform::new(&devices).unwrap())
            .map_err(|e| e.kind()),
        Err(ErrorKind::InvalidValue)
    );
    drop(conn);
}

#[test]
fn a_create_journal_beside_another_apps_file_changes_nothing() {
    let dir = TempDir::new("planted");
    // Another app's database in rollback-journal mode, and an empty file of another app.
    let other = dir.file("other.sqlite");
    let conn = rusqlite::Connection::open(&other).unwrap();
    conn.execute_batch("CREATE TABLE notes (body TEXT); INSERT INTO notes VALUES ('kept');")
        .unwrap();
    drop(conn);
    let empty = dir.file("app.lock");
    std::fs::write(&empty, b"").unwrap();
    let create = journal(4096, 0);
    // The same journal with bytes after its header, as a super-journal's name would put there.
    let mut named = create.clone();
    named[500..504].copy_from_slice(b"name");
    let devices = dir.file("devices");
    for (name, bytes) in [
        ("a create's", &create),
        ("with bytes after its header", &named),
    ] {
        std::fs::write(suffixed(&other, "-journal"), bytes).unwrap();
        std::fs::write(suffixed(&empty, "-journal"), bytes).unwrap();
        let before = contents(&dir.0);
        assert_eq!(
            open(&other, &devices, 1).map(drop).map_err(|e| e.kind()),
            Err(ErrorKind::InvalidValue),
            "{name}: opening"
        );
        for path in [&other, &empty] {
            assert_eq!(
                Database::delete_database_file(path, &SystemPlatform::new(&devices).unwrap())
                    .map_err(|e| e.kind()),
                Err(ErrorKind::InvalidValue),
                "{name}: deleting {}",
                path.display()
            );
        }
        assert!(contents(&dir.0) == before, "{name}: the files changed");
    }
}
