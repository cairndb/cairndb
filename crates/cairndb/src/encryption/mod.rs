//! Encryption at rest (`spec/encryption.md` section 5), the `encryption` feature: a database
//! file and its WAL sealed page by page with a file key, and a key file beside the database file
//! that holds the file key, sealed once for each way to unlock it.
//!
//! An app opens an encrypted database by giving [`Encryption`] to the open options:
//!
//! ```no_run
//! use std::path::Path;
//! use cairndb::encryption::{Encryption, Unlock};
//! use cairndb::{Database, Location, OpenOptions, Schema, SystemPlatform};
//!
//! # let schemas: Vec<Schema> = Vec::new();
//! let platform = SystemPlatform::new("/var/lib/my-app/cairndb-device")?;
//! let encryption = Encryption::new(Unlock::passphrase("correct horse battery staple"));
//! let options = OpenOptions::default().with_file_layer(Box::new(encryption));
//! let db = Database::open_with(
//!     Location::File(Path::new("notes.db")),
//!     "notes",
//!     &schemas,
//!     Box::new(platform),
//!     options,
//! )?;
//! # Ok::<(), cairndb::Error>(())
//! ```
//!
//! The first open creates the key file (`notes.db-key`) with one key slot for each way given;
//! later opens unlock it with the first way that opens it. The key file belongs with the database
//! file: a copy of one without the other cannot be opened. [`encrypt_database_file`],
//! [`decrypt_database_file`] and [`change_file_key`] change a closed database's files by copying
//! them (section 5.8).
//!
//! - [`key_file`]: the key file through the platform.
//! - [`vfs`]: the encrypting layer, a SQLite file system.
//! - [`copy`]: turning encryption on or off, and changing the file key.

mod copy;
mod key_file;
mod vfs;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cairndb_core::{Error, ErrorKind, FileLayer, LayerSettings, Platform, Result};
use cairndb_crypto::PageKey;
pub use cairndb_crypto::{Key, PassphraseCost};
use zeroize::Zeroizing;

/// The swap step of a copy, for tests of a swap a stop interrupted; not part of the API.
#[doc(hidden)]
pub use cairndb_core::FileChange;
pub use copy::{change_file_key, decrypt_database_file, encrypt_database_file};

/// A key store: where the platform keeps secret keys for an app, such as the Keychain or a
/// secret protected by the operating system (`spec/encryption.md` section 2.3, the `platform`
/// way). [`Unlock::key_store`] keeps a database's wrapping key in one, under an identifier the
/// key file records.
pub trait KeyStore: Send + Sync {
    /// The key kept under `identifier`, or `None` if the store has none.
    ///
    /// # Errors
    ///
    /// `keyUnavailable` when the person cancelled; `storage` when the store fails.
    fn get(&self, identifier: &[u8]) -> Result<Option<Key>>;

    /// Keeps `key` under `identifier`, for a new database.
    ///
    /// # Errors
    ///
    /// `storage` when the store fails.
    fn put(&self, identifier: &[u8], key: &Key) -> Result<()>;
}

/// One way to unlock an encrypted database's file key (the `unlock` option of
/// `spec/encryption.md` section 11). Each way except [`Unlock::file_key`] is a key slot of the
/// key file, made when the database is created.
pub struct Unlock(Way);

/// The ways of [`Unlock`].
pub(crate) enum Way {
    /// The file key itself, with no slot.
    FileKey(Key),
    /// A wrapping key the app gives: a key slot (kind 1) with this identifier.
    AppKey { identifier: Vec<u8>, key: Key },
    /// A passphrase: a passphrase slot (kind 2), wiped from memory when dropped.
    Passphrase(Zeroizing<String>),
    /// A wrapping key kept in a key store under this identifier: a key slot (kind 1).
    KeyStore {
        identifier: Vec<u8>,
        store: Arc<dyn KeyStore>,
    },
}

impl Unlock {
    /// A passphrase the person types, stretched with Argon2id at the passphrase cost
    /// ([`Encryption::with_passphrase_cost`]). It is normalised to Unicode NFC first.
    #[must_use]
    pub fn passphrase(passphrase: impl Into<String>) -> Self {
        Self(Way::Passphrase(Zeroizing::new(passphrase.into())))
    }

    /// A 32-byte wrapping key the app gives (`appKey`), for example one from its own server
    /// after a login. `identifier` (at most 1,024 bytes, possibly empty) is stored in the key
    /// slot in the clear, so the app can tell its keys apart; opening tries the slots with it.
    #[must_use]
    pub fn app_key(identifier: impl Into<Vec<u8>>, key: Key) -> Self {
        Self(Way::AppKey {
            identifier: identifier.into(),
            key,
        })
    }

