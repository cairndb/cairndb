//! Helpers the core's integration tests share. Each test file uses some of them.

#![allow(dead_code, reason = "each test file uses some of the helpers")]

pub mod every_type;
pub mod shop;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use cairndb_core::{ErrorKind, Schema, Value};
use serde_json::Value as JsonValue;

pub fn schema(json: &JsonValue) -> Schema {
    Schema::from_json(json).unwrap_or_else(|e| panic!("schema refused: {e}"))
}

pub fn record(json: &JsonValue) -> BTreeMap<String, Value> {
    match Value::from_json(json) {
        Value::Object(map) => map,
        _ => panic!("a record is an object"),
    }
}

pub fn kind<T: std::fmt::Debug>(result: cairndb_core::Result<T>) -> ErrorKind {
    result.expect_err("should fail").kind()
}

/// A new, empty folder for one test.
pub fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cairndb-core-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// A database file in a new, empty folder.
pub fn temp_file(name: &str) -> PathBuf {
    temp_dir(name).join("db.sqlite")
}

pub fn sql(path: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(path).expect("opens with SQLite")
}

/// Removes a file for the test platform, as a native platform does.
pub fn remove_file(path: &Path) -> cairndb_core::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(cairndb_core::Error::new(
            ErrorKind::Storage,
            format!("cannot remove {}: {e}", path.display()),
        )),
    }
}
