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
//! A challenge slot (a passkey, or a key the platform keeps and never hands out) is answered
//! before the open, since the answer may take a prompt or a wait: [`challenges`] lists the
//! challenges to answer, and [`Unlock::challenge`] gives the answers. That asks every challenge
//! before any way is tried; to prompt only when the ways before a challenge do not open the
//! database (section 5.2), unlock the key file ahead of the open instead, one way at a time:
//! [`key_file_for_open`] reads it, [`key_file_challenges`] gives one challenge way's challenges,
//! [`unlock_key_file`] tries a way, and the database opens with the [`UnlockedFile`] it gives.
//! The bindings do this.
//!
//! - [`key_file`]: the key file through the platform.
//! - [`vfs`]: the encrypting layer, a SQLite file system.
//! - [`copy`]: turning encryption on or off, and changing the file key.
//! - [`ahead`]: unlocking a key file ahead of the open.
//! - [`random`]: the operating system's random source, from which every key, salt, nonce and id
//!   of encryption at rest is drawn; never the app's platform.

mod ahead;

// The core recognises a key file by its form, to delete an encrypted database without its key.
const _: () = {
    assert!(cairndb_crypto::KEY_FILE_LENGTH == cairndb_core::FileChange::KEY_FILE_LENGTH);
    let (crypto, core) = (
        cairndb_crypto::KEY_FILE_MAGIC,
        cairndb_core::FileChange::KEY_FILE_MAGIC,
    );
    let mut i = 0;
    while i < crypto.len() {
        assert!(crypto[i] == core[i]);
        i += 1;
    }
};
mod copy;
mod key_file;
mod random;
mod vfs;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cairndb_core::{Error, ErrorKind, FileLayer, LayerSettings, Platform, Result};
use cairndb_crypto::PageKey;
pub use cairndb_crypto::{Key, PassphraseCost};
use key_file::{LeftKeyFile, Repair};
use zeroize::Zeroizing;

pub use ahead::{
    KeyFileAtOpen, UnlockedFile, key_file_challenges, key_file_for_open, unlock_key_file,
};
/// For the bindings: a key file made before the database (browser tabs), and a key store asked
/// only for a key the key file has a place for (the JavaScript key store). Not part of the API.
#[doc(hidden)]
pub use ahead::{create_key_file, key_file_has_key_slot};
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

    /// Forgets the key kept under `identifier`, if any: sync forgets a database's old device
    /// keys once new ones replace them (`spec/sync.md` section 7.9).
    ///
    /// # Errors
    ///
    /// `storage` when the store fails.
    fn remove(&self, identifier: &[u8]) -> Result<()>;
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
    /// A key the platform keeps, which answered these challenges: a challenge slot (kind 3)
    /// with this identifier.
    Challenge {
        identifier: Vec<u8>,
        answers: Vec<Answer>,
    },
}

/// A key's answer to one challenge of a challenge slot (`spec/encryption.md` section 5.1, kind
/// 3): 32 bytes, such as a passkey's PRF output with the challenge as its salt.
pub struct Answer {
    challenge: [u8; 32],
    answer: Key,
}

impl Answer {
    /// The answer `answer` to `challenge`, one that [`challenges`] listed.
    #[must_use]
    pub fn new(challenge: [u8; 32], answer: Key) -> Self {
        Self { challenge, answer }
    }
}

/// The file id and challenge slot id a new database will have, fixed before it is made so
/// that its challenge can be answered first ([`Challenges::new_file`]). Neither is secret: both
/// are written in the clear in the key file. Use each one for one database only: the file id
/// is what keeps two databases' pages apart (section 5.1). It is used only with a challenge
/// way; a key file without one gets a random file id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NewFile {
    file_id: [u8; 16],
    slot_id: [u8; 8],
}

impl NewFile {
    /// A new file with this file id and challenge slot id, as [`NewFile::file_id`] and
    /// [`NewFile::slot_id`] gave them.
    #[must_use]
    pub fn from_parts(file_id: [u8; 16], slot_id: [u8; 8]) -> Self {
        Self { file_id, slot_id }
    }

    /// Draws a new file's file id and challenge slot id from the operating system's random
    /// source, never an app's platform.
    ///
    /// # Errors
    ///
    /// `storage` when the operating system has no random bytes to give.
    pub fn generate() -> Result<Self> {
        let mut new = Self {
            file_id: [0; 16],
            slot_id: [0; 8],
        };
        random::fill(&mut new.file_id)?;
        random::fill(&mut new.slot_id)?;
        Ok(new)
    }

