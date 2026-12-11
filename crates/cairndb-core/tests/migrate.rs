//! Data migrations on one device (`spec/migrations.md`): custom functions and their examples,
//! failures and retries, development mode, a move a crash interrupts, history and restore of
//! translated writes, progress, and live queries after a move.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use cairndb_core::{
    Database, ErrorKind, HistoryChange, LiveEvent, Location, MigrationProgress, Migrations,
    OpenOptions, Query, Read, Schema, TestPlatform, Value,
};
use serde_json::{Value as JsonValue, json};

mod support;

use support::schema;

/// Version 1: a name in two fields.
fn v1() -> Schema {
    schema(&json!({ "version": 1, "collections": { "people": {
        "primaryKey": "id",
        "history": "forever",
        "fields": {
            "id": { "type": "string" },
            "first": { "type": "string" },
            "last": { "type": "string" }
        }
    } } }))
}

/// Version 2: the two fields joined by a built-in step.
fn v2_join() -> Schema {
    schema(&json!({ "version": 2, "collections": { "people": {
        "primaryKey": "id",
        "history": "forever",
        "fields": {
            "id": { "type": "string" },
            "name": { "type": "string" }
        },
        "migrate": [
            { "from": ["first", "last"], "set": { "name": { "join": ["first", "last"], "by": " " } } }
        ]
    } } }))
}

/// Version 2: the two fields joined by the custom function `app.join`.
fn v2_custom() -> Schema {
    schema(&json!({ "version": 2, "collections": { "people": {
        "primaryKey": "id",
        "history": "forever",
        "fields": {
            "id": { "type": "string" },
            "name": { "type": "string" }
        },
        "migrate": [
            { "from": ["first", "last"], "to": ["name"], "run": "app.join",
              "examples": [ { "input": { "first": "Ada", "last": "Lovelace" },
                              "output": { "name": "Ada Lovelace" } } ] }
        ]
    } } }))
}

fn text(input: &BTreeMap<String, Value>, field: &str) -> String {
    match input.get(field) {
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

/// Joins the names; fails for a first name `Bad`.
fn join(input: &BTreeMap<String, Value>) -> Result<Value, String> {
    let first = text(input, "first");
    if first == "Bad" {
        return Err("a bad name".to_owned());
    }
    let name = format!("{first} {}", text(input, "last"));
    Ok(Value::Object(BTreeMap::from([(
        "name".to_owned(),
        Value::String(name),
    )])))
}

/// Joins the names, `Bad` included.
#[expect(clippy::unnecessary_wraps, reason = "the type of a migration function")]
fn join_all(input: &BTreeMap<String, Value>) -> Result<Value, String> {
    let name = format!("{} {}", text(input, "first"), text(input, "last"));
    Ok(Value::Object(BTreeMap::from([(
        "name".to_owned(),
        Value::String(name),
    )])))
}

fn person(id: &str, first: &str, last: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("id".to_owned(), Value::from(id)),
        ("first".to_owned(), Value::from(first)),
        ("last".to_owned(), Value::from(last)),
    ])
}

thread_local! {
    /// One platform per test (each test runs on its own thread), so a file opened again finds
    /// the write numbers it stored.
    static PLATFORM: Arc<TestPlatform> = Arc::new(TestPlatform::new(1_000, 1));
}

fn platform() -> Arc<TestPlatform> {
    PLATFORM.with(Arc::clone)
}

fn open(
    location: Location<'_>,
    schemas: &[Schema],
    options: OpenOptions,
) -> cairndb_core::Result<Database> {
    Database::open_with(location, "test", schemas, Box::new(platform()), options)
}

fn name(db: &Database, key: &str) -> Option<Value> {
    db.get("people", key)
        .expect("reads")
        .and_then(|r| r.values.get("name").cloned())
}

/// A file for one test, removed first.
fn file(test: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "cairndb-core-migrate-{}-{test}.db",
        std::process::id()
    ));
    remove(&path);
    path
}

fn remove(path: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let mut p = path.as_os_str().to_owned();
        p.push(suffix);
        let _ = std::fs::remove_file(p);
    }
}

/// Fills a file database at version 1 with `people` records.
fn fill(path: &Path, people: &[(&str, &str, &str)]) {
    let mut db = open(Location::File(path), &[v1()], OpenOptions::default()).expect("opens");
    for (id, first, last) in people {
        db.insert("people", &person(id, first, last))
            .expect("inserts");
    }
}

fn count_rows(path: &Path, sql: &str) -> i64 {
    let conn = rusqlite::Connection::open(path).expect("opens the file");
    conn.query_row(sql, [], |r| r.get(0)).expect("counts")
}

