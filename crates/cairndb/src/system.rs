//! The platform for native programs: the system clock, the operating system's secure random
//! source, and write-number records as small files in a folder the app chooses.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use cairndb_core::{DeviceId, Error, ErrorKind, Platform, Result};

/// The platform for native programs.
///
/// Write-number records (`spec/storage.md` section 4.5) are kept as one small file per device
/// id in `folder`. Choose a folder that is **not** copied, synced or backed up together with the
/// database files, such as a per-machine application data folder: if it travelled with them, a
/// copied database could not notice it was copied.
#[derive(Clone, Debug)]
pub struct SystemPlatform {
    folder: PathBuf,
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
        Ok(Self { folder })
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
    Error::new(ErrorKind::Storage, format!("{}: {error}", path.display()))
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
        std::fs::rename(&temporary, &path).map_err(|e| storage(&path, &e))?;
        #[cfg(unix)]
        std::fs::File::open(&self.folder)
            .and_then(|folder| folder.sync_all())
            .map_err(|e| storage(&self.folder, &e))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let _ = std::fs::remove_dir_all(&folder);
    }
}
