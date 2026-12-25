//! The CairnDB core: one database on one device, on SQLite.
//!
//! It opens and creates databases, checks schemas and moves a database through its schema
//! versions, and inserts, changes, deletes and reads records in transactions. Every write goes
//! into the change log and, in the same SQLite transaction, into the record tables, as
//! `spec/storage.md` (storage format 2) lays them out. Devices exchange log entries and merge
//! them by the rules of `spec/merge-rules.md`: conflicts, their resolution, delete conflicts
//! and history. Queries and live queries follow `spec/query.md`.
//!
//! Apps use the `cairndb` crate, which re-exports this API.
//!
//! ```
//! use std::collections::BTreeMap;
//! use cairndb_core::{Database, Location, Schema, TestPlatform, Value};
//!
//! let schema = Schema::parse(r#"{"version": 1, "collections": {"products": {
//!     "primaryKey": "id",
//!     "fields": {"id": {"type": "string"}, "name": {"type": "string"}, "stock": {"type": "counter"}}
//! }}}"#)?;
//! // A platform for tests (the `test-platform` feature); an app uses its facade's platform.
//! let platform = Box::new(TestPlatform::new(1_000, 7));
//! let mut db = Database::open(Location::Memory, "shop", &[schema], platform)?;
//!
//! let tea = BTreeMap::from([("id".to_owned(), Value::from("tea")), ("name".to_owned(), Value::from("Green tea"))]);
//! db.insert("products", &tea)?;
//! db.add("products", "tea", "stock", &Value::Integer(12))?;
//!
//! let record = db.get("products", "tea")?.expect("the record exists");
//! assert_eq!(record.values["name"], Value::from("Green tea"));
//! # Ok::<(), cairndb_core::Error>(())
//! ```

mod attachment;
mod database;
mod encoding;
mod error;
mod export;
mod import;
mod live;
mod log;
mod merge;
mod migrate;
mod platform;
mod query;
mod schema;
mod sort;
mod storage;
#[cfg(any(test, feature = "test-platform"))]
mod test_platform;
#[cfg(test)]
mod test_random;
mod value;
mod write;

#[cfg(feature = "attachments")]
pub use attachment::api as attachments;
pub use database::{
    Checkpoint, Database, Durability, FileChange, FileLayer, LayerSettings, Location, OpenOptions,
};
#[cfg(feature = "sync")]
pub use database::{StartOverWork, SyncBatch, SyncChange, SyncMeta, SyncRecord, SyncSent};
pub use error::{Error, ErrorKind, Result};
pub use export::{EXPORT_FORMAT, ExportOptions, ExportReport};
pub use import::{DEFAULT_MAX_LINE_BYTES, ImportOptions, ImportReport, MAX_LINE_LIMIT, OnExisting};
pub use live::{LiveChange, LiveEvent, LiveQuery, LiveResult, LiveUpdate};
pub use log::{LogCallback, LogEntry, LogLevel, Logger, describe_error};
pub use merge::WriteId;
pub use merge::conflicts::{Conflicts, DeleteConflict, Deletion, FieldConflict};
pub use merge::custom::{CustomInput, RuleFailure, RuleFunction, Rules, Version};
pub use merge::exchange::SetAsideReport;
/// The raw change log's types: only with the calls that take and give them.
#[cfg(feature = "raw-entries")]
pub use merge::exchange::{
    ApplyReport, Entry, EntryCursor, EntryPage, SNAPSHOT_FORMAT, SnapshotLoad, SnapshotReport,
};
#[cfg(feature = "sync")]
pub use merge::exchange::{LeftUnsent, SetAsideWork};
pub use merge::history::{HistoryChange, HistoryEntry, HistoryKind};
pub use merge::quarantine::QuarantineReport;
pub use migrate::{
    MigrationFailure, MigrationFunction, MigrationProgress, Migrations, ProgressHandler,
};
pub use platform::{DeviceId, Platform};
pub use query::{
    Cursor, Explanation, Found, Query, QueryOptions, Read, SlowQuery, SlowQueryHandler,
};
pub use schema::{FieldType, ItemType, Schema};
/// The `serde_json` this crate takes in [`Schema::from_json`], [`Query::from_json`] and
/// [`Value::from_json`]. Build those values with it, so that they are always of the version
/// the crate is built with. Depending on this crate has two costs, whichever entry point the
/// app calls: `serde_json` comes in at exactly that version, so the app and its other
/// dependencies must use it too, and with `arbitrary_precision` on, which cargo then turns on
/// for every crate of the app that uses `serde_json` (it keeps each number's text, so that
/// whole numbers beyond 64 bits are read exactly or refused, never rounded). The text entry
/// points [`Schema::parse`] and [`Query::parse`] only spare the app's own code from using
/// `serde_json` types.
pub use serde_json;
/// A platform for tests: a clock the test sets and random bytes that are **not** secure. Only
/// with the `test-platform` feature, so that an app cannot use it by mistake.
#[cfg(any(test, feature = "test-platform"))]
pub use test_platform::TestPlatform;
pub use value::{Decimal, Record, Value};
pub use write::{KeyGenerator, Transaction};

/// The version of this crate, shared by every CairnDB crate and package.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
