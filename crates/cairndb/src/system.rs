//! The platform for native programs: the system clock, the operating system's secure random
//! source, and write-number records as small files in a folder the app chooses.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cairndb_core::{DeviceId, Error, ErrorKind, Logger, Platform, Result};

/// The platform for native programs.
///
/// Write-number records (`spec/storage.md` section 4.5) are kept as one small file per device
/// id in `folder`. Choose a folder that is **not** copied, synced or backed up together with the
/// database files, such as a per-machine application data folder: if it travelled with them, a
/// copied database could not notice it was copied. Each record has a lock file beside it, so
/// that copies of one database open in several processes update it one at a time. A write
/// waits for that lock with no limit, unless [`SystemPlatform::with_lock_wait`] sets one.
#[derive(Clone, Debug)]
pub struct SystemPlatform {
    folder: PathBuf,
    logger: Option<Arc<Logger>>,
    lock_wait: Option<Duration>,
}

/// How long taking a database's lock waits for another connection: long enough for two that
/// take it at once to settle which one has it, short enough that a database open elsewhere is
/// refused at once to a person's eye.
const LOCK_FILE_WAIT: Duration = Duration::from_millis(50);

/// SQLite's busy handler for the lock file: tries again every [`LOCK_RETRY`] until about
/// [`LOCK_FILE_WAIT`] has passed. Counted in tries, not with SQLite's own busy timeout, whose
/// sleeps last far longer than asked where the system's timer is coarse.
fn wait_for_lock_file(tries: i32) -> bool {
    let limit = LOCK_FILE_WAIT.as_millis() / LOCK_RETRY.as_millis();
    if u128::try_from(tries).unwrap_or(u128::MAX) >= limit {
        return false;
    }
    std::thread::sleep(LOCK_RETRY);
    true
}

/// How long a wait for a record's lock sleeps between tries: far below any useful lock wait, and
/// a try costs one system call, so it is not worth an option.
const LOCK_RETRY: Duration = Duration::from_millis(5);

impl SystemPlatform {
    /// A platform keeping its write-number records in `folder`, which is created if missing.
    /// On Unix the folder is its owner's only (0o700), and so are the records in it (0o600):
    /// a folder or record that others may read is made so here, where the file system lets the
    /// mode change, and the records made later are.
    ///
    /// # Errors
    ///
    /// `storage` if the folder cannot be created, or its permissions changed.
    pub fn new(folder: impl Into<PathBuf>) -> Result<Self> {
        let folder = folder.into();
        std::fs::create_dir_all(&folder).map_err(|e| storage(&folder, &e))?;
        keep_private(&folder, Entry::Folder)?;
        #[cfg(unix)]
        for entry in std::fs::read_dir(&folder).map_err(|e| storage(&folder, &e))? {
            let entry = entry.map_err(|e| storage(&folder, &e))?;
            if entry.file_type().is_ok_and(|t| t.is_file()) && is_record_file(&entry.file_name()) {
                keep_private(&entry.path(), Entry::File)?;
            }
        }
        Ok(Self {
            folder,
            logger: None,
            lock_wait: None,
        })
    }

    /// Sets how long a write (or taking a new device id) waits for the lock of its write-number
    /// record while another process, with a copy of the same database open, holds it. After that
    /// the write fails with `databaseLocked` and nothing of it is kept. No limit by default; a
    /// zero wait fails at once, and a wait too long to count is no limit. Native only: in
    /// JavaScript the record is held by one process or Worker and is never waited for.
    #[must_use]
    pub fn with_lock_wait(mut self, wait: Duration) -> Self {
        self.lock_wait = Some(wait);
        self
    }

    /// Sends the core's log entries to `logger`.
    #[must_use]
    pub fn with_logger(mut self, logger: Logger) -> Self {
        self.logger = Some(Arc::new(logger));
        self
    }

    fn file(&self, device: &DeviceId) -> PathBuf {
        let mut name = String::with_capacity(32);
        for byte in device {
            let _ = write!(name, "{byte:02x}");
        }
        self.folder.join(name)
    }
}

fn storage(path: &Path, error: &std::io::Error) -> Error {
    // A full disk is `storageFull`, as for the database itself (`spec/storage.md` 4.8).
    let kind = if error.kind() == std::io::ErrorKind::StorageFull {
        ErrorKind::StorageFull
    } else {
        ErrorKind::Storage
    };
    Error::new(kind, format!("{}: {error}", path.display()))
}