#[test]
fn a_custom_step_translates_old_writes() {
    let mut db = open(Location::Memory, &[v1()], OpenOptions::default()).expect("opens");
    db.insert("people", &person("p1", "Ada", "Lovelace"))
        .expect("inserts");
    db.update(
        "people",
        "p1",
        &BTreeMap::from([("first".to_owned(), Value::from("Augusta"))]),
    )
    .expect("updates");
    db.register_migration("app.join", join).expect("registers");
    db.migrate(&[v1(), v2_custom()]).expect("moves up");
    assert_eq!(name(&db, "p1"), Some(Value::from("Augusta Lovelace")));
    assert_eq!(db.take_migration_failures(), Vec::new());
    db.check_derived_tables().expect("derived tables match");
}

#[test]
fn a_step_whose_function_is_not_registered_is_refused() {
    let e = open(
        Location::Memory,
        &[v1(), v2_custom()],
        OpenOptions::default(),
    )
    .expect_err("refused");
    assert_eq!(e.kind(), ErrorKind::InvalidSchema);
    let mut db = open(Location::Memory, &[v1()], OpenOptions::default()).expect("opens");
    let e = db.migrate(&[v1(), v2_custom()]).expect_err("refused");
    assert_eq!(e.kind(), ErrorKind::InvalidSchema);
    assert!(
        db.get("people", "p1")
            .expect("still at version 1")
            .is_none()
    );
}

#[test]
fn examples_that_do_not_match_make_the_step_fail_for_every_write() {
    let mut db = open(Location::Memory, &[v1()], OpenOptions::default()).expect("opens");
    db.insert("people", &person("p1", "Ada", "Lovelace"))
        .expect("inserts");
    db.register_migration("app.join", |_| {
        Ok(Value::Object(BTreeMap::from([(
            "name".to_owned(),
            Value::from("wrong"),
        )])))
    })
    .expect("registers");
    db.migrate(&[v1(), v2_custom()]).expect("moves up");
    assert_eq!(name(&db, "p1"), None, "the output keeps its older value");
    let failures = db.take_migration_failures();
    assert_eq!(failures.len(), 1);
    assert!(
        failures[0].message.contains("examples"),
        "{}",
        failures[0].message
    );
    // A function that matches its examples, then a retry, translates the write.
    db.register_migration("app.join", join).expect("registers");
    db.retry_migrations().expect("retries");
    assert_eq!(name(&db, "p1"), Some(Value::from("Ada Lovelace")));
    db.check_derived_tables().expect("derived tables match");
}

#[test]
fn a_failure_is_reported_once_and_a_retry_or_a_new_build_tries_again() {
    let path = file("failure");
    fill(&path, &[("p1", "Ada", "Lovelace"), ("p2", "Bad", "Name")]);
    let options = |function: fn(&BTreeMap<String, Value>) -> Result<Value, String>, build: &str| {
        OpenOptions::default()
            .with_migrations(Migrations::new().with("app.join", function))
            .with_functions_build(build)
    };
    {
        let db = open(
            Location::File(&path),
            &[v1(), v2_custom()],
            options(join, "1"),
        )
        .expect("opens");
        assert_eq!(name(&db, "p1"), Some(Value::from("Ada Lovelace")));
        assert_eq!(name(&db, "p2"), None);
        let failures = db.take_migration_failures();
        assert_eq!(failures.len(), 1);
        assert_eq!(
            (
                failures[0].key.as_str(),
                failures[0].version,
                failures[0].step
            ),
            ("p2", 2, 0)
        );
        assert_eq!(failures[0].message, "`app.join` failed: a bad name");
    }
    {
        // The same build: nothing is tried again, nothing reported again.
        let mut db = open(
            Location::File(&path),
            &[v1(), v2_custom()],
            options(join, "1"),
        )
        .expect("opens");
        assert_eq!(name(&db, "p2"), None);
        db.retry_migrations().expect("retries");
        assert!(db.take_migration_failures().is_empty(), "reported once");
        assert_eq!(name(&db, "p2"), None);
        db.check_derived_tables().expect("derived tables match");
    }
    {
        // The same build with a fixed function: only a retry asked for tries again.
        let mut db = open(
            Location::File(&path),
            &[v1(), v2_custom()],
            options(join_all, "1"),
        )
        .expect("opens");
        assert_eq!(name(&db, "p2"), None);
        db.retry_migrations().expect("retries");
        assert_eq!(name(&db, "p2"), Some(Value::from("Bad Name")));
    }
    remove(&path);
    let path = file("build");
    fill(&path, &[("p2", "Bad", "Name")]);
    drop(
        open(
            Location::File(&path),
            &[v1(), v2_custom()],
            options(join, "1"),
        )
        .expect("opens"),
    );
    // Another build tries every failed translation again when it opens.
    let db = open(
        Location::File(&path),
        &[v1(), v2_custom()],
        options(join_all, "2"),
    )
    .expect("opens");
    assert_eq!(name(&db, "p2"), Some(Value::from("Bad Name")));
    db.check_derived_tables().expect("derived tables match");
    drop(db);
    assert_eq!(
        count_rows(&path, "SELECT count(*) FROM cairn_migration_failures"),
        0
    );
    remove(&path);
}

