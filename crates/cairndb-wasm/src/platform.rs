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
//! it was stored, so no write is stored twice. A transaction that takes no write number (one
//! that writes only local-only collections) is remembered just after it commits, under write
//! number 0, which every version vector holds; if the tab ends between the two, a resend of it
//! is stored again (it is not yet atomic with the commit). When write numbers are given back
//! after a failed commit, the requests stored with them are forgotten.
//!
//! Files are removed through SQLite's default file system ([`remove_file`]), which is OPFS in a
//! browser Worker and `node:fs` in Node: `std::fs` does not exist on this target. The files beside
//! an encrypted database go through it too (`crate::files`).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use cairndb::{DeviceId, Error, ErrorKind, Logger, Platform, Result, TestPlatform};
#[cfg(feature = "encryption")]
use cairndb::{LogLevel, describe_error};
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
        /// The sync key store's values (the encryption build's).
        #[cfg_attr(not(feature = "encryption"), allow(dead_code))]
        keys: HashMap<Vec<u8>, Vec<u8>>,
    },
    File(Connection),
}

/// The platform of a database opened by the JavaScript package.
pub(crate) struct WebPlatform {
    store: Mutex<Store>,
    logger: Option<Logger>,
    /// The name of the database the record serves, for its log entries
    /// (the encryption build's).
    #[cfg_attr(not(feature = "encryption"), allow(dead_code))]
    database: String,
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

/// A SQLite error of the record database. A full disk is `storageFull`, as in the database
/// itself (`spec/storage.md` section 4.8): the record is written first, before each commit.
fn sqlite(error: &rusqlite::Error) -> Error {
    let kind = if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) {
        ErrorKind::StorageFull
    } else {
        ErrorKind::Storage
    };
    Error::new(kind, format!("the write-number record: SQLite: {error}"))
}

fn to_i64(n: u64) -> Result<i64> {
    i64::try_from(n).map_err(|_| storage("a write number beyond 64 bits"))
}

fn to_u64(n: i64) -> Result<u64> {
    u64::try_from(n).map_err(|_| storage("a negative write number"))
}

impl WebPlatform {
    /// A platform whose record is kept in memory, for a database in memory.
    pub fn in_memory(logger: Option<Logger>) -> Self {
        Self {
            store: Mutex::new(Store::Memory {
                numbers: HashMap::new(),
                forwarded: BTreeMap::new(),
                keys: HashMap::new(),
            }),
            logger,
            database: String::new(),
            pending: Mutex::new(None),
        }
    }