/// Whether `name` is one of this platform's files in its folder: a record (32 hex digits, the
/// device id), its lock (`.lock`) or a new record being written (`.new`). Other files in a
/// folder the app chose are left as they are. The JavaScript package's records are named
/// otherwise (`node-connector.ts`), each after its own format.
#[cfg(unix)]
fn is_record_file(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let id = name
        .strip_suffix(".lock")
        .or_else(|| name.strip_suffix(".new"))
        .unwrap_or(name);
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `path` with `suffix` added to its last part, as SQLite names a database's files.
fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

/// What [`keep_private`] tightens at a path: a regular file, or a folder.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Entry {
    File,
    Folder,
}

/// Makes the file or folder at `path`, if there is one, its owner's only on Unix: no
/// permission for the group or others, keeping the owner's. Only `entry` is tightened: a link
/// in place of a file is not followed (a link the app gave as the folder is), and anything else
/// at the path is left as it is. A mode the
/// file system or the owner does not let change (a FAT or network mount, a file of another
/// user's) is left as it is. Does nothing elsewhere.
#[cfg_attr(
    not(unix),
    allow(clippy::unnecessary_wraps, reason = "it fails only on Unix")
)]
fn keep_private(path: &Path, entry: Entry) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        // The folder is the app's choice, so a link to it is followed; a file is not.
        let metadata = match entry {
            Entry::File => std::fs::symlink_metadata(path),
            Entry::Folder => std::fs::metadata(path),
        };
        let metadata = match metadata {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(storage(path, &e)),
        };
        let kind = metadata.file_type();
        let expected = match entry {
            Entry::File => kind.is_file(),
            Entry::Folder => kind.is_dir(),
        };
        let mode = metadata.permissions().mode();
        if expected && mode & 0o077 != 0 {
            // Any failure leaves the mode as it is (`spec/storage.md` section 3).
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o7700));
        }
    }
    #[cfg(not(unix))]
    let _ = (path, entry);
    Ok(())
}

/// Options that create a file its owner's only on Unix (0o600), whatever the process's umask
/// would let others read.
fn private_file_options() -> std::fs::OpenOptions {
    #[cfg(unix)]
    {
        let mut options = std::fs::OpenOptions::new();
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options
    }
    #[cfg(not(unix))]
    std::fs::OpenOptions::new()
}

/// A new file at `path`, empty, its owner's only on Unix.
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    private_file_options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
}

/// How the lock file is opened: never through a link in its place (on Unix).
const LOCK_FILE_FLAGS: rusqlite::OpenFlags = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
    .union(rusqlite::OpenFlags::SQLITE_OPEN_CREATE)
    .union(rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
    .union(rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW);

/// `path` with the folders above its last part resolved, so that no link is left in them; the
/// last part is kept as it is. Unchanged elsewhere than on Unix, where SQLite does not resolve
/// links in a path.
#[cfg_attr(
    not(unix),
    allow(clippy::unnecessary_wraps, reason = "it fails only on Unix")
)]
fn resolved_folders(path: &Path) -> std::io::Result<PathBuf> {
    #[cfg(unix)]
    if let Some(name) = path.file_name() {
        let folder = match path.parent() {
            Some(folder) if !folder.as_os_str().is_empty() => folder,
            _ => Path::new("."),
        };
        return Ok(std::fs::canonicalize(folder)?.join(name));
    }
    Ok(path.to_path_buf())
}

/// Removes a file; one that does not exist is not an error.
fn remove(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(storage(path, &e)),
    }
}

