//! Unlocking a key file ahead of the open, for a binding whose ways need a wait (a challenge
//! answered after a prompt, a key store that answers later) or whose database is held by another
//! thread (a browser tab that does not hold the database checks its ways against the key file
//! that the holding tab sends it). The binding reads the key file once ([`key_file_for_open`]),
//! tries the app's ways on its bytes one at a time, in the app's order, asking for each only
//! when it is reached ([`key_file_challenges`], [`unlock_key_file`]), and opens with the
//! [`UnlockedFile`] the first one gives.

use std::path::Path;

use cairndb_core::{Error, ErrorKind, FileChange, LogLevel, Platform, Result};
use cairndb_crypto::{KEY_FILE_LENGTH, Key, KeyFile, SlotKind};

use super::key_file::LeftKeyFile;
use super::{Encryption, Unlock, key_file};

/// A key file unlocked ahead of the open ([`unlock_key_file`]): the file key, held in memory that
/// is wiped when this is dropped, and never handed out as bytes.
pub struct UnlockedFile {
    file_key: Key,
}

impl UnlockedFile {
    /// The way to open the database with this file key: [`Unlock::file_key`], which the open
    /// checks against the key file again. Open with
    /// [`Encryption::only_existing_key_file`], so that a key file gone meanwhile is not replaced
    /// by one with no slot for the app's ways.
    #[must_use]
    pub fn unlock(&self) -> Unlock {
        Unlock::file_key(self.file_key.clone())
    }
}

impl std::fmt::Debug for UnlockedFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UnlockedFile(..)")
    }
}

/// What is at a database's location before the open: whether a database is there, and the key
/// file's bytes if one is ([`key_file_for_open`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyFileAtOpen {
    /// Whether a database is there: a main file that is not empty.
    pub database: bool,
    /// The key file's bytes, as they are, if there is one the open would try the ways on.
    pub key_file: Option<Vec<u8>>,
}

/// What is at the location of the database file `path`, read as the open will read it: a change
/// of the files that a stop interrupted is finished first, under the database's lock
/// (`spec/encryption.md` section 5.8). With no database, a key file there is one a creation left
/// (section 5.7): the open tries the app's ways on it first, and makes a new one only if they do
/// not open it. One whose database was made, and is gone, is not given: the open keeps it aside.
///
/// # Errors
///
/// `invalidValue`, changing nothing, for an empty main file beside a WAL that holds writes (no
/// CairnDB database, as the open refuses it); `databaseLocked` when the database's files are
/// being opened or changed; `storage` when the files cannot be read or an interrupted change
/// cannot be finished.
pub fn key_file_for_open(path: &Path, platform: &dyn Platform) -> Result<KeyFileAtOpen> {
    let _lock = platform.lock_file(&FileChange::lock_file(path))?;
    FileChange::finish_interrupted(path, platform)?;
    let database = !key_file::no_database(platform, path)?;
    let mut key_file = platform.read_file(&key_file::key_path(path), KEY_FILE_LENGTH)?;
    if !database
        && let Some(bytes) = &key_file
        && KeyFile::read(bytes).is_ok_and(|read| !read.is_as_created())
    {
        key_file = None;
    }
    Ok(KeyFileAtOpen { database, key_file })
}

/// The challenges of the challenge slots with `identifier` in the key file `key_file`, newest
/// copy's first and each once, for a challenge way to answer (section 5.2).
///
/// # Errors
///
/// As reading a key file: `storage` when no copy is readable, `formatTooNew` or
/// `unsupportedSuite` for a key file this version cannot read.
pub fn key_file_challenges(key_file: &[u8], identifier: &[u8]) -> Result<Vec<[u8; 32]>> {
    let read = KeyFile::read(key_file).map_err(key_file::key_file_error)?;
    let mut challenges = Vec::new();
    for slot in read.slots() {
        if slot.kind() == SlotKind::Challenge && slot.identifier() == Some(identifier) {
            for challenge in read.challenges(slot.id()) {
                if !challenges.contains(&challenge) {
                    challenges.push(challenge);
                }
            }
        }
    }
    Ok(challenges)
}

