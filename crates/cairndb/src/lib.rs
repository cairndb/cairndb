//! CairnDB: a local-first database. Records live on the device, sync between devices, and merge
//! with a rule per field.
//!
//! This crate is the public facade: it re-exports the core's API and adds a platform for
//! native programs, [`SystemPlatform`]. So far a database works on one device; merging, queries
//! and live queries follow (see the repository's `ROADMAP.md`).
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

pub use cairndb_core::{
    Cursor, Explanation, Found, Query, QueryOptions, Read, SlowQuery, SlowQueryHandler,
};
pub use cairndb_core::{
    Database, Decimal, DeviceId, Error, ErrorKind, FieldType, ItemType, Location, Platform, Record,
    Result, Schema, TestPlatform, Transaction, Value,
};

#[cfg(not(target_family = "wasm"))]
mod system;
#[cfg(not(target_family = "wasm"))]
pub use system::SystemPlatform;

/// The version of this crate, shared by every CairnDB crate and package.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn version_has_three_parts() {
        assert_eq!(VERSION.split('.').count(), 3);
    }
}