#[test]
fn batches_of_no_writes_are_refused() {
    let path = file("no-batch");
    fill(&path, &[("p1", "Ada", "Lovelace")]);
    let options = OpenOptions::default()
        .with_migrations(Migrations::new().with("app.join", join))
        .with_batch_writes(0);
    let e = open(Location::File(&path), &[v1(), v2_custom()], options).expect_err("fails");
    assert_eq!(e.kind(), ErrorKind::InvalidValue);
    assert!(e.to_string().contains("batch_writes"), "{e}");
    remove(&path);
}

#[test]
fn in_development_mode_a_failure_stops_the_move() {
    let path = file("development");
    fill(&path, &[("p1", "Ada", "Lovelace"), ("p2", "Bad", "Name")]);
    let options = OpenOptions::default()
        .with_migrations(Migrations::new().with("app.join", join))
        .with_development(true)
        .with_batch_writes(1);
    let e = open(Location::File(&path), &[v1(), v2_custom()], options).expect_err("fails");
    assert_eq!(e.kind(), ErrorKind::MigrationFailed);
    assert!(e.to_string().contains("a bad name"), "{e}");
    // The database stayed on version 1, with no rows of the move left.
    assert_eq!(count_rows(&path, "SELECT count(*) FROM cairn_migrated"), 0);
    assert_eq!(
        count_rows(
            &path,
            "SELECT count(*) FROM cairn_meta WHERE name LIKE 'migrating%'"
        ),
        0
    );
    let mut db = open(
        Location::File(&path),
        &[v1()],
        OpenOptions::default()
            .with_migrations(Migrations::new().with("app.join", join))
            .with_development(true),
    )
    .expect("opens at version 1");
    let e = db.migrate(&[v1(), v2_custom()]).expect_err("fails");
    assert_eq!(e.kind(), ErrorKind::MigrationFailed);
    assert!(
        db.get("people", "p1")
            .expect("reads")
            .is_some_and(|r| r.values.contains_key("first"))
    );
    drop(db);
    remove(&path);
}

#[test]
fn a_move_a_crash_interrupts_goes_on_from_the_batches_done() {
    let path = file("crash");
    let people: Vec<(String, String, String)> = (0..6)
        .map(|i| (format!("p{i}"), format!("F{i}"), format!("L{i}")))
        .collect();
    let borrowed: Vec<(&str, &str, &str)> = people
        .iter()
        .map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_str()))
        .collect();
    fill(&path, &borrowed);
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&events);
    let crashing = OpenOptions::default()
        .with_batch_writes(2)
        .with_progress_handler(Box::new(move |p: &MigrationProgress| {
            seen.lock().expect("a lock").push(*p);
            assert!(p.translated < 4, "a crash in the middle of the move");
        }));
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        open(Location::File(&path), &[v1(), v2_join()], crashing)
    }));
    assert!(crashed.is_err(), "the open crashed");
    assert_eq!(
        count_rows(&path, "SELECT count(*) FROM cairn_migrated WHERE shape = 2"),
        4,
        "two batches were done"
    );
    let events_after = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&events_after);
    let db = open(
        Location::File(&path),
        &[v1(), v2_join()],
        OpenOptions::default()
            .with_batch_writes(2)
            .with_progress_handler(Box::new(move |p: &MigrationProgress| {
                seen.lock().expect("a lock").push(*p);
            })),
    )
    .expect("opens");
    let after = events_after.lock().expect("a lock").clone();
    assert_eq!(
        after.first().map(|p| (p.translated, p.total)),
        Some((4, 6)),
        "the batches done are kept: {after:?}"
    );
    assert_eq!(after.last().map(|p| p.translated), Some(6));
    for (id, first, last) in &people {
        assert_eq!(name(&db, id), Some(Value::from(format!("{first} {last}"))));
    }
    db.check_derived_tables().expect("derived tables match");
    drop(db);
    assert_eq!(
        count_rows(
            &path,
            "SELECT count(*) FROM cairn_meta WHERE name LIKE 'migrating%'"
        ),
        0
    );
    assert_eq!(
        events.lock().expect("a lock").first().map(|p| p.total),
        Some(6)
    );
    remove(&path);
}

