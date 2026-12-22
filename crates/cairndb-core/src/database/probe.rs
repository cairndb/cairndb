//! Telling a CairnDB database from another file before opening or deleting it: a file that
//! holds another app's data is refused and left as it is (`spec/data-model.md` section 2).

use std::path::Path;

use rusqlite::Connection;
use rusqlite::config::DbConfig;

use super::open::set_exclusive;
use super::path::{open_file, open_immutable};
use super::swap::suffixed;
use crate::error::{Error, ErrorKind, Result};
use crate::platform::Platform;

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
///
/// A stop can leave the main file part-way through a write that SQLite finishes or undoes
/// when it next opens the file: a checkpoint, which copies pages from the log into it, or the
/// commit that creates a database, in rollback-journal mode. Read alone, such a main file may
/// not show CairnDB's tables, or not read at all. A create's journal ([`journal`]) with no log
/// means a cut create, which SQLite rolls back to an empty file; with no journal to play
/// back, the log is read ([`read_through_log`]). Any other journal keeps the main file's
/// verdict: a connection that may write would play it back into the file.
pub(crate) fn check_file_is_cairndb(path: &Path, platform: &dyn Platform) -> Result<Checked> {
    let probe = match read_immutable(path)? {
        Probe::Missing => return Ok(Checked::AsItIs),
        Probe::NotSqlite => return Err(not_sqlite()),
        probe => probe,
    };
    let journal = journal(path, platform)?;
    // A log with writes is no SQLite database.
    let log = matches!(read_immutable(&suffixed(path, "-wal"))?, Probe::NotSqlite);
    // A create's journal with no log (CairnDB creates a database before it turns WAL mode on).
    // It is CairnDB's cut create only if what its commit wrote of the main file is CairnDB's:
    // SQLite writes pages in order, so page 1, which holds the start of the list of tables,
    // is there and names `cairn_meta`. Beside another app's file, it stays that app's.
    if matches!(journal, Journal::NewFile) && !log {
        match &probe {
            Probe::Kind(FileKind::CairnDb) => return Ok(Checked::CutCreate),
            Probe::Damaged(_) if first_page_names_cairn_meta(path, platform)? => {
                return Ok(Checked::CutCreate);
            }
            _ => {}
        }
    }
    let refusal = match probe {
        // An empty main file beside a log with writes is another app's.
        Probe::Kind(FileKind::Empty) if log => return Err(not_sqlite()),
        Probe::Kind(FileKind::Empty) if has_journal(path, platform)? => {
            return Ok(Checked::EmptyWithJournal);
        }
        Probe::Kind(FileKind::CairnDb | FileKind::Empty) => return Ok(Checked::AsItIs),
        Probe::Damaged(e) => e,
        Probe::Kind(FileKind::Foreign) | Probe::Missing | Probe::NotSqlite => not_cairndb(),
    };
    // With no journal to play back, the log decides.
    if !matches!(journal, Journal::None) || !log {
        return Err(refusal);
    }
    match read_through_log(path) {
        Ok(FileKind::CairnDb) => Ok(Checked::AsItIs),
        Ok(_) => Err(not_cairndb()),
        // Another app that holds its database blocks the read of its log: its tables, in the
        // main file, already say it is not CairnDB's.
        Err(e)
            if e.kind() == ErrorKind::DatabaseLocked
                && refusal.kind() == ErrorKind::InvalidValue =>
        {
            Err(refusal)
        }
        Err(e) => Err(e),
    }
}

/// What [`check_file_is_cairndb`] found a file it lets through to be.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Checked {
    /// A CairnDB database, a new empty file, or no file.
    AsItIs,
    /// The create of a CairnDB database that a stop cut off while it committed: SQLite rolls it
    /// back to an empty file when it opens it.
    CutCreate,
    /// An empty file with a rollback journal beside it (a create's cut before anything reached
    /// the file, or another app's): it cannot be told from another app's file. Opening makes a
    /// database in it, as in any empty file; deleting refuses it before a connection would play
    /// back or remove the journal.
    EmptyWithJournal,
}

/// Whether a rollback journal is beside the database file at `path`, whatever it holds: SQLite
/// removes or plays back any journal beside an empty file. `false` where the platform cannot
/// say.
fn has_journal(path: &Path, platform: &dyn Platform) -> Result<bool> {
    match platform.file_exists(&suffixed(path, "-journal")) {
        Err(e) if e.kind() == ErrorKind::NotSupported => Ok(false),
        other => other,
    }
}

