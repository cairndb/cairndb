//! The encrypting layer (`spec/encryption.md` section 5): a SQLite file system (VFS) over the
//! platform's own, which seals every page of an encrypted database file and every frame of its
//! WAL, and refuses every other kind of file.
//!
//! One layer is registered per process, under [`NAME`]. It serves only the files registered with
//! it ([`register`]), each with the page key, file id and page size of its own key file, so one
//! file key is never used for two files (section 5.3). A file it does not know is refused.
//!
//! - [`main_file`]: pages of the database file, and the header read of a torn page 1 (5.3, 5.5).
//! - [`wal_file`]: WAL frames (5.4), and finding a valid frame of page 1 in the WAL (5.5).

#![allow(
    unsafe_code,
    reason = "a SQLite VFS is called by SQLite through C function pointers"
)]

mod main_file;
mod wal_file;

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::ptr;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use cairndb_core::{Error, ErrorKind, Result};
use cairndb_crypto::{PageKey, RandomSource};
use rusqlite::ffi;

use wal_file::WalState;

/// The name the layer is registered under.
pub(super) const NAME: &str = "cairndb-encryption";

/// What the layer knows of one database file it serves.
pub(super) struct FileState {
    /// The file's full path, as SQLite gives it to `xOpen`.
    name: Vec<u8>,
    /// The key of the file's pages and WAL frames.
    pub page_key: PageKey,
    /// The page size, from the key file.
    pub page_size: usize,
    /// Whether the file is the target of a copy (section 5.8): its rollback journal, and only
    /// its, is kept in memory.
    pub copy_target: bool,
    /// Log entries for the app: `walFrameDropped`, `pageOneHealed`.
    pub log: Mutex<Vec<(&'static str, String)>>,
}

impl FileState {
    fn note(&self, event: &'static str, message: String) {
        lock(&self.log).push((event, message));
    }
}

/// A file registered with the layer. Dropping it removes the file from the layer; files SQLite
/// still has open keep their state until they are closed.
pub(super) struct Registration {
    name: Vec<u8>,
    state: Arc<FileState>,
}

impl Registration {
    /// Takes the log entries the layer made for the file.
    pub(super) fn take_log(&self) -> Vec<(&'static str, String)> {
        std::mem::take(&mut *lock(&self.state.log))
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        lock(registry()).remove(&self.name);
    }
}

/// Registers the database file at `path` (as SQLite is given it) with the layer, with the page
/// key and page size of its key file. A copy target's rollback journal is kept in memory.
///
/// # Errors
///
/// `databaseLocked` when the file is already registered (open in this process); `storage` when
/// the layer cannot be registered with SQLite or the path cannot be made full.
pub(super) fn register(
    path: &Path,
    page_key: PageKey,
    page_size: u32,
    copy_target: bool,
) -> Result<Registration> {
    let base = base_vfs()?;
    let name = full_path(base, path)?;
    let state = Arc::new(FileState {
        name: name.clone(),
        page_key,
        page_size: usize::try_from(page_size).expect("a page size fits"),
        copy_target,
        log: Mutex::new(Vec::new()),
    });
    let mut files = lock(registry());
    if files.contains_key(&name) {
        return Err(Error::new(
            ErrorKind::DatabaseLocked,
            "the database is open in another connection",
        ));
    }
    files.insert(name.clone(), Arc::clone(&state));
    Ok(Registration { name, state })
}

/// The name of the platform's VFS the layer sits over: the one a plain copy is written through.
pub(super) fn base_name() -> Result<String> {
    let base = base_vfs()?;
    // SAFETY: a registered VFS's name is a NUL-terminated string that lives as long as it is
    // registered; the platform's VFS is never unregistered.
    Ok(unsafe { CStr::from_ptr((*base.0).zName) }
        .to_string_lossy()
        .into_owned())
}

/// Every file registered, by its full path as SQLite gives it to `xOpen`.
fn registry() -> &'static Mutex<BTreeMap<Vec<u8>, Arc<FileState>>> {
    static FILES: Mutex<BTreeMap<Vec<u8>, Arc<FileState>>> = Mutex::new(BTreeMap::new());
    &FILES
}

