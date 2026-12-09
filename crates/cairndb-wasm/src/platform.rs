//! The platform for the wasm build: JavaScript's clock and secure random source, and the
//! write-number record (`spec/storage.md` section 4.5) in a small SQLite database of its own.
//!
//! The record database is opened through the same SQLite file system as the database: in the
//! browser, a file next to it in its OPFS pool, which is never exported with it; in Node, a
//! file in a per-user folder away from the database file. For databases in memory the record is
//! kept in memory.
//!
//! The record database also remembers the writes forwarded from other tabs ([`Forwarded`]): the
//! request id of each, with its write number and result, stored before the transaction commits.
//! A tab that resends a write after the tab holding the database closed can then learn whether
//! it was stored, so no write is stored twice.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use cairndb::{DeviceId, Error, ErrorKind, Platform, Result};
use rusqlite::{Connection, OptionalExtension, params};
use wasm_bindgen::JsValue;
use wasm_bindgen::prelude::wasm_bindgen;

#[wasm_bindgen]
extern "C" {
    /// `crypto.getRandomValues`, in browsers and in Node.
    #[wasm_bindgen(js_namespace = crypto, js_name = getRandomValues, catch)]
    fn get_random_values(bytes: &mut [u8]) -> std::result::Result<JsValue, JsValue>;
}

/// How many forwarded requests the record database remembers.
const FORWARDED_KEPT: i64 = 1000;

/// A forwarded write the record database holds: the device id and write number it was stored
/// under, and its result as JSON. The device matters: a database that took a new device id
/// still holds the writes of the old one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Forwarded {
    pub device: DeviceId,
    pub number: u64,
    pub result: String,
}

enum Store {
    Memory {
        numbers: HashMap<DeviceId, u64>,
        forwarded: BTreeMap<String, Forwarded>,
    },
    File(Connection),
}

/// The platform of a database opened by the JavaScript package.
pub(crate) struct WebPlatform {
    store: Mutex<Store>,
    /// The forwarded request the running transaction belongs to, and its result as JSON. It is
    /// recorded with the write number, just before the transaction commits.
    pending: Mutex<Option<(String, String)>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn storage(message: impl std::fmt::Display) -> Error {
    Error::new(
        ErrorKind::Storage,
        format!("the write-number record: {message}"),
    )
}

fn sqlite(error: &rusqlite::Error) -> Error {
    storage(format!("SQLite: {error}"))
}

fn to_i64(n: u64) -> Result<i64> {
    i64::try_from(n).map_err(|_| storage("a write number beyond 64 bits"))
}

fn to_u64(n: i64) -> Result<u64> {
    u64::try_from(n).map_err(|_| storage("a negative write number"))
}

impl WebPlatform {
    /// A platform whose record is kept in memory, for a database in memory.
    pub fn in_memory() -> Self {
        Self {
            store: Mutex::new(Store::Memory {
                numbers: HashMap::new(),
                forwarded: BTreeMap::new(),
            }),
            pending: Mutex::new(None),
        }
    }

