//! The one error type of the core. Each kind carries the error name the spec uses, so every
//! binding reports the same names.

use std::fmt;

/// What went wrong, by the error names of the spec (`spec/data-model.md` section 10,
/// `spec/storage.md` section 14, `spec/query.md` section 12).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The database was written in a storage format newer than this core knows.
    FormatTooNew,
    /// The database holds a schema version newer than the newest the app gives.
    SchemaTooOld,
    /// A schema, or the list of schema versions, breaks a rule of the data model.
    InvalidSchema,
    /// A schema version changed after it was used, or a change between versions is not allowed.
    SchemaChangeNotAllowed,
    /// A value does not fit its field, or a write is malformed.
    InvalidValue,
    /// A required field has no value.
    Required,
    /// An insert gives a key that a live record already has.
    Exists,
    /// A write names a record that does not exist, or a restore names a write that did not set
    /// the field (`spec/data-model.md` sections 8.3 and 10).
    NotFound,
    /// A device's own counter total would leave 64 bits.
    CounterOverflow,
    /// The schema uses something this version of CairnDB does not support yet: `text` fields
    /// (`spec/data-model.md` section 6.2).
    NotSupported,
    /// SQLite or the platform's storage failed (`spec/data-model.md` section 10).
    Storage,
    /// `resolve` or `resolveDelete` found no open conflict to resolve.
    NoConflict,
    /// A received transaction was made under another schema with the same version number.
    SchemaMismatch,
    /// A received transaction is not in the canonical encoding.
    InvalidEncoding,
    /// A received transaction uses write ids this device holds for a different transaction.
    WriteIdReused,
    /// A query's shape is wrong, or it does not fit the schema (`spec/query.md` section 12).
    InvalidQuery,
    /// `requireIndex` is on and no index is usable for a query (`spec/query.md` section 10.3).
    NoIndex,
    /// In development mode, a migration function failed while the database moved to a new
    /// version (`spec/migrations.md` section 4.4).
    MigrationFailed,
    /// The device's storage is full; the transaction was rolled back (`spec/storage.md`
    /// section 4.8).
    StorageFull,
    /// The database file is open in another connection, in this process or another
    /// (`spec/data-model.md` section 2).
    DatabaseLocked,
}

