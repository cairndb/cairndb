//! Deleting a whole database (`spec/data-model.md` section 2): its file, SQLite's journal files
//! beside it, and the platform's write-number record of its device id.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, OptionalExtension};

use super::Database;
use super::open::set_exclusive;
use super::path::{check_path, open_file};
use super::probe::{cannot_be_opened, check_file_is_cairndb, not_cairndb};
use crate::error::{Error, ErrorKind, Result, err};
use crate::log::{LogLevel, log_to};
use crate::platform::{DeviceId, Platform};

/// The files of a database at `path`: SQLite's journal files, then the file itself. The
/// journals go first: if removing one fails after the file is gone, a new database made at
/// the path could take in the old one's log.
fn files(path: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut name = OsString::from(path.as_os_str());
        name.push(suffix);
        out.push(PathBuf::from(name));
    }
    out.push(path.to_owned());
    out
}

fn remove_files(platform: &dyn Platform, path: &Path) -> Result<()> {
    for file in files(path) {
        platform.remove_file(&file)?;
    }
    Ok(())
}

/// Removes SQLite's journal files beside `path`, where there is no database file.
fn remove_side_files(platform: &dyn Platform, path: &Path) -> Result<()> {
    for file in files(path).iter().filter(|file| file.as_path() != path) {
        platform.remove_file(file)?;
    }
    Ok(())
}

impl Database {
    /// Closes the database and deletes it: its file and SQLite's journal files beside it, the
    /// files of its file layer (an encrypted database's key file), and the platform's
    /// write-number record of its device id. A database in memory is closed.
    ///
    /// Deleting removes this copy only. Other devices keep their copies, and this device can
    /// sync again into a new database.
    ///
    /// # Errors
    ///
    /// `storage` if SQLite cannot close the database or a file cannot be removed. Files already
    /// removed stay removed. Calling [`Database::delete_database_file`] removes the files left
    /// while the database file is still there; once it is gone, the write-number record of
    /// its device id is left behind (a few bytes, never read again).
    pub fn delete_database(self) -> Result<()> {
        let Self {
            conn,
            platform,
            path,
            device,
            name,
            layer,
            ..
        } = self;
        // An encrypted database's files are removed under its lock, as they are created
        // (`spec/encryption.md` section 5.6), so no open creates a key file meanwhile.
        let files_lock = match (&layer, &path) {
            (Some(_), Some(path)) => {
                Some(platform.lock_file(&super::swap::FileChange::lock_file(path))?)
            }
            _ => None,
        };
        conn.close().map_err(|(_, e)| Error::from(e))?;
        if let Some(path) = &path {
            remove_files(platform.as_ref(), path)?;
        }
        // The layer's files (an encrypted database's key file) go after the database file: a
        // key file left alone is a creation that did not finish, which a new database replaces.
        for file in layer.iter().flat_map(|layer| layer.files()) {
            platform.remove_file(&file)?;
        }
        drop(files_lock);
        platform.remove_write_number(&device)?;
        log_to(platform.as_ref(), &name, LogLevel::Info, "deleted", |_| {
            "deleted the database".to_owned()
        });
        Ok(())
    }

    /// Deletes the database file at `path` without opening it as a database, for example when
    /// it fails to open. The platform removes the files and the write-number record. A path
    /// with nothing at it is not an error: SQLite's journal files left beside it are removed.
    ///
    /// # Errors
    ///
    /// - `databaseLocked` if the database is open, in this process or another;
    /// - `invalidValue` if the file is not a CairnDB database, or, on Windows, if the path has a
    ///   `:` after its drive ([`Database::check_windows_path`]);
    /// - `storage` if something is at the path that SQLite cannot open (a file this device may
    ///   not read and write, or a folder), which is left as it is; or if SQLite fails or a file
    ///   cannot be removed.
    pub fn delete_database_file(path: &Path, platform: &dyn Platform) -> Result<()> {
        check_path(path)?;
        // Checked first on a connection that cannot write, so that another app's database is
        // left exactly as it is.
        check_file_is_cairndb(path)?;
        let conn = match open_file(path, OpenFlags::SQLITE_OPEN_READ_WRITE) {
            Ok(conn) => conn,
            // SQLite says the same for no file as for one it may not open, which may be
            // another app's: the platform tells them apart.
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::CannotOpen =>
            {
                if platform.file_exists(path)? {
                    return Err(cannot_be_opened(&e));
                }
                // Nothing to delete, but files a crash left beside it go, so that a new
                // database made at the path cannot take in an old log.
                remove_side_files(platform, path)?;
                // A database made at the path meanwhile may have lost its journal: say so.
                if platform.file_exists(path)? {
                    return Err(Error::new(
                        ErrorKind::Storage,
                        "a database was made at the path while it was being deleted; close it \
                         and delete it again",
                    ));
                }
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        };
        set_exclusive(&conn)?;
        // A write lock fails at once if another connection holds the database.
        conn.execute_batch("BEGIN EXCLUSIVE").map_err(|e| {
            let not_a_database = e.sqlite_error_code() == Some(rusqlite::ErrorCode::NotADatabase);
            let e = Error::from(e);
            if e.kind() == ErrorKind::DatabaseLocked {
                Error::new(ErrorKind::DatabaseLocked, "the database is open")
            } else if not_a_database {
                not_cairndb()
            } else {
                e
            }
        })?;
        let device = own_device(&conn).map_err(|e| {
            if e.message().contains("file is not a database") {
                not_cairndb()
            } else {
                e
            }
        })?;
        conn.execute_batch("COMMIT")?;
        conn.close().map_err(|(_, e)| Error::from(e))?;
        remove_files(platform, path)?;
        platform.remove_write_number(&device)
    }
}

/// The device id of the database open on `conn`, which must be a CairnDB database.
fn own_device(conn: &Connection) -> Result<DeviceId> {
    let has_meta: bool = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'cairn_meta'",
        [],
        |r| r.get::<_, i64>(0).map(|n| n > 0),
    )?;
    if !has_meta {
        return Err(not_cairndb());
    }
    let id: Option<Vec<u8>> = conn
        .query_row(
            "SELECT d.id FROM cairn_devices d JOIN cairn_meta m ON m.name = 'device' AND m.value = d.dev",
            [],
            |r| r.get(0),
        )
        .optional()?;
    match id.map(DeviceId::try_from) {
        Some(Ok(id)) => Ok(id),
        _ => err(ErrorKind::Storage, "the database has no device id"),
    }
}