    /// A platform whose record is the SQLite database at `path`, created if missing. The path is
    /// absolute (the package resolves it), so SQLite never reads it as a `file:` URI.
    pub fn in_file(path: &Path, database: &str, logger: Option<Logger>) -> Result<Self> {
        let conn = Connection::open(path).map_err(|e| sqlite(&e))?;
        conn.query_row("PRAGMA locking_mode = EXCLUSIVE", [], |_| Ok(()))
            .map_err(|e| sqlite(&e))?;
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
            .map_err(|e| sqlite(&e))?;
        // On the disk before the database's commit, whatever its `durability`
        // (`spec/storage.md` section 4.5).
        conn.execute_batch("PRAGMA synchronous = FULL")
            .map_err(|e| sqlite(&e))?;
        // A device key's seed the sync key store replaces (sealed in place of plain) or forgets
        // is overwritten with zeros, not left in a free page (`set_key`).
        conn.execute_batch("PRAGMA secure_delete = ON")
            .map_err(|e| sqlite(&e))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS write_numbers (
                 device BLOB PRIMARY KEY, number INTEGER NOT NULL) STRICT;
             CREATE TABLE IF NOT EXISTS forwarded (
                 request TEXT PRIMARY KEY, device BLOB NOT NULL, number INTEGER NOT NULL,
                 result TEXT NOT NULL) STRICT;
             CREATE TABLE IF NOT EXISTS sync_keys (
                 identifier BLOB PRIMARY KEY, value BLOB NOT NULL) STRICT;",
        )
        .map_err(|e| sqlite(&e))?;
        Ok(Self {
            store: Mutex::new(Store::File(conn)),
            logger,
            database: database.to_owned(),
            pending: Mutex::new(None),
        })
    }

    /// The value the sync key store keeps under `identifier` (`crate::sync`), if any.
    #[cfg(feature = "encryption")]
    pub fn key(&self, identifier: &[u8]) -> Result<Option<Vec<u8>>> {
        match &*lock(&self.store) {
            Store::Memory { keys, .. } => Ok(keys.get(identifier).cloned()),
            Store::File(conn) => conn
                .query_row(
                    "SELECT value FROM sync_keys WHERE identifier = ?1",
                    [identifier],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| sqlite(&e)),
        }
    }

    /// Keeps `value` under `identifier` for the sync key store, or forgets it (`None`). On the
    /// disk when it returns: the record database is written with `synchronous = FULL`. The value
    /// it replaces or forgets leaves no copy in the record's files: its page is rewritten with
    /// zeros where it was (`secure_delete`), and the WAL, which still holds the old page, is
    /// copied into the database file and cut to nothing. If that checkpoint fails, the write
    /// stands, `keyCheckpointFailed` is logged, and the old copy stays in the WAL until the
    /// next checkpoint or the close.
    #[cfg(feature = "encryption")]
    pub fn set_key(&self, identifier: &[u8], value: Option<&[u8]>) -> Result<()> {
        match (&mut *lock(&self.store), value) {
            (Store::Memory { keys, .. }, Some(value)) => {
                keys.insert(identifier.to_vec(), value.to_vec());
                Ok(())
            }
            (Store::Memory { keys, .. }, None) => {
                keys.remove(identifier);
                Ok(())
            }
            (Store::File(conn), value) => {
                match value {
                    Some(value) => conn.execute(
                        "INSERT INTO sync_keys (identifier, value) VALUES (?1, ?2)
                         ON CONFLICT (identifier) DO UPDATE SET value = excluded.value",
                        params![identifier, value],
                    ),
                    None => {
                        conn.execute("DELETE FROM sync_keys WHERE identifier = ?1", [identifier])
                    }
                }
                .map_err(|e| sqlite(&e))?;
                // The only connection to the record (`locking_mode = EXCLUSIVE`), so no reader
                // holds the WAL back. The value is stored already: a checkpoint that fails, or
                // is busy (its first column is 1) and did not cut the WAL, does not fail the
                // write; it is logged.
                let checkpoint = conn
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .map_err(|e| sqlite(&e));
                let reason = match checkpoint {
                    Ok(0) => return Ok(()),
                    Ok(_) => None,
                    Err(error) => Some(error),
                };
                if let Some(logger) = &self.logger {
                    logger.send(
                        LogLevel::Warn,
                        &self.database,
                        "keyCheckpointFailed",
                        |data| {
                            let why = reason.map_or_else(
                                || "busy".to_owned(),
                                |error| describe_error(&error, data),
                            );
                            format!(
                                "a replaced or forgotten device key may stay in the write-number \
                             record's WAL until its next checkpoint ({why})"
                            )
                        },
                    );
                }
                Ok(())
            }
        }
    }

    /// Marks the running transaction as the forwarded request `request`, with `result`.
    pub fn set_pending(&self, request: String, result: String) {
        *lock(&self.pending) = Some((request, result));
    }

    /// Takes the pending request, if the transaction did not record it with a write number.
    pub fn take_pending(&self) -> Option<(String, String)> {
        lock(&self.pending).take()
    }

    /// Remembers the forwarded request `request` of a committed transaction that took no write
    /// number, with its result, under `device` and write number 0.
    pub fn remember_committed(
        &self,
        device: &DeviceId,
        request: String,
        result: String,
    ) -> Result<()> {
        match &mut *lock(&self.store) {
            Store::Memory { forwarded, .. } => {
                forwarded.insert(
                    request,
                    Forwarded {
                        device: *device,
                        number: 0,
                        result,
                    },
                );
                Ok(())
            }
            Store::File(conn) => {
                conn.execute(
                    "INSERT OR REPLACE INTO forwarded (request, device, number, result)
                     VALUES (?1, ?2, 0, ?3)",
                    params![request, device.as_slice(), result],
                )
                .map_err(|e| sqlite(&e))?;
                trim_forwarded(conn)
            }
        }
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
            Store::Memory {
                numbers, forwarded, ..
            } => {
                if numbers.get(device) != Some(&expected) {
                    return Ok(false);
                }
                numbers.insert(*device, number);
                if number < expected {
                    // Given back: the requests stored with those numbers were not stored.
                    forwarded.retain(|_, f| f.device != *device || f.number <= number);
                }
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
                if number < expected {
                    // Given back: the requests stored with those numbers were not stored.
                    tx.execute(
                        "DELETE FROM forwarded WHERE device = ?1 AND number > ?2",
                        params![device.as_slice(), to_i64(number)?],
                    )
                    .map_err(|e| sqlite(&e))?;
                }
                if let Some((request, result)) = pending.take() {
                    tx.execute(
                        "INSERT OR REPLACE INTO forwarded (request, device, number, result)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![request, device.as_slice(), to_i64(number)?, result],
                    )
                    .map_err(|e| sqlite(&e))?;
                    trim_forwarded(&tx)?;
                }
                tx.commit().map_err(|e| sqlite(&e))?;
                Ok(true)
            }
        }
    }

    fn remove_file(&self, path: &Path) -> Result<()> {
        remove_file(path)
    }

    fn file_exists(&self, path: &Path) -> Result<bool> {
        file_exists(path)
    }

    fn logger(&self) -> Option<&Logger> {
        self.logger.as_ref()
    }

    fn read_file(&self, path: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
        crate::files::read(path, limit)
    }

    fn create_file(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        crate::files::create(path, bytes)
    }

    fn write_file_at(&self, path: &Path, offset: u64, bytes: &[u8]) -> Result<()> {
        crate::files::write_at(path, offset, bytes)
    }

    fn rename_file(&self, from: &Path, to: &Path) -> Result<()> {
        crate::files::rename(from, to)
    }

    fn sync_file(&self, path: &Path) -> Result<()> {
        crate::files::sync(path)
    }

    fn lock_file(&self, path: &Path) -> Result<Box<dyn std::any::Any + Send>> {
        crate::files::lock(path)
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

/// Keeps the newest [`FORWARDED_KEPT`] forwarded requests.
fn trim_forwarded(conn: &Connection) -> Result<()> {
    conn.execute(
        "DELETE FROM forwarded WHERE rowid <= (SELECT max(rowid) FROM forwarded) - ?1",
        [FORWARDED_KEPT],
    )
    .map(|_| ())
    .map_err(|e| sqlite(&e))
}

/// Removes the file at `path` through SQLite's default file system, the one the databases are
/// opened through. A file that does not exist is not an error.
pub(crate) fn remove_file(path: &Path) -> Result<()> {
    use rusqlite::ffi;
    let failed = |what: &str| {
        Error::new(
            ErrorKind::Storage,
            format!("cannot remove {}: {what}", path.display()),
        )
    };
    let name = std::ffi::CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| failed("the path holds a NUL"))?;
    // SAFETY: `sqlite3_vfs_find(NULL)` returns SQLite's default file system, which stays
    // registered while the wasm instance lives (`storage.rs`), or NULL. Its `xDelete` takes the
    // file system itself and a NUL-terminated path that lives through the call. Wasm here is
    // single-threaded, so nothing unregisters it meanwhile.
    #[allow(
        unsafe_code,
        reason = "removing a file is a call into SQLite's file system"
    )]
    let code = unsafe {
        let vfs = ffi::sqlite3_vfs_find(std::ptr::null());
        match vfs.as_ref().and_then(|v| v.xDelete) {
            Some(delete) => delete(vfs, name.as_ptr(), 0),
            None => return Err(failed("no SQLite file system is installed")),
        }
    };
    match code {
        ffi::SQLITE_OK | ffi::SQLITE_IOERR_DELETE_NOENT => Ok(()),
        ffi::SQLITE_IOERR_DELETE => Err(failed(
            "the file system refused; close any program that has it open, check that its folder \
             can be written, then delete the database again",
        )),
        _ => Err(failed(&format!("SQLite error {code}"))),
    }
}

