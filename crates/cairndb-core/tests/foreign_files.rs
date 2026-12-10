//! Files that are not CairnDB databases: another app's database is refused and left as it is,
//! whatever characters its path holds.

#![allow(
    clippy::too_many_lines,
    reason = "scenario tests check many steps in a row"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cairndb_core::{Database, ErrorKind, Location, TestPlatform};

mod support;

use support::shop::v1;
use support::{kind, remove_file, temp_dir};

/// Another app's SQLite database in WAL mode, with writes still in its log: the files of a
/// live database copied while it is open.
fn foreign_database_with_a_log(dir: &Path) -> PathBuf {
    let live = dir.join("live.sqlite");
    let conn = rusqlite::Connection::open(&live).unwrap();
    conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
        .unwrap();
    conn.execute_batch("PRAGMA wal_autocheckpoint = 0; CREATE TABLE notes (body TEXT);")
        .unwrap();
    conn.execute("INSERT INTO notes VALUES ('kept')", [])
        .unwrap();
    let copy = dir.join("other-app.sqlite");
    for suffix in ["", "-wal"] {
        std::fs::copy(
            format!("{}{suffix}", live.display()),
            format!("{}{suffix}", copy.display()),
        )
        .unwrap();
    }
    drop(conn);
    copy
}

#[test]
fn a_file_with_unusual_characters_in_its_path_is_checked_as_any_other() {
    let dir = temp_dir("unusual name");
    let shared = Arc::new(TestPlatform::new(1_000, 9));
    let platform = || Box::new(Arc::clone(&shared));
    // A CairnDB database opens again, which reads it as immutable first.
    let path = dir.join("a b#c%d&e=f;g.sqlite");
    for _ in 0..2 {
        let db = Database::open(Location::File(&path), "test", &[v1()], platform()).expect("opens");
        db.close().expect("closes");
    }
    // Another app's database there is refused as one, not as a file that could not be read.
    let foreign = foreign_database_with_a_log(&dir);
    let unusual = dir.join("other app #1.sqlite");
    std::fs::rename(&foreign, &unusual).unwrap();
    std::fs::rename(
        format!("{}-wal", foreign.display()),
        format!("{}-wal", unusual.display()),
    )
    .unwrap();
    let error =
        Database::open(Location::File(&unusual), "test", &[v1()], platform()).expect_err("refused");
    assert!(
        error.to_string().contains("is not a CairnDB database"),
        "{error}"
    );
    // A path that starts with `file:` is a file path, not a URI for the file after it: that
    // file is not reached, by opening or by deleting.
    let plain = foreign_database_with_a_log(&temp_dir("as-uri"));
    let as_uri = PathBuf::from(format!("file:{}", plain.display()));
    let log = PathBuf::from(format!("{}-wal", plain.display()));
    let before = (std::fs::read(&plain).unwrap(), std::fs::read(&log).unwrap());
    let opened = Database::open(Location::File(&as_uri), "test", &[v1()], platform());
    assert!(
        opened.is_err(),
        "a path in a folder that does not exist is refused"
    );
    let _ = Database::delete_database_file(&as_uri, shared.as_ref());
    let after = (std::fs::read(&plain).unwrap(), std::fs::read(&log).unwrap());
    assert!(after == before, "the file or its log was changed");
}

#[test]
fn another_apps_database_and_its_log_are_left_as_they_are() {
    let dir = temp_dir("foreign-wal");
    let path = foreign_database_with_a_log(&dir);
    let wal = dir.join("other-app.sqlite-wal");
    let listing = || {
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    let files_before = listing();
    let before = (std::fs::read(&path).unwrap(), std::fs::read(&wal).unwrap());
    assert!(!before.1.is_empty(), "the copy has writes in its log");
    let platform = Arc::new(
        TestPlatform::new(1_000, 9)
            .with_file_remover(remove_file)
            .with_file_checker(|file: &Path| Ok(std::fs::symlink_metadata(file).is_ok())),
    );
    assert_eq!(
        kind(Database::open(
            Location::File(&path),
            "test",
            &[v1()],
            Box::new(Arc::clone(&platform)),
        )),
        ErrorKind::InvalidValue
    );
    assert_eq!(
        kind(Database::delete_database_file(&path, platform.as_ref())),
        ErrorKind::InvalidValue
    );
    let after = (std::fs::read(&path).unwrap(), std::fs::read(&wal).unwrap());
    assert!(before == after, "the files were changed");
    assert_eq!(listing(), files_before, "files were added or removed");
    // An empty SQLite file that another app has marked as its own is not taken over either.
    for pragma in ["application_id = 7", "user_version = 3"] {
        let marked = dir.join(format!("marked-{}.sqlite", pragma.len()));
        let conn = rusqlite::Connection::open(&marked).unwrap();
        conn.execute_batch(&format!("PRAGMA {pragma}")).unwrap();
        drop(conn);
        assert_eq!(
            kind(Database::open(
                Location::File(&marked),
                "test",
                &[v1()],
                Box::new(Arc::clone(&platform)),
            )),
            ErrorKind::InvalidValue,
            "{pragma}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A path that starts with `file:` is a file path like any other, not a SQLite URI: a `#` or
/// `?` in it does not cut it short (only Unix allows `:` in a file name).
#[cfg(unix)]
#[test]
fn a_path_that_starts_with_file_opens_the_file_of_that_name() {
    use support::record;
    use support::shop::open_with;

    let cut = format!("cairndb-test-{}", std::process::id());
    let name = format!("file:{cut}#part?mode=ro.sqlite");
    let path = Path::new(&name);
    let there = |path: &Path| std::fs::symlink_metadata(path).is_ok();
    let platform = Arc::new(TestPlatform::new(1_000, 1));
    let mut db = open_with(&platform, Location::File(path));
    db.insert(
        "items",
        &record(&serde_json::json!({ "id": "a", "name": "A" })),
    )
    .unwrap();
    db.close().unwrap();
    assert!(there(path), "the file has the whole name");
    assert!(!there(Path::new(&cut)), "no file has the name cut at `#`");
    let db = open_with(&platform, Location::File(path));
    assert!(db.get("items", "a").unwrap().is_some());
    db.close().unwrap();
    let remover = TestPlatform::new(1_000, 1)
        .with_file_remover(remove_file)
        .with_file_checker(|file: &Path| Ok(std::fs::symlink_metadata(file).is_ok()));
    Database::delete_database_file(path, &remover).unwrap();
    assert!(!there(path));
}
