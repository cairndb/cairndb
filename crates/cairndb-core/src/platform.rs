//! What the core needs from the platform it runs on. Each binding fills this in; the core itself
//! reads no clock, no random source and no storage outside the database file, so it builds for
//! every target, `wasm32-unknown-unknown` included.

use crate::error::Result;

/// A device id: 16 random bytes chosen once per copy of a database.
pub type DeviceId = [u8; 16];

/// The platform services the core uses.
///
/// The write-number record (`spec/storage.md` section 4.5) MUST live outside the database file,
/// in storage that is never copied, backed up or restored with it, so that a copied or restored
/// database is noticed and takes a new device id.
pub trait Platform: Send {
    /// The current time, in milliseconds since 1970-01-01T00:00:00Z.
    fn now(&self) -> i64;

    /// Fills `bytes` from a cryptographically secure random source.
    ///
    /// The core draws from it only ids that are not secret: device ids, local ids and random
    /// record keys. Ids drawn from a weak source can collide between devices and records, so it
    /// must still be secure outside tests. Key material never comes from it: encryption at rest
    /// draws every key, salt, nonce and id from the operating system's generator itself
    /// (`spec/encryption.md` section 2), so an app's own platform cannot weaken them.
    ///
    /// # Errors
    ///
    /// When the platform has no secure random source.
    fn fill_random(&self, bytes: &mut [u8]) -> Result<()>;

    /// The highest write number recorded for `device`, or `None` if there is no record.
    ///
    /// # Errors
    ///
    /// When the platform's storage cannot be read.
    fn load_write_number(&self, device: &DeviceId) -> Result<Option<u64>>;

    /// Records `number` as the highest write number used by `device`. The core calls it before
    /// each local transaction commits.
    ///
    /// # Errors
    ///
    /// When the platform's storage cannot be written. The transaction is then rolled back.
    fn store_write_number(&self, device: &DeviceId, number: u64) -> Result<()>;

    /// Records `number` as the highest write number used by `device`, but only if the record
    /// still holds `expected`, as one atomic step: no other copy of the database on this machine
    /// may change the record in between (`spec/storage.md` section 4.5). Returns whether it
    /// recorded `number`. A missing record does not hold `expected`.
    ///
    /// The core calls it before each local transaction commits, with `expected` the write number
    /// the device had before the transaction. In a database that syncs, the number recorded is
    /// the write number plus the batch numbers claimed under the id (`spec/storage.md` section
    /// 15.1), and the core also calls it to claim a batch, moving the record by one: a platform
    /// that keeps the number with something of its own, such as a forwarded write, compares it
    /// with that sum ([`Database::recorded_number`](crate::Database::recorded_number)), not with
    /// the write number alone.
    ///
    /// # Errors
    ///
    /// When the platform's storage cannot be read or written, or (`databaseLocked`) when the
    /// platform waits for another process's hold on the record no longer than the app allows.
    /// The transaction is then rolled back.
    fn compare_and_set_write_number(
        &self,
        device: &DeviceId,
        expected: u64,
        number: u64,
    ) -> Result<bool>;

    /// Records `number` for `device` only if there is no record for it yet, as one atomic step
    /// in the same sense as [`Platform::compare_and_set_write_number`]. Returns whether it
    /// recorded `number`. The core calls it to start a record that copies of a database share,
    /// such as the report sequence's (`spec/storage.md` section 15.1), so that a copy that
    /// started it first is never set back.
    ///
    /// The default reads the record, then stores `number` if there was none: one step only on
    /// a platform where no other process writes the record. A platform whose record other
    /// processes may write gives its own, and a platform that wraps another forwards it: the
    /// default would quietly drop the inner platform's single step.
    ///
    /// # Errors
    ///
    /// As [`Platform::compare_and_set_write_number`].
    fn create_write_number(&self, device: &DeviceId, number: u64) -> Result<bool> {
        if self.load_write_number(device)?.is_some() {
            return Ok(false);
        }
        self.store_write_number(device, number)?;
        Ok(true)
    }

    /// Removes the write-number record of `device`, when its database is deleted. The default
    /// does nothing: a record left behind costs a few bytes and is never read again.
    ///
    /// # Errors
    ///
    /// When the platform's storage cannot be written.
    fn remove_write_number(&self, device: &DeviceId) -> Result<()> {
        let _ = device;
        Ok(())
    }