/// The state of the file SQLite names `name` (full), if it is registered.
fn find(name: &[u8]) -> Option<Arc<FileState>> {
    lock(registry()).get(name).cloned()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The platform's VFS, the one that was SQLite's default when the layer was registered.
#[derive(Clone, Copy)]
struct Base(*mut ffi::sqlite3_vfs);

// SAFETY: a VFS is a table of functions and constants that SQLite shares between threads.
unsafe impl Send for Base {}
// SAFETY: as above.
unsafe impl Sync for Base {}

/// Registers the layer with SQLite once per process, and returns the VFS it sits over.
fn base_vfs() -> Result<Base> {
    static LAYER: OnceLock<std::result::Result<Base, String>> = OnceLock::new();
    LAYER
        .get_or_init(install)
        .clone()
        .map_err(|e| Error::new(ErrorKind::Storage, e))
}

fn install() -> std::result::Result<Base, String> {
    // SAFETY: `sqlite3_vfs_find(NULL)` initialises SQLite and returns its default VFS. The layer's
    // VFS is leaked, so it lives for the rest of the process, as a registered VFS must.
    unsafe {
        let base = ffi::sqlite3_vfs_find(ptr::null());
        if base.is_null() {
            return Err("SQLite has no file system to encrypt over".to_owned());
        }
        let name = CString::new(NAME).expect("no NUL in the name");
        let vfs = Box::leak(Box::new(ffi::sqlite3_vfs {
            iVersion: 2,
            szOsFile: c_int::try_from(std::mem::size_of::<LayerFile>()).expect("a small struct"),
            mxPathname: (*base).mxPathname,
            pNext: ptr::null_mut(),
            zName: name.into_raw(),
            pAppData: base.cast(),
            xOpen: Some(x_open),
            xDelete: Some(x_delete),
            xAccess: Some(x_access),
            xFullPathname: Some(x_full_pathname),
            xDlOpen: None,
            xDlError: None,
            xDlSym: None,
            xDlClose: None,
            xRandomness: Some(x_randomness),
            xSleep: Some(x_sleep),
            xCurrentTime: Some(x_current_time),
            xGetLastError: Some(x_get_last_error),
            xCurrentTimeInt64: Some(x_current_time_int64),
            xSetSystemCall: None,
            xGetSystemCall: None,
            xNextSystemCall: None,
        }));
        let code = ffi::sqlite3_vfs_register(vfs, 0);
        if code != ffi::SQLITE_OK {
            return Err(format!(
                "SQLite did not register the encrypting layer (code {code})"
            ));
        }
        Ok(Base(base))
    }
}

/// `path` made full by the base VFS, as SQLite gives it to `xOpen`.
fn full_path(base: Base, path: &Path) -> Result<Vec<u8>> {
    let text = path.to_str().ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidValue,
            "an encrypted database's path must be valid UTF-8",
        )
    })?;
    // The core gives SQLite a path starting `file:` as `./file:…`, never as a URI.
    let text = if text.starts_with("file:") {
        format!("./{text}")
    } else {
        text.to_owned()
    };
    let c_path = CString::new(text)
        .map_err(|_| Error::new(ErrorKind::InvalidValue, "a path with a NUL character"))?;
    // SAFETY: the base VFS writes at most `mxPathname + 1` bytes into `out`, which is that long.
    unsafe {
        let length = usize::try_from((*base.0).mxPathname).unwrap_or(0) + 1;
        let mut out = vec![0u8; length];
        let code = ((*base.0)
            .xFullPathname
            .expect("every VFS has xFullPathname"))(
            base.0,
            c_path.as_ptr(),
            c_int::try_from(length).unwrap_or(c_int::MAX),
            out.as_mut_ptr().cast(),
        );
        if code != ffi::SQLITE_OK && code != ffi::SQLITE_OK_SYMLINK {
            return Err(Error::new(
                ErrorKind::Storage,
                format!("SQLite could not make the path full (code {code})"),
            ));
        }
        let end = out.iter().position(|&b| b == 0).unwrap_or(out.len());
        out.truncate(end);
        Ok(out)
    }
}

