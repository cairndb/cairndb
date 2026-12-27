//! Deleting a whole database (`spec/data-model.md` section 2): its file, SQLite's journal files
//! beside it, an encrypted database's key file, the files an interrupted change of encryption
//! left, and the platform's write-number record of its device id.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags, OptionalExtension};

use super::Database;
use super::missing_pages::check_log_belongs;
use super::open::set_exclusive;
use super::path::{check_path, open_file};
use super::probe::{
    Checked, FileKind, Probe, cannot_be_opened, check_file_is_cairndb, file_kind, kind_error,
    not_cairndb, read_immutable,
};
use super::swap::{
    FileChange, Marker, delete_with_key_files, mark_deleted, marker, remove_copy, suffixed,
};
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

/// What is at the path of a database being deleted, which says whose the key file beside it is.
#[derive(Clone, Copy)]
enum MainFile {
    /// A plain database: a key file beside it is another database's.
    Plain,
    /// An encrypted database: the key file is its own.
    Encrypted,
    /// Nothing: the key file is a deleted database's only if the marker of a delete says so, or
    /// if the copy a change was to put in the main file's place is still there.
    Missing,
}

/// Removes the database file at `path` and every file beside it that is the database's, in an
/// order that a stop cannot turn into a database that comes back (`spec/data-model.md` section
/// 2): the copies an interrupted change of encryption left (`.old`, `.next`, either of which
/// may be a plain copy, and the plain copy's journal) and their key files, then the file and
/// SQLite's files beside it, then its key file, and the swap marker last. `.old` and `.old-key`
/// are the database's only with the marker of a change beside them; without one they are not
/// CairnDB's (an app's own backup, say) and stay (`spec/encryption.md` section 5.8). The lock
/// file stays (section 5.6).
///
/// The key file is removed only when it is known to be the database's ([`MainFile`]): a database
/// moved elsewhere may need the one that is there. So a plain database's marker goes before its
/// main file: left alone after a stop, it would call that key file the deleted database's.
fn remove_all(platform: &dyn Platform, path: &Path, main_file: MainFile) -> Result<()> {
    let marker = marker(path, platform)?;
    let mut own_key_file = marker == Marker::Delete;
    if marker == Marker::Change {
        platform.remove_file(&suffixed(path, ".old"))?;
        platform.remove_file(&suffixed(path, ".old-key"))?;
        // Until here a stop leaves a change the next open finishes, for its copy is there.
        // Without the copy, the main file was in its place, and was moved elsewhere since.
        if matches!(main_file, MainFile::Missing)
            && platform.file_exists(&FileChange::next_file(path))?
        {
            mark_deleted(path, platform);
            own_key_file = true;
        }
    }
    remove_copy(path, platform)?;
    let key_file = FileChange::key_file(path);
    match main_file {
        MainFile::Plain => {
            platform.remove_file(&suffixed(path, ".swap"))?;
            remove_files(platform, path)
        }
        MainFile::Encrypted => {
            delete_with_key_files(path, &[key_file], platform, || remove_files(platform, path))
        }
        MainFile::Missing => {
            remove_side_files(platform, path)?;
            if own_key_file {
                platform.remove_file(&key_file)?;
            }
            platform.remove_file(&suffixed(path, ".swap"))
        }
    }
}

/// Whether a key file is beside the database file at `path`: a file of a key file's length
/// whose copy A or copy B starts with a key file's magic (`spec/encryption.md` section 5.1). A
/// key file of a newer version counts too, so that a database a newer version made can be
/// deleted. A platform that keeps no encrypted database's files has none.
fn has_key_file(platform: &dyn Platform, path: &Path) -> Result<bool> {
    let limit = FileChange::KEY_FILE_LENGTH + 1;
    let bytes = match platform.read_file(&FileChange::key_file(path), limit) {
        Err(e) if e.kind() == ErrorKind::NotSupported => return Ok(false),
        other => other?,
    };
    Ok(bytes.is_some_and(|bytes| FileChange::is_key_file(&bytes)))
}

