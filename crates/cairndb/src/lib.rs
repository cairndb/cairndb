//! CairnDB: a local-first database. Records live on the device and merge with a rule per field,
//! and sync between devices through a relay (the `sync` feature).
//!
//! This crate is the public facade: it re-exports the core's API and adds a platform for
//! native programs, [`SystemPlatform`]. Queries run once ([`Database::find`]) or live
//! ([`Database::subscribe`]). With the `sync` feature, the `sync` module syncs a database with
//! other devices through a relay. With the `attachments` feature, the `attachments` module
//! keeps files with records. With the `raw-entries` feature,
//! `Database::entries_since` and `Database::apply` exchange change log entries between
//! databases directly, for tests; their entries hold attachment keys, which no call an app is
//! meant to use gives. The `sync` feature turns them on for its host: they are not for apps
//! then either. They are **unstable**, as are [`Database::version_vector`],
//! [`Database::check_derived_tables`] and [`Database::explain`]: each may change or go in any
//! version, without notice.
//!
//! ```no_run
//! use std::collections::BTreeMap;
//! use std::path::Path;
//! use cairndb::{Database, Location, Schema, SystemPlatform, Value};
//!
//! let v1 = Schema::parse(r#"{"version": 1, "collections": {"notes": {
//!     "primaryKey": "id", "fields": {"id": {"type": "string"}, "title": {"type": "string"}}
//! }}}"#)?;
//! // Write numbers are recorded outside the database file, in a folder that is never copied
//! // or backed up with it.
//! let platform = SystemPlatform::new("/var/lib/my-app/cairndb-device")?;
//! let mut db = Database::open(Location::File(Path::new("notes.db")), "notes", &[v1], Box::new(platform))?;
//! let key = db.insert("notes", &BTreeMap::from([("title".to_owned(), Value::from("Hello"))]))?;
//! assert!(db.get("notes", &key)?.is_some());
//! # Ok::<(), cairndb::Error>(())
//! ```

pub use cairndb_core::serde_json;
/// The raw change log's types, with the calls that take and give them (`raw-entries`).
#[cfg(feature = "raw-entries")]
pub use cairndb_core::{
    ApplyReport, Entry, EntryCursor, EntryPage, SNAPSHOT_FORMAT, SnapshotLoad, SnapshotReport,
};
pub use cairndb_core::{
    Checkpoint, CompactReport, Conflicts, Cursor, CustomInput, DEFAULT_MAX_LINE_BYTES, Database,
    Decimal, DeleteConflict, Deletion, DeviceId, Durability, EXPORT_FORMAT, Error, ErrorKind,
    Explanation, ExportOptions, FieldConflict, FieldType, Found, HistoryChange, HistoryEntry,
    HistoryKind, ImportOptions, ImportReport, ItemType, KeyGenerator, LiveChange, LiveEvent,
    LiveQuery, LiveResult, LiveUpdate, Location, LogCallback, LogEntry, LogLevel, Logger,
    MAX_LINE_LIMIT, OnExisting, Platform, QuarantineReport, Query, QueryOptions, Read, Record,
    Result, RuleFailure, RuleFunction, Rules, Schema, SetAsideReport, SlowQuery, SlowQueryHandler,
    Transaction, Value, Version, WriteId, describe_error,
};
pub use cairndb_core::{
    MigrationFailure, MigrationFunction, MigrationProgress, Migrations, OpenOptions,
    ProgressHandler,
};

#[cfg(feature = "test-platform")]
pub use cairndb_core::TestPlatform;

#[cfg(not(target_family = "wasm"))]
mod system;
#[cfg(not(target_family = "wasm"))]
pub use system::SystemPlatform;

#[cfg(feature = "attachments")]
pub mod attachments;
#[cfg(feature = "encryption")]
pub mod encryption;
#[cfg(feature = "sync")]
pub mod sync;
pub use cairndb_core::{FileLayer, LayerSettings};

/// The version of this crate, shared by every CairnDB crate and package.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn version_is_three_numbers_with_an_optional_pre_release() {
        let (release, pre) = VERSION.split_once('-').unwrap_or((VERSION, ""));
        let numbers: Vec<&str> = release.split('.').collect();
        assert_eq!(numbers.len(), 3, "{VERSION}");
        assert!(
            numbers.iter().all(|n| n.parse::<u64>().is_ok()),
            "{VERSION}"
        );
        let tags = ["alpha.", "beta.", "rc."];
        assert!(
            pre.is_empty() || tags.iter().any(|t| pre.starts_with(t)),
            "{VERSION}"
        );
    }
}