    /// The new key file's file id.
    #[must_use]
    pub fn file_id(&self) -> [u8; 16] {
        self.file_id
    }

    /// The new challenge slot's id.
    #[must_use]
    pub fn slot_id(&self) -> [u8; 8] {
        self.slot_id
    }

    /// The challenge of the new challenge slot.
    #[must_use]
    pub fn challenge(&self) -> [u8; 32] {
        cairndb_crypto::slot_challenge(&self.file_id, &self.slot_id)
    }
}

/// The challenges a challenge way must answer before a database opens ([`challenges`]).
#[derive(Debug)]
pub struct Challenges {
    /// The challenges, the newest copy's first; each is answered with [`Answer`].
    pub challenges: Vec<[u8; 32]>,
    /// For a database not made yet: the file id and slot id the challenge was computed from,
    /// for [`Encryption::with_new_file`].
    pub new_file: Option<NewFile>,
}

/// The challenges to answer before opening the database file at `path` with a challenge way
/// whose identifier is `identifier` (`spec/encryption.md` section 5.2). For a database that
/// exists, those of its key file's challenge slots with that identifier (none if it has no key
/// file: opening then says why). For one not made yet, the challenge of a new slot, with the
/// [`NewFile`] to give [`Encryption::with_new_file`]. A change of the files that a stop
/// interrupted is finished first, as opening does (section 5.8), so that the challenges are
/// those of the key file the open will read.
///
/// # Errors
///
/// `databaseLocked` when the database is open; `storage` when the files cannot be read or the
/// key file is not readable, or an interrupted change cannot be finished; `formatTooNew` or
/// `unsupportedSuite` for a key file this version cannot read.
pub fn challenges(path: &Path, platform: &dyn Platform, identifier: &[u8]) -> Result<Challenges> {
    {
        let _lock = platform.lock_file(&cairndb_core::FileChange::lock_file(path))?;
        cairndb_core::FileChange::finish_interrupted(path, platform)?;
    }
    if key_file::no_database(platform, path)? {
        let new_file = NewFile::generate()?;
        return Ok(Challenges {
            challenges: vec![new_file.challenge()],
            new_file: Some(new_file),
        });
    }
    let challenges =
        match platform.read_file(&key_file::key_path(path), cairndb_crypto::KEY_FILE_LENGTH)? {
            Some(bytes) => key_file_challenges(&bytes, identifier)?,
            None => Vec::new(),
        };
    Ok(Challenges {
        challenges,
        new_file: None,
    })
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

    /// A key the platform keeps and never hands out (the web's non-extractable key, a passkey's
    /// PRF): a challenge slot (kind 3) with `identifier` (at most 1,024 bytes, possibly empty,
    /// such as a passkey's credential id). `answers` are the key's answers to the challenges
    /// [`challenges`] listed; a new database also needs [`Encryption::with_new_file`].
    #[must_use]
    pub fn challenge(identifier: impl Into<Vec<u8>>, answers: Vec<Answer>) -> Self {
        Self(Way::Challenge {
            identifier: identifier.into(),
            answers,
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
            Way::Challenge { .. } => "Unlock::Challenge(..)",
        })
    }
}