impl ErrorKind {
    /// Every kind, in the order they are declared here, so that a binding can build its own
    /// list of names, hints and anchors from the core instead of copying it. A slice, so that
    /// a new kind changes no public type.
    pub const ALL: &'static [Self] = &[
        Self::FormatTooNew,
        Self::SchemaTooOld,
        Self::InvalidSchema,
        Self::SchemaChangeNotAllowed,
        Self::InvalidValue,
        Self::Required,
        Self::Exists,
        Self::NotFound,
        Self::CounterOverflow,
        Self::NotSupported,
        Self::Storage,
        Self::NoConflict,
        Self::SchemaMismatch,
        Self::InvalidEncoding,
        Self::WriteIdReused,
        Self::InvalidQuery,
        Self::NoIndex,
        Self::MigrationFailed,
        Self::StorageFull,
        Self::DatabaseLocked,
    ];

    /// The error's name as the spec writes it, such as `invalidValue`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::FormatTooNew => "formatTooNew",
            Self::SchemaTooOld => "schemaTooOld",
            Self::InvalidSchema => "invalidSchema",
            Self::SchemaChangeNotAllowed => "schemaChangeNotAllowed",
            Self::InvalidValue => "invalidValue",
            Self::Required => "required",
            Self::Exists => "exists",
            Self::NotFound => "notFound",
            Self::CounterOverflow => "counterOverflow",
            Self::NotSupported => "notSupported",
            Self::Storage => "storage",
            Self::NoConflict => "noConflict",
            Self::SchemaMismatch => "schemaMismatch",
            Self::InvalidEncoding => "invalidEncoding",
            Self::WriteIdReused => "writeIdReused",
            Self::InvalidQuery => "invalidQuery",
            Self::NoIndex => "noIndex",
            Self::MigrationFailed => "migrationFailed",
            Self::StorageFull => "storageFull",
            Self::DatabaseLocked => "databaseLocked",
        }
    }

    /// A short hint for people on how to fix the error (`spec/data-model.md` section 10).
    #[must_use]
    pub fn hint(self) -> &'static str {
        match self {
            Self::FormatTooNew => {
                "Update the app to a version of CairnDB that knows this storage format."
            }
            Self::SchemaTooOld => {
                "A newer version of the app has used this database: update the app."
            }
            Self::InvalidSchema => "Fix the schema as the message says; nothing in it was applied.",
            Self::SchemaChangeNotAllowed => {
                "Never change a schema version once used; add a new version. To change a field's type, add a new field and fill it with a migration."
            }
            Self::InvalidValue => {
                "Check the value against the field's type, and the collection and field names, in the schema."
            }
            Self::Required => {
                "Give the field a value, or make it optional in a new schema version."
            }
            Self::Exists => {
                "Use update or upsert to change a record that exists, or leave the key out to get a new one."
            }
            Self::NotFound => {
                "Check the key: the record may have been deleted, on this device or another."
            }
            Self::CounterOverflow => {
                "Keep each device's total of the counter within 64 bits, for example with a smaller scale."
            }
            Self::NotSupported => "Use a string field until collaborative text is offered.",
            Self::Storage => {
                "Check that the database file can be read and written and is not damaged; the message says what failed."
            }
            Self::NoConflict => {
                "Read the record's conflicts again: another write may have resolved this one."
            }
            Self::SchemaMismatch => {
                "Two builds of the app use different schemas under one version number: give every change a new version."
            }
            Self::InvalidEncoding => {
                "The entry was damaged on the way or made by faulty code: get it again from the sender."
            }
            Self::WriteIdReused => {
                "A copy of a database wrote under another copy's device id; the docs on copied databases say what to do."
            }
            Self::InvalidQuery => "Fix the part of the query the message names.",
            Self::NoIndex => {
                "Declare an index the query can use, in a new schema version, or turn off requireIndex."
            }
            Self::StorageFull => {
                "Free space on the device or remove data, then try again; nothing was written and the database is still usable."
            }
            Self::DatabaseLocked => {
                "Close the other connection to this database first: a database file is open once at a time."
            }
            Self::MigrationFailed => {
                "Fix the migration function the message names, or its examples; in release builds the step's outputs keep older values until a retry succeeds."
            }
        }
    }

    /// The anchor of the error on the documentation's error page: `errors#` and the name in
    /// lower case with hyphens, such as `errors#invalid-value` (`spec/data-model.md` section 10).
    #[must_use]
    pub fn docs_anchor(self) -> String {
        let mut anchor = String::from("errors#");
        for c in self.name().chars() {
            if c.is_ascii_uppercase() {
                anchor.push('-');
                anchor.push(c.to_ascii_lowercase());
            } else {
                anchor.push(c);
            }
        }
        anchor
    }
}

/// An error from the core: a kind, which carries the spec's error name, and a message for people.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    kind: ErrorKind,
    message: String,
}

impl Error {
    /// Makes an error of `kind` with a message saying what was wrong.
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// The kind of error.
    #[must_use]
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The spec's name for the error, such as `invalidValue`.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.kind.name()
    }

    /// The message for people.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// A short hint for people on how to fix the error.
    #[must_use]
    pub fn hint(&self) -> &'static str {
        self.kind.hint()
    }

    /// The error's anchor on the documentation's error page, such as `errors#invalid-value`.
    #[must_use]
    pub fn docs_anchor(&self) -> String {
        self.kind.docs_anchor()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind.name(), self.message)
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        let kind = match error.sqlite_error_code() {
            // Disk full, or the page limit reached: SQLite rolls the statement back, and the
            // caller rolls back the transaction (`spec/storage.md` section 4.8).
            Some(rusqlite::ErrorCode::DiskFull) => ErrorKind::StorageFull,
            // Another connection holds the database. `SQLITE_LOCKED` is a conflict inside one
            // connection (a table in use by a statement still running): a bug, not another
            // connection, so it stays `storage`.
            Some(rusqlite::ErrorCode::DatabaseBusy) => ErrorKind::DatabaseLocked,
            _ => ErrorKind::Storage,
        };
        Self::new(kind, format!("SQLite: {error}"))
    }
}

/// The core's result type.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Shorthand for an error of `kind`.
pub(crate) fn err<T>(kind: ErrorKind, message: impl Into<String>) -> Result<T> {
    Err(Error::new(kind, message))
}

#[cfg(test)]
mod tests {
    use super::{Error, ErrorKind};

