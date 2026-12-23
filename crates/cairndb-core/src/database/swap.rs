//! Changing a database's files by copying it into a new file and swapping the files
//! (`spec/encryption.md` section 5.8): turning encryption on or off, or changing the file key.
//! The copy itself is the facade's; the core names the files, swaps them in an order a stop can
//! always finish, and finishes or cleans up a change when it opens the database.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::error::{Error, ErrorKind, Result};
use crate::platform::Platform;

/// A change of a database's files by copying: the kind byte of its swap marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileChange {
    /// A plain database copied into an encrypted one.
    EncryptionOn,
    /// An encrypted database copied into a plain one.
    EncryptionOff,
    /// An encrypted database copied into one with a new file key.
    NewFileKey,
}

impl FileChange {
    /// The length of a key file (`spec/encryption.md` section 5.1): two copies of 4,096 bytes.
    /// The facade's encryption checks that its key files have it.
    pub const KEY_FILE_LENGTH: usize = 8192;

    /// The bytes each copy of a key file starts with (`spec/encryption.md` section 5.1).
    pub const KEY_FILE_MAGIC: &[u8; 8] = b"CAIRNKEY";

    /// Whether `bytes` have a key file's form: a key file's length, and copy A or copy B
    /// starting with a key file's magic, `CAIRNKEY` (`spec/encryption.md` section 5.1). A key
    /// file of a newer version has it too; what is in its copies is not checked here.
    #[must_use]
    pub fn is_key_file(bytes: &[u8]) -> bool {
        let magic = Self::KEY_FILE_MAGIC;
        bytes.len() == Self::KEY_FILE_LENGTH
            && (bytes.starts_with(magic) || bytes[Self::KEY_FILE_LENGTH / 2..].starts_with(magic))
    }

    /// The key file of the database file at `path`: `<name>-key`.
    #[must_use]
    pub fn key_file(path: &Path) -> PathBuf {
        suffixed(path, "-key")
    }

    /// The file a copy of the database at `path` is made in: `<name>.next`.
    #[must_use]
    pub fn next_file(path: &Path) -> PathBuf {
        suffixed(path, ".next")
    }

    /// The key file of [`FileChange::next_file`]: `<name>.next-key`.
    #[must_use]
    pub fn next_key_file(path: &Path) -> PathBuf {
        suffixed(path, ".next-key")
    }

    /// Refuses with `storage` the database open on `conn`, in exclusive locking mode, when the
    /// write-ahead log beside its file is not its own (`spec/storage.md` section 4.5): called
    /// before anything copies the log into the file. After a refusal, closing `conn` leaves both
    /// as they are.
    ///
    /// # Errors
    ///
    /// `storage` as above or when a file cannot be read, `invalidValue` when the file is not
    /// SQLite, `databaseLocked` when another connection holds it.
    pub fn check_log_belongs(conn: &Connection) -> Result<()> {
        super::missing_pages::check_log_belongs(conn)
    }

    /// The lock file of the database file at `path`: `<name>-lock`, which
    /// [`Platform::lock_file`] locks while the database is open, deleted, or its files are
    /// created, repaired or swapped.
    #[must_use]
    pub fn lock_file(path: &Path) -> PathBuf {
        suffixed(path, "-lock")
    }

    /// Swaps in a copy of the database at `path`, once the copy is checked and synced and every
    /// connection to the database is closed (section 5.8, steps 5 to 7): writes the swap marker,
    /// renames the files, then deletes the old ones and the marker. From the marker on, the
    /// change is made: if this stops, opening the database finishes it. The caller holds the
    /// database's [lock](FileChange::lock_file) from before the copy until this returns.
    ///
    /// # Errors
    ///
    /// `storage` when the copy or its key file is missing, or when a plain database has a key
    /// file beside it, which is another database's and would be lost (nothing is changed then);
    /// or when a file cannot be written, renamed or removed.
    pub fn swap(self, path: &Path, platform: &dyn Platform) -> Result<()> {
        check_no_old_files(path, platform)?;
        let next_key = matches!(self, Self::EncryptionOn | Self::NewFileKey);
        if !platform.file_exists(&Self::next_file(path))?
            || (next_key && !platform.file_exists(&Self::next_key_file(path))?)
        {
            return Err(Error::new(
                ErrorKind::Storage,
                "the copy of the database, or its key file, is gone before the swap; the \
                 database was not changed",
            ));
        }
        if self == Self::EncryptionOn && platform.file_exists(&Self::key_file(path))? {
            return Err(Error::new(
                ErrorKind::Storage,
                "a key file is beside the plain database, and is not its own: it must be kept \
                 aside before the swap; the database was not changed",
            ));
        }
        platform.create_file(&suffixed(path, ".swap"), &[self.byte()])?;
        finish_with_marker(path, self, platform)
    }