/// Whether anything is at `path` in SQLite's default file system, the one the databases are
/// opened through.
pub(crate) fn file_exists(path: &Path) -> Result<bool> {
    // On Node, a link to nothing counts too, as on native targets, which SQLite's own check
    // (following links) does not see.
    if let Some(found) = crate::nodefs::present(&path.to_string_lossy()) {
        return found.map_err(|()| {
            Error::new(
                ErrorKind::Storage,
                format!(
                    "cannot tell whether {} exists: the file system cannot say",
                    path.display()
                ),
            )
        });
    }
    file_to_open_exists(path)
}

/// Whether a file SQLite's default file system would open is at `path`: on Node, a link is
/// followed, so a link to nothing is no file, as for a native read.
pub(crate) fn file_to_open_exists(path: &Path) -> Result<bool> {
    use rusqlite::ffi;
    let failed = |what: &str| {
        Error::new(
            ErrorKind::Storage,
            format!("cannot tell whether {} exists: {what}", path.display()),
        )
    };
    let name = std::ffi::CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| failed("the path holds a NUL"))?;
    let mut out: std::ffi::c_int = 0;
    // SAFETY: `sqlite3_vfs_find(NULL)` returns SQLite's default file system, which stays
    // registered while the wasm instance lives (`storage.rs`), or NULL. Wasm here is
    // single-threaded, so nothing unregisters it meanwhile. Its `xAccess` takes the file system
    // itself, a NUL-terminated path and a pointer to an int, all of which live through the
    // call, and writes only that int.
    #[allow(
        unsafe_code,
        reason = "asking for a file is a call into SQLite's file system"
    )]
    let code = unsafe {
        let vfs = ffi::sqlite3_vfs_find(std::ptr::null());
        match vfs.as_ref().and_then(|v| v.xAccess) {
            Some(access) => access(vfs, name.as_ptr(), ffi::SQLITE_ACCESS_EXISTS, &raw mut out),
            None => return Err(failed("no SQLite file system is installed")),
        }
    };
    match code {
        ffi::SQLITE_OK => Ok(out != 0),
        _ => Err(failed(&format!("SQLite error {code}"))),
    }
}

