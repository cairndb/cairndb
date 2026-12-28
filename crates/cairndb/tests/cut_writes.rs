//! A database whose files a kill left part-way through a write, made again exactly, step by
//! step, instead of by random kills: a checkpoint cut off part-way after a schema move. SQLite
//! repairs it from the write-ahead log when it opens the database. The check that the file is a
//! CairnDB database, which runs before that, must not refuse it (`spec/data-model.md` section
//! 2), and deleting it must work too. (`every_cut.rs` cuts off a create.)
//!
//! And journals beside files they do not belong to, and another app's files cut off part-way:
//! these are refused and left as they are.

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

/// A rollback journal of one transaction, as SQLite has synced it before it writes the database
/// file: its header, a sector of 512 bytes, then `records`, each a page number and the page as
/// it was. The file had `pages_before` pages when the transaction began. One on an empty file
/// has 0 and no records.
fn journal(page_size: u32, pages_before: u32, records: &[(u32, &[u8])]) -> Vec<u8> {
    let start = 0x5eed_1234_u32;
    let count = u32::try_from(records.len()).unwrap();
    let mut journal = vec![0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
    for word in [count, start, pages_before, 512, page_size] {
        journal.extend_from_slice(&word.to_be_bytes());
    }
    journal.resize(512, 0);
    for (number, page) in records {
        journal.extend_from_slice(&number.to_be_bytes());
        journal.extend_from_slice(page);
        let sum = page
            .iter()
            .rev()
            .skip(199)
            .step_by(200)
            .fold(start, |sum, &byte| sum.wrapping_add(byte.into()));
        journal.extend_from_slice(&sum.to_be_bytes());
    }
    journal
}

/// Page 1 of a new database file once incremental vacuum is set, before it holds a table: what
/// CairnDB's first commit writes.
fn empty_page_one(dir: &TempDir) -> Vec<u8> {
    let path = dir.file("empty-page.sqlite");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA page_size = 4096; PRAGMA auto_vacuum = INCREMENTAL")
        .unwrap();
    drop(conn);
    let page = std::fs::read(&path).unwrap();
    assert_eq!(page.len(), 4096);
    std::fs::remove_file(&path).unwrap();
    page
}

/// `file` with its change counter set to `counter`, as a copy made another way may have it.
fn with_counter(file: &[u8], counter: u32) -> Vec<u8> {
    let mut file = file.to_vec();
    file[24..28].copy_from_slice(&counter.to_be_bytes());
    file[92..96].copy_from_slice(&counter.to_be_bytes());
    file
}

/// The file of a closed database with three notes, in WAL mode.
fn with_three_notes(dir: &TempDir, devices: &Path) -> Vec<u8> {
    let path = dir.file("whole.sqlite");
    let mut db = open(&path, devices, 1).unwrap();
    for n in 0..3 {
        let note = BTreeMap::from([("id".to_owned(), Value::from(format!("n{n}")))]);
        db.insert("notes", &note).unwrap();
    }
    db.close().unwrap();
    std::fs::read(&path).unwrap()
}

/// A whole database with notes in it, put in the place of one whose create was cut off, whose
/// journal was left: SQLite would play that journal back into it and lose the notes.
#[test]
fn a_journal_of_another_database_beside_a_whole_one_is_refused_and_loses_nothing() {
    let dir = TempDir::new("stale");
    let devices = dir.file("devices");
    let whole = with_three_notes(&dir, &devices);
    assert_eq!(whole[18], 2, "in WAL mode");
    let pages = u32::try_from(whole.len() / 4096).unwrap();

    // Page 1 of a database of 26 pages in rollback-journal mode, with fewer tables.
    let older = |counter| {
        let mut page = with_counter(&whole[..4096], counter);
        page[18..20].copy_from_slice(&[1, 1]);
        page[28..32].copy_from_slice(&26_u32.to_be_bytes());
        page[40..44].copy_from_slice(&20_u32.to_be_bytes());
        page
    };
    let empty = empty_page_one(&dir);
    let foreign = dir.file("foreign.sqlite");
    let conn = rusqlite::Connection::open(&foreign).unwrap();
    conn.execute_batch("CREATE TABLE other (x)").unwrap();
    drop(conn);
    let foreign = std::fs::read(&foreign).unwrap();
    // The same database before a write that changed another page: page 1 alone does not tell.
    let mut written = whole[4096..8192].to_vec();
    written[4000] ^= 1;
    let journals = [
        ("of the first commit", journal(4096, 0, &[])),
        (
            "of the commit of the tables",
            journal(4096, 1, &[(1, &empty)]),
        ),
        ("of another app", journal(4096, 2, &[(1, &foreign[..4096])])),
        (
            "of a create's last commits",
            journal(4096, 26, &[(1, &older(2))]),
        ),
        (
            "of another database in use",
            journal(4096, 26, &[(1, &older(9_000))]),
        ),
        (
            "of a write to the same database",
            journal(4096, pages, &[(1, &whole[..4096]), (2, &written)]),
        ),
        (
            "without page 1",
            journal(4096, pages, &[(2, &whole[4096..8192])]),
        ),
    ];
    let path = dir.file("db.sqlite");
    let counter = u32::from_be_bytes(whole[24..28].try_into().unwrap());
    // The next counter after each journal's, and the same.
    for counter in [counter, 1, 2, 3] {
        for (name, journal) in &journals {
            let what = format!("counter {counter}, a journal {name}");
            std::fs::write(&path, with_counter(&whole, counter)).unwrap();
            std::fs::write(suffixed(&path, "-journal"), journal).unwrap();
            let before = contents(&dir.0);
            let error = open(&path, &devices, 1).map(drop).expect_err(&what);
            assert_eq!(error.kind(), ErrorKind::Storage, "{what}: {error}");
            // It names the journal, and asks to keep both files: it may be the only copy of
            // something.
            for text in ["-journal", "Nothing was changed", "Keep both files"] {
                assert!(error.to_string().contains(text), "{what}: {error}");
            }
            assert!(contents(&dir.0) == before, "{what}: the files changed");
            // The database is whole without it.
            std::fs::remove_file(suffixed(&path, "-journal")).unwrap();
            let db = open(&path, &devices, 1).unwrap();
            assert_eq!(notes(&db).len(), 3, "{what}");
            db.close().unwrap();
            // Deleting goes on: the file is plainly a CairnDB database.
            std::fs::write(&path, with_counter(&whole, counter)).unwrap();
            std::fs::write(suffixed(&path, "-journal"), journal).unwrap();
            Database::delete_database_file(&path, &SystemPlatform::new(&devices).unwrap())
                .unwrap_or_else(|e| panic!("{what}: deleting: {e}"));
            assert!(!path.exists() && !suffixed(&path, "-journal").exists());
        }
    }
    // Beside the log of a crash, too.
    let live = dir.file("live.sqlite");
    let mut db = open(&live, &devices, 1).unwrap();
    let note = BTreeMap::from([("id".to_owned(), Value::from("in the log"))]);
    db.insert("notes", &note).unwrap();
    for suffix in ["", "-wal"] {
        std::fs::copy(suffixed(&live, suffix), suffixed(&path, suffix)).unwrap();
    }
    db.close().unwrap();
    for (name, journal) in &journals {
        std::fs::write(suffixed(&path, "-journal"), journal).unwrap();
        let before = contents(&dir.0);
        let opened = open(&path, &devices, 1).map(drop);
        assert_eq!(
            opened.map_err(|e| e.kind()),
            Err(ErrorKind::Storage),
            "{name}"
        );
        assert!(contents(&dir.0) == before, "{name}: the files changed");
    }
}

/// The journal of the change to WAL mode, the one journal that a whole database in WAL mode can
/// have of its own: it opens with every note, and it is deleted.
#[test]
fn the_journal_of_the_change_to_wal_mode_is_played_back() {
    let dir = TempDir::new("mode");
    let devices = dir.file("devices");
    let whole = with_three_notes(&dir, &devices);
    let pages = u32::try_from(whole.len() / 4096).unwrap();
    let counter = u32::from_be_bytes(whole[24..28].try_into().unwrap());
    let mut before = with_counter(&whole[..4096], counter - 1);
    before[18..20].copy_from_slice(&[1, 1]);
    // A device whose sectors are larger than a page has SQLite keep the next pages, too.
    let one = [(1, &before[..])];
    let two = [(1, &before[..]), (2, &whole[4096..8192])];
    let path = dir.file("db.sqlite");
    for records in [&one[..], &two] {
        for delete in [false, true] {
            std::fs::write(&path, &whole).unwrap();
            std::fs::write(suffixed(&path, "-journal"), journal(4096, pages, records)).unwrap();
            if delete {
                let platform = SystemPlatform::new(&devices).unwrap();
                Database::delete_database_file(&path, &platform).unwrap();
                assert!(!path.exists());
            } else {
                let db = open(&path, &devices, 1).unwrap();
                assert_eq!(notes(&db).len(), 3);
                db.close().unwrap();
            }
        }
    }
}

/// A kill before a journal holds a whole page, where SQLite does not wait for the device: its
/// header is there and counts its pages by its size. It puts nothing back, so the file is as good
/// as without it: a whole database (another tool was taking it out of WAL mode), or the empty page
/// 1 of a create.
#[test]
fn a_journal_with_no_whole_page_changes_nothing() {
    let dir = TempDir::new("begun");
    let devices = dir.file("devices");
    let whole = with_three_notes(&dir, &devices);
    let empty = empty_page_one(&dir);
    let path = dir.file("db.sqlite");
    for (file, held) in [(&whole, 3), (&empty, 0)] {
        let pages = u32::try_from(file.len() / 4096).unwrap();
        let mut begun = journal(4096, pages, &[(1, &file[..4096])]);
        begun[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
        for length in [20, 512, 516, 4000] {
            std::fs::write(&path, file).unwrap();
            std::fs::write(suffixed(&path, "-journal"), &begun[..length]).unwrap();
            let db = open(&path, &devices, 1)
                .unwrap_or_else(|e| panic!("{held} notes, {length} bytes: {e}"));
            assert_eq!(notes(&db).len(), held, "{length} bytes");
            db.close().unwrap();
        }
    }
}

/// Another app's file that SQLite cannot read, for one damaged byte or a statement of a newer
/// SQLite, beside a journal whose page 1 names CairnDB's tables: the journal alone does not make
/// the file CairnDB's.
#[test]
fn a_cairndb_journal_beside_another_apps_unreadable_file_changes_nothing() {
    let dir = TempDir::new("unreadable");
    let devices = dir.file("devices");
    let whole = with_three_notes(&dir, &devices);
    let all: Vec<(u32, &[u8])> = (1..).zip(whole.chunks(4096)).collect();
    let pages = u32::try_from(all.len()).unwrap();
    let path = dir.file("db.sqlite");
    for damaged in [true, false] {
        let _ = std::fs::remove_file(&path);
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE invoices (id INTEGER PRIMARY KEY, text TEXT);
             WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 600)
             INSERT INTO invoices (text) SELECT printf('kept %01000d', i) FROM n;
             CREATE VIEW v AS SELECT 'cairn_meta';",
        )
        .unwrap();
        if !damaged {
            conn.execute_batch(
                "PRAGMA writable_schema = ON;
                 UPDATE sqlite_master SET sql = sql || ' NEWER SYNTAX' WHERE name = 'v';",
            )
            .unwrap();
        }
        drop(conn);
        let mut file = std::fs::read(&path).unwrap();
        // It has every page that the journal's list of tables names.
        assert!(file.len() > whole.len());
        if damaged {
            // The kind of page 1.
            file[100] = 0x77;
        }
        // Whatever the counters say.
        for (records, before) in [(&all[..], pages), (&all[..1], 1)] {
            for counter in [4, 5, 77] {
                let first = with_counter(&whole[..4096], 4);
                let mut records = records.to_vec();
                records[0].1 = &first;
                std::fs::write(&path, with_counter(&file, counter)).unwrap();
                std::fs::write(suffixed(&path, "-journal"), journal(4096, before, &records))
                    .unwrap();
                let files = contents(&dir.0);
                assert!(open(&path, &devices, 1).is_err());
                let platform = SystemPlatform::new(&devices).unwrap();
                assert!(Database::delete_database_file(&path, &platform).is_err());
                assert!(contents(&dir.0) == files, "the files changed");
            }
        }
    }
}

