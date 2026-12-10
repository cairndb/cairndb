//! Telling a CairnDB database from another file before opening or deleting it: a file that
//! holds another app's data is refused and left as it is (`spec/data-model.md` section 2).

use std::path::Path;

use rusqlite::Connection;

use super::path::{open_file, open_immutable};
use crate::error::{Error, ErrorKind, Result};

/// What a SQLite file holds, for opening and deleting.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FileKind {
    /// A CairnDB database: it has `cairn_meta`.
    CairnDb,
    /// Another app's database: tables, or an application id or user version, but no
    /// `cairn_meta`.
    Foreign,
    /// Nothing yet: a new file, which may become a CairnDB database.
    Empty,
}

/// What the database open on `conn` holds.
pub(super) fn file_kind(conn: &Connection) -> rusqlite::Result<FileKind> {
    let (exists, objects, application, version): (i64, i64, i64, i64) = conn.query_row(
        "SELECT (SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'cairn_meta'),
                (SELECT count(*) FROM sqlite_master),
                (SELECT application_id FROM pragma_application_id),
                (SELECT user_version FROM pragma_user_version)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    Ok(if exists > 0 {
        FileKind::CairnDb
    } else if objects > 0 || application != 0 || version != 0 {
        FileKind::Foreign
    } else {
        FileKind::Empty
    })
}

/// The error of reading a file to see what it holds: `invalidValue` if it is not SQLite,
/// `databaseLocked` if another connection holds it.
pub(super) fn kind_error(e: rusqlite::Error) -> Error {
    if e.sqlite_error_code() == Some(rusqlite::ErrorCode::NotADatabase) {
        return not_cairndb();
    }
    let e = Error::from(e);
    if e.kind() == ErrorKind::DatabaseLocked {
        Error::new(
            ErrorKind::DatabaseLocked,
            "the database is open in another connection",
        )
    } else {
        e
    }
}

/// Whether the database open on `conn` is a CairnDB database, or a new, empty file it may
/// become: refuses with `invalidValue` a file that is not SQLite, and another app's SQLite
/// database (`spec/data-model.md` section 2): adding CairnDB's tables to it would mix the
/// two, and deleting the database would then delete the other app's data too. Returns
/// whether `cairn_meta` is there.
pub(crate) fn check_is_cairndb(conn: &Connection) -> Result<bool> {
    match file_kind(conn).map_err(kind_error)? {
        FileKind::CairnDb => Ok(true),
        FileKind::Foreign => Err(not_cairndb()),
        FileKind::Empty => Ok(false),
    }
}

/// Checks the file at `path` as [`check_is_cairndb`] does, without changing it or adding a
/// file beside it, before a connection that may write opens it: closing that connection
/// would take another app's log into its file. A path with no file passes.
///
/// The file is read as immutable, which reads the main file only, takes no lock and makes
/// no file. CairnDB makes its tables before it turns WAL mode on, so its main file always
/// shows them. A main file that shows nothing while a WAL log with writes lies beside it
/// belongs to another app, whose tables are all in that log.
pub(crate) fn check_file_is_cairndb(path: &Path) -> Result<()> {
    match read_immutable(path)? {
        Probe::Missing | Probe::Kind(FileKind::CairnDb) => Ok(()),
        Probe::Kind(FileKind::Foreign) => Err(not_cairndb()),
        Probe::NotSqlite => Err(not_sqlite()),
        Probe::Kind(FileKind::Empty) => {
            let mut log = path.as_os_str().to_owned();
            log.push("-wal");
            // A log with writes is no SQLite database; a missing or empty one holds nothing.
            match read_immutable(Path::new(&log))? {
                Probe::NotSqlite => Err(not_sqlite()),
                _ => Ok(()),
            }
        }
    }
}

/// What reading a file as immutable found.
pub(super) enum Probe {
    /// No file.
    Missing,
    /// A file that is not a SQLite database.
    NotSqlite,
    /// A SQLite database.
    Kind(FileKind),
}

/// Reads the file at `path` as immutable: the file only, with no lock and no file made
/// beside it. A path that is not UTF-8 cannot be written as a URI, so it is read read-only
/// instead, which in WAL mode may make the shared-memory file beside it.
pub(super) fn read_immutable(path: &Path) -> Result<Probe> {
    let opened = match open_immutable(path) {
        Some(opened) => opened,
        None => open_read_only(path),
    };
    let conn = match opened {
        Ok(conn) => conn,
        Err(e) if cannot_open(&e) => return missing(path),
        Err(e) => return Err(open_error(e)),
    };
    let probe = match file_kind(&conn) {
        Ok(kind) => Probe::Kind(kind),
        Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::NotADatabase) => {
            Probe::NotSqlite
        }
        Err(e) if not_read(&e) => return Err(cannot_be_opened(&e)),
        Err(e) => return Err(kind_error(e)),
    };
    conn.close().map_err(|(_, e)| Error::from(e))?;
    Ok(probe)
}