/// The secure random source of nonces: the operating system's, as the platform's is.
pub(super) struct OsRandom;

impl RandomSource for OsRandom {
    type Error = getrandom::Error;

    fn fill_random(&self, bytes: &mut [u8]) -> std::result::Result<(), Self::Error> {
        getrandom::fill(bytes)
    }
}

// --- files --------------------------------------------------------------------------------------

/// What a file the layer opened is.
enum Kind {
    /// The database file: sealed pages.
    Main(Arc<FileState>),
    /// Its WAL: sealed frames.
    Wal(Arc<FileState>, WalState),
    /// A copy target's rollback journal, in memory only.
    Memory(Vec<u8>),
}

/// The layer's file: SQLite's file header first, as SQLite requires, then the layer's own.
#[repr(C)]
struct LayerFile {
    base: ffi::sqlite3_file,
    kind: Kind,
    /// The base VFS's file, for `Main` and `Wal`; null for `Memory`.
    inner: *mut ffi::sqlite3_file,
}

static IO_METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    // Version 1: no shared-memory and no memory-mapping methods (section 5.6).
    iVersion: 1,
    xClose: Some(x_close),
    xRead: Some(x_read),
    xWrite: Some(x_write),
    xTruncate: Some(x_truncate),
    xSync: Some(x_sync),
    xFileSize: Some(x_file_size),
    xLock: Some(x_lock),
    xUnlock: Some(x_unlock),
    xCheckReservedLock: Some(x_check_reserved_lock),
    xFileControl: Some(x_file_control),
    xSectorSize: Some(x_sector_size),
    xDeviceCharacteristics: Some(x_device_characteristics),
    xShmMap: None,
    xShmLock: None,
    xShmBarrier: None,
    xShmUnmap: None,
    xFetch: None,
    xUnfetch: None,
};

/// The base file under a layer file, for reads and writes of whole sealed units.
pub(super) struct Inner(*mut ffi::sqlite3_file);

impl Inner {
    /// Reads `buf.len()` bytes at `offset`. A short read fills the rest with zeros and returns
    /// `SQLITE_IOERR_SHORT_READ`.
    pub(super) fn read(&self, buf: &mut [u8], offset: u64) -> c_int {
        let (Ok(amount), Ok(offset)) = (c_int::try_from(buf.len()), i64::try_from(offset)) else {
            return ffi::SQLITE_IOERR_READ;
        };
        // SAFETY: `self.0` is an open base file (SQLite does not call a closed file), and `buf`
        // is valid for `amount` bytes.
        unsafe {
            ((*(*self.0).pMethods).xRead.expect("xRead"))(
                self.0,
                buf.as_mut_ptr().cast(),
                amount,
                offset,
            )
        }
    }

    pub(super) fn write(&self, buf: &[u8], offset: u64) -> c_int {
        let (Ok(amount), Ok(offset)) = (c_int::try_from(buf.len()), i64::try_from(offset)) else {
            return ffi::SQLITE_IOERR_WRITE;
        };
        // SAFETY: as for `read`.
        unsafe {
            ((*(*self.0).pMethods).xWrite.expect("xWrite"))(
                self.0,
                buf.as_ptr().cast(),
                amount,
                offset,
            )
        }
    }

    pub(super) fn size(&self) -> Result<u64, c_int> {
        let mut size = 0i64;
        // SAFETY: as for `read`; `size` lives for the call.
        let code =
            unsafe { ((*(*self.0).pMethods).xFileSize.expect("xFileSize"))(self.0, &raw mut size) };
        if code == ffi::SQLITE_OK {
            u64::try_from(size).map_err(|_| ffi::SQLITE_IOERR_FSTAT)
        } else {
            Err(code)
        }
    }
}

/// The WAL of a database file, opened read-only through the base VFS by the layer itself, to
/// find page 1 before SQLite opens it (section 5.5); closed when dropped.
pub(super) struct BaseFile {
    file: *mut ffi::sqlite3_file,
    /// The names, in the layout SQLite gives a VFS (the database's name, then its journal's and
    /// its WAL's), so that the base VFS can read URI parameters around the WAL's name as it does
    /// for SQLite's own opens. A VFS may keep the name's pointer while the file is open.
    names: ffi::sqlite3_filename,
}

