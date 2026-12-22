//! A platform for tests (the `test-platform` feature): a clock the test sets, a seeded random
//! source, and write-number records in memory.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use crate::error::Result;
use crate::platform::{DeviceId, Platform};

/// A platform for tests: a clock the caller sets, a seeded random source, and write-number
/// records kept in memory. An app uses the platform of its facade or binding instead, such
/// as `SystemPlatform`.
///
/// Its random bytes are **not** secure. Do not use it for data that leaves the process.
///
/// Like the rest of the core, it touches no file: a test that deletes a database file gives
/// it a way to remove files with [`TestPlatform::with_file_remover`], and to tell whether one
/// is there with [`TestPlatform::with_file_checker`].
#[derive(Debug)]
pub struct TestPlatform {
    time: AtomicI64,
    seed: Mutex<u64>,
    first_random_byte: Mutex<Option<u8>>,
    write_numbers: Mutex<HashMap<DeviceId, u64>>,
    logger: Option<crate::log::Logger>,
    file_remover: Option<FileRemover>,
    file_checker: Option<FileChecker>,
}

/// A function that tells whether anything is at a path.
type ExistsFn = dyn Fn(&Path) -> Result<bool> + Send + Sync;

/// How a [`TestPlatform`] tells whether anything is at a path, given by the test.
#[derive(Clone)]
struct FileChecker(Arc<ExistsFn>);

impl std::fmt::Debug for FileChecker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FileChecker")
    }
}

/// A function that removes a file.
type RemoveFn = dyn Fn(&Path) -> Result<()> + Send + Sync;

/// How a [`TestPlatform`] removes a file, given by the test.
#[derive(Clone)]
struct FileRemover(Arc<RemoveFn>);

impl std::fmt::Debug for FileRemover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FileRemover")
    }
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
            file_remover: None,
            file_checker: None,
        }
    }

    /// Removes files with `remover`, which succeeds when the file is already gone. Without
    /// one, removing a file fails with `notSupported`.
    #[must_use]
    pub fn with_file_remover(
        mut self,
        remover: impl Fn(&Path) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.file_remover = Some(FileRemover(Arc::new(remover)));
        self
    }

    /// Tells whether anything is at a path with `checker`. Without one, asking fails with
    /// `notSupported`.
    #[must_use]
    pub fn with_file_checker(
        mut self,
        checker: impl Fn(&Path) -> Result<bool> + Send + Sync + 'static,
    ) -> Self {
        self.file_checker = Some(FileChecker(Arc::new(checker)));
        self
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

    fn create_write_number(&self, device: &DeviceId, number: u64) -> Result<bool> {
        let mut records = lock(&self.write_numbers);
        if records.contains_key(device) {
            return Ok(false);
        }
        records.insert(*device, number);
        Ok(true)
    }

    fn remove_write_number(&self, device: &DeviceId) -> Result<()> {
        lock(&self.write_numbers).remove(device);
        Ok(())
    }

    fn remove_file(&self, path: &Path) -> Result<()> {
        match &self.file_remover {
            Some(remover) => (remover.0)(path),
            None => Err(crate::error::Error::new(
                crate::error::ErrorKind::NotSupported,
                "this test platform removes no files: give it one with `with_file_remover`",
            )),
        }
    }

    fn file_exists(&self, path: &Path) -> Result<bool> {
        match &self.file_checker {
            Some(checker) => (checker.0)(path),
            None => Err(crate::error::Error::new(
                crate::error::ErrorKind::NotSupported,
                "this test platform looks at no files: give it a way with `with_file_checker`",
            )),
        }
    }

    fn logger(&self) -> Option<&crate::log::Logger> {
        self.logger.as_ref()
    }
}