/// Whether SQLite opened a file but could not read it, as with a folder on some systems,
/// which it reads at once or at the first query.
pub(super) fn not_read(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(f, _)
            if f.extended_code == rusqlite::ffi::SQLITE_IOERR_READ
                || f.extended_code == rusqlite::ffi::SQLITE_IOERR_SHORT_READ
    )
}

/// The error for a failed open of a file being checked.
pub(super) fn open_error(e: rusqlite::Error) -> Error {
    if not_read(&e) {
        cannot_be_opened(&e)
    } else {
        e.into()
    }
}

/// Whether SQLite could not open a file, as it says for one that does not exist.
pub(super) fn cannot_open(e: &rusqlite::Error) -> bool {
    e.sqlite_error_code() == Some(rusqlite::ErrorCode::CannotOpen)
}

/// What to make of a file the immutable read could not open. It is missing only if a plain
/// open of the same path fails too; a file there that the URI did not reach (a path the URI
/// changed, or one a file system reads otherwise) cannot be checked, and is refused.
///
/// Opening without a query changes nothing: SQLite reads only the file's header, and takes
/// no lock and makes no file beside it until it is queried (though a file system may open it
/// for writing). A file that neither open reaches may also be one this device may not read
/// and write: deleting asks the platform whether anything is there (`delete.rs`).
pub(super) fn missing(path: &Path) -> Result<Probe> {
    match open_read_only(path) {
        Ok(conn) => {
            drop(conn);
            Err(Error::new(
                ErrorKind::InvalidValue,
                "the file could not be checked to be a CairnDB database, and was left as it \
                 is; give a path without unusual characters",
            ))
        }
        Err(e) if cannot_open(&e) => Ok(Probe::Missing),
        Err(e) => Err(open_error(e)),
    }
}

pub(super) fn open_read_only(path: &Path) -> rusqlite::Result<Connection> {
    open_file(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
}

/// The error for something at a database's path that SQLite cannot open or read: a file this
/// device may not read and write, or a folder. Opening and deleting leave it as it is.
pub(crate) fn cannot_be_opened(cause: &dyn std::fmt::Display) -> Error {
    Error::new(
        ErrorKind::Storage,
        format!(
            "a file of the database could not be opened ({cause}), and was left as it is; check \
             that it is a file this device may read and write"
        ),
    )
}

/// The error for a file that is not SQLite to the core: another app's file, or an encrypted
/// database, whose pages open only with its key file and its key (`spec/encryption.md` section
/// 5.7). Opening and deleting leave it as they find it.
pub(crate) fn not_sqlite() -> Error {
    Error::new(
        ErrorKind::InvalidValue,
        "the file is not a CairnDB database, and was left as it is; it may be an encrypted \
         database, which opens only with its encryption options and its key file (one whose key \
         file is lost cannot be opened)",
    )
}

/// The error for a file that is not a CairnDB database, which opening and deleting leave as
/// they find it.
pub(crate) fn not_cairndb() -> Error {
    Error::new(
        ErrorKind::InvalidValue,
        "the file is not a CairnDB database, and was left as it is; give the path of a CairnDB \
         database, or of a file that does not exist yet",
    )
}