#[test]
fn pending_rows_of_another_build_are_dropped() {
    let path = file("pending");
    fill(&path, &[("p1", "Ada", "Lovelace"), ("p2", "Bo", "Cy")]);
    let crashing = OpenOptions::default()
        .with_migrations(Migrations::new().with("app.join", join))
        .with_functions_build("1")
        .with_batch_writes(1)
        .with_progress_handler(Box::new(|p: &MigrationProgress| {
            assert!(p.translated < 1, "a crash after the first batch");
        }));
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        open(Location::File(&path), &[v1(), v2_custom()], crashing)
    }));
    assert!(crashed.is_err());
    assert_eq!(
        count_rows(&path, "SELECT count(*) FROM cairn_migrated WHERE shape = 2"),
        1
    );
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&events);
    let db = open(
        Location::File(&path),
        &[v1(), v2_custom()],
        OpenOptions::default()
            .with_migrations(Migrations::new().with("app.join", join_all))
            .with_functions_build("2")
            .with_progress_handler(Box::new(move |p: &MigrationProgress| {
                seen.lock().expect("a lock").push(*p);
            })),
    )
    .expect("opens");
    assert_eq!(
        events.lock().expect("a lock").first().map(|p| p.translated),
        Some(0),
        "nothing of the other build is kept"
    );
    assert_eq!(name(&db, "p2"), Some(Value::from("Bo Cy")));
    db.check_derived_tables().expect("derived tables match");
    drop(db);
    remove(&path);
}

#[test]
fn history_and_restore_use_the_translated_writes() {
    let mut db = open(Location::Memory, &[v1()], OpenOptions::default()).expect("opens");
    db.insert("people", &person("p1", "Ada", "Lovelace"))
        .expect("inserts");
    db.update(
        "people",
        "p1",
        &BTreeMap::from([("first".to_owned(), Value::from("Grace"))]),
    )
    .expect("updates");
    db.migrate(&[v1(), v2_join()]).expect("moves up");
    assert_eq!(name(&db, "p1"), Some(Value::from("Grace Lovelace")));
    let history = db.history("people", "p1").expect("history");
    assert_eq!(history.len(), 2);
    assert_eq!(
        history[0].changes.get("name"),
        Some(&HistoryChange::Set(Value::from("Ada Lovelace")))
    );
    assert_eq!(
        history[1].changes.get("name"),
        Some(&HistoryChange::Set(Value::from("Grace Lovelace")))
    );
    db.restore("people", "p1", "name", history[0].write)
        .expect("restores");
    assert_eq!(name(&db, "p1"), Some(Value::from("Ada Lovelace")));
    db.check_derived_tables().expect("derived tables match");
}

#[test]
fn a_delete_step_deletes_only_the_records_it_matches() {
    let v2 = schema(&json!({ "version": 2, "collections": { "people": {
        "primaryKey": "id",
        "fields": {
            "id": { "type": "string" },
            "first": { "type": "string" },
            "last": { "type": "string" }
        },
        "migrate": [ { "from": ["last"], "deleteIf": { "last": "Gone" } } ]
    } } }));
    let mut db = open(Location::Memory, &[v1()], OpenOptions::default()).expect("opens");
    db.insert("people", &person("p1", "Ada", "Gone"))
        .expect("inserts");
    db.insert("people", &person("p2", "Bo", "Here"))
        .expect("inserts");
    db.migrate(&[v1(), v2]).expect("moves up");
    assert!(db.get("people", "p1").expect("reads").is_none());
    assert!(db.get("people", "p2").expect("reads").is_some());
    db.check_derived_tables().expect("derived tables match");
}

#[test]
fn live_queries_are_told_of_a_move_that_translates() {
    let mut db = open(Location::Memory, &[v1()], OpenOptions::default()).expect("opens");
    db.insert("people", &person("p1", "Ada", "Lovelace"))
        .expect("inserts");
    let query = Query::from_json(&json!({})).expect("a query");
    let (_live, events) = db
        .subscribe_channel("people", &query, Read::Find)
        .expect("subscribes");
    let first = events.try_recv().expect("the first result");
    assert!(matches!(first, LiveEvent::Update(_)));
    db.migrate(&[v1(), v2_join()]).expect("moves up");
    let after = events.try_recv().expect("a result after the move");
    let LiveEvent::Update(update) = after else {
        panic!("an update: {after:?}");
    };
    let shown = format!("{:?}", update.result);
    assert!(shown.contains("Ada Lovelace"), "{shown}");
}

