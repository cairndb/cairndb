//! A SQLite file system for Node: every file operation is a synchronous call to
//! `globalThis.__cairndbNodeFs`, which the package fills with `node:fs` functions before it
//! installs this file system.
//!
//! Locks are no-ops: `node:fs` has none. The core opens every database with
//! `locking_mode=EXCLUSIVE` and one connection, and the package keeps a lock file so that only
//! one process opens a database file at a time.

use std::cell::Cell;

use rsqlite_vfs::{
    AccessMode, LockLevel, OpenAccess, OpenOptions, OpenRequest, OpenedFile, SQLiteIoMethods,
    SQLiteVfs, SyncOptions, VfsError, VfsErrorCode, VfsFile, VfsResult, VfsStore, register_vfs,
};
use sqlite_wasm_rs::WasmOsCallback;
use wasm_bindgen::prelude::*;

use crate::convert::float;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = __cairndbNodeFs, js_name = open)]
    fn fs_open(path: &str, create: bool, exclusive: bool, read_only: bool) -> i32;
    #[wasm_bindgen(js_namespace = __cairndbNodeFs, js_name = close)]
    fn fs_close(fd: i32);
    #[wasm_bindgen(js_namespace = __cairndbNodeFs, js_name = read)]
    fn fs_read(fd: i32, buf: &mut [u8], offset: f64) -> i32;
    #[wasm_bindgen(js_namespace = __cairndbNodeFs, js_name = write)]
    fn fs_write(fd: i32, buf: &[u8], offset: f64) -> i32;
    #[wasm_bindgen(js_namespace = __cairndbNodeFs, js_name = truncate)]
    fn fs_truncate(fd: i32, size: f64) -> i32;
    #[wasm_bindgen(js_namespace = __cairndbNodeFs, js_name = sync)]
    fn fs_sync(fd: i32) -> i32;
    #[wasm_bindgen(js_namespace = __cairndbNodeFs, js_name = size)]
    fn fs_size(fd: i32) -> f64;
    #[wasm_bindgen(js_namespace = __cairndbNodeFs, js_name = exists)]
    fn fs_exists(path: &str) -> bool;
    #[wasm_bindgen(js_namespace = __cairndbNodeFs, js_name = present)]
    fn fs_present(path: &str) -> i32;
    #[wasm_bindgen(js_namespace = __cairndbNodeFs, js_name = unlink)]
    fn fs_unlink(path: &str) -> i32;
    #[wasm_bindgen(js_namespace = __cairndbNodeFs, js_name = rename)]
    fn fs_rename(from: &str, to: &str) -> i32;
    #[wasm_bindgen(js_namespace = __cairndbNodeFs, js_name = tempPath)]
    fn fs_temp_path(n: u32) -> String;
}

fn io_error(code: VfsErrorCode, what: &'static str) -> VfsError {
    VfsError::new(code, what.into())
}

/// What the host's `write`, `truncate`, `sync` and `unlink` return: done, failed, or failed
/// because the disk is full. `unlink` counts a file that does not exist as done.
const FS_OK: i32 = 0;
const FS_FULL: i32 = 2;

/// The result of a `write`, `truncate` or `sync`: a full disk is `SQLITE_FULL`, which the core
/// reports as `storageFull` (`spec/storage.md` section 4.8).
fn io_result(code: i32, otherwise: VfsErrorCode, what: &'static str) -> VfsResult<()> {
    match code {
        FS_OK => Ok(()),
        FS_FULL => Err(io_error(VfsErrorCode::Full, "the disk is full")),
        _ => Err(io_error(otherwise, what)),
    }
}

pub struct NodeFile {
    fd: i32,
    path: String,
}

impl VfsFile for NodeFile {
    fn read(&mut self, buf: &mut [u8], offset: u64) -> VfsResult<usize> {
        // The bytes read, or -1 when the read failed.
        usize::try_from(fs_read(self.fd, buf, float(offset)))
            .map_err(|_| io_error(VfsErrorCode::IoRead, "read failed"))
    }

    fn write(&mut self, buf: &[u8], offset: u64) -> VfsResult<()> {
        io_result(
            fs_write(self.fd, buf, float(offset)),
            VfsErrorCode::IoWrite,
            "write failed",
        )
    }

    fn truncate(&mut self, size: u64) -> VfsResult<()> {
        io_result(
            fs_truncate(self.fd, float(size)),
            VfsErrorCode::IoTruncate,
            "truncate failed",
        )
    }

    fn sync(&mut self, _options: SyncOptions) -> VfsResult<()> {
        io_result(fs_sync(self.fd), VfsErrorCode::IoSync, "fsync failed")
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a file size from fstat is a whole, non-negative number below 2^53"
    )]
    fn size(&self) -> VfsResult<u64> {
        // The size, or -1 when fstat failed.
        let size = fs_size(self.fd);
        if size < 0.0 {
            return Err(io_error(VfsErrorCode::IoStat, "fstat failed"));
        }
        Ok(size as u64)
    }

    fn lock(&mut self, _level: LockLevel) -> VfsResult<()> {
        Ok(())
    }

    fn unlock(&mut self, _level: LockLevel) -> VfsResult<()> {
        Ok(())
    }

    fn check_reserved_lock(&self) -> VfsResult<bool> {
        Ok(false)
    }
}

