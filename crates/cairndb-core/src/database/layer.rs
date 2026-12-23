//! A layer between SQLite and the platform's files that a database's files go through, such as
//! encryption at rest (`spec/encryption.md` section 5), and the connection such a database is
//! opened with. The layer is given by the facade; the core holds no key and does no
//! cryptography. It opens the database through the layer's SQLite file system, with the settings
//! of section 5.6, and calls the layer at the points the layer needs.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use super::open::set_exclusive;
use super::path::sqlite_path;
use crate::error::{Error, ErrorKind, Result};
use crate::platform::Platform;

/// A layer that a database's files go through ([`OpenOptions::with_file_layer`]): the
/// facade's encryption at rest.
///
/// [`OpenOptions::with_file_layer`]: super::OpenOptions::with_file_layer
pub trait FileLayer: Send {
    /// Makes the layer ready for the database file at `path`, before SQLite opens it, and
    /// returns how SQLite opens it. Encryption reads or creates the key file here. A new file
    /// gets `page_size` (the app's [`OpenOptions::with_page_size`], checked to be a power of
    /// two from 512 to 65,536); an existing one keeps its own.
    ///
    /// [`OpenOptions::with_page_size`]: super::OpenOptions::with_page_size
    ///
    /// # Errors
    ///
    /// Any error of the layer; the database is not opened.
    fn prepare(
        &mut self,
        path: &Path,
        platform: &dyn Platform,
        page_size: u32,
    ) -> Result<LayerSettings>;

    /// Called once the database file is open, holds the core's tables (a new one's are committed)
    /// and this connection holds SQLite's exclusive lock on it: no other connection, in this process or
    /// another, can open the database until it is closed. Encryption changes its key file here.
    ///
    /// # Errors
    ///
    /// Any error of the layer; the database is not opened.
    fn opened(&mut self, platform: &dyn Platform) -> Result<()>;

    /// The files beside the database file that belong to it, such as the key file. Deleting
    /// the database removes them after the database file.
    fn files(&self) -> Vec<PathBuf>;

    /// Whether the layer encrypts everything it writes, the database file and its WAL, so that
    /// the database is not plain on disk ([`Database::plain_on_disk`]).
    ///
    /// [`Database::plain_on_disk`]: super::Database::plain_on_disk
    fn encrypts(&self) -> bool;

    /// The log entries the layer has for the app since it was last asked, each an event name
    /// and a message (`spec/data-model.md` section 13). The core logs them at level `warn`
    /// once the database is open.
    fn take_log(&mut self) -> Vec<(&'static str, String)>;
}

/// How SQLite opens a database file that goes through a [`FileLayer`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct LayerSettings {
    /// The name of the SQLite file system (VFS) the layer registered.
    pub vfs: String,
    /// The page size, set before anything is written, and checked on an existing file.
    pub page_size: u32,
    /// The bytes SQLite reserves at the end of every page for the layer.
    pub reserved_bytes: u8,
}

impl LayerSettings {
    /// Settings with these values.
    #[must_use]
    pub fn new(vfs: impl Into<String>, page_size: u32, reserved_bytes: u8) -> Self {
        Self {
            vfs: vfs.into(),
            page_size,
            reserved_bytes,
        }
    }
}

/// Opens a connection to the database file at `path` through the layer's file system, with
/// the settings of `spec/encryption.md` section 5.6, before the core reads anything: exclusive
/// locking, the reserved bytes, temporary storage in memory and no memory-mapped reads. A new
/// file gets the page size and goes to WAL mode by way of an in-memory journal (5.7, step 2), so
/// no journal file is ever made; an existing one must be in WAL mode with the page size given.
/// The connection keeps up to `statements` prepared statements for reuse.
pub(super) fn connect(
    path: &Path,
    settings: &LayerSettings,
    statements: usize,
) -> Result<Connection> {
    let conn = Connection::open_with_flags_and_vfs(
        sqlite_path(path),
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        settings.vfs.as_str(),
    )?;
    set_exclusive(&conn)?;
    set_reserved_bytes(&conn, settings.reserved_bytes)?;
    conn.execute_batch("PRAGMA temp_store = MEMORY; PRAGMA mmap_size = 0")?;
    let pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
    if pages == 0 {
        conn.execute_batch(&format!("PRAGMA page_size = {}", settings.page_size))?;
        conn.query_row("PRAGMA journal_mode = MEMORY", [], |_| Ok(()))?;
        let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(Error::new(
                ErrorKind::Storage,
                format!("a new encrypted database file went to journal mode {mode}, not WAL"),
            ));
        }
    } else {
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(Error::new(
                ErrorKind::Storage,
                format!("an encrypted database file in journal mode {mode}, not WAL"),
            ));
        }
        let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
        if page_size != i64::from(settings.page_size) {
            return Err(Error::new(
                ErrorKind::Storage,
                format!(
                    "the database file's page size is {page_size}, its key file's {}",
                    settings.page_size
                ),
            ));
        }
    }
    conn.set_prepared_statement_cache_capacity(statements);
    Ok(conn)
}

/// Sets the bytes SQLite reserves at the end of every page of `main`. It takes effect on a new
/// file; on an existing one SQLite keeps the count the file has, which the layer checks.
fn set_reserved_bytes(conn: &Connection, reserved: u8) -> Result<()> {
    let mut count = std::ffi::c_int::from(reserved);
    // SAFETY: `conn.handle()` is the open connection's handle, used only during this call and
    // while `conn` is borrowed. `SQLITE_FCNTL_RESERVE_BYTES` takes a pointer to one `int`,
    // which lives on this stack frame for the call; SQLite handles the operation itself,
    // without the file system, and keeps no pointer to it.
    #[allow(
        unsafe_code,
        reason = "SQLite sets reserved bytes only through sqlite3_file_control"
    )]
    let code = unsafe {
        rusqlite::ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr(),
            rusqlite::ffi::SQLITE_FCNTL_RESERVE_BYTES,
            std::ptr::from_mut(&mut count).cast(),
        )
    };
    if code == rusqlite::ffi::SQLITE_OK {
        Ok(())
    } else {
        Err(Error::new(
            ErrorKind::Storage,
            format!("SQLite did not set the reserved bytes (code {code})"),
        ))
    }
}