    /// Removes one file of a database being deleted: the database file itself, or SQLite's
    /// journal files beside it, in the file system SQLite uses on this platform. A file that
    /// does not exist is not an error.
    ///
    /// # Errors
    ///
    /// `storage` when the file exists and cannot be removed.
    fn remove_file(&self, path: &std::path::Path) -> Result<()>;

    /// Whether anything is at `path` (a file, a folder, or a link, even one to nothing), in the
    /// file system SQLite uses on this platform; a path under a file holds nothing. Deleting a
    /// database asks when SQLite cannot open its file, to tell a path that holds nothing, which
    /// is nothing to delete, from a file it may not read and write, which is left as it is.
    ///
    /// # Errors
    ///
    /// `storage` when the file system cannot say.
    fn file_exists(&self, path: &std::path::Path) -> Result<bool>;

    /// Where the core sends its log entries, if anywhere (`spec/data-model.md` section 13).
    /// The default sends them nowhere.
    fn logger(&self) -> Option<&crate::log::Logger> {
        None
    }

    /// Reads at most `limit` bytes from the start of the file at `path`, or `None` if there is
    /// no file. Encrypted databases read their key file, and the first page of a database file,
    /// with it; the core reads the marker of a change of files (`spec/encryption.md` section
    /// 5.8). The default reads nothing.
    ///
    /// # Errors
    ///
    /// `storage` when the file exists and cannot be read; `notSupported` (the default) on a
    /// platform that keeps no encrypted database.
    fn read_file(&self, path: &std::path::Path, limit: usize) -> Result<Option<Vec<u8>>> {
        let _ = (path, limit);
        Err(no_file_access())
    }

    /// Makes `path` hold `bytes`, so that a stop at any point leaves the file as it was or
    /// whole: written to a file with another name, synced, renamed to `path`, and the folder
    /// synced (`spec/encryption.md` section 5.1). A file at `path` is replaced.
    ///
    /// # Errors
    ///
    /// `storage` when the file cannot be written; `notSupported` (the default) on a platform
    /// that keeps no encrypted database.
    fn create_file(&self, path: &std::path::Path, bytes: &[u8]) -> Result<()> {
        let _ = (path, bytes);
        Err(no_file_access())
    }

    /// Writes `bytes` at `offset` of the existing file at `path`, and syncs the file before it
    /// returns: a change of an encrypted database's key file (`spec/encryption.md` section
    /// 5.1).
    ///
    /// # Errors
    ///
    /// `storage` when the file cannot be written; `notSupported` (the default) on a platform
    /// that keeps no encrypted database.
    fn write_file_at(&self, path: &std::path::Path, offset: u64, bytes: &[u8]) -> Result<()> {
        let _ = (path, offset, bytes);
        Err(no_file_access())
    }

    /// Renames the file `from` to `to`, replacing a file at `to`, and makes the rename durable
    /// (the folder synced) before it returns (`spec/encryption.md` section 5.8).
    ///
    /// # Errors
    ///
    /// `storage` when the file cannot be renamed; `notSupported` (the default) on a platform
    /// that keeps no encrypted database.
    fn rename_file(&self, from: &std::path::Path, to: &std::path::Path) -> Result<()> {
        let _ = (from, to);
        Err(no_file_access())
    }

    /// Syncs the file at `path` to the disk (`spec/encryption.md` section 5.8).
    ///
    /// # Errors
    ///
    /// `storage` when the file cannot be synced; `notSupported` (the default) on a platform
    /// that keeps no encrypted database.
    fn sync_file(&self, path: &std::path::Path) -> Result<()> {
        let _ = path;
        Err(no_file_access())
    }

    /// Takes an exclusive lock on the file at `path`, made empty if there is none, and keeps it
    /// until the returned guard is dropped. It does not wait for a lock another process or
    /// connection holds: that fails with `databaseLocked`, after at most a short settling wait
    /// (50 ms on native platforms) that lets one of two lockers starting at once win. The core holds a database's lock while the database is
    /// open or deleted, and the facade while it creates a key file or changes the files
    /// (`spec/encryption.md` sections 5.6 and 5.8). The file is never deleted, so every locker
    /// locks the same file. A lock the system releases when the process ends, however it ends,
    /// is best: native programs take SQLite's own lock on the file (ADR 0013).
    ///
    /// # Errors
    ///
    /// `databaseLocked` when another holds the lock; `storage` when the file cannot be made or
    /// locked; `notSupported` (the default) on a platform that keeps no encrypted database (a
    /// plain database then opens with no lock but SQLite's own on its file).
    #[must_use = "the lock is released when the guard is dropped"]
    fn lock_file(&self, path: &std::path::Path) -> Result<Box<dyn std::any::Any + Send>> {
        let _ = path;
        Err(no_file_access())
    }