#[test]
fn progress_is_told_for_each_batch() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&events);
    let mut db = open(Location::Memory, &[v1()], OpenOptions::default()).expect("opens");
    for i in 0..5 {
        db.insert("people", &person(&format!("p{i}"), "A", "B"))
            .expect("inserts");
    }
    db.on_migration_progress(move |p| seen.lock().expect("a lock").push(*p));
    db.migrate(&[v1(), v2_join()]).expect("moves up");
    let events = events.lock().expect("a lock").clone();
    assert_eq!(
        events.first().map(|p| (p.version, p.translated, p.total)),
        Some((2, 0, 5))
    );
    assert_eq!(events.last().map(|p| p.translated), Some(5));
}

#[test]
fn a_retry_keeps_the_results_functions_returned() {
    let mut db = open(Location::Memory, &[v1()], OpenOptions::default()).expect("opens");
    db.insert("people", &person("p1", "Grace", "Hopper"))
        .expect("inserts");
    db.insert("people", &person("p2", "Grace", "Hopper"))
        .expect("inserts");
    db.update(
        "people",
        "p2",
        &BTreeMap::from([("first".to_owned(), Value::from("Bad"))]),
    )
    .expect("updates");
    db.register_migration("app.join", join).expect("registers");
    db.migrate(&[v1(), v2_custom()]).expect("moves up");
    assert_eq!(name(&db, "p1"), Some(Value::from("Grace Hopper")));
    assert_eq!(
        name(&db, "p2"),
        Some(Value::from("Grace Hopper")),
        "the failed write gives nothing"
    );
    // A function that now gives another result for an input it was called on (against the
    // rules, but it happens): the retry fills the failure and keeps the result given before.
    db.register_migration("app.join", |input| {
        let name = match (text(input, "first").as_str(), text(input, "last").as_str()) {
            ("Ada", "Lovelace") => "Ada Lovelace",
            ("Bad", _) => "Fixed",
            _ => "Changed",
        };
        Ok(Value::Object(BTreeMap::from([(
            "name".to_owned(),
            Value::from(name),
        )])))
    })
    .expect("registers");
    db.retry_migrations().expect("retries");
    assert_eq!(name(&db, "p1"), Some(Value::from("Grace Hopper")));
    assert_eq!(name(&db, "p2"), Some(Value::from("Fixed")));
    let history = db.history("people", "p2").expect("history");
    assert_eq!(
        history[0].changes.get("name"),
        Some(&HistoryChange::Set(Value::from("Grace Hopper"))),
        "the write whose translation succeeded keeps its result"
    );
}

/// Version 3 after [`v2_join`]: a field from the name in capitals.
fn v3_upper() -> Schema {
    schema(&json!({ "version": 3, "collections": { "people": {
        "primaryKey": "id",
        "history": "forever",
        "fields": {
            "id": { "type": "string" },
            "name": { "type": "string" },
            "loud": { "type": "string" }
        },
        "migrate": [ { "from": ["name"], "set": { "loud": { "upper": "name" } } } ]
    } } }))
}

fn loud(db: &Database, key: &str) -> Option<Value> {
    db.get("people", key)
        .expect("reads")
        .and_then(|r| r.values.get("loud").cloned())
}

#[test]
fn an_interrupted_move_leaves_the_rows_in_use_of_the_version_before() {
    let path = file("three");
    fill(
        &path,
        &[
            ("p1", "Ada", "Lovelace"),
            ("p2", "Bo", "Cy"),
            ("p3", "Di", "Ed"),
        ],
    );
    let v2 = v2_join();
    let v3 = v3_upper();
    drop(
        open(
            Location::File(&path),
            &[v1(), v2.clone()],
            OpenOptions::default(),
        )
        .expect("opens"),
    );
    let crashing = OpenOptions::default()
        .with_batch_writes(1)
        .with_progress_handler(Box::new(|p: &MigrationProgress| {
            assert!(p.translated < 1, "a crash after the first batch");
        }));
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        open(
            Location::File(&path),
            &[v1(), v2.clone(), v3.clone()],
            crashing,
        )
    }));
    assert!(crashed.is_err());
    {
        // Still on version 2: its translations are all there.
        let db = open(
            Location::File(&path),
            &[v1(), v2.clone()],
            OpenOptions::default(),
        )
        .expect("opens");
        assert_eq!(name(&db, "p1"), Some(Value::from("Ada Lovelace")));
        let history = db.history("people", "p1").expect("history");
        assert_eq!(
            history[0].changes.get("name"),
            Some(&HistoryChange::Set(Value::from("Ada Lovelace")))
        );
        db.check_derived_tables().expect("derived tables match");
    }
    let db = open(
        Location::File(&path),
        &[v1(), v2, v3],
        OpenOptions::default(),
    )
    .expect("opens");
    assert_eq!(loud(&db, "p1"), Some(Value::from("ADA LOVELACE")));
    assert_eq!(name(&db, "p3"), Some(Value::from("Di Ed")));
    db.check_derived_tables().expect("derived tables match");
    drop(db);
    remove(&path);
}

