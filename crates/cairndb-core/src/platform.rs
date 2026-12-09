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
        }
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
}