/// The platform of test databases (`cairndb/testing`): the core's [`TestPlatform`], with files
/// removed through SQLite's default file system.
pub(crate) struct TestHost(pub std::sync::Arc<TestPlatform>);

impl Platform for TestHost {
    fn now(&self) -> i64 {
        self.0.now()
    }

    fn fill_random(&self, bytes: &mut [u8]) -> Result<()> {
        self.0.fill_random(bytes)
    }

    fn load_write_number(&self, device: &DeviceId) -> Result<Option<u64>> {
        self.0.load_write_number(device)
    }

    fn store_write_number(&self, device: &DeviceId, number: u64) -> Result<()> {
        self.0.store_write_number(device, number)
    }

    fn compare_and_set_write_number(
        &self,
        device: &DeviceId,
        expected: u64,
        number: u64,
    ) -> Result<bool> {
        self.0
            .compare_and_set_write_number(device, expected, number)
    }

    fn create_write_number(&self, device: &DeviceId, number: u64) -> Result<bool> {
        self.0.create_write_number(device, number)
    }

    fn remove_write_number(&self, device: &DeviceId) -> Result<()> {
        self.0.remove_write_number(device)
    }

    fn remove_file(&self, path: &Path) -> Result<()> {
        remove_file(path)
    }

    fn file_exists(&self, path: &Path) -> Result<bool> {
        file_exists(path)
    }

    fn logger(&self) -> Option<&Logger> {
        self.0.logger()
    }

    fn read_file(&self, path: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
        crate::files::read(path, limit)
    }

    fn create_file(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        crate::files::create(path, bytes)
    }

    fn write_file_at(&self, path: &Path, offset: u64, bytes: &[u8]) -> Result<()> {
        crate::files::write_at(path, offset, bytes)
    }

    fn rename_file(&self, from: &Path, to: &Path) -> Result<()> {
        crate::files::rename(from, to)
    }

    fn sync_file(&self, path: &Path) -> Result<()> {
        crate::files::sync(path)
    }

    fn lock_file(&self, path: &Path) -> Result<Box<dyn std::any::Any + Send>> {
        crate::files::lock(path)
    }
}
