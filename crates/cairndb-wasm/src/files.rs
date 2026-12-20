//! The files beside an encrypted database (`spec/encryption.md` sections 5.1, 5.6 and 5.8):
//! the key file, the swap marker and the copies, read, written, renamed and synced through
//! SQLite's default file system, the one the databases are opened through (the OPFS pool in a
//! browser Worker, `node:fs` in Node). The [`Platform`](cairndb::Platform) methods of the wasm
//! build call these.
//!
//! **Renaming.** Node renames a file with `fs.renameSync`, which replaces the target in one step.
//! The OPFS pool has no rename: a file is copied into a new file of the pool, which gets its name
//! only once its bytes are written and flushed (the pool's import), and then the old file is
//! removed. A stop leaves either name, or both with the same bytes: a change of the files
//! (section 5.8) does each rename again from its marker, and a key file being created is made
//! again while there is no database. Replacing a file removes it first.
//!
//! **Locking.** One wasm instance holds a database's files at a time (in a browser the Worker that
//! holds the pool, in Node the process that holds the package's lock file), so the lock of
//! [`lock`] is a set of paths in this instance, and no lock file is written.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ffi::{CString, c_int};
use std::path::{Path, PathBuf};

use cairndb::{Error, ErrorKind, Result};
use rusqlite::ffi;
use wasm_bindgen::prelude::*;

use crate::errors::{JsResult, js};
use crate::platform::{file_to_open_exists, remove_file};

/// The most bytes of a key file read: more than any key file has. Whether the bytes are a key
/// file is checked where they are unlocked.
const KEY_FILE_READ_LIMIT: usize = 64 * 1024;

/// The bytes of the key file beside the database file at `path`, as they are; `undefined` if
/// there is none. A tab that holds an open database sends them to the other tabs, which check
/// their own ways against them (`spec/encryption.md` section 5.2).
///
/// # Errors
///
/// `storage` when the file cannot be read.
#[wasm_bindgen(js_name = readKeyFile)]
pub fn read_key_file(path: &str) -> JsResult<Option<Vec<u8>>> {
    read(&with_suffix(Path::new(path), "-key"), KEY_FILE_READ_LIMIT).map_err(|e| js(&e))
}

/// Removes the temporary files that a stop can leave beside the database file at `path`, while
/// [`create`] wrote a file of the database under its temporary name: the key file's, the copy's
/// key file's and the swap marker's (`spec/encryption.md` section 5.6). The caller holds the
/// database: none of them is being written.
///
/// # Errors
///
/// `storage` when a file cannot be removed.
#[wasm_bindgen(js_name = removeTemporaryFiles)]
pub fn remove_temporary_files(path: &str) -> JsResult<()> {
    for suffix in ["-key.tmp", ".next-key.tmp", ".swap.tmp"] {
        remove_file(&with_suffix(Path::new(path), suffix)).map_err(|e| js(&e))?;
    }
    Ok(())
}

/// How many bytes a rename in the OPFS pool copies at a time.
const COPY_CHUNK: usize = 1 << 16;

/// Reads at most `limit` bytes from the start of the file at `path`, or `None` if there is none.
/// A link to nothing is none, as for a native read: there is nothing to read through it.
pub(crate) fn read(path: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
    if !file_to_open_exists(path)? {
        return Ok(None);
    }
    let file = File::open(path, Access::Read)?;
    let size = usize::try_from(file.size()?).unwrap_or(usize::MAX);
    let mut bytes = vec![0; size.min(limit)];
    file.read(&mut bytes, 0)?;
    file.close()?;
    Ok(Some(bytes))
}

/// Makes `path` hold `bytes`: written to `<path>.tmp`, synced, then renamed over `path`.
pub(crate) fn create(path: &Path, bytes: &[u8]) -> Result<()> {
    let temporary = with_suffix(path, ".tmp");
    remove_file(&temporary)?;
    let file = File::open(&temporary, Access::Create)?;
    let written = file.write(bytes, 0).and_then(|()| file.sync());
    let closed = file.close();
    written.and(closed)?;
    rename(&temporary, path)
}

/// Writes `bytes` at `offset` of the existing file at `path`, and syncs it.
pub(crate) fn write_at(path: &Path, offset: u64, bytes: &[u8]) -> Result<()> {
    let file = File::open(path, Access::Write)?;
    let written = file.write(bytes, offset).and_then(|()| file.sync());
    let closed = file.close();
    written.and(closed)
}