    /// A wrapping key kept in `store` under `identifier` (the `platform` way): made and kept
    /// there when the database is created, read from there when it is opened.
    #[must_use]
    pub fn key_store(identifier: impl Into<Vec<u8>>, store: Arc<dyn KeyStore>) -> Self {
        Self(Way::KeyStore {
            identifier: identifier.into(),
            store,
        })
    }

    /// The file key itself, which the app keeps; no key slot holds it. A new database takes it
    /// as its file key.
    #[must_use]
    pub fn file_key(key: Key) -> Self {
        Self(Way::FileKey(key))
    }
}

impl std::fmt::Debug for Unlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.0 {
            Way::FileKey(_) => "Unlock::FileKey(..)",
            Way::AppKey { .. } => "Unlock::AppKey(..)",
            Way::Passphrase(_) => "Unlock::Passphrase(..)",
            Way::KeyStore { .. } => "Unlock::KeyStore(..)",
        })
    }
}

/// Encryption at rest for one database: the ways to unlock it and the cost of new passphrase
/// slots. Given to [`OpenOptions::with_file_layer`](cairndb_core::OpenOptions::with_file_layer),
/// it is the layer the database's files go through while it is open.
pub struct Encryption {
    ways: Vec<Way>,
    passphrase_cost: PassphraseCost,
    open: Option<OpenFile>,
    log: Vec<(&'static str, String)>,
}

/// What an [`Encryption`] holds while its database is open.
struct OpenFile {
    key_path: PathBuf,
    /// The file key, until the key file is checked for repair once the database is locked.
    file_key: Option<Key>,
    registration: vfs::Registration,
}

impl Encryption {
    /// Encryption unlocked by `unlock`.
    #[must_use]
    pub fn new(unlock: Unlock) -> Self {
        Self {
            ways: vec![unlock.0],
            passphrase_cost: PassphraseCost::MINIMUM,
            open: None,
            log: Vec::new(),
        }
    }

    /// Adds another way to unlock the database: each is a key slot of a new database's key file,
    /// and opening tries them in the order given.
    #[must_use]
    pub fn or(mut self, unlock: Unlock) -> Self {
        self.ways.push(unlock.0);
        self
    }

    /// Sets the Argon2id cost of new passphrase slots (`passphraseCost`): memory from 64 MiB to
    /// 1 GiB (`memory_kib` 65,536 to 1,048,576), passes from 3 to 64, lanes from 1 to 16. The
    /// default is the least: 64 MiB, 3 passes, 1 lane. A cost outside the limits fails the open
    /// with `invalidValue`. Each slot keeps its own cost, so opening uses the slot's.
    #[must_use]
    pub fn with_passphrase_cost(mut self, cost: PassphraseCost) -> Self {
        self.passphrase_cost = cost;
        self
    }

    /// Reads the key file of the database file at `path` and unlocks it, creating both when
    /// there is no database yet (sections 5.2 and 5.7).
    fn unlock_or_create(
        &self,
        path: &Path,
        platform: &dyn Platform,
        key_path: &Path,
    ) -> Result<cairndb_crypto::UnlockedKeyFile> {
        let no_database = platform
            .read_file(path, 1)?
            .is_none_or(|bytes| bytes.is_empty());
        let create = || {
            key_file::create(
                platform,
                key_path,
                &self.ways,
                self.passphrase_cost,
                key_file::NEW_PAGE_SIZE,
            )
        };
        let unlocked = match key_file::read(platform, key_path) {
            Ok(Some(read)) => key_file::unlock(&read, &self.ways),
            Ok(None) => Err(Error::new(
                ErrorKind::InvalidValue,
                "the database file has no key file beside it, and was left as it is: it is \
                 not encrypted, or it is an encrypted database whose key file is lost, which \
                 cannot be opened",
            )),
            Err(e) => Err(e),
        };
        match unlocked {
            // With no database, there is nothing the key file could open: a creation did not
            // finish, or this is the first open. A new key file replaces any there.
            Err(_) if no_database => create(),
            result => result,
        }
    }
}

impl std::fmt::Debug for Encryption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Encryption")
            .field("ways", &self.ways.len())
            .field("passphrase_cost", &self.passphrase_cost)
            .field("open", &self.open.is_some())
            .finish_non_exhaustive()
    }
}