    #[test]
    fn all_lists_every_kind_once() {
        let names: std::collections::BTreeSet<&str> =
            ErrorKind::ALL.iter().map(|k| k.name()).collect();
        assert_eq!(names.len(), ErrorKind::ALL.len());
        // Every kind has its place in `ALL`: a kind added to the enum but not to `ALL` fails
        // to compile here (no wildcard arm), or fails the check below.
        let place = |kind: ErrorKind| match kind {
            ErrorKind::FormatTooNew => 0,
            ErrorKind::SchemaTooOld => 1,
            ErrorKind::InvalidSchema => 2,
            ErrorKind::SchemaChangeNotAllowed => 3,
            ErrorKind::InvalidValue => 4,
            ErrorKind::Required => 5,
            ErrorKind::Exists => 6,
            ErrorKind::NotFound => 7,
            ErrorKind::CounterOverflow => 8,
            ErrorKind::NotSupported => 9,
            ErrorKind::Storage => 10,
            ErrorKind::NoConflict => 11,
            ErrorKind::SchemaMismatch => 12,
            ErrorKind::InvalidEncoding => 13,
            ErrorKind::WriteIdReused => 14,
            ErrorKind::InvalidQuery => 15,
            ErrorKind::NoIndex => 16,
            ErrorKind::MigrationFailed => 17,
            ErrorKind::StorageFull => 18,
            ErrorKind::DatabaseLocked => 19,
        };
        let places: Vec<usize> = ErrorKind::ALL.iter().map(|k| place(*k)).collect();
        assert_eq!(places, (0..20).collect::<Vec<_>>());
    }

    #[test]
    fn only_another_connection_is_databaselocked() {
        let sqlite = |code: i32| {
            Error::from(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                None,
            ))
            .kind()
        };
        assert_eq!(
            sqlite(rusqlite::ffi::SQLITE_BUSY),
            ErrorKind::DatabaseLocked
        );
        assert_eq!(sqlite(rusqlite::ffi::SQLITE_LOCKED), ErrorKind::Storage);
        assert_eq!(sqlite(rusqlite::ffi::SQLITE_FULL), ErrorKind::StorageFull);
    }

    #[test]
    fn every_error_has_a_hint_and_an_anchor() {
        assert_eq!(
            ErrorKind::InvalidValue.docs_anchor(),
            "errors#invalid-value"
        );
        assert_eq!(
            ErrorKind::FormatTooNew.docs_anchor(),
            "errors#format-too-new"
        );
        assert_eq!(ErrorKind::NoIndex.docs_anchor(), "errors#no-index");
        assert!(ErrorKind::StorageFull.hint().ends_with("usable."));
    }

    /// A full disk is a page limit here: SQLite reports both as `SQLITE_FULL`.
    #[test]
    fn a_full_storage_rolls_the_transaction_back_and_the_database_stays_usable() {
        full_storage(crate::Location::Memory);
        let dir = std::env::temp_dir().join(format!("cairndb-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        full_storage(crate::Location::File(&dir.join("full.sqlite")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn full_storage(location: crate::Location<'_>) {
        use std::collections::BTreeMap;

        use crate::{Database, Platform, Schema, TestPlatform, Value};

        let schema = Schema::parse(
            r#"{"version": 1, "collections": {"notes": {"primaryKey": "id",
                "fields": {"id": {"type": "string"}, "text": {"type": "string"}}}}}"#,
        )
        .unwrap();
        let platform = std::sync::Arc::new(TestPlatform::new(1_000, 1));
        let mut db = Database::open(
            location,
            "full",
            &[schema],
            Box::new(std::sync::Arc::clone(&platform)),
        )
        .unwrap();
        let note = |id: &str, size: usize| {
            BTreeMap::from([
                ("id".to_owned(), Value::from(id)),
                ("text".to_owned(), Value::from("x".repeat(size))),
            ])
        };
        db.insert("notes", &note("small", 10)).unwrap();
        let pages: i64 = db
            .conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap();
        db.conn
            .pragma_update(None, "max_page_count", pages + 2)
            .unwrap();
        let vector = db.version_vector().unwrap();
        let full = db.write(|tx| {
            tx.insert("notes", &note("a", 10))?;
            tx.insert("notes", &note("big", 200_000))?;
            Ok(())
        });
        assert_eq!(full.unwrap_err().kind(), ErrorKind::StorageFull);
        assert!(db.get("notes", "a").unwrap().is_none());
        assert_eq!(db.version_vector().unwrap(), vector);
        assert_eq!(
            platform.load_write_number(&db.device_id()).unwrap(),
            Some(1)
        );
        db.check_derived_tables().unwrap();
        // Small writes still fit, and with room again, so does the big one.
        db.insert("notes", &note("a", 10)).unwrap();
        db.conn
            .pragma_update(None, "max_page_count", 1_000_000)
            .unwrap();
        db.insert("notes", &note("big", 200_000)).unwrap();
        db.check_derived_tables().unwrap();
        assert_eq!(db.version_vector().unwrap()[&db.device_id()], 3);
    }
}