impl BaseFile {
    /// Opens the existing WAL of the database file `name` (full) read-only, or `None` if there
    /// is none.
    pub(super) fn open_wal(name: &[u8]) -> Result<Option<Self>, c_int> {
        let base = base_vfs().map_err(|_| ffi::SQLITE_CANTOPEN)?;
        let database = CString::new(name).map_err(|_| ffi::SQLITE_CANTOPEN)?;
        let journal =
            CString::new([name, b"-journal"].concat()).map_err(|_| ffi::SQLITE_CANTOPEN)?;
        let wal = CString::new([name, b"-wal"].concat()).map_err(|_| ffi::SQLITE_CANTOPEN)?;
        // SAFETY: `sqlite3_create_filename` copies the three names; the result is freed once, on
        // drop or below. The base VFS gets room for its `szOsFile` bytes, zeroed, and the WAL's
        // name inside that layout, which lives as long as the file.
        unsafe {
            let names = ffi::sqlite3_create_filename(
                database.as_ptr(),
                journal.as_ptr(),
                wal.as_ptr(),
                0,
                ptr::null_mut(),
            );
            if names.is_null() {
                return Err(ffi::SQLITE_NOMEM);
            }
            let size = usize::try_from((*base.0).szOsFile).unwrap_or(0);
            let file = ffi::sqlite3_malloc64(size as u64).cast::<ffi::sqlite3_file>();
            if file.is_null() {
                ffi::sqlite3_free_filename(names);
                return Err(ffi::SQLITE_NOMEM);
            }
            ptr::write_bytes(file.cast::<u8>(), 0, size);
            let mut out = 0;
            let code = ((*base.0).xOpen.expect("xOpen"))(
                base.0,
                ffi::sqlite3_filename_wal(names),
                file,
                ffi::SQLITE_OPEN_READONLY | ffi::SQLITE_OPEN_WAL,
                &raw mut out,
            );
            if code == ffi::SQLITE_OK {
                return Ok(Some(Self { file, names }));
            }
            if !(*file).pMethods.is_null() {
                ((*(*file).pMethods).xClose.expect("xClose"))(file);
            }
            ffi::sqlite3_free(file.cast());
            ffi::sqlite3_free_filename(names);
            if code == ffi::SQLITE_CANTOPEN {
                Ok(None)
            } else {
                Err(code)
            }
        }
    }

    pub(super) fn inner(&self) -> Inner {
        Inner(self.file)
    }
}

impl Drop for BaseFile {
    fn drop(&mut self) {
        // SAFETY: the file was opened by the base VFS and is closed once, here, before the
        // names it may point into are freed.
        unsafe {
            ((*(*self.file).pMethods).xClose.expect("xClose"))(self.file);
            ffi::sqlite3_free(self.file.cast());
            ffi::sqlite3_free_filename(self.names);
        }
    }
}

/// The layer file behind SQLite's file pointer.
///
/// # Safety
///
/// `file` is a file this layer opened and has not closed, and no other reference to it is live.
#[allow(
    clippy::cast_ptr_alignment,
    reason = "SQLite allocates a file's `szOsFile` bytes with 8-byte alignment"
)]
unsafe fn layer_file<'a>(file: *mut ffi::sqlite3_file) -> &'a mut LayerFile {
    // SAFETY: the caller's promise; `LayerFile` starts with SQLite's file header.
    unsafe { &mut *file.cast::<LayerFile>() }
}

/// The kind of file SQLite asks for, from its open flags.
fn file_type(flags: c_int) -> c_int {
    flags & 0x000F_FF00
}