    /// Finishes a change of the database's files at `path` that a stop interrupted after its
    /// swap marker, or removes the files a change that was not made left beside it (section
    /// 5.8). Opening a database does this first; a copy does it before it starts. The caller
    /// holds the database's [lock](FileChange::lock_file). Gives whether a change was finished.
    ///
    /// # Errors
    ///
    /// `storage` when a file cannot be read, renamed or removed, or the change cannot be
    /// finished without losing the database (nothing is deleted then).
    pub fn finish_interrupted(path: &Path, platform: &dyn Platform) -> Result<bool> {
        let change = marker(path, platform)? == Marker::Change;
        finish(path, platform)?;
        check_no_old_files(path, platform)?;
        Ok(change && platform.file_exists(path)?)
    }

    fn byte(self) -> u8 {
        match self {
            Self::EncryptionOn => 1,
            Self::EncryptionOff => 2,
            Self::NewFileKey => 3,
        }
    }
}

/// What the swap marker `<name>.swap` beside a database file says is under way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Marker {
    /// No marker is there.
    None,
    /// A change of the files (section 5.8), of a kind [`finish`] reads.
    Change,
    /// A delete of an encrypted database ([`DELETING`]).
    Delete,
}

/// The swap marker's byte while an encrypted database is deleted: once the main file is gone, it
/// says that the key file left beside it was that database's (`spec/data-model.md` section 2).
const DELETING: u8 = 4;

/// Turns the marker of a change into that of a delete, where the main file is gone and the copy
/// that would take its place is about to be removed: from here on a stop leaves a deleted
/// database, whose key file goes with it. The marker's one byte is written over, for a stop while
/// the file is replaced could leave none. As in [`delete_with_key_files`], where it cannot be
/// written the delete goes on, and a stop then leaves the key file.
pub(super) fn mark_deleted(path: &Path, platform: &dyn Platform) {
    let _ = platform.write_file_at(&suffixed(path, ".swap"), 0, &[DELETING]);
}

/// The marker beside the database file at `path`. One that cannot be read on this platform, or
/// of an unknown kind, is taken for a change of the files.
pub(super) fn marker(path: &Path, platform: &dyn Platform) -> Result<Marker> {
    let file = suffixed(path, ".swap");
    if !platform.file_exists(&file)? {
        return Ok(Marker::None);
    }
    match platform.read_file(&file, 2) {
        Err(e) if e.kind() == ErrorKind::NotSupported => Ok(Marker::Change),
        Err(e) => Err(e),
        Ok(None) => Ok(Marker::None),
        Ok(Some(bytes)) if bytes == [DELETING] => Ok(Marker::Delete),
        Ok(Some(_)) => Ok(Marker::Change),
    }
}

/// Removes the main file of an encrypted database with `remove_main`, then its key file, with a
/// marker beside them meanwhile, so that whoever comes after a stop knows whose key file is left.
/// The marker is only a help: where it cannot be written (a full disk), the delete goes on
/// without it, and a stop then leaves a key file that nothing deletes.
pub(super) fn delete_with_key_files(
    path: &Path,
    key_files: &[PathBuf],
    platform: &dyn Platform,
    remove_main: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let file = suffixed(path, ".swap");
    let _ = platform.create_file(&file, &[DELETING]);
    if let Err(e) = remove_main() {
        // Still there: were it moved elsewhere now, the marker would call the key file it needs
        // a deleted database's.
        if platform.file_exists(path) == Ok(true) {
            let _ = platform.remove_file(&file);
        }
        return Err(e);
    }
    for key_file in key_files {
        platform.remove_file(key_file)?;
    }
    platform.remove_file(&file)
}

/// Takes the database's [lock](FileChange::lock_file) for an open of the database file at
/// `path`, which the open keeps for as long as the database is open (`spec/encryption.md`
/// section 5.6). `None` on a platform that has no such lock, unless the open goes through a
/// file layer (encryption creates and repairs its key file under the lock), which then fails.
pub(super) fn lock_for_open(
    path: &Path,
    platform: &dyn Platform,
    layer: bool,
) -> Result<Option<Box<dyn std::any::Any + Send>>> {
    match platform.lock_file(&FileChange::lock_file(path)) {
        Ok(guard) => Ok(Some(guard)),
        Err(e) if e.kind() == ErrorKind::NotSupported && !layer => Ok(None),
        Err(e) => Err(e),
    }
}