/// Syncs the file at `path`.
pub(crate) fn sync(path: &Path) -> Result<()> {
    let file = File::open(path, Access::Write)?;
    let synced = file.sync();
    let closed = file.close();
    synced.and(closed)
}

/// Renames `from` to `to`, replacing a file at `to`.
///
/// **Not atomic in the OPFS pool** (see [`rename_in_pool`]): a stop part way can leave no file
/// at `to`, with the bytes still at `from`. A caller that needs `to` to hold the old or the new
/// bytes after a crash must look for `from` when `to` is missing.
pub(crate) fn rename(from: &Path, to: &Path) -> Result<()> {
    if let Some(renamed) = crate::nodefs::rename(&text(from)?, &text(to)?) {
        return renamed.map_err(|()| {
            storage(format!(
                "cannot rename {} to {}",
                from.display(),
                to.display()
            ))
        });
    }
    crate::storage::with_pool(|pool| rename_in_pool(pool, from, to))
        .unwrap_or_else(|| Err(storage("no file system that renames files is installed")))
}

/// A rename in the OPFS pool: `to` removed, `from`'s bytes imported as `to`, then `from` removed.
/// The pool has no rename, and an import cannot replace a file, so `to` is gone from its removal
/// until the import commits.
fn rename_in_pool(
    pool: &sqlite_wasm_vfs::sahpool::OpfsSAHPoolUtil,
    from: &Path,
    to: &Path,
) -> Result<()> {
    use rsqlite_vfs::transfer::{DbTransfer, ImportTarget};
    remove_file(to)?;
    let source = File::open(from, Access::Read)?;
    let copied = (|| {
        let size = source.size()?;
        let failed = |e: &dyn std::fmt::Display| {
            storage(format!(
                "cannot copy {} to {}: {e}",
                from.display(),
                to.display()
            ))
        };
        let mut target = pool
            .create_import(&text(to)?, size)
            .map_err(|e| failed(&e))?;
        let mut chunk = vec![0; COPY_CHUNK];
        let mut done = 0u64;
        while done < size {
            let n = usize::try_from((size - done).min(COPY_CHUNK as u64)).unwrap_or(COPY_CHUNK);
            source.read(&mut chunk[..n], done)?;
            target.write_at(done, &chunk[..n]).map_err(|e| failed(&e))?;
            done += n as u64;
        }
        target.commit().map_err(|e| failed(&e))
    })();
    let closed = source.close();
    copied.and(closed)?;
    remove_file(from)
}

thread_local! {
    /// The paths whose lock is held in this wasm instance.
    static LOCKED: RefCell<BTreeSet<PathBuf>> = const { RefCell::new(BTreeSet::new()) };
}

/// Takes the lock of `path` in this wasm instance, until the guard is dropped.
pub(crate) fn lock(path: &Path) -> Result<Box<dyn std::any::Any + Send>> {
    let taken = LOCKED.with(|locked| locked.borrow_mut().insert(path.to_path_buf()));
    if taken {
        Ok(Box::new(Lock(path.to_path_buf())))
    } else {
        Err(Error::new(
            ErrorKind::DatabaseLocked,
            "the database's files are being changed or opened by another connection",
        ))
    }
}

/// A held lock of [`lock`].
struct Lock(PathBuf);

impl Drop for Lock {
    fn drop(&mut self) {
        LOCKED.with(|locked| locked.borrow_mut().remove(&self.0));
    }
}

/// How a file is opened.
#[derive(Clone, Copy)]
enum Access {
    Read,
    Write,
    Create,
}

/// A file opened through SQLite's default file system; closed when dropped.
struct File {
    handle: *mut ffi::sqlite3_file,
    path: PathBuf,
    /// The name, which the file system may point into while the file is open.
    _name: CString,
}

