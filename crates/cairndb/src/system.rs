//! The platform for native programs: the system clock, the operating system's secure random
//! source, and write-number records as small files in a folder the app chooses.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use cairndb_core::{DeviceId, Error, ErrorKind, Logger, Platform, Result};

/// The platform for native programs.
///
/// Write-number records (`spec/storage.md` section 4.5) are kept as one small file per device
/// id in `folder`. Choose a folder that is **not** copied, synced or backed up together with the
/// database files, such as a per-machine application data folder: if it travelled with them, a
/// copied database could not notice it was copied. Each record has a lock file beside it, so
/// that copies of one database open in several processes update it one at a time.
#[derive(Clone, Debug)]
pub struct SystemPlatform {
    folder: PathBuf,
    logger: Option<Arc<Logger>>,
}

impl SystemPlatform {
    /// A platform keeping its write-number records in `folder`, which is created if missing.
    ///
    /// # Errors
    ///
    /// `storage` if the folder cannot be created.
    pub fn new(folder: impl Into<PathBuf>) -> Result<Self> {
        let folder = folder.into();
        std::fs::create_dir_all(&folder).map_err(|e| storage(&folder, &e))?;
        Ok(Self {
            folder,
            logger: None,
        })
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

/// Removes a file; one that does not exist is not an error.
fn remove(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(storage(path, &e)),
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
        let mut file = std::fs::File::create(&temporary).map_err(|e| storage(&temporary, &e))?;
        std::io::Write::write_all(&mut file, number.to_string().as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|e| storage(&temporary, &e))?;
        drop(file);
        // On Windows the rename can fail while another process has the record open for
        // reading; the write then fails with `storage` and the transaction is rolled back.
        std::fs::rename(&temporary, &path).map_err(|e| storage(&path, &e))?;
        #[cfg(unix)]
        std::fs::File::open(&self.folder)
            .and_then(|folder| folder.sync_all())
            .map_err(|e| storage(&self.folder, &e))?;
        Ok(())
    }

    fn compare_and_set_write_number(
        &self,
        device: &DeviceId,
        expected: u64,
        number: u64,
    ) -> Result<bool> {
        // An exclusive lock on a file beside the record, held until `lock` is dropped, makes
        // the read and the write one step for every process on this machine.
        let path = self.file(device).with_extension("lock");
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| storage(&path, &e))?;
        lock.lock().map_err(|e| storage(&path, &e))?;
        if self.load_write_number(device)? != Some(expected) {
            return Ok(false);
        }
        self.store_write_number(device, number)?;
        drop(lock);
        Ok(true)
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
}