unsafe extern "C" fn x_open(
    vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    // SAFETY: SQLite gives a VFS this layer registered, a NUL-terminated name or null, and room
    // for `szOsFile` bytes at `file`.
    unsafe {
        (*file).pMethods = ptr::null();
        if name.is_null() {
            return ffi::SQLITE_CANTOPEN;
        }
        let full = CStr::from_ptr(name).to_bytes();
        let kind = match file_type(flags) {
            ffi::SQLITE_OPEN_MAIN_DB => find(full).map(Kind::Main),
            ffi::SQLITE_OPEN_WAL => full
                .strip_suffix(b"-wal")
                .and_then(find)
                .map(|state| Kind::Wal(state, WalState::default())),
            ffi::SQLITE_OPEN_MAIN_JOURNAL => full
                .strip_suffix(b"-journal")
                .and_then(find)
                .filter(|state| state.copy_target)
                .map(|_| Kind::Memory(Vec::new())),
            // A rollback or super-journal, a temporary or transient file: plain data would
            // reach the disk (section 5.6).
            _ => None,
        };
        let Some(kind) = kind else {
            return ffi::SQLITE_CANTOPEN;
        };
        let mut inner = ptr::null_mut();
        if matches!(kind, Kind::Memory(_)) {
            if !out_flags.is_null() {
                *out_flags = flags;
            }
        } else {
            let base = (*vfs).pAppData.cast::<ffi::sqlite3_vfs>();
            let size = usize::try_from((*base).szOsFile).unwrap_or(0);
            inner = ffi::sqlite3_malloc64(size as u64).cast::<ffi::sqlite3_file>();
            if inner.is_null() {
                return ffi::SQLITE_NOMEM;
            }
            ptr::write_bytes(inner.cast::<u8>(), 0, size);
            let code = ((*base).xOpen.expect("xOpen"))(base, name, inner, flags, out_flags);
            if code != ffi::SQLITE_OK {
                if !(*inner).pMethods.is_null() {
                    ((*(*inner).pMethods).xClose.expect("xClose"))(inner);
                }
                ffi::sqlite3_free(inner.cast());
                return code;
            }
        }
        #[allow(
            clippy::cast_ptr_alignment,
            reason = "SQLite allocates a file's `szOsFile` bytes with 8-byte alignment"
        )]
        ptr::write(
            file.cast::<LayerFile>(),
            LayerFile {
                base: ffi::sqlite3_file {
                    pMethods: &raw const IO_METHODS,
                },
                kind,
                inner,
            },
        );
        ffi::SQLITE_OK
    }
}

unsafe extern "C" fn x_close(file: *mut ffi::sqlite3_file) -> c_int {
    // SAFETY: SQLite closes each file it opened once, and uses it no more.
    unsafe {
        let f = layer_file(file);
        let mut code = ffi::SQLITE_OK;
        if let Kind::Wal(state, wal) = &mut f.kind {
            code = wal.flush(state, &Inner(f.inner));
            wal.discard();
        }
        if !f.inner.is_null() {
            let closed = ((*(*f.inner).pMethods).xClose.expect("xClose"))(f.inner);
            if code == ffi::SQLITE_OK {
                code = closed;
            }
            ffi::sqlite3_free(f.inner.cast());
            f.inner = ptr::null_mut();
        }
        ptr::drop_in_place(&raw mut f.kind);
        (*file).pMethods = ptr::null();
        code
    }
}

unsafe extern "C" fn x_read(
    file: *mut ffi::sqlite3_file,
    buf: *mut c_void,
    amount: c_int,
    offset: i64,
) -> c_int {
    // SAFETY: SQLite gives an open file and a buffer of `amount` bytes.
    unsafe {
        let f = layer_file(file);
        let (Ok(length), Ok(offset)) = (usize::try_from(amount), u64::try_from(offset)) else {
            return ffi::SQLITE_IOERR_READ;
        };
        if length == 0 || buf.is_null() {
            return ffi::SQLITE_OK;
        }
        let buf = std::slice::from_raw_parts_mut(buf.cast::<u8>(), length);
        let inner = Inner(f.inner);
        match &mut f.kind {
            Kind::Main(state) => main_file::read(state, &inner, buf, offset),
            Kind::Wal(state, wal) => wal.read(state, &inner, buf, offset),
            Kind::Memory(bytes) => memory_read(bytes, buf, offset),
        }
    }
}

