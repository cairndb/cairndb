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
}

impl ErrorKind {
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
        }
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
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind.name(), self.message)
    }
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::new(ErrorKind::Storage, format!("SQLite: {error}"))
    }
}

/// The core's result type.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Shorthand for an error of `kind`.
pub(crate) fn err<T>(kind: ErrorKind, message: impl Into<String>) -> Result<T> {
    Err(Error::new(kind, message))
}