impl SystemPlatform {
    /// Records `number` for `device` if `holds` accepts what the record holds, as one step for
    /// every process on this machine: an exclusive lock on a file beside the record is held
    /// from the read to the end of the write, so two such writes of a record never share its
    /// temporary file. (The core writes a record without it only for a device id it has just
    /// drawn, which no other process uses.) Returns whether it recorded `number`.
    fn store_if(
        &self,
        device: &DeviceId,
        number: u64,
        holds: impl FnOnce(Option<u64>) -> bool,
    ) -> Result<bool> {
        let path = self.file(device).with_extension("lock");
        let lock = private_file_options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| storage(&path, &e))?;
        self.take_lock(&lock, &path)?;
        if !holds(self.load_write_number(device)?) {
            return Ok(false);
        }
        self.store_write_number(device, number)?;
        drop(lock);
        Ok(true)
    }

    /// Takes the exclusive lock of `lock` (the file at `path`), waiting at most the lock wait
    /// if one is set.
    fn take_lock(&self, lock: &std::fs::File, path: &Path) -> Result<()> {
        let Some(wait) = self.lock_wait else {
            return lock.lock().map_err(|e| storage(path, &e));
        };
        let Some(deadline) = Instant::now().checked_add(wait) else {
            return lock.lock().map_err(|e| storage(path, &e));
        };
        loop {
            match lock.try_lock() {
                Ok(()) => return Ok(()),
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(e)) => return Err(storage(path, &e)),
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(Error::new(
                    ErrorKind::DatabaseLocked,
                    format!(
                        "{}: another process held the write-number record's lock for longer \
                         than the lock wait ({} ms)",
                        path.display(),
                        wait.as_millis()
                    ),
                ));
            }
            std::thread::sleep(LOCK_RETRY.min(deadline - now));
        }
    }
}

impl Platform for SystemPlatform {
    fn now(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
    }

    fn fill_random(&self, bytes: &mut [u8]) -> Result<()> {
        getrandom::fill(bytes)
            .map_err(|e| Error::new(ErrorKind::Storage, format!("no secure random source: {e}")))
    }

    fn load_write_number(&self, device: &DeviceId) -> Result<Option<u64>> {
        let path = self.file(device);
        match std::fs::read_to_string(&path) {
            Ok(text) => text.trim().parse().map(Some).map_err(|_| {
                Error::new(
                    ErrorKind::Storage,
                    format!("{}: not a write number", path.display()),
                )
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(storage(&path, &e)),
        }
    }

    fn store_write_number(&self, device: &DeviceId, number: u64) -> Result<()> {
        // Write a new file and rename it over the old one, so a crash leaves one or the other.
        let path = self.file(device);
        let temporary = path.with_extension("new");
        // Both are synced to disk, so a power loss cannot leave an empty record behind a commit.
        let mut file = create_private(&temporary).map_err(|e| storage(&temporary, &e))?;
        std::io::Write::write_all(&mut file, number.to_string().as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|e| storage(&temporary, &e))?;
        drop(file);
        // On Windows the rename can fail while another process has the record open for
        // reading; the write then fails with `storage` and the transaction is rolled back.
        std::fs::rename(&temporary, &path).map_err(|e| storage(&path, &e))?;
        // The rename too, on every system, so the record is on the disk before the commit
        // whatever the database's durability (`spec/storage.md` section 4.5).
        sync_folder(&path)
    }

    fn compare_and_set_write_number(
        &self,
        device: &DeviceId,
        expected: u64,
        number: u64,
    ) -> Result<bool> {
        self.store_if(device, number, |held| held == Some(expected))
    }

    fn create_write_number(&self, device: &DeviceId, number: u64) -> Result<bool> {
        self.store_if(device, number, |held| held.is_none())
    }

    fn remove_write_number(&self, device: &DeviceId) -> Result<()> {
        let path = self.file(device);
        remove(&path)?;
        remove(&path.with_extension("lock"))
    }

    /// SQLite's files on native targets are in the operating system's file system.
    fn remove_file(&self, path: &Path) -> Result<()> {
        remove(path)
    }

    fn file_exists(&self, path: &Path) -> Result<bool> {
        match std::fs::symlink_metadata(path) {
            Ok(_) => Ok(true),
            // A path under a file holds nothing either.
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(false)
            }
            Err(e) => Err(storage(path, &e)),
        }
    }

    fn logger(&self) -> Option<&Logger> {
        self.logger.as_deref()
    }

    fn read_file(&self, path: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(storage(path, &e)),
        };
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(
            &mut std::io::Read::take(file, u64::try_from(limit).unwrap_or(u64::MAX)),
            &mut bytes,
        )
        .map_err(|e| storage(path, &e))?;
        Ok(Some(bytes))
    }