unsafe extern "C" fn x_write(
    file: *mut ffi::sqlite3_file,
    buf: *const c_void,
    amount: c_int,
    offset: i64,
) -> c_int {
    // SAFETY: SQLite gives an open file and a buffer of `amount` bytes.
    unsafe {
        let f = layer_file(file);
        let (Ok(length), Ok(offset)) = (usize::try_from(amount), u64::try_from(offset)) else {
            return ffi::SQLITE_IOERR_WRITE;
        };
        if length == 0 || buf.is_null() {
            return ffi::SQLITE_OK;
        }
        let buf = std::slice::from_raw_parts(buf.cast::<u8>(), length);
        let inner = Inner(f.inner);
        match &mut f.kind {
            Kind::Main(state) => main_file::write(state, &inner, buf, offset),
            Kind::Wal(state, wal) => wal.write(state, &inner, buf, offset),
            Kind::Memory(bytes) => memory_write(bytes, buf, offset),
        }
    }
}

/// Runs `op` on the base file of a `Main` or `Wal` file, after any WAL frame header held back
/// is sealed; `memory` answers for a `Memory` file.
///
/// # Safety
///
/// As [`layer_file`].
unsafe fn on_inner(
    file: *mut ffi::sqlite3_file,
    memory: impl FnOnce(&mut Vec<u8>) -> c_int,
    op: impl FnOnce(*mut ffi::sqlite3_file, &ffi::sqlite3_io_methods) -> c_int,
) -> c_int {
    // SAFETY: the caller's promise; the base file is open while the layer file is.
    unsafe {
        let f = layer_file(file);
        match &mut f.kind {
            Kind::Memory(bytes) => return memory(bytes),
            Kind::Wal(state, wal) => {
                let code = wal.flush(state, &Inner(f.inner));
                if code != ffi::SQLITE_OK {
                    return code;
                }
            }
            Kind::Main(_) => {}
        }
        op(f.inner, &*(*f.inner).pMethods)
    }
}

unsafe extern "C" fn x_truncate(file: *mut ffi::sqlite3_file, size: i64) -> c_int {
    // SAFETY: SQLite gives an open file.
    unsafe {
        let code = on_inner(
            file,
            |bytes| {
                bytes.truncate(usize::try_from(size).unwrap_or(0));
                ffi::SQLITE_OK
            },
            |inner, m| (m.xTruncate.expect("xTruncate"))(inner, size),
        );
        if let Kind::Wal(_, wal) = &mut layer_file(file).kind {
            wal.discard();
        }
        code
    }
}

unsafe extern "C" fn x_sync(file: *mut ffi::sqlite3_file, flags: c_int) -> c_int {
    // SAFETY: SQLite gives an open file.
    unsafe {
        on_inner(
            file,
            |_| ffi::SQLITE_OK,
            |inner, m| (m.xSync.expect("xSync"))(inner, flags),
        )
    }
}

unsafe extern "C" fn x_file_size(file: *mut ffi::sqlite3_file, size: *mut i64) -> c_int {
    // SAFETY: SQLite gives an open file and room for one `i64`.
    unsafe {
        on_inner(
            file,
            |bytes| {
                *size = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
                ffi::SQLITE_OK
            },
            |inner, m| (m.xFileSize.expect("xFileSize"))(inner, size),
        )
    }
}

unsafe extern "C" fn x_lock(file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    // SAFETY: SQLite gives an open file.
    unsafe {
        on_inner(
            file,
            |_| ffi::SQLITE_OK,
            |inner, m| (m.xLock.expect("xLock"))(inner, level),
        )
    }
}

unsafe extern "C" fn x_unlock(file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    // SAFETY: SQLite gives an open file.
    unsafe {
        on_inner(
            file,
            |_| ffi::SQLITE_OK,
            |inner, m| (m.xUnlock.expect("xUnlock"))(inner, level),
        )
    }
}

unsafe extern "C" fn x_check_reserved_lock(file: *mut ffi::sqlite3_file, out: *mut c_int) -> c_int {
    // SAFETY: SQLite gives an open file and room for one `int`.
    unsafe {
        on_inner(
            file,
            |_| {
                *out = 0;
                ffi::SQLITE_OK
            },
            |inner, m| (m.xCheckReservedLock.expect("xCheckReservedLock"))(inner, out),
        )
    }
}