/// A CairnDB database that SQLite cannot read, beside a journal of another CairnDB database, or
/// of another moment of the same one: both list `cairn_meta`, but they are not of one commit. It
/// is refused, and the journal is not played back into it.
#[test]
fn a_journal_of_another_commit_beside_a_damaged_database_changes_nothing() {
    let dir = TempDir::new("commit");
    let devices = dir.file("devices");
    let whole = with_three_notes(&dir, &devices);
    let pages = u32::try_from(whole.len() / 4096).unwrap();
    // Cut short: the list of tables goes on in pages that are not there.
    let damaged = with_counter(&whole[..4 * 4096], 77);
    let path = dir.file("db.sqlite");
    for (name, counter, journal_pages) in [
        ("two commits older", 75, pages),
        ("a commit later", 78, pages),
        (
            "the last commit's, of a file of another size",
            76,
            pages - 1,
        ),
    ] {
        let first = with_counter(&whole[..4096], counter);
        let journal = journal(4096, journal_pages, &[(1, &first)]);
        std::fs::write(&path, &damaged).unwrap();
        std::fs::write(suffixed(&path, "-journal"), journal).unwrap();
        assert!(!shows_alone(&path, "cairn_meta"), "{name}: it reads");
        let before = contents(&dir.0);
        assert!(open(&path, &devices, 1).is_err(), "{name}: opening");
        assert!(contents(&dir.0) == before, "{name}: opening changed it");
        let platform = SystemPlatform::new(&devices).unwrap();
        let deleted = Database::delete_database_file(&path, &platform);
        assert!(deleted.is_err(), "{name}: deleting");
        assert!(contents(&dir.0) == before, "{name}: deleting changed it");
    }
}