#[derive(Default)]
pub struct AppData {
    temp: Cell<u32>,
}

pub struct Store;

impl VfsStore for Store {
    type File = NodeFile;
    type AppData = AppData;

    fn open_file(data: &AppData, request: OpenRequest<'_>) -> VfsResult<OpenedFile<NodeFile>> {
        let options = request.options;
        let path = if let Some(name) = request.filename {
            name.path().to_owned()
        } else {
            data.temp.set(data.temp.get() + 1);
            fs_temp_path(data.temp.get())
        };
        let create = options.create() || request.filename.is_none();
        // A file SQLite opens read-only (checking another app's file, for one) is opened for
        // reading only, so that a file this device may only read can be checked too.
        let read_only = options.access() == OpenAccess::ReadOnly;
        let fd = fs_open(&path, create, options.exclusive(), read_only);
        if fd < 0 {
            return Err(VfsError::new(
                VfsErrorCode::CantOpen,
                format!("cannot open {path}").into(),
            ));
        }
        Ok(OpenedFile {
            file: NodeFile { fd, path },
            access: options.access(),
        })
    }

    fn close_file(
        _data: &AppData,
        _name: Option<&str>,
        file: NodeFile,
        options: OpenOptions,
    ) -> VfsResult<()> {
        fs_close(file.fd);
        if options.delete_on_close() {
            // A temporary file left behind holds nothing SQLite reads again.
            let _ = fs_unlink(&file.path);
        }
        Ok(())
    }

    fn access(_data: &AppData, name: &str, _mode: AccessMode) -> VfsResult<bool> {
        Ok(fs_exists(name))
    }

    fn full_pathname(_data: &AppData, name: &str) -> VfsResult<String> {
        Ok(name.to_owned())
    }

    /// A file that does not exist is removed already. Any other failure is SQLite's delete
    /// error, so deleting a database fails rather than leaving its records behind.
    fn delete_file(_data: &AppData, name: &str, _sync_dir: bool) -> VfsResult<()> {
        if fs_unlink(name) == FS_OK {
            Ok(())
        } else {
            Err(VfsError::new(
                VfsErrorCode::IoDelete,
                format!(
                    "cannot remove {name}: close any program that has it open, check that its \
                     folder can be written, then delete the database again"
                )
                .into(),
            ))
        }
    }
}

pub struct Io;

impl SQLiteIoMethods for Io {
    type Store = Store;
}

pub struct Vfs;

static OS: WasmOsCallback = WasmOsCallback;

impl SQLiteVfs<Io> for Vfs {
    type Os = WasmOsCallback;

    fn os(_data: &AppData) -> &WasmOsCallback {
        &OS
    }
}

thread_local! {
    static INSTALLED: Cell<bool> = const { Cell::new(false) };
}

/// The name this file system is registered under.
const NAME: &str = "cairndb-nodefs";

/// Whether this file system is SQLite's default, the one databases are opened through.
fn is_default() -> bool {
    use rusqlite::ffi;
    // SAFETY: `sqlite3_vfs_find(NULL)` returns SQLite's default file system or NULL. A file
    // system stays registered while the wasm instance lives (`install` here and `storage.rs`),
    // and wasm here is single-threaded, so nothing unregisters it while its name is read. The
    // name is a NUL-terminated string SQLite keeps for as long.
    #[allow(
        unsafe_code,
        reason = "reading SQLite's default file system is an FFI call"
    )]
    unsafe {
        let vfs = ffi::sqlite3_vfs_find(std::ptr::null());
        !vfs.is_null()
            && !(*vfs).zName.is_null()
            && std::ffi::CStr::from_ptr((*vfs).zName).to_bytes() == NAME.as_bytes()
    }
}

/// Whether anything is at `path` (a file, a folder, or a link, even one to nothing), if this
/// file system is installed and SQLite's default: `None` if not, `Some(Err(()))` if Node cannot
/// say. SQLite's own checks follow links instead (`access`), as on native targets.
pub(crate) fn present(path: &str) -> Option<Result<bool, ()>> {
    if !INSTALLED.with(Cell::get) || !is_default() {
        return None;
    }
    Some(match fs_present(path) {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(()),
    })
}

/// Renames `from` to `to`, replacing `to`, and syncs the folder where Node can, if this file
/// system is installed and SQLite's default: `None` if not.
pub(crate) fn rename(from: &str, to: &str) -> Option<Result<(), ()>> {
    if !INSTALLED.with(Cell::get) || !is_default() {
        return None;
    }
    Some(if fs_rename(from, to) == FS_OK {
        Ok(())
    } else {
        Err(())
    })
}

/// Registers the file system as SQLite's default, once per wasm instance.
pub fn install() -> Result<(), String> {
    if INSTALLED.with(Cell::get) {
        return Ok(());
    }
    // SAFETY: `register_vfs` hands SQLite a pointer to the VFS it allocates. It is sound as long
    // as the VFS stays registered while SQLite may use it: it is never unregistered, so it lives
    // as long as the wasm instance, and wasm here is single-threaded.
    #[allow(unsafe_code, reason = "registering a SQLite VFS is an FFI call")]
    let _registration = unsafe { register_vfs::<Io, Vfs>(NAME, AppData::default(), true) }
        .map_err(|e| format!("{e:?}"))?;
    INSTALLED.with(|i| i.set(true));
    Ok(())
}
