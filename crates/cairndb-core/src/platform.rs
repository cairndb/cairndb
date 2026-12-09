//! What the core needs from the platform it runs on. Each binding fills this in; the core itself
//! reads no clock, no random source and no storage outside the database file, so it builds for
//! every target, `wasm32-unknown-unknown` included.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};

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
    /// journal files beside it. A file that does not exist is not an error. The default uses
    /// the standard library's file system; a platform whose files live elsewhere (the web)
    /// replaces it.
    ///
    /// # Errors
    ///
    /// `storage` when the file exists and cannot be removed.
    fn remove_file(&self, path: &std::path::Path) -> Result<()> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(crate::error::Error::new(
                crate::error::ErrorKind::Storage,
                format!("cannot remove {}: {e}", path.display()),
            )),
        }
    }

    /// Where the core sends its log entries, if anywhere (`spec/data-model.md` section 13).
    /// The default sends them nowhere.
    fn logger(&self) -> Option<&crate::log::Logger> {
        None
    }
}

/// A platform for tests and in-memory databases: a clock the caller sets, a seeded random
/// source, and write-number records kept in memory.
///
/// Its random bytes are **not** secure. Do not use it for data that leaves the process.
#[derive(Debug)]
pub struct TestPlatform {
    time: AtomicI64,
    seed: Mutex<u64>,
    first_random_byte: Mutex<Option<u8>>,
    write_numbers: Mutex<HashMap<DeviceId, u64>>,
    logger: Option<crate::log::Logger>,
}

impl TestPlatform {
    /// A test platform whose clock reads `time` and whose random bytes come from `seed`.
    #[must_use]
    pub fn new(time: i64, seed: u64) -> Self {
        Self {
            time: AtomicI64::new(time),
            seed: Mutex::new(seed),
            first_random_byte: Mutex::new(None),
            write_numbers: Mutex::new(HashMap::new()),
            logger: None,
        }
    }

    /// Sends the core's log entries to `logger`.
    #[must_use]
    pub fn with_logger(mut self, logger: crate::log::Logger) -> Self {
        self.logger = Some(logger);
        self
    }

    /// Makes the first byte of the next random fill `byte`: a database created next gets a
    /// device id starting with it, so tests can order devices.
    #[must_use]
    pub fn with_device_byte(self, byte: u8) -> Self {
        *lock(&self.first_random_byte) = Some(byte);
        self
    }

    /// Sets the clock.
    pub fn set_time(&self, time: i64) {
        self.time.store(time, Ordering::SeqCst);
    }

    /// Forgets every write-number record, as on a machine the database was copied to.
    pub fn forget_write_numbers(&self) {
        lock(&self.write_numbers).clear();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Platform for TestPlatform {
    fn now(&self) -> i64 {
        self.time.load(Ordering::SeqCst)
    }

    fn fill_random(&self, bytes: &mut [u8]) -> Result<()> {
        let mut state = lock(&self.seed);
        for byte in bytes.iter_mut() {
            // splitmix64: plenty for tests, not secure.
            *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = *state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            *byte = (z ^ (z >> 31)).to_le_bytes()[0];
        }
        if let (Some(first), Some(byte)) = (bytes.first_mut(), lock(&self.first_random_byte).take())
        {
            *first = byte;
        }
        Ok(())
    }

    fn load_write_number(&self, device: &DeviceId) -> Result<Option<u64>> {
        Ok(lock(&self.write_numbers).get(device).copied())
    }

    fn store_write_number(&self, device: &DeviceId, number: u64) -> Result<()> {
        lock(&self.write_numbers).insert(*device, number);
        Ok(())
    }

    fn compare_and_set_write_number(
        &self,
        device: &DeviceId,
        expected: u64,
        number: u64,
    ) -> Result<bool> {
        let mut records = lock(&self.write_numbers);
        if records.get(device) != Some(&expected) {
            return Ok(false);
        }
        records.insert(*device, number);
        Ok(true)
    }

    fn remove_write_number(&self, device: &DeviceId) -> Result<()> {
        lock(&self.write_numbers).remove(device);
        Ok(())
    }

    fn logger(&self) -> Option<&crate::log::Logger> {
        self.logger.as_ref()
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

    fn logger(&self) -> Option<&crate::log::Logger> {
        (**self).logger()
    }
}