    fn create_file(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        // A name of its own for each write, so two writers never share a temporary file.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut temporary = path.as_os_str().to_owned();
        temporary.push(format!(
            ".new-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let temporary = PathBuf::from(temporary);
        let mut file = create_private(&temporary).map_err(|e| storage(&temporary, &e))?;
        let written = std::io::Write::write_all(&mut file, bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| storage(&temporary, &e));
        drop(file);
        let renamed = written.and_then(|()| self.rename_file(&temporary, path));
        if renamed.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        renamed
    }

    fn write_file_at(&self, path: &Path, offset: u64, bytes: &[u8]) -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|e| storage(path, &e))?;
        std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(offset))
            .and_then(|_| std::io::Write::write_all(&mut file, bytes))
            .and_then(|()| file.sync_all())
            .map_err(|e| storage(path, &e))
    }

    fn rename_file(&self, from: &Path, to: &Path) -> Result<()> {
        std::fs::rename(from, to).map_err(|e| storage(to, &e))?;
        sync_folder(to)
    }

    /// SQLite's own lock on the lock file, an empty file opened as a SQLite database (ADR 0013):
    /// an exclusive transaction (`BEGIN EXCLUSIVE`), never ended, holds SQLite's exclusive lock
    /// until the guard is dropped. The system releases it when the process ends, however it
    /// ends, and it is the same lock on every system, so a program with its own SQLite that
    /// locks the file the same way is excluded too. The transaction writes nothing and has no
    /// journal, so the file stays empty and nothing is made beside it.
    fn lock_file(&self, path: &Path) -> Result<Box<dyn std::any::Any + Send>> {
        use rusqlite::{Connection, ErrorCode};
        let lock = |e: rusqlite::Error| match e.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy) => Error::new(
                ErrorKind::DatabaseLocked,
                format!(
                    "{}: the database is open, or its files are being changed, in another \
                     connection",
                    path.display()
                ),
            ),
            _ => Error::new(
                ErrorKind::Storage,
                format!("{}: cannot take the database's lock: {e}", path.display()),
            ),
        };
        // Only an empty file is taken as the lock file: one with something in it (a WAL
        // database, say) would be changed by the settings below. Nothing CairnDB does writes
        // to it, so anything else was put there.
        match std::fs::symlink_metadata(path) {
            Ok(meta) if !meta.is_file() || meta.len() > 0 => {
                return Err(Error::new(
                    ErrorKind::Storage,
                    format!(
                        "{} is not the empty file the database's lock is taken on: if nothing \
                         else uses it, delete it and open the database again",
                        path.display()
                    ),
                ));
            }
            // Made here, its owner's only, rather than by SQLite with the umask's mode.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match private_file_options()
                    .write(true)
                    .create_new(true)
                    .open(path)
                {
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(storage(path, &e)),
                }
            }
            _ => {}
        }
        // On Unix, `SQLITE_OPEN_NOFOLLOW` refuses a link in place of the lock file, also one
        // put there after the check above (SQLite resolves every link in a path before it opens
        // the file). It refuses a link anywhere else in the path too, so SQLite is given the
        // path with its folders resolved: a folder the app chose may be reached through a link,
        // and macOS's `/var` is one (to `/private/var`, where its temporary folders are). On
        // Windows SQLite does not look for links, and only the check above refuses one.
        let mut conn = Connection::open_with_flags(
            resolved_folders(path).map_err(|e| storage(path, &e))?,
            LOCK_FILE_FLAGS,
        )
        .map_err(lock)?;
        // Two connections taking the lock at once can each hold SQLite's shared lock on the way
        // to the exclusive one, and with no wait both would fail. With a short wait, SQLite
        // fails the one that would deadlock at once, which lets go of its shared lock, and the
        // other waits for it and wins. A lock held elsewhere fails after this wait. (Exclusive
        // locking mode is not used: in it, a connection whose transaction failed keeps its
        // shared lock, and both would fail.)
        conn.busy_handler(Some(wait_for_lock_file)).map_err(lock)?;
        // No journal: nothing is ever written, and an exclusive transaction would otherwise
        // create one beside the lock file.
        conn.query_row("PRAGMA journal_mode = OFF", [], |_| Ok(()))
            .map_err(lock)?;
        conn.execute_batch("BEGIN EXCLUSIVE").map_err(lock)?;
        // Dropping the connection closes it, which releases the lock.
        Ok(Box::new(conn))
    }

    /// On Unix, a new database file is made empty and its owner's only, unless something is at
    /// its path or a log or journal is beside it (another app's, or a cut create).
    fn make_private_file(&self, path: &Path) -> Result<()> {
        if !cfg!(unix) {
            return Ok(());
        }
        for suffix in ["", "-wal", "-journal"] {
            if self.file_exists(&suffixed(path, suffix))? {
                return Ok(());
            }
        }
        match private_file_options()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(storage(path, &e)),
        }
    }

    /// On Unix: the database file, its write-ahead log and shared memory, its key file and its
    /// lock file become their owner's only, where the file system lets their mode change.
    /// SQLite gives the log and shared memory it makes later the database file's permissions.
    fn protect_files(&self, path: &Path) -> Result<()> {
        for suffix in ["", "-wal", "-shm", "-key", "-lock"] {
            keep_private(&suffixed(path, suffix), Entry::File)?;
        }
        Ok(())
    }

    fn sync_file(&self, path: &Path) -> Result<()> {
        // Windows syncs a file only through a handle that may write it.
        std::fs::OpenOptions::new()
            .read(true)
            .write(cfg!(windows))
            .open(path)
            .and_then(|file| file.sync_all())
            .map_err(|e| storage(path, &e))
    }
}