#[test]
fn failures_found_before_a_crash_are_reported_when_the_move_ends() {
    let path = file("crash-failure");
    fill(&path, &[("p1", "Bad", "Name"), ("p2", "Bo", "Cy")]);
    let crashing = OpenOptions::default()
        .with_migrations(Migrations::new().with("app.join", join))
        .with_batch_writes(1)
        .with_progress_handler(Box::new(|p: &MigrationProgress| {
            assert!(p.translated < 1, "a crash after the first batch");
        }));
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        open(Location::File(&path), &[v1(), v2_custom()], crashing)
    }));
    assert!(crashed.is_err());
    assert_eq!(
        count_rows(
            &path,
            "SELECT count(*) FROM cairn_migration_failures WHERE shape = 2"
        ),
        1,
        "the first batch found the failure"
    );
    let db = open(
        Location::File(&path),
        &[v1(), v2_custom()],
        with_join(OpenOptions::default()),
    )
    .expect("opens");
    let failures = db.take_migration_failures();
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert_eq!(failures[0].key, "p1");
    assert_eq!(failures[0].message, "`app.join` failed: a bad name");
    drop(db);
    // In development mode, the same crash then fails the move when it goes on.
    remove(&path);
    fill(&path, &[("p1", "Bad", "Name"), ("p2", "Bo", "Cy")]);
    let crashing = OpenOptions::default()
        .with_migrations(Migrations::new().with("app.join", join))
        .with_batch_writes(1)
        .with_progress_handler(Box::new(|p: &MigrationProgress| {
            assert!(p.translated < 1, "a crash after the first batch");
        }));
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        open(Location::File(&path), &[v1(), v2_custom()], crashing)
    }));
    assert!(crashed.is_err());
    let e = open(
        Location::File(&path),
        &[v1(), v2_custom()],
        with_join(OpenOptions::default().with_development(true)),
    )
    .expect_err("fails");
    assert_eq!(e.kind(), ErrorKind::MigrationFailed);
    remove(&path);
}

fn with_join(options: OpenOptions) -> OpenOptions {
    options.with_migrations(Migrations::new().with("app.join", join))
}

#[test]
fn an_old_failure_is_not_reported_again_by_a_later_move() {
    let v3 = schema(&json!({ "version": 3, "collections": { "people": {
        "primaryKey": "id",
        "history": "forever",
        "fields": {
            "id": { "type": "string" },
            "name": { "type": "string" },
            "loud": { "type": "string" }
        },
        "migrate": [ { "from": ["name"], "set": { "loud": { "upper": "name" } } } ]
    } } }));
    let mut db = open(Location::Memory, &[v1()], with_join(OpenOptions::default())).expect("opens");
    db.insert("people", &person("p1", "Bad", "Name"))
        .expect("inserts");
    db.insert("people", &person("p2", "Ada", "Lovelace"))
        .expect("inserts");
    db.migrate(&[v1(), v2_custom()]).expect("moves up");
    assert_eq!(db.take_migration_failures().len(), 1);
    db.migrate(&[v1(), v2_custom(), v3.clone()])
        .expect("moves up");
    assert_eq!(db.take_migration_failures(), Vec::new());
    assert_eq!(loud(&db, "p2"), Some(Value::from("ADA LOVELACE")));
    db.check_derived_tables().expect("derived tables match");
    // In development mode a failure from before the move does not stop it.
    let path = file("old-failure");
    fill(&path, &[("p1", "Bad", "Name")]);
    drop(
        open(
            Location::File(&path),
            &[v1(), v2_custom()],
            with_join(OpenOptions::default()),
        )
        .expect("opens"),
    );
    let db = open(
        Location::File(&path),
        &[v1(), v2_custom(), v3],
        with_join(OpenOptions::default().with_development(true)),
    )
    .expect("the old failure does not stop the move");
    assert_eq!(db.take_migration_failures(), Vec::new());
    drop(db);
    remove(&path);
}