    /// A platform whose record is the SQLite database at `path`, created if missing.
    pub fn in_file(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).map_err(|e| sqlite(&e))?;
        conn.query_row("PRAGMA locking_mode = EXCLUSIVE", [], |_| Ok(()))
            .map_err(|e| sqlite(&e))?;
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
            .map_err(|e| sqlite(&e))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS write_numbers (
                 device BLOB PRIMARY KEY, number INTEGER NOT NULL) STRICT;
             CREATE TABLE IF NOT EXISTS forwarded (
                 request TEXT PRIMARY KEY, device BLOB NOT NULL, number INTEGER NOT NULL,
                 result TEXT NOT NULL) STRICT;",
        )
        .map_err(|e| sqlite(&e))?;
        Ok(Self {
            store: Mutex::new(Store::File(conn)),
            pending: Mutex::new(None),
        })
    }

    /// Marks the running transaction as the forwarded request `request`, with `result`.
    pub fn set_pending(&self, request: String, result: String) {
        *lock(&self.pending) = Some((request, result));
    }

    /// Forgets the pending request, whether or not its transaction committed.
    pub fn clear_pending(&self) {
        lock(&self.pending).take();
    }

    /// The forwarded request `request`, if the record holds it.
    pub fn forwarded(&self, request: &str) -> Result<Option<Forwarded>> {
        match &*lock(&self.store) {
            Store::Memory { forwarded, .. } => Ok(forwarded.get(request).cloned()),
            Store::File(conn) => conn
                .query_row(
                    "SELECT device, number, result FROM forwarded WHERE request = ?1",
                    [request],
                    |r| {
                        Ok((
                            r.get::<_, Vec<u8>>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()
                .map_err(|e| sqlite(&e))?
                .map(|(device, number, result)| {
                    Ok(Forwarded {
                        device: device.try_into().map_err(|_| {
                            storage("a forwarded write's device id is not 16 bytes")
                        })?,
                        number: to_u64(number)?,
                        result,
                    })
                })
                .transpose(),
        }
    }
}

impl Platform for WebPlatform {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "Date.now() is a whole number of milliseconds, far inside 64 bits"
    )]
    fn now(&self) -> i64 {
        js_sys::Date::now() as i64
    }

    fn fill_random(&self, bytes: &mut [u8]) -> Result<()> {
        // getRandomValues fills at most 65,536 bytes per call.
        for chunk in bytes.chunks_mut(65_536) {
            get_random_values(chunk).map_err(|e| {
                Error::new(
                    ErrorKind::Storage,
                    format!("no secure random source (crypto.getRandomValues): {e:?}"),
                )
            })?;
        }
        Ok(())
    }

    fn load_write_number(&self, device: &DeviceId) -> Result<Option<u64>> {
        match &*lock(&self.store) {
            Store::Memory { numbers, .. } => Ok(numbers.get(device).copied()),
            Store::File(conn) => conn
                .query_row(
                    "SELECT number FROM write_numbers WHERE device = ?1",
                    [device.as_slice()],
                    |r| r.get::<_, i64>(0),
                )
                .optional()
                .map_err(|e| sqlite(&e))?
                .map(to_u64)
                .transpose(),
        }
    }

    /// Records `number` whatever the record held. The core uses it to start a new device's
    /// record at 0.
    fn store_write_number(&self, device: &DeviceId, number: u64) -> Result<()> {
        match &mut *lock(&self.store) {
            Store::Memory { numbers, .. } => {
                numbers.insert(*device, number);
                Ok(())
            }
            Store::File(conn) => conn
                .execute(
                    "INSERT INTO write_numbers (device, number) VALUES (?1, ?2)
                     ON CONFLICT (device) DO UPDATE SET number = excluded.number",
                    params![device.as_slice(), to_i64(number)?],
                )
                .map(|_| ())
                .map_err(|e| sqlite(&e)),
        }
    }

    /// Records `number` only if the record holds `expected`, as one conditional `UPDATE` in one
    /// SQLite transaction on the record database. Nothing else writes that file in between: in
    /// browsers only the Worker holding the database's OPFS pool can open it, and in Node the
    /// record file belongs to one database path, which one process at a time holds (its lock
    /// file).
    /// When it records, the forwarded request of the running transaction, if any, is stored
    /// with it under this device id.
    fn compare_and_set_write_number(
        &self,
        device: &DeviceId,
        expected: u64,
        number: u64,
    ) -> Result<bool> {
        let mut store = lock(&self.store);
        let mut pending = lock(&self.pending);
        match &mut *store {
            Store::Memory { numbers, forwarded } => {
                if numbers.get(device) != Some(&expected) {
                    return Ok(false);
                }
                numbers.insert(*device, number);
                if let Some((request, result)) = pending.take() {
                    forwarded.insert(
                        request,
                        Forwarded {
                            device: *device,
                            number,
                            result,
                        },
                    );
                }
                Ok(true)
            }
            Store::File(conn) => {
                let tx = conn.transaction().map_err(|e| sqlite(&e))?;
                let changed = tx
                    .execute(
                        "UPDATE write_numbers SET number = ?3 WHERE device = ?1 AND number = ?2",
                        params![device.as_slice(), to_i64(expected)?, to_i64(number)?],
                    )
                    .map_err(|e| sqlite(&e))?;
                if changed == 0 {
                    return Ok(false);
                }
                if let Some((request, result)) = pending.take() {
                    tx.execute(
                        "INSERT OR REPLACE INTO forwarded (request, device, number, result)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![request, device.as_slice(), to_i64(number)?, result],
                    )
                    .map_err(|e| sqlite(&e))?;
                    tx.execute(
                        "DELETE FROM forwarded WHERE rowid <= (SELECT max(rowid) FROM forwarded) - ?1",
                        [FORWARDED_KEPT],
                    )
                    .map_err(|e| sqlite(&e))?;
                }
                tx.commit().map_err(|e| sqlite(&e))?;
                Ok(true)
            }
        }
    }

    fn remove_write_number(&self, device: &DeviceId) -> Result<()> {
        match &mut *lock(&self.store) {
            Store::Memory { numbers, .. } => {
                numbers.remove(device);
                Ok(())
            }
            Store::File(conn) => conn
                .execute(
                    "DELETE FROM write_numbers WHERE device = ?1",
                    [device.as_slice()],
                )
                .map(|_| ())
                .map_err(|e| sqlite(&e)),
        }
    }
}