    /// Called before SQLite opens the database file at `path`, once the open's options and any
    /// file layer have accepted it, so a refused open makes no file: when nothing is at `path`,
    /// nor a write-ahead log or journal beside it, a platform that has file permissions makes an
    /// empty file there that only its owner may read and write, so the database is never
    /// readable by others, not even for a moment.
    /// SQLite takes an empty file for a new database, and gives the write-ahead log and shared
    /// memory it makes the database file's permissions. Does nothing by default.
    ///
    /// # Errors
    ///
    /// `storage` when the file cannot be made.
    fn make_private_file(&self, path: &std::path::Path) -> Result<()> {
        let _ = path;
        Ok(())
    }

    /// Called at every open once the file at `path` is known to be a CairnDB database, before
    /// anything is written to it: a platform that has file permissions makes the database's
    /// files readable by their owner only (the file, its write-ahead log and shared memory, its
    /// key file and lock file, those that exist), where it can. Does nothing by default.
    ///
    /// # Errors
    ///
    /// `storage` when the permissions cannot be read.
    fn protect_files(&self, path: &std::path::Path) -> Result<()> {
        let _ = path;
        Ok(())
    }
}

/// The error of the file methods a platform does not give.
fn no_file_access() -> crate::error::Error {
    crate::error::Error::new(
        crate::error::ErrorKind::NotSupported,
        "this platform keeps no encrypted database's files",
    )
}

/// Sharing one platform between several databases (each database owns a `Box<dyn Platform>`).
impl<P: Platform + Sync + ?Sized> Platform for std::sync::Arc<P> {
    fn now(&self) -> i64 {
        (**self).now()
    }

    fn fill_random(&self, bytes: &mut [u8]) -> Result<()> {
        (**self).fill_random(bytes)
    }

    fn load_write_number(&self, device: &DeviceId) -> Result<Option<u64>> {
        (**self).load_write_number(device)
    }

    fn store_write_number(&self, device: &DeviceId, number: u64) -> Result<()> {
        (**self).store_write_number(device, number)
    }

    fn compare_and_set_write_number(
        &self,
        device: &DeviceId,
        expected: u64,
        number: u64,
    ) -> Result<bool> {
        (**self).compare_and_set_write_number(device, expected, number)
    }

    fn create_write_number(&self, device: &DeviceId, number: u64) -> Result<bool> {
        (**self).create_write_number(device, number)
    }

    fn remove_write_number(&self, device: &DeviceId) -> Result<()> {
        (**self).remove_write_number(device)
    }

    fn remove_file(&self, path: &std::path::Path) -> Result<()> {
        (**self).remove_file(path)
    }

    fn file_exists(&self, path: &std::path::Path) -> Result<bool> {
        (**self).file_exists(path)
    }

    fn logger(&self) -> Option<&crate::log::Logger> {
        (**self).logger()
    }

    fn read_file(&self, path: &std::path::Path, limit: usize) -> Result<Option<Vec<u8>>> {
        (**self).read_file(path, limit)
    }

    fn create_file(&self, path: &std::path::Path, bytes: &[u8]) -> Result<()> {
        (**self).create_file(path, bytes)
    }

    fn write_file_at(&self, path: &std::path::Path, offset: u64, bytes: &[u8]) -> Result<()> {
        (**self).write_file_at(path, offset, bytes)
    }

    fn rename_file(&self, from: &std::path::Path, to: &std::path::Path) -> Result<()> {
        (**self).rename_file(from, to)
    }

    fn sync_file(&self, path: &std::path::Path) -> Result<()> {
        (**self).sync_file(path)
    }

    fn lock_file(&self, path: &std::path::Path) -> Result<Box<dyn std::any::Any + Send>> {
        (**self).lock_file(path)
    }
}