/// Another app killed while it drops its only table: the main file, read alone, holds nothing,
/// and its journal puts the table back. It is refused before SQLite plays the journal back.
#[test]
fn another_apps_dropped_table_that_comes_back_is_refused_and_left_as_it_is() {
    let dir = TempDir::new("dropped");
    let path = dir.file("db.sqlite");
    for vacuum in ["NONE", "INCREMENTAL"] {
        for long in [false, true] {
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(suffixed(&path, "-journal"));
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "PRAGMA page_size = 4096; PRAGMA auto_vacuum = {vacuum};
                 CREATE TABLE notes (body TEXT);
                 WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300)
                 INSERT INTO notes SELECT 'kept ' || i FROM n;"
            ))
            .unwrap();
            let old = std::fs::read(&path).unwrap();
            conn.execute_batch("DROP TABLE notes").unwrap();
            drop(conn);
            let mut file = std::fs::read(&path).unwrap()[..4096].to_vec();
            file.extend_from_slice(&old[4096..]);
            assert!(!shows_alone_any_table(&dir, &file));
            std::fs::write(&path, &file).unwrap();
            let all: Vec<(u32, &[u8])> = (1..).zip(old.chunks(4096)).collect();
            let pages = u32::try_from(all.len()).unwrap();
            let mut journal = journal(4096, pages, &all);
            if long {
                // Longer than the core reads.
                journal.resize(3 << 20, 0);
            }
            std::fs::write(suffixed(&path, "-journal"), journal).unwrap();
            let before = contents(&dir.0);
            let devices = dir.file("devices");
            let opened = open(&path, &devices, 1).map(drop);
            assert_eq!(opened.map_err(|e| e.kind()), Err(ErrorKind::InvalidValue));
            let platform = SystemPlatform::new(&devices).unwrap();
            let deleted = Database::delete_database_file(&path, &platform);
            assert_eq!(deleted.map_err(|e| e.kind()), Err(ErrorKind::InvalidValue));
            assert!(contents(&dir.0) == before, "{vacuum}: the files changed");
            // What the refusal kept.
            let conn = rusqlite::Connection::open(&path).unwrap();
            let kept: i64 = conn
                .query_row("SELECT count(*) FROM notes", [], |r| r.get(0))
                .unwrap();
            assert_eq!(kept, 300);
        }
    }
}

/// Whether the database file `file`, read with no journal, holds a table.
fn shows_alone_any_table(dir: &TempDir, file: &[u8]) -> bool {
    let path = dir.file("alone.sqlite");
    std::fs::write(&path, file).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    let tables: i64 = conn
        .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
        .unwrap();
    drop(conn);
    std::fs::remove_file(&path).unwrap();
    tables > 0
}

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
            ("puts pages back", journal(size, 1, &[])),
            ("a create's", journal(size, 0, &[])),
            ("cut short", journal(size, 0, &[])[..20].to_vec()),
            ("a sector SQLite reads no header from", {
                let mut bytes = journal(size, 0, &[]);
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
    let create = journal(4096, 0, &[]);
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