/// Whether the first page of the file at `path` holds the name `cairn_meta`, as the page 1 a
/// CairnDB create writes does: as a leaf of the list of tables (pages of 8,192 bytes or more),
/// or, when the list takes more pages, in the bytes page 1 held before it split, which SQLite
/// leaves in place unless `secure_delete` is on (CairnDB never turns it on for a database
/// file). `false` if the platform cannot read it, which refuses the file.
fn first_page_names_cairn_meta(path: &Path, platform: &dyn Platform) -> Result<bool> {
    let bytes = match platform.read_file(path, 65_536) {
        Err(e) if e.kind() == ErrorKind::NotSupported => return Ok(false),
        other => other?,
    };
    let Some(bytes) = bytes else {
        return Ok(false);
    };
    // The page size is at byte 16; 1 means 65,536.
    let page_size = match bytes.get(16..18) {
        Some(&[0, 1]) => 65_536,
        Some(&[high, low]) => usize::from(u16::from_be_bytes([high, low])),
        _ => return Ok(false),
    };
    let page = &bytes[..bytes.len().min(page_size)];
    Ok(page.windows(10).any(|w| w == b"cairn_meta"))
}

/// What the file at `path`, whose main file read alone shows another app's tables or does not
/// read, holds once its log is read, the way SQLite reads it when it opens the file. The caller
/// has found no journal SQLite would play back, which this connection would otherwise play
/// back into the file. The connection writes nothing and adds no file: exclusive locking mode
/// keeps the log's index in memory instead of a shared-memory file; `query_only`; and closing
/// it does not copy the log into the file.
fn read_through_log(path: &Path) -> Result<FileKind> {
    let conn = open_file(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(open_error)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    set_exclusive(&conn)?;
    conn.execute_batch("PRAGMA query_only = ON")?;
    let kind = file_kind(&conn).map_err(kind_error)?;
    conn.close().map_err(|(_, e)| Error::from(e))?;
    Ok(kind)
}

/// The first bytes of a rollback journal that SQLite plays back.
const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

/// The rollback journal beside a database file, as SQLite reads it when it opens the file.
enum Journal {
    /// None, or one SQLite does not play back: empty, or with its first byte zero (the
    /// journal of a finished transaction, kept in exclusive locking mode).
    None,
    /// The journal of a transaction that began on an empty file, as SQLite leaves it while it
    /// commits: playing it back cuts the file to nothing.
    NewFile,
    /// Any other: one that puts pages back or names a super-journal, one SQLite reads otherwise,
    /// or one there that the platform cannot read.
    Other,
}

/// The most bytes a journal's header sector has (SQLite's largest sector size).
const MAX_SECTOR: u32 = 65_536;

/// Reads the rollback journal beside the database file at `path`. It is [`Journal::NewFile`]
/// only when SQLite would play it back and that only cuts the file to nothing: the journal's
/// magic, no page records (`nRec` 0, or `0xffffffff` when SQLite counts them from the size),
/// 0 pages at the start (byte 16), sector and page sizes SQLite accepts (bytes 20 and 24; a
/// sector of at least 512 bytes, the least SQLite reads a journal header from), and nothing
/// after the header (zeros to the end of its sector: no page, no super-journal's name).
fn journal(path: &Path, platform: &dyn Platform) -> Result<Journal> {
    let limit = usize::try_from(MAX_SECTOR).unwrap_or(usize::MAX) + 1;
    let file = suffixed(path, "-journal");
    let bytes = match platform.read_file(&file, limit) {
        // A platform that reads no file may still say whether one is there.
        Err(e) if e.kind() == ErrorKind::NotSupported => {
            return Ok(match platform.file_exists(&file) {
                Ok(false) => Journal::None,
                Ok(true) => Journal::Other,
                Err(e) if e.kind() == ErrorKind::NotSupported => Journal::Other,
                Err(e) => return Err(e),
            });
        }
        other => other?,
    };
    let Some(bytes) = bytes else {
        return Ok(Journal::None);
    };
    if bytes.first().copied().unwrap_or(0) == 0 {
        return Ok(Journal::None);
    }
    let word = |at: usize| {
        bytes
            .get(at..at + 4)
            .and_then(|b| b.try_into().ok())
            .map(u32::from_be_bytes)
    };
    let (Some(records), Some(pages), Some(sector), Some(page_size)) =
        (word(8), word(16), word(20), word(24))
    else {
        return Ok(Journal::Other);
    };
    let new_file = bytes[..8] == JOURNAL_MAGIC
        && (records == 0 || records == u32::MAX)
        && pages == 0
        && sector.is_power_of_two()
        && (512..=MAX_SECTOR).contains(&sector)
        && page_size.is_power_of_two()
        && (512..=65_536).contains(&page_size)
        && usize::try_from(sector).is_ok_and(|sector| bytes.len() == sector)
        // The rest of the header sector is zero: no super-journal's name ends in it.
        && bytes[28..].iter().all(|&b| b == 0);
    Ok(if new_file {
        Journal::NewFile
    } else {
        Journal::Other
    })
}

/// What reading a file as immutable found.
pub(super) enum Probe {
    /// No file.
    Missing,
    /// A file that is not a SQLite database.
    NotSqlite,
    /// A SQLite database whose pages do not read whole (SQLite's "malformed"), with the error.
    Damaged(Error),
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
        Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseCorrupt) => {
            Probe::Damaged(kind_error(e))
        }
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