impl FileLayer for Encryption {
    fn prepare(&mut self, path: &Path, platform: &dyn Platform) -> Result<LayerSettings> {
        if self.open.is_some() {
            return Err(Error::new(
                ErrorKind::InvalidValue,
                "these encryption options already opened a database; give new ones",
            ));
        }
        self.passphrase_cost
            .check()
            .map_err(|e| Error::new(ErrorKind::InvalidValue, format!("passphraseCost: {e}")))?;
        let key_path = key_file::key_path(path);
        let unlocked = self.unlock_or_create(path, platform, &key_path)?;
        let page_key = PageKey::new(unlocked.file_key(), unlocked.file_id());
        if key_file::creation_did_not_finish(platform, path, &unlocked, &page_key)? {
            platform.remove_file(&key_file::wal_path(path))?;
            platform.remove_file(path)?;
            self.log.push((
                "creationDiscarded",
                "a database file whose creation did not finish was deleted and is made again"
                    .to_owned(),
            ));
        }
        let registration = vfs::register(path, page_key, unlocked.page_size(), false)?;
        self.open = Some(OpenFile {
            key_path,
            file_key: Some(unlocked.file_key().clone()),
            registration,
        });
        Ok(LayerSettings::new(
            vfs::NAME,
            unlocked.page_size(),
            key_file::reserved_bytes(),
        ))
    }

    fn opened(&mut self, platform: &dyn Platform) -> Result<()> {
        let Some(open) = &mut self.open else {
            return Ok(());
        };
        if let Some(file_key) = open.file_key.take()
            && key_file::repair(platform, &open.key_path, &file_key)?
        {
            self.log.push((
                "keyFileRepaired",
                "a copy of the key file was damaged or older than the other, and was written \
                 again"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    fn files(&self) -> Vec<PathBuf> {
        // The key file. The lock file stays: another connection may hold or be about to lock
        // it, and a new file at its name would let two lockers each hold a lock.
        self.open.iter().map(|open| open.key_path.clone()).collect()
    }

    fn take_log(&mut self) -> Vec<(&'static str, String)> {
        let mut entries = std::mem::take(&mut self.log);
        if let Some(open) = &self.open {
            entries.extend(open.registration.take_log());
        }
        entries
    }
}

#[cfg(test)]
mod tests {
    use cairndb_core::{Database, Location, OpenOptions, Schema};
    use cairndb_crypto::PageKey;
    use rusqlite::{Connection, OpenFlags};

    use super::{Encryption, Key, Unlock, copy, key_file, vfs};
    use crate::SystemPlatform;

    /// With powersafe overwrite off and `synchronous = FULL`, SQLite pads each commit of the WAL
    /// to a sector boundary, and writes the frame that crosses the sync point in two parts with a
    /// sync between them: the layer holds the first part until the frame is whole.
    #[test]
    fn a_frame_written_in_parts_across_a_sync_is_sealed_whole() {
        let dir = std::env::temp_dir().join(format!("cairndb-psow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.db");
        let schema = Schema::from_json(&serde_json::json!({"version": 1, "collections": {
            "notes": {"primaryKey": "id", "fields": {"id": {"type": "string"}}}
        }}))
        .unwrap();
        let encryption = || Encryption::new(Unlock::app_key("k", Key::from_bytes([3; 32])));
        let platform = || Box::new(SystemPlatform::new(dir.join("device")).unwrap());
        let open = || {
            Database::open_with(
                Location::File(&path),
                "notes",
                std::slice::from_ref(&schema),
                platform(),
                OpenOptions::default().with_file_layer(Box::new(encryption())),
            )
            .unwrap()
        };
        open().close().unwrap();

        let read = key_file::read(&*platform(), &key_file::key_path(&path))
            .unwrap()
            .unwrap();
        let unlocked = key_file::unlock(&read, &encryption().ways).unwrap();
        let page_key = PageKey::new(unlocked.file_key(), unlocked.file_id());
        let registration = vfs::register(&path, page_key, unlocked.page_size(), false).unwrap();
        let uri = format!(
            "{}?vfs={}&psow=0",
            copy::file_uri(&path).unwrap(),
            vfs::NAME
        );
        let conn = Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_URI,
        )
        .unwrap();
        conn.execute_batch(
            "PRAGMA locking_mode = EXCLUSIVE; PRAGMA temp_store = MEMORY; PRAGMA mmap_size = 0;
             PRAGMA synchronous = FULL; PRAGMA wal_autocheckpoint = 5; CREATE TABLE t (x TEXT)",
        )
        .unwrap();
        // Checkpoints start the WAL again over its old frames: new frames are written over
        // frames of the earlier run, which do not open with the new salts.
        for i in 0..200 {
            conn.execute("INSERT INTO t VALUES (?1)", [format!("row {i}")])
                .unwrap();
        }
        let count: i64 = conn
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 200);
        drop(conn);
        drop(registration);

        let db = open();
        db.check_derived_tables().unwrap();
        db.close().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
