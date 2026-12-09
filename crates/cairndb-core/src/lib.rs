//! The CairnDB core: one database on one device, on SQLite.
//!
//! It opens and creates databases, checks schemas and moves a database through its schema
//! versions, and inserts, changes, deletes and reads records in transactions. Every write goes
//! into the change log and, in the same SQLite transaction, into the record tables, as
//! `spec/storage.md` (storage format 1) lays them out. Devices exchange log entries and merge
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

mod cbor;
mod chain;
mod database;
mod derive;
mod error;
mod json;
mod live;
mod merge;
mod platform;
mod query;
mod schema;
mod storage;
mod typed;
mod value;
mod write;

pub use database::{Database, Location};
pub use error::{Error, ErrorKind, Result};
pub use live::{LiveChange, LiveEvent, LiveQuery, LiveResult, LiveUpdate};
pub use merge::WriteId;
pub use merge::conflicts::{Conflicts, DeleteConflict, Deletion, FieldConflict};
pub use merge::custom::{CustomInput, RuleFailure, RuleFunction, Version};
pub use merge::exchange::{ApplyReport, Entry};
pub use merge::history::{HistoryChange, HistoryEntry, HistoryKind};
pub use merge::quarantine::QuarantineReport;
pub use platform::{DeviceId, Platform, TestPlatform};
pub use query::{
    Cursor, Explanation, Found, Query, QueryOptions, Read, SlowQuery, SlowQueryHandler,
};
pub use schema::{FieldType, ItemType, Schema};
pub use value::{Decimal, Record, Value};
pub use write::Transaction;

/// The version of this crate, shared by every CairnDB crate and package.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