/// Syncs the folder holding `path`, so that a rename into it is on the disk. On Windows the
/// folder is opened as a folder (`FILE_FLAG_BACKUP_SEMANTICS`) and flushed, which writes its
/// entries through.
fn sync_folder(path: &Path) -> Result<()> {
    let folder = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        options.write(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
    }
    options
        .open(folder)
        .and_then(|folder| folder.sync_all())
        .map_err(|e| storage(folder, &e))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anything_at_a_path_exists_and_a_path_under_a_file_holds_nothing() {
        let folder =
            std::env::temp_dir().join(format!("cairndb-system-exists-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        std::fs::write(folder.join("file"), b"x").unwrap();
        let platform = SystemPlatform::new(folder.join("devices")).unwrap();
        assert!(platform.file_exists(&folder.join("file")).unwrap());
        assert!(platform.file_exists(&folder.join("sub")).unwrap());
        assert!(!platform.file_exists(&folder.join("missing")).unwrap());
        assert!(
            !platform
                .file_exists(&folder.join("file").join("under"))
                .unwrap()
        );
        #[cfg(unix)]
        {
            // A link to nothing is something at the path.
            std::os::unix::fs::symlink(folder.join("nowhere"), folder.join("link")).unwrap();
            assert!(platform.file_exists(&folder.join("link")).unwrap());
        }
        std::fs::remove_dir_all(&folder).unwrap();
    }

    /// On Unix, the device folder and the database's files are their owner's only, when they
    /// are made and, if something made them looser, at the next open.
    #[cfg(unix)]
    #[test]
    fn the_device_folder_and_the_database_files_are_the_owners_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let set_mode = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        // Files readable by all, and a folder anyone may list, as a umask of 022 makes them.
        let loosen = |path: &Path| set_mode(path, 0o644);
        let folder =
            std::env::temp_dir().join(format!("cairndb-system-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let devices = folder.join("devices");
        let db_path = folder.join("db.cairn");
        let schema = crate::Schema::parse(
            r#"{"version": 1, "collections": {"notes": {
                "primaryKey": "id", "fields": {"id": {"type": "string"}}}}}"#,
        )
        .unwrap();
        let open = || {
            let platform = SystemPlatform::new(&devices).unwrap();
            let location = crate::Location::File(&db_path);
            crate::Database::open(
                location,
                "test",
                std::slice::from_ref(&schema),
                Box::new(platform),
            )
            .unwrap()
        };
        let app_file = devices.join("app-notes.txt");
        let outside = folder.join("outside.txt");
        // A link in place of the database's key file: not followed.
        let link = PathBuf::from(format!("{}-key", db_path.display()));
        let check = || {
            assert_eq!(mode(&devices), 0o700);
            for entry in std::fs::read_dir(&devices).unwrap() {
                let path = entry.unwrap().path();
                if path != app_file {
                    assert_eq!(mode(&path), 0o600, "{}", path.display());
                }
            }
            for suffix in ["", "-wal", "-lock"] {
                let file = PathBuf::from(format!("{}{suffix}", db_path.display()));
                assert_eq!(mode(&file), 0o600, "{}", file.display());
            }
        };
        std::fs::create_dir_all(&folder).unwrap();
        let db = open();
        check();
        drop(db);
        set_mode(&devices, 0o755);
        for entry in std::fs::read_dir(&devices).unwrap() {
            loosen(&entry.unwrap().path());
        }
        loosen(&db_path);
        // A new record a crash left behind is tightened like the others.
        let leftover = devices.join(format!("{}.new", "a".repeat(32)));
        std::fs::write(&leftover, b"1").unwrap();
        loosen(&leftover);
        // A file of the app's own in the folder is left as it is.
        std::fs::write(&app_file, b"mine").unwrap();
        loosen(&app_file);
        // So is a link in it, and the file it points to.
        std::fs::write(&outside, b"elsewhere").unwrap();
        loosen(&outside);
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let db = open();
        check();
        assert_eq!(mode(&app_file), 0o644);
        assert_eq!(mode(&outside), 0o644);
        std::fs::remove_file(&link).unwrap();
        drop(db);
        let platform = SystemPlatform::new(&devices).unwrap();
        // A new database file is its owner's only before SQLite opens it, whatever the umask.
        let new_db = folder.join("new.cairn");
        platform.make_private_file(&new_db).unwrap();
        assert_eq!(mode(&new_db), 0o600);
        assert_eq!(std::fs::metadata(&new_db).unwrap().len(), 0);
        // Another app's file is refused, and its mode is left as it was.
        let foreign = folder.join("foreign.db");
        std::fs::write(&foreign, b"not a database, not empty either").unwrap();
        loosen(&foreign);
        let refused = crate::Database::open(
            crate::Location::File(&foreign),
            "test",
            std::slice::from_ref(&schema),
            Box::new(SystemPlatform::new(&devices).unwrap()),
        );
        assert!(refused.is_err());
        assert_eq!(mode(&foreign), 0o644);
        let key_file = folder.join("other-key");
        platform.create_file(&key_file, b"k").unwrap();
        assert_eq!(mode(&key_file), 0o600);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    /// The lock file's open refuses a link in its place even when the link is put there after
    /// the check for one: SQLite itself refuses it. A link in the folders above it is resolved
    /// first, so it is followed.
    #[cfg(unix)]
    #[test]
    fn the_lock_files_open_refuses_a_link_in_its_place_and_follows_one_above_it() {
        use rusqlite::Connection;
        let folder =
            std::env::temp_dir().join(format!("cairndb-system-lock-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(folder.join("real")).unwrap();
        std::os::unix::fs::symlink(folder.join("real"), folder.join("through")).unwrap();
        let flags = LOCK_FILE_FLAGS;
        // Through the linked folder: opened, in the real one.
        let lock = folder.join("through").join("a.db-lock");
        let resolved = resolved_folders(&lock).unwrap();
        assert_eq!(
            resolved,
            std::fs::canonicalize(folder.join("real"))
                .unwrap()
                .join("a.db-lock")
        );
        drop(Connection::open_with_flags(&resolved, flags).unwrap());
        assert!(folder.join("real").join("a.db-lock").exists());
        // A link where the lock file is, as if put there after the check: refused, and the
        // file it points to is left as it is.
        let target = folder.join("target");
        std::fs::write(&target, b"").unwrap();
        let lock = folder.join("through").join("b.db-lock");
        std::os::unix::fs::symlink(&target, folder.join("real").join("b.db-lock")).unwrap();
        let refused = Connection::open_with_flags(resolved_folders(&lock).unwrap(), flags)
            .map(drop)
            .unwrap_err();
        assert_eq!(
            refused.sqlite_error().map(|e| e.extended_code),
            Some(rusqlite::ffi::SQLITE_CANTOPEN_SYMLINK),
            "{refused}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"");
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_write_waits_for_the_record_lock_no_longer_than_the_lock_wait() {
        let folder =
            std::env::temp_dir().join(format!("cairndb-system-lock-wait-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let device = [7; 16];
        let platform = SystemPlatform::new(&folder)
            .unwrap()
            .with_lock_wait(Duration::from_millis(50));
        platform.store_write_number(&device, 1).unwrap();
        // Another process holding the lock, as a copy of the database open elsewhere would.
        let held = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(platform.file(&device).with_extension("lock"))
            .unwrap();
        held.lock().unwrap();
        let started = Instant::now();
        let error = platform
            .compare_and_set_write_number(&device, 1, 2)
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::DatabaseLocked, "{error}");
        assert!(started.elapsed() >= Duration::from_millis(50));
        assert_eq!(platform.load_write_number(&device).unwrap(), Some(1));
        // Once the lock is free, the write goes through.
        drop(held);
        assert!(
            platform
                .compare_and_set_write_number(&device, 1, 2)
                .unwrap()
        );
        assert_eq!(platform.load_write_number(&device).unwrap(), Some(2));
        // A wait too long to count is no limit, not a panic.
        let forever = platform.with_lock_wait(Duration::MAX);
        assert!(forever.compare_and_set_write_number(&device, 2, 3).unwrap());
        std::fs::remove_dir_all(&folder).unwrap();
    }

    /// A record is started only where there is none, and under the record's lock, as a
    /// compare-and-set is.
    #[test]
    fn a_record_is_started_only_where_there_is_none() {
        let folder =
            std::env::temp_dir().join(format!("cairndb-system-create-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let device = [8; 16];
        let platform = SystemPlatform::new(&folder)
            .unwrap()
            .with_lock_wait(Duration::from_millis(50));
        assert!(platform.create_write_number(&device, 0).unwrap());
        assert_eq!(platform.load_write_number(&device).unwrap(), Some(0));
        assert!(
            platform
                .compare_and_set_write_number(&device, 0, 7)
                .unwrap()
        );
        assert!(!platform.create_write_number(&device, 0).unwrap());
        assert_eq!(platform.load_write_number(&device).unwrap(), Some(7));
        let other = [9; 16];
        let held = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(platform.file(&other).with_extension("lock"))
            .unwrap();
        held.lock().unwrap();
        let error = platform.create_write_number(&other, 0).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::DatabaseLocked, "{error}");
        assert_eq!(platform.load_write_number(&other).unwrap(), None);
        drop(held);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn write_numbers_survive_in_their_folder() {
        let folder =
            std::env::temp_dir().join(format!("cairndb-system-platform-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let platform = SystemPlatform::new(&folder).unwrap();
        let device = [7u8; 16];
        assert_eq!(platform.load_write_number(&device).unwrap(), None);
        platform.store_write_number(&device, 42).unwrap();
        assert_eq!(
            SystemPlatform::new(&folder)
                .unwrap()
                .load_write_number(&device)
                .unwrap(),
            Some(42)
        );
        let mut a = [0u8; 16];
        let mut b = [0u8; 16];
        platform.fill_random(&mut a).unwrap();
        platform.fill_random(&mut b).unwrap();
        assert_ne!(a, b);
        assert!(platform.now() > 1_700_000_000_000);
        assert!(
            platform
                .compare_and_set_write_number(&device, 42, 43)
                .unwrap()
        );
        assert!(
            !platform
                .compare_and_set_write_number(&device, 42, 44)
                .unwrap()
        );
        assert_eq!(platform.load_write_number(&device).unwrap(), Some(43));
        assert!(
            !platform
                .compare_and_set_write_number(&[8u8; 16], 0, 1)
                .unwrap()
        );
        platform.remove_write_number(&device).unwrap();
        assert_eq!(platform.load_write_number(&device).unwrap(), None);
        let file = folder.join("a-database-file");
        std::fs::write(&file, b"data").unwrap();
        platform.remove_file(&file).unwrap();
        assert!(!file.exists());
        platform.remove_file(&file).unwrap();
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn files_are_created_whole_written_in_place_read_and_renamed() {
        let folder =
            std::env::temp_dir().join(format!("cairndb-system-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let platform = SystemPlatform::new(&folder).unwrap();
        let file = folder.join("data-key");
        assert_eq!(platform.read_file(&file, 10).unwrap(), None);
        platform.create_file(&file, b"abcdef").unwrap();
        platform.create_file(&file, b"ghijkl").unwrap();
        assert!(!folder.join("data-key.new").exists());
        platform.write_file_at(&file, 2, b"XY").unwrap();
        assert_eq!(platform.read_file(&file, 100).unwrap().unwrap(), b"ghXYkl");
        assert_eq!(platform.read_file(&file, 3).unwrap().unwrap(), b"ghX");
        platform.sync_file(&file).unwrap();
        let moved = folder.join("moved");
        platform.rename_file(&file, &moved).unwrap();
        assert_eq!(platform.read_file(&file, 1).unwrap(), None);
        assert_eq!(platform.read_file(&moved, 1).unwrap().unwrap(), b"g");
        assert!(platform.write_file_at(&file, 0, b"x").is_err());
        let _ = std::fs::remove_dir_all(&folder);
    }
}
