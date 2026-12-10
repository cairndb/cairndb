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
    /// the device had before the transaction.
    ///
    /// # Errors
    ///
    /// When the platform's storage cannot be read or written. The transaction is then rolled
    /// back.
    fn compare_and_set_write_number(
        &self,
        device: &DeviceId,
        expected: u64,
        number: u64,
    ) -> Result<bool>;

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
}
