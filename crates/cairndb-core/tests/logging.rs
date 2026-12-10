//! Logging (`spec/data-model.md` section 13): what the log says, without record data, and
//! `slowQuery` warnings with no handler.

#![allow(
    clippy::too_many_lines,
    reason = "scenario tests check many steps in a row"
)]

use std::sync::{Arc, Mutex};

use cairndb_core::{Location, LogLevel, Logger, Query, TestPlatform};
use serde_json::json;

mod support;

use support::record;
use support::shop::open_with;

#[test]
fn logs_say_what_happened_without_record_data() {
    let entries = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&entries);
    let logger = Logger::new(LogLevel::Debug, move |entry| {
        sink.lock().unwrap().push(format!(
            "{} {} {} {}",
            entry.level.name(),
            entry.database,
            entry.event,
            entry.message
        ));
    });
    let platform = Arc::new(TestPlatform::new(1_000, 6).with_logger(logger));
    let mut db = open_with(&platform, Location::Memory);
    db.insert(
        "items",
        &record(&json!({ "id": "secret-key", "name": "secret-value" })),
    )
    .unwrap();
    let _ = db.insert(
        "items",
        &record(&json!({ "id": "secret-key", "name": "secret-value" })),
    );
    let lines = entries.lock().unwrap().clone();
    assert!(
        lines.iter().any(|l| l.starts_with("info test opened")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("debug test committed")),
        "{lines:?}"
    );
    assert!(lines.iter().all(|l| !l.contains("secret")), "{lines:?}");

    // At `Warn`, only warnings and errors come through.
    let count = Arc::new(Mutex::new(0));
    let counter = Arc::clone(&count);
    let quiet = Logger::new(LogLevel::Warn, move |_| *counter.lock().unwrap() += 1);
    assert!(!quiet.enabled(LogLevel::Info) && quiet.enabled(LogLevel::Error));
    let platform = Arc::new(TestPlatform::new(1_000, 7).with_logger(quiet));
    let mut db = open_with(&platform, Location::Memory);
    db.insert("items", &record(&json!({ "id": "a", "name": "A" })))
        .unwrap();
    assert_eq!(*count.lock().unwrap(), 0);
}

#[test]
fn slow_query_warnings_with_no_handler_go_to_the_logger() {
    let entries = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&entries);
    let logger = Logger::new(LogLevel::Warn, move |entry| {
        sink.lock()
            .unwrap()
            .push(format!("{} {}", entry.level.name(), entry.event));
    });
    let platform = Arc::new(TestPlatform::new(1_000, 8).with_logger(logger));
    let mut db = open_with(&platform, Location::Memory);
    db.set_query_options(cairndb_core::QueryOptions::default().with_development(true));
    let query = Query::parse(r#"{"where": {"name": "Tea"}}"#).unwrap();
    db.find("items", &query).unwrap();
    assert_eq!(*entries.lock().unwrap(), ["warn slowQuery"]);
}