/// The file controls passed to the base file: locking and syncing. Every other one is refused,
/// so that nothing outside the layer gets the base file or reads around it (section 5.6).
const PASSED_FILE_CONTROLS: [c_int; 8] = [
    ffi::SQLITE_FCNTL_LOCKSTATE,
    ffi::SQLITE_FCNTL_LAST_ERRNO,
    ffi::SQLITE_FCNTL_HAS_MOVED,
    ffi::SQLITE_FCNTL_SYNC,
    ffi::SQLITE_FCNTL_COMMIT_PHASETWO,
    ffi::SQLITE_FCNTL_PERSIST_WAL,
    ffi::SQLITE_FCNTL_POWERSAFE_OVERWRITE,
    ffi::SQLITE_FCNTL_BUSYHANDLER,
];

unsafe extern "C" fn x_file_control(
    file: *mut ffi::sqlite3_file,
    op: c_int,
    arg: *mut c_void,
) -> c_int {
    if !PASSED_FILE_CONTROLS.contains(&op) {
        return ffi::SQLITE_NOTFOUND;
    }
    // SAFETY: SQLite gives an open file, and `arg` as the operation defines it.
    unsafe {
        on_inner(
            file,
            |_| ffi::SQLITE_NOTFOUND,
            |inner, m| (m.xFileControl.expect("xFileControl"))(inner, op, arg),
        )
    }
}

unsafe extern "C" fn x_sector_size(file: *mut ffi::sqlite3_file) -> c_int {
    // SAFETY: SQLite gives an open file.
    unsafe {
        let f = layer_file(file);
        if f.inner.is_null() {
            return 4096;
        }
        ((*(*f.inner).pMethods).xSectorSize.expect("xSectorSize"))(f.inner)
    }
}

/// Characteristics the layer must not claim: its writes are not atomic, nor safely appended,
/// whatever the base file's are (section 5.6).
const NOT_CLAIMED: c_int = ffi::SQLITE_IOCAP_ATOMIC
    | ffi::SQLITE_IOCAP_ATOMIC512
    | ffi::SQLITE_IOCAP_ATOMIC1K
    | ffi::SQLITE_IOCAP_ATOMIC2K
    | ffi::SQLITE_IOCAP_ATOMIC4K
    | ffi::SQLITE_IOCAP_ATOMIC8K
    | ffi::SQLITE_IOCAP_ATOMIC16K
    | ffi::SQLITE_IOCAP_ATOMIC32K
    | ffi::SQLITE_IOCAP_ATOMIC64K
    | ffi::SQLITE_IOCAP_SAFE_APPEND
    | ffi::SQLITE_IOCAP_BATCH_ATOMIC;

unsafe extern "C" fn x_device_characteristics(file: *mut ffi::sqlite3_file) -> c_int {
    // SAFETY: SQLite gives an open file.
    unsafe {
        let f = layer_file(file);
        if f.inner.is_null() {
            return 0;
        }
        ((*(*f.inner).pMethods)
            .xDeviceCharacteristics
            .expect("xDeviceCharacteristics"))(f.inner)
            & !NOT_CLAIMED
    }
}

fn memory_read(bytes: &[u8], buf: &mut [u8], offset: u64) -> c_int {
    let start = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(bytes.len());
    let n = buf.len().min(bytes.len() - start);
    buf[..n].copy_from_slice(&bytes[start..start + n]);
    buf[n..].fill(0);
    if n < buf.len() {
        ffi::SQLITE_IOERR_SHORT_READ
    } else {
        ffi::SQLITE_OK
    }
}

fn memory_write(bytes: &mut Vec<u8>, buf: &[u8], offset: u64) -> c_int {
    let Some(end) = usize::try_from(offset)
        .ok()
        .and_then(|start| start.checked_add(buf.len()))
    else {
        return ffi::SQLITE_IOERR_WRITE;
    };
    if bytes.len() < end {
        bytes.resize(end, 0);
    }
    bytes[end - buf.len()..end].copy_from_slice(buf);
    ffi::SQLITE_OK
}