#[test]
fn registering_a_rule_merges_step_outputs_that_use_it() {
    let v2 = schema(&json!({ "version": 2, "collections": { "people": {
        "primaryKey": "id",
        "fields": {
            "id": { "type": "string" },
            "name": { "type": "string", "conflicts": "custom:app.longest" }
        },
        "migrate": [
            { "from": ["first", "last"], "set": { "name": { "join": ["first", "last"], "by": " " } } }
        ]
    } } }));
    let device = |byte: u8| {
        Database::open(
            Location::Memory,
            "test",
            &[v1()],
            Box::new(Arc::new(TestPlatform::new(1_000, 1).with_device_byte(byte))),
        )
        .expect("opens")
    };
    let (mut a, mut b) = (device(b'A'), device(b'B'));
    a.insert("people", &person("p1", "Ada", "Lovelace"))
        .expect("inserts");
    let sync = |from: &Database, to: &mut Database| {
        let entries = from
            .entries_since(&to.version_vector().expect("a vector"))
            .expect("entries");
        to.apply(&entries).expect("applies");
    };
    sync(&a, &mut b);
    let first = |v: &str| BTreeMap::from([("first".to_owned(), Value::from(v))]);
    a.update("people", "p1", &first("Augusta"))
        .expect("updates");
    b.update("people", "p1", &first("Al")).expect("updates");
    sync(&a, &mut b);
    sync(&b, &mut a);
    a.migrate(&[v1(), v2.clone()]).expect("moves up");
    a.register_rule("app.longest", |input| {
        Ok(input
            .versions
            .iter()
            .map(|v| v.value.clone())
            .max_by_key(|v| match v {
                Value::String(s) => s.len(),
                _ => 0,
            })
            .unwrap_or(Value::Null))
    })
    .expect("registers");
    a.check_derived_tables().expect("derived tables match");
    let record = a.get("people", "p1").expect("reads").expect("a record");
    assert_eq!(
        record.values.get("name"),
        Some(&Value::from("Augusta Lovelace"))
    );
}

#[test]
fn local_only_collections_and_exports_use_the_translated_writes() {
    let local = |version: u32, fields: JsonValue, migrate: Option<JsonValue>| {
        let mut collection = json!({ "primaryKey": "id", "local": true, "fields": fields });
        if let Some(steps) = migrate {
            collection["migrate"] = steps;
        }
        schema(&json!({ "version": version, "collections": { "drafts": collection } }))
    };
    let v1 = local(
        1,
        json!({ "id": { "type": "string" }, "first": { "type": "string" }, "last": { "type": "string" } }),
        None,
    );
    let v2 = local(
        2,
        json!({ "id": { "type": "string" }, "name": { "type": "string" } }),
        Some(json!([
            { "from": ["first", "last"], "set": { "name": { "join": ["first", "last"], "by": " " } } }
        ])),
    );
    let mut db = open(
        Location::Memory,
        std::slice::from_ref(&v1),
        OpenOptions::default(),
    )
    .expect("opens");
    db.insert("drafts", &person("d1", "Ada", "Lovelace"))
        .expect("inserts");
    db.migrate(&[v1, v2]).expect("moves up");
    let record = db.get("drafts", "d1").expect("reads").expect("a record");
    assert_eq!(
        record.values.get("name"),
        Some(&Value::from("Ada Lovelace"))
    );
    db.check_derived_tables().expect("derived tables match");
    let mut out = Vec::new();
    db.export(None, &mut out).expect("exports");
    let text = String::from_utf8(out).expect("UTF-8");
    assert!(text.contains("\"name\":\"Ada Lovelace\""), "{text}");
    assert!(!text.contains("first"), "{text}");
}

/// Version 2 with two built-in steps, in the order given: `join` sets `name`, `copy` sets
/// `surname`.
fn v2_two_steps(join_first: bool) -> Schema {
    let join = json!({ "from": ["first", "last"], "set": { "name": { "join": ["first", "last"], "by": " " } } });
    let copy = json!({ "from": ["last"], "set": { "surname": { "copy": "last" } } });
    let steps = if join_first {
        vec![join, copy]
    } else {
        vec![copy, join]
    };
    schema(&json!({ "version": 2, "collections": { "people": {
        "primaryKey": "id",
        "history": "forever",
        "fields": {
            "id": { "type": "string" },
            "name": { "type": "string" },
            "surname": { "type": "string" }
        },
        "migrate": steps
    } } }))
}