/// Takes the lock of the database's files for a delete, where the platform has one, so that no
/// open takes the database, creates a key file or swaps files meanwhile (`spec/encryption.md`
/// section 5.6). An open database holds it, so its delete fails here with `databaseLocked`.
/// It is taken whatever is at `path`, even nothing, since an open may create a database there
/// while the delete runs; the empty lock file stays. Only where the lock file cannot be made
/// and nothing of a database is there (its folder is missing, say) does the delete go on
/// without it: there is nothing to remove.
fn lock_for_delete(
    platform: &dyn Platform,
    path: &Path,
) -> Result<Option<Box<dyn std::any::Any + Send>>> {
    match platform.lock_file(&FileChange::lock_file(path)) {
        Ok(guard) => Ok(Some(guard)),
        Err(e) if e.kind() == ErrorKind::NotSupported => Ok(None),
        Err(e) if e.kind() == ErrorKind::Storage => {
            for suffix in [
                "",
                "-wal",
                "-journal",
                "-key",
                ".next",
                ".next-key",
                ".swap",
            ] {
                if platform.file_exists(&suffixed(path, suffix))? {
                    return Err(e);
                }
            }
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Deletes the encrypted database at `path`, closed, without its key: its main file is sealed, so
/// it is checked only for SQLite's lock, which an open connection holds. Its write-number record
/// stays: the device id it is kept by is inside the sealed file.
fn delete_encrypted(platform: &dyn Platform, path: &Path) -> Result<()> {
    let conn = open_file(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    set_exclusive(&conn)?;
    // Taking SQLite's lock reads page 1, which is sealed: "not a database" says the lock was
    // free. A connection that holds the database makes it fail with "busy" first.
    match conn.execute_batch("BEGIN EXCLUSIVE") {
        Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::NotADatabase) => {}
        Err(e) => {
            let e = Error::from(e);
            return Err(if e.kind() == ErrorKind::DatabaseLocked {
                Error::new(ErrorKind::DatabaseLocked, "the database is open")
            } else {
                e
            });
        }
        Ok(()) => {
            return err(
                ErrorKind::Storage,
                "the encrypted database's file became readable while it was being deleted; \
                 delete it again",
            );
        }
    }
    conn.close().map_err(|(_, e)| Error::from(e))?;
    remove_all(platform, path, MainFile::Encrypted)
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
            files_lock,
            ..
        } = self;
        // The files are removed under the lock the database holds while open (`spec/encryption.md`
        // section 5.6), so no open creates a key file or takes the database meanwhile.
        conn.close().map_err(|(_, e)| Error::from(e))?;
        if let Some(path) = &path {
            let platform = platform.as_ref();
            // The layer's files (an encrypted database's key file) go after the database file: a
            // database without its key file could be neither opened nor deleted.
            match layer.as_ref().map(|layer| layer.files()) {
                Some(files) if !files.is_empty() => {
                    delete_with_key_files(path, &files, platform, || remove_files(platform, path))?;
                }
                _ => remove_files(platform, path)?,
            }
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
    /// The files an interrupted change of encryption left go too, whatever is at the path. A key
    /// file beside a plain database, or beside nothing, may be that of a database moved
    /// elsewhere, and stays, unless a delete or a change of encryption that a stop interrupted
    /// left it.
    /// A database whose create a stop cut off while it committed, which SQLite rolls back to an
    /// empty file, is deleted too.
    ///
    /// An encrypted database (a main file that is not SQLite, with a key file beside it) is
    /// deleted without its key: its file, its WAL, its key file and those leftovers. Its
    /// write-number record stays (a few bytes, never read again): the device id it is kept by
    /// is inside the sealed file.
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
        let _files_lock = lock_for_delete(platform, path)?;
        // An encrypted database: its main file is not SQLite without the key, and its key file
        // is beside it.
        if has_key_file(platform, path)? && matches!(read_immutable(path)?, Probe::NotSqlite) {
            return delete_encrypted(platform, path);
        }
        // Checked first on a connection that cannot write, so that another app's database is
        // left exactly as it is.
        let checked = check_file_is_cairndb(path, platform)?;
        // An empty file with a journal beside it holds nothing of a CairnDB database: refused
        // before a connection would play the journal back or remove it.
        if checked == Checked::EmptyWithJournal {
            return Err(not_cairndb());
        }
        // A whole CairnDB database: the journal, which is not its own, goes first, so that no
        // connection plays it back.
        if checked == Checked::JournalOfAnother {
            platform.remove_file(&suffixed(path, "-journal"))?;
        }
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
                // Nothing to delete, but files a crash or a change of encryption left beside it
                // go, so that a new database made at the path cannot take in an old log.
                remove_all(platform, path, MainFile::Missing)?;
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
        // Until the file is known to be CairnDB's: closing a connection that refuses another
        // app's file must not copy that app's log into it.
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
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
        let device = own_device(&conn, checked == Checked::CutCreate).map_err(|e| {
            if e.message().contains("file is not a database") {
                not_cairndb()
            } else {
                e
            }
        })?;
        conn.execute_batch("COMMIT")?;
        if device.is_some() && check_log_belongs(&conn).is_ok() {
            // CairnDB's: closing copies its log into the file, so that the file is whole if
            // removing it fails after its log is gone. Not a log that is not the file's own,
            // which would damage it.
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)?;
        }
        conn.close().map_err(|(_, e)| Error::from(e))?;
        remove_all(platform, path, MainFile::Plain)?;
        match device {
            Some(device) => platform.remove_write_number(&device),
            None => Ok(()),
        }
    }
}

/// The device id of the database open on `conn`, which must be a CairnDB database; `None` for
/// the empty file a create that a stop cut off leaves once SQLite has rolled it back
/// (`cut_create`), which has none.
fn own_device(conn: &Connection, cut_create: bool) -> Result<Option<DeviceId>> {
    match file_kind(conn).map_err(kind_error)? {
        FileKind::CairnDb => {}
        FileKind::Empty if cut_create => return Ok(None),
        FileKind::Empty | FileKind::Foreign => return Err(not_cairndb()),
    }
    let id: Option<Vec<u8>> = conn
        .query_row(
            "SELECT d.id FROM cairn_devices d JOIN cairn_meta m ON m.name = 'device' AND m.value = d.dev",
            [],
            |r| r.get(0),
        )
        .optional()?;
    match id.map(DeviceId::try_from) {
        Some(Ok(id)) => Ok(Some(id)),
        _ => err(ErrorKind::Storage, "the database has no device id"),
    }
}