/// Makes the key file of a database not made yet at `path`, with `encryption`'s ways (as the
/// first open would, section 5.7), and gives the file key to open with. A binding whose other
/// threads check their ways against the key file (browser tabs) makes it before the database, so
/// that it is there to check from the start. A key file already there is kept if its
/// database was never made and one of the ways opens it, as the open does with one a creation
/// left. Otherwise it is replaced: it is first kept aside under a new name, and `keyFileReplaced` is
/// logged through `platform`'s logger, about the database `name`. A key file that cannot be
/// read, or is damaged, is left as it is and fails with its error. `page_size` is the database's, as the open will be given it;
/// a key file kept keeps its own, which the open then uses, as it does for any key file there.
///
/// # Errors
///
/// `invalidValue` for a `name` that is not a database name, when a database is already there, or an empty main file beside a WAL that
/// holds writes (no CairnDB database), or for a `passphraseCost` or `page_size`
/// outside its limits; `databaseLocked` when the files are being opened or changed; `storage`,
/// `formatTooNew` or `unsupportedSuite` when the key file there cannot be read; `storage` when
/// the key file cannot be kept aside or written.
pub fn create_key_file(
    path: &Path,
    name: &str,
    platform: &dyn Platform,
    encryption: &Encryption,
    page_size: u32,
) -> Result<UnlockedFile> {
    cairndb_core::Database::check_name(name)?;
    encryption
        .passphrase_cost
        .check()
        .map_err(|e| Error::new(ErrorKind::InvalidValue, format!("passphraseCost: {e}")))?;
    let _lock = platform.lock_file(&FileChange::lock_file(path))?;
    if !key_file::no_database(platform, path)? {
        return Err(Error::new(
            ErrorKind::InvalidValue,
            "a database is already there: its key file is not made again",
        ));
    }
    let key_path = key_file::key_path(path);
    if let Some(read) = key_file::read(platform, &key_path)? {
        match key_file::unlock_or_keep_aside(platform, &key_path, &read, &encryption.ways)? {
            LeftKeyFile::Unlocked(kept) => {
                return Ok(UnlockedFile {
                    file_key: kept.file_key().clone(),
                });
            }
            LeftKeyFile::KeptAside(message) => {
                if let Some(logger) = platform.logger() {
                    logger.send(LogLevel::Warn, name, "keyFileReplaced", |_| message);
                }
            }
        }
    }
    let unlocked = key_file::create(
        platform,
        &key_path,
        &encryption.ways,
        encryption.passphrase_cost,
        encryption.new_file.as_ref(),
        page_size,
        key_file::Database::ToBeMade,
    )?;
    Ok(UnlockedFile {
        file_key: unlocked.file_key().clone(),
    })
}

/// Whether the key file `key_file` has a key slot with `identifier`: a key store way is asked
/// for its key only then, as the open does (section 5.2).
///
/// # Errors
///
/// `storage`, `formatTooNew` or `unsupportedSuite` when the key file cannot be read.
pub fn key_file_has_key_slot(key_file: &[u8], identifier: &[u8]) -> Result<bool> {
    let read = KeyFile::read(key_file).map_err(key_file::key_file_error)?;
    Ok(read
        .slots()
        .iter()
        .any(|slot| slot.kind() == SlotKind::Key && slot.identifier() == Some(identifier)))
}

/// Unlocks the key file `key_file` with the first of `encryption`'s ways that opens it, as the
/// open does (section 5.2), without opening the database.
///
/// # Errors
///
/// As the open: `wrongKey` when no way opens it, `keyUnavailable` when a key store has no key,
/// `storage` when a way is right but the key file is damaged or no copy is readable,
/// `formatTooNew` or `unsupportedSuite` for a key file this version cannot read. An empty
/// `key_file` (a database with none) is `invalidValue`, as opening such a database is.
pub fn unlock_key_file(key_file: &[u8], encryption: &Encryption) -> Result<UnlockedFile> {
    if key_file.is_empty() {
        return Err(key_file::no_key_file());
    }
    let read = KeyFile::read(key_file).map_err(key_file::key_file_error)?;
    let unlocked = key_file::unlock(&read, &encryption.ways)?;
    Ok(UnlockedFile {
        file_key: unlocked.file_key().clone(),
    })
}