#[test]
fn steps_written_in_another_order_are_the_same_steps() {
    let path = file("reorder");
    fill(&path, &[("p1", "Ada", "Lovelace")]);
    let mut a = open(Location::File(&path), &[v1()], OpenOptions::default()).expect("opens");
    // Two devices on version 1 change different inputs of `join` at the same time.
    let other = |letter: u8| {
        let platform = TestPlatform::new(2_000, u64::from(letter)).with_device_byte(letter);
        let mut db =
            Database::open(Location::Memory, "test", &[v1()], Box::new(platform)).expect("opens");
        let entries = a.entries_since(&BTreeMap::new()).expect("entries");
        db.apply(&entries).expect("applies");
        db
    };
    let mut b = other(b'B');
    let mut c = other(b'C');
    b.update(
        "people",
        "p1",
        &BTreeMap::from([("first".to_owned(), Value::from("Augusta"))]),
    )
    .expect("updates");
    c.update(
        "people",
        "p1",
        &BTreeMap::from([("last".to_owned(), Value::from("King"))]),
    )
    .expect("updates");
    for device in [&b, &c] {
        let entries = device
            .entries_since(&a.version_vector().expect("vector"))
            .expect("entries");
        assert_eq!(a.apply(&entries).expect("applies").applied, 1);
    }
    a.migrate(&[v1(), v2_two_steps(false)]).expect("moves up");
    assert_eq!(name(&a, "p1"), Some(Value::from("Augusta King")));
    drop(a);
    // The same version with its steps in the other order: the same schema hash, so the
    // database opens, and the stored translations still mean the same steps.
    let a = open(
        Location::File(&path),
        &[v1(), v2_two_steps(true)],
        OpenOptions::default(),
    )
    .expect("opens");
    assert_eq!(name(&a, "p1"), Some(Value::from("Augusta King")));
    a.check_derived_tables().expect("derived tables match");
    drop(a);
    remove(&path);
}

/// Joins the names; panics for a first name `Bad`, as a broken function might, so that
/// opening stops half way (after the examples, which it passes).
fn join_panics(input: &BTreeMap<String, Value>) -> Result<Value, String> {
    assert_ne!(text(input, "first"), "Bad", "a broken function");
    join_all(input)
}

#[test]
fn a_new_build_whose_retry_stops_is_retried_at_the_next_opening() {
    let path = file("build-retry");
    fill(&path, &[("p2", "Bad", "Name")]);
    let options = |function: fn(&BTreeMap<String, Value>) -> Result<Value, String>, build: &str| {
        OpenOptions::default()
            .with_migrations(Migrations::new().with("app.join", function))
            .with_functions_build(build)
    };
    drop(
        open(
            Location::File(&path),
            &[v1(), v2_custom()],
            options(join, "1"),
        )
        .expect("opens"),
    );
    // Build 2 stops while it tries the failed translation again.
    let stopped = std::panic::catch_unwind(|| {
        open(
            Location::File(&path),
            &[v1(), v2_custom()],
            options(join_panics, "2"),
        )
    });
    assert!(stopped.is_err());
    // Build 2 again, fixed: the retry runs, as the build was not recorded.
    let db = open(
        Location::File(&path),
        &[v1(), v2_custom()],
        options(join_all, "2"),
    )
    .expect("opens");
    assert_eq!(name(&db, "p2"), Some(Value::from("Bad Name")));
    db.check_derived_tables().expect("derived tables match");
    drop(db);
    remove(&path);
}

/// Version 2 with a `copy` step first and the custom `join` second, as written. In resolved
/// order the custom step comes first: its canonical form starts with `examples`.
fn v2_copy_then_custom() -> Schema {
    schema(&json!({ "version": 2, "collections": { "people": {
        "primaryKey": "id",
        "history": "forever",
        "fields": {
            "id": { "type": "string" },
            "name": { "type": "string" },
            "surname": { "type": "string" }
        },
        "migrate": [
            { "from": ["last"], "set": { "surname": { "copy": "last" } } },
            { "from": ["first", "last"], "to": ["name"], "run": "app.join",
              "examples": [ { "input": { "first": "Ada", "last": "Lovelace" },
                              "output": { "name": "Ada Lovelace" } } ] }
        ]
    } } }))
}

#[test]
fn a_failing_step_is_named_by_its_place_as_written() {
    // In development mode, the error names the step as written.
    let path = file("written-place-dev");
    fill(&path, &[("p1", "Bad", "Name")]);
    let options = OpenOptions::default()
        .with_migrations(Migrations::new().with("app.join", join))
        .with_development(true);
    let e = open(
        Location::File(&path),
        &[v1(), v2_copy_then_custom()],
        options,
    )
    .expect_err("fails");
    assert!(e.to_string().contains("step 1:"), "{e}");
    remove(&path);
    // Otherwise, the failure the database reports names it so too.
    let path = file("written-place");
    fill(&path, &[("p1", "Bad", "Name")]);
    let options = OpenOptions::default().with_migrations(Migrations::new().with("app.join", join));
    let db = open(
        Location::File(&path),
        &[v1(), v2_copy_then_custom()],
        options,
    )
    .expect("opens");
    let failures = db.take_migration_failures();
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert_eq!(failures[0].step, 1);
    drop(db);
    remove(&path);
}