#[allow(
    unsafe_code,
    reason = "the files are opened, read and written through SQLite's file system"
)]
impl File {
    fn open(path: &Path, access: Access) -> Result<Self> {
        let name = CString::new(text(path)?).map_err(|_| storage("a path with a NUL"))?;
        let flags = ffi::SQLITE_OPEN_MAIN_JOURNAL
            | match access {
                Access::Read => ffi::SQLITE_OPEN_READONLY,
                Access::Write => ffi::SQLITE_OPEN_READWRITE,
                Access::Create => ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE,
            };
        // SAFETY: `sqlite3_vfs_find(NULL)` returns SQLite's default file system, which stays
        // registered while the wasm instance lives, or NULL. The file gets `szOsFile` zeroed
        // bytes from SQLite's allocator, freed in `close` or here on failure; the name lives as
        // long as the file. Wasm here is single-threaded.
        unsafe {
            let vfs = ffi::sqlite3_vfs_find(std::ptr::null());
            let Some(open) = vfs.as_ref().and_then(|v| v.xOpen) else {
                return Err(storage("no SQLite file system is installed"));
            };
            let size = usize::try_from((*vfs).szOsFile).unwrap_or(0);
            let file = ffi::sqlite3_malloc64(size as u64).cast::<ffi::sqlite3_file>();
            if file.is_null() {
                return Err(storage("out of memory"));
            }
            std::ptr::write_bytes(file.cast::<u8>(), 0, size);
            let mut out = 0;
            let code = open(vfs, name.as_ptr(), file, flags, &raw mut out);
            if code != ffi::SQLITE_OK {
                if !(*file).pMethods.is_null() {
                    ((*(*file).pMethods).xClose.expect("xClose"))(file);
                }
                ffi::sqlite3_free(file.cast());
                return Err(storage(format!(
                    "cannot open {} (SQLite error {code})",
                    path.display()
                )));
            }
            Ok(Self {
                handle: file,
                path: path.to_path_buf(),
                _name: name,
            })
        }
    }

    fn methods(&self) -> &ffi::sqlite3_io_methods {
        // SAFETY: an open file has its methods until it is closed, which takes `self`.
        unsafe { &*(*self.handle).pMethods }
    }

    fn check(&self, code: c_int, what: &str) -> Result<()> {
        match code {
            ffi::SQLITE_OK => Ok(()),
            ffi::SQLITE_FULL => Err(Error::new(
                ErrorKind::StorageFull,
                format!("cannot {what} {}: the disk is full", self.path.display()),
            )),
            _ => Err(storage(format!(
                "cannot {what} {} (SQLite error {code})",
                self.path.display()
            ))),
        }
    }

    fn size(&self) -> Result<u64> {
        let mut size = 0i64;
        // SAFETY: an open file; `size` lives through the call.
        let code =
            unsafe { (self.methods().xFileSize.expect("xFileSize"))(self.handle, &raw mut size) };
        self.check(code, "read the size of")?;
        u64::try_from(size).map_err(|_| storage("a negative file size"))
    }

    fn read(&self, buf: &mut [u8], offset: u64) -> Result<()> {
        let amount = c_int::try_from(buf.len()).map_err(|_| storage("a read too large"))?;
        let at = i64::try_from(offset).map_err(|_| storage("an offset too large"))?;
        // SAFETY: an open file; `buf` is valid for `amount` bytes.
        let code = unsafe {
            (self.methods().xRead.expect("xRead"))(self.handle, buf.as_mut_ptr().cast(), amount, at)
        };
        self.check(code, "read")
    }

    fn write(&self, buf: &[u8], offset: u64) -> Result<()> {
        let amount = c_int::try_from(buf.len()).map_err(|_| storage("a write too large"))?;
        let at = i64::try_from(offset).map_err(|_| storage("an offset too large"))?;
        // SAFETY: an open file; `buf` is valid for `amount` bytes.
        let code = unsafe {
            (self.methods().xWrite.expect("xWrite"))(self.handle, buf.as_ptr().cast(), amount, at)
        };
        self.check(code, "write")
    }

    fn sync(&self) -> Result<()> {
        // SAFETY: an open file.
        let code =
            unsafe { (self.methods().xSync.expect("xSync"))(self.handle, ffi::SQLITE_SYNC_NORMAL) };
        self.check(code, "sync")
    }

    /// Closes the file, reporting a failure that dropping it would not.
    fn close(mut self) -> Result<()> {
        let code = self.close_once();
        if code == ffi::SQLITE_OK {
            Ok(())
        } else {
            Err(storage(format!(
                "cannot close {} (SQLite error {code})",
                self.path.display()
            )))
        }
    }
}

#[allow(unsafe_code, reason = "closing a file of SQLite's file system")]
impl File {
    /// Closes the file and frees its memory, once.
    fn close_once(&mut self) -> c_int {
        if self.handle.is_null() {
            return ffi::SQLITE_OK;
        }
        // SAFETY: the file is open; it is closed once, then its memory freed and the pointer
        // cleared, so neither happens again.
        unsafe {
            let code = ((*(*self.handle).pMethods).xClose.expect("xClose"))(self.handle);
            ffi::sqlite3_free(self.handle.cast());
            self.handle = std::ptr::null_mut();
            code
        }
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let _ = self.close_once();
    }
}

fn text(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::new(ErrorKind::InvalidValue, "a path must be valid UTF-8"))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn storage(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Storage, message)
}