/// Encryption at rest for one database: the ways to unlock it and the cost of new passphrase
/// slots. Given to [`OpenOptions::with_file_layer`](cairndb_core::OpenOptions::with_file_layer),
/// it is the layer the database's files go through while it is open.
pub struct Encryption {
    ways: Vec<Way>,
    passphrase_cost: PassphraseCost,
    new_file: Option<NewFile>,
    open: Option<OpenFile>,
    log: Vec<(&'static str, String)>,
    /// Whether the open may make a key file where none opens (section 5.7).
    may_create: bool,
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
            new_file: None,
            open: None,
            log: Vec::new(),
            may_create: true,
        }
    }

    /// Opens only with the key file that is there: no new key file is made, even where there is
    /// no database. For a file key unlocked ahead of the open ([`UnlockedFile`]), whose key file
    /// must still be the one it came from: a new one would have no slot for the app's ways, and
    /// nothing would open the database once the file key is forgotten.
    #[must_use]
    pub fn only_existing_key_file(mut self) -> Self {
        self.may_create = false;
        self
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

    /// The file id and challenge slot id of a database this makes, from [`challenges`] (or
    /// [`NewFile::generate`] for the target of a copy), so that the challenge answered is the
    /// new slot's. Needed only with a challenge way, when the database is made.
    #[must_use]
    pub fn with_new_file(mut self, new_file: NewFile) -> Self {
        self.new_file = Some(new_file);
        self
    }

    /// Reads the key file of the database file at `path` and unlocks it, creating both when
    /// there is no database yet (sections 5.2 and 5.7), a new one for pages of `page_size`.
    /// A key file that is there, with no database beside it, is used if its database was never
    /// made and one of the ways unlocks it. Otherwise it is kept aside under a new name, a new
    /// one is made, and this is logged (`keyFileReplaced`): a database moved away from it still
    /// opens with it.
    /// A key file that cannot be read, or is damaged, fails the open instead.
    fn unlock_or_create(
        &mut self,
        path: &Path,
        platform: &dyn Platform,
        key_path: &Path,
        page_size: u32,
    ) -> Result<cairndb_crypto::UnlockedKeyFile> {
        let no_database = key_file::no_database(platform, path)?;
        let create = || {
            key_file::create(
                platform,
                key_path,
                &self.ways,
                self.passphrase_cost,
                self.new_file.as_ref(),
                page_size,
                key_file::Database::ToBeMade,
            )
        };
        if no_database && !self.may_create {
            // Unlocked ahead of the open (`only_existing_key_file`): the key file must still
            // be the one that was unlocked.
            return key_file::read(platform, key_path)
                .ok()
                .flatten()
                .filter(cairndb_crypto::KeyFile::is_as_created)
                .and_then(|read| key_file::unlock(&read, &self.ways).ok())
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::Storage,
                        "the key file is gone or changed since it was unlocked ahead of the \
                         open; open the database again",
                    )
                });
        }
        let Some(read) = key_file::read(platform, key_path)? else {
            // With no database, there is nothing a key file could open: this is the first open,
            // or a creation that did not finish before its key file was written.
            return if no_database {
                create()
            } else {
                Err(key_file::no_key_file())
            };
        };
        if !no_database {
            return key_file::unlock(&read, &self.ways);
        }
        match key_file::unlock_or_keep_aside(platform, key_path, &read, &self.ways)? {
            LeftKeyFile::Unlocked(unlocked) => Ok(unlocked),
            LeftKeyFile::KeptAside(message) => {
                self.log.push(("keyFileReplaced", message));
                create()
            }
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
    fn prepare(
        &mut self,
        path: &Path,
        platform: &dyn Platform,
        page_size: u32,
    ) -> Result<LayerSettings> {
        if self.open.is_some() {
            return Err(Error::new(
                ErrorKind::InvalidValue,
                "these encryption options already opened a database; give new ones",
            ));
        }
        self.passphrase_cost
            .check()
            .map_err(|e| Error::new(ErrorKind::InvalidValue, format!("passphraseCost: {e}")))?;
        // SQLite needs at least 480 bytes of each page besides the ones reserved for sealing.
        if page_size < key_file::MIN_PAGE_SIZE {
            return Err(Error::new(
                ErrorKind::InvalidValue,
                format!(
                    "`page_size` (`pageSize` in JavaScript) of an encrypted database must be at \
                     least {}; got {page_size}",
                    key_file::MIN_PAGE_SIZE
                ),
            ));
        }
        let key_path = key_file::key_path(path);
        let unlocked = self.unlock_or_create(path, platform, &key_path, page_size)?;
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
        let Some(file_key) = open.file_key.take() else {
            return Ok(());
        };
        let repaired = key_file::repair(platform, &open.key_path, &file_key)?;
        // The database opens without it (a full disk, a key file that cannot be written): the
        // next open tries again.
        let _ = key_file::raise(platform, &open.key_path, &file_key);
        match repaired {
            Repair::NotNeeded => {}
            Repair::Done => self.log.push((
                "keyFileRepaired",
                "a copy of the key file was damaged or older than the other, and was written \
                 again"
                    .to_owned(),
            )),
            Repair::NotWritten(e) => self.log.push((
                "keyFileNotRepaired",
                format!(
                    "a copy of the key file is damaged or older than the other and could not be \
                     written ({e}); the other copy opened the database, and the next open tries again"
                ),
            )),
        }
        Ok(())
    }

    fn files(&self) -> Vec<PathBuf> {
        // The key file. The lock file stays: another connection may hold or be about to lock
        // it, and a new file at its name would let two lockers each hold a lock.
        self.open.iter().map(|open| open.key_path.clone()).collect()
    }

    fn encrypts(&self) -> bool {
        true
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