// --- the VFS's other methods, passed to the base ------------------------------------------------

/// The base VFS of the layer's VFS.
///
/// # Safety
///
/// `vfs` is the layer's VFS, whose `pAppData` is the base VFS.
unsafe fn base_of(vfs: *mut ffi::sqlite3_vfs) -> *mut ffi::sqlite3_vfs {
    // SAFETY: the caller's promise.
    unsafe { (*vfs).pAppData.cast() }
}

unsafe extern "C" fn x_delete(
    vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    sync: c_int,
) -> c_int {
    // SAFETY: SQLite gives the layer's VFS and a NUL-terminated name.
    unsafe {
        let base = base_of(vfs);
        let code = ((*base).xDelete.expect("xDelete"))(base, name, sync);
        // A copy target's journal was kept in memory, so it is not on the disk to delete.
        let in_memory = !name.is_null()
            && CStr::from_ptr(name)
                .to_bytes()
                .strip_suffix(b"-journal")
                .and_then(find)
                .is_some_and(|state| state.copy_target);
        if code == ffi::SQLITE_IOERR_DELETE_NOENT && in_memory {
            ffi::SQLITE_OK
        } else {
            code
        }
    }
}

unsafe extern "C" fn x_access(
    vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    flags: c_int,
    out: *mut c_int,
) -> c_int {
    // SAFETY: SQLite gives the layer's VFS; the arguments pass through unchanged.
    unsafe {
        let base = base_of(vfs);
        ((*base).xAccess.expect("xAccess"))(base, name, flags, out)
    }
}

unsafe extern "C" fn x_full_pathname(
    vfs: *mut ffi::sqlite3_vfs,
    name: *const c_char,
    n: c_int,
    out: *mut c_char,
) -> c_int {
    // SAFETY: as for `x_access`.
    unsafe {
        let base = base_of(vfs);
        ((*base).xFullPathname.expect("xFullPathname"))(base, name, n, out)
    }
}

unsafe extern "C" fn x_randomness(vfs: *mut ffi::sqlite3_vfs, n: c_int, out: *mut c_char) -> c_int {
    // SAFETY: as for `x_access`.
    unsafe {
        let base = base_of(vfs);
        ((*base).xRandomness.expect("xRandomness"))(base, n, out)
    }
}

unsafe extern "C" fn x_sleep(vfs: *mut ffi::sqlite3_vfs, microseconds: c_int) -> c_int {
    // SAFETY: as for `x_access`.
    unsafe {
        let base = base_of(vfs);
        ((*base).xSleep.expect("xSleep"))(base, microseconds)
    }
}

unsafe extern "C" fn x_current_time(vfs: *mut ffi::sqlite3_vfs, out: *mut f64) -> c_int {
    // SAFETY: as for `x_access`.
    unsafe {
        let base = base_of(vfs);
        ((*base).xCurrentTime.expect("xCurrentTime"))(base, out)
    }
}

unsafe extern "C" fn x_get_last_error(
    vfs: *mut ffi::sqlite3_vfs,
    n: c_int,
    out: *mut c_char,
) -> c_int {
    // SAFETY: as for `x_access`.
    unsafe {
        let base = base_of(vfs);
        match (*base).xGetLastError {
            Some(get) => get(base, n, out),
            None => 0,
        }
    }
}

unsafe extern "C" fn x_current_time_int64(vfs: *mut ffi::sqlite3_vfs, out: *mut i64) -> c_int {
    // SAFETY: as for `x_access`.
    unsafe {
        let base = base_of(vfs);
        if (*base).iVersion >= 2
            && let Some(get) = (*base).xCurrentTimeInt64
        {
            return get(base, out);
        }
        let mut days = 0f64;
        let code = ((*base).xCurrentTime.expect("xCurrentTime"))(base, &raw mut days);
        #[allow(
            clippy::cast_possible_truncation,
            reason = "milliseconds since a Julian date fit"
        )]
        {
            *out = (days * 86_400_000.0) as i64;
        }
        code
    }
}