/// Finishes a change of the database's files, or a delete of an encrypted database, that a stop
/// interrupted after its swap marker, or removes the copy a change that was not made left beside
/// the file (section 5.8). Called when a database file is opened. A platform that keeps no
/// encrypted database's files cannot have made such a change, and is left alone. Without a
/// marker, `<name>.old` and `<name>.old-key` are never CairnDB's (a change refuses to start while
/// either exists, and deletes them before it removes its marker), so they are left alone.
pub(super) fn finish(path: &Path, platform: &dyn Platform) -> Result<()> {
    let marker = match platform.read_file(&suffixed(path, ".swap"), 2) {
        Err(e) if e.kind() == ErrorKind::NotSupported => return Ok(()),
        other => other?,
    };
    match marker.as_deref() {
        Some([1]) => finish_with_marker(path, FileChange::EncryptionOn, platform),
        Some([2]) => finish_with_marker(path, FileChange::EncryptionOff, platform),
        Some([3]) => finish_with_marker(path, FileChange::NewFileKey, platform),
        Some([DELETING]) => {
            // With the main file still there, it was not deleted: the database stays.
            if !platform.file_exists(path)? {
                platform.remove_file(&FileChange::key_file(path))?;
            }
            // Of a change that the delete found half made.
            remove_copy(path, platform)?;
            platform.remove_file(&suffixed(path, ".swap"))
        }
        Some(_) => Err(Error::new(
            ErrorKind::Storage,
            "the marker of a change of the database's files holds no known kind of change; \
             nothing was changed",
        )),
        None => remove_copy(path, platform),
    }
}

/// Removes the copy a change of the database's files made beside it, with its journal and key
/// file.
pub(super) fn remove_copy(path: &Path, platform: &dyn Platform) -> Result<()> {
    for suffix in [".next", ".next-journal", ".next-key"] {
        platform.remove_file(&suffixed(path, suffix))?;
    }
    Ok(())
}

/// Section 5.8, steps 6 and 7, from wherever a stop left them: each rename not yet done, then
/// the old files and the marker removed.
fn finish_with_marker(path: &Path, change: FileChange, platform: &dyn Platform) -> Result<()> {
    let next = FileChange::next_file(path);
    let next_key = FileChange::next_key_file(path);
    let key = FileChange::key_file(path);
    let old = suffixed(path, ".old");
    let old_key = suffixed(path, ".old-key");
    if platform.file_exists(&next)? {
        if platform.file_exists(path)? {
            platform.rename_file(path, &old)?;
        }
        match change {
            FileChange::NewFileKey => {
                // A key file beside a remaining next key file is the old one.
                if platform.file_exists(&next_key)? {
                    if platform.file_exists(&key)? {
                        platform.rename_file(&key, &old_key)?;
                    }
                    platform.rename_file(&next_key, &key)?;
                }
            }
            FileChange::EncryptionOn => {
                if platform.file_exists(&next_key)? {
                    platform.rename_file(&next_key, &key)?;
                }
            }
            FileChange::EncryptionOff => {
                if platform.file_exists(&key)? {
                    platform.rename_file(&key, &old_key)?;
                }
            }
        }
        platform.rename_file(&next, path)?;
    } else if !platform.file_exists(path)? && platform.file_exists(&old)? {
        // The copy is gone before it took the database's place: only the old file holds the
        // database, so nothing is deleted.
        return Err(Error::new(
            ErrorKind::Storage,
            format!(
                "a change of the database's files cannot be finished: its new file is missing, \
                 and {} holds the database; nothing was deleted",
                old.display()
            ),
        ));
    }
    platform.remove_file(&old)?;
    platform.remove_file(&old_key)?;
    platform.remove_file(&suffixed(path, ".swap"))
}

/// Refuses a change of the database's files while `<name>.old` or `<name>.old-key` exists: the
/// change would rename over it and then delete it, and with no marker it is not CairnDB's.
fn check_no_old_files(path: &Path, platform: &dyn Platform) -> Result<()> {
    for suffix in [".old", ".old-key"] {
        let old = suffixed(path, suffix);
        if platform.file_exists(&old)? {
            return Err(Error::new(
                ErrorKind::InvalidValue,
                format!(
                    "{} is in the way: a change of the database's files uses that name for the \
                     old file; move it elsewhere first. Nothing was changed",
                    old.display()
                ),
            ));
        }
    }
    Ok(())
}

/// `path` with `suffix` added to its file name.
pub(super) fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}
