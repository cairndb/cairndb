//! Log entries for the app (`spec/data-model.md` section 13): what the core did and what went
//! wrong, sent to a callback the app or its binding connects through the platform
//! ([`crate::Platform::logger`]).
//!
//! Entries hold no record data: error messages, which can quote keys and values, are left out
//! unless the logger asks for record data ([`Logger::with_record_data`]).

use std::fmt;

use crate::database::Database;

/// How important a log entry is. Each level includes the ones before it: a logger at `Info`
/// gets `Error`, `Warn` and `Info` entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LogLevel {
    /// Something failed: the app's call returned an error it may not expect, such as `storage`.
    Error,
    /// Something the app should know about: a copied database, quarantined transactions,
    /// refused entries.
    Warn,
    /// What the database did: opened, moved to a schema version, upgraded its format, exported.
    Info,
    /// Every transaction and every exchange of entries.
    Debug,
}

impl LogLevel {
    /// The level's name: `error`, `warn`, `info` or `debug`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }
}

/// One log entry.
#[derive(Clone, Copy, Debug)]
pub struct LogEntry<'a> {
    /// How important it is.
    pub level: LogLevel,
    /// The name of the database it is about.
    pub database: &'a str,
    /// What happened, as a fixed name such as `committed` or `schemaMoved`, for filtering.
    pub event: &'static str,
    /// What happened, for people.
    pub message: &'a str,
}

/// The callback a [`Logger`] sends entries to.
pub type LogCallback = dyn Fn(&LogEntry<'_>) + Send + Sync;

/// Where log entries go: a callback, the most detailed level it wants, and whether entries may
/// quote record data.
pub struct Logger {
    level: LogLevel,
    record_data: bool,
    callback: Box<LogCallback>,
}

impl Logger {
    /// A logger that sends entries up to `level` to `callback`, without record data.
    pub fn new(level: LogLevel, callback: impl Fn(&LogEntry<'_>) + Send + Sync + 'static) -> Self {
        Self {
            level,
            record_data: false,
            callback: Box::new(callback),
        }
    }

    /// Lets entries quote record data: the messages of errors, which can hold keys and
    /// values. Off by default; turn it on only where logs are as private as the database.
    #[must_use]
    pub fn with_record_data(mut self, on: bool) -> Self {
        self.record_data = on;
        self
    }

    /// The most detailed level the logger wants.
    #[must_use]
    pub fn level(&self) -> LogLevel {
        self.level
    }

    /// Whether entries may quote record data.
    #[must_use]
    pub fn record_data(&self) -> bool {
        self.record_data
    }

    /// Whether the logger wants entries of `level`.
    #[must_use]
    pub fn enabled(&self, level: LogLevel) -> bool {
        level <= self.level
    }

    /// Sends an entry about `database` if the logger wants `level`, for a binding or facade
    /// that does something with no database open. `message` gets whether record data may be
    /// quoted, and is called only when the entry is sent.
    pub fn send(
        &self,
        level: LogLevel,
        database: &str,
        event: &'static str,
        message: impl FnOnce(bool) -> String,
    ) {
        if !self.enabled(level) {
            return;
        }
        let message = message(self.record_data);
        (self.callback)(&LogEntry {
            level,
            database,
            event,
            message: &message,
        });
    }
}

impl fmt::Debug for Logger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Logger")
            .field("level", &self.level)
            .field("record_data", &self.record_data)
            .finish_non_exhaustive()
    }
}

impl Database {
    /// Sends a log entry if the platform's logger wants `level`. `message` gets whether record
    /// data may be quoted, and is called only when the entry is sent.
    pub(crate) fn log(
        &self,
        level: LogLevel,
        event: &'static str,
        message: impl FnOnce(bool) -> String,
    ) {
        log_to(self.platform.as_ref(), &self.name, level, event, message);
    }
}

/// Sends a log entry through `platform`'s logger, for code that runs before there is a
/// [`Database`].
pub(crate) fn log_to(
    platform: &dyn crate::platform::Platform,
    database: &str,
    level: LogLevel,
    event: &'static str,
    message: impl FnOnce(bool) -> String,
) {
    if let Some(logger) = platform.logger() {
        logger.send(level, database, event, message);
    }
}

/// An error for a log entry: its name, and its message only when record data may be quoted.
#[must_use]
pub fn describe_error(error: &crate::error::Error, record_data: bool) -> String {
    if record_data {
        error.to_string()
    } else {
        error.name().to_owned()
    }
}
