//! An encrypted database's key file through the platform (`spec/encryption.md` sections 5.1,
//! 5.2 and 5.7): reading it, creating it with a slot for each way to unlock it, unlocking it,
//! repairing a copy, and telling a creation that did not finish.
//!
//! The bytes of the key file are the cryptography crate's; this module moves them through the
//! [`Platform`] and maps its errors to the core's. Its random bytes are the operating system's,
//! never the platform's ([`random`](super::random)).

use std::path::Path;

use cairndb_core::{Error, ErrorKind, FileChange, Platform, Result};
use cairndb_crypto::{
    self as crypto, KEY_FILE_LENGTH, Key, KeyFile, NewKeyFile, NewSlot, PAGE_RESERVED_BYTES,
    PageKey, PassphraseCost, SlotKind, SlotRandomness, UnlockedKeyFile, WAL_FRAME_HEADER_LENGTH,
};

use super::random::{self, OsRandom};
use super::{NewFile, Way};

/// The smallest page size of a new encrypted database: SQLite needs 480 bytes of each page
/// besides the 40 reserved for sealing, and page sizes are powers of two.
pub(super) const MIN_PAGE_SIZE: u32 = 1024;

/// The key file at `key_path`, read but not unlocked, or `None` if there is none.
pub(super) fn read(platform: &dyn Platform, key_path: &Path) -> Result<Option<KeyFile>> {
    match platform.read_file(key_path, KEY_FILE_LENGTH)? {
        Some(bytes) => KeyFile::read(&bytes).map(Some).map_err(key_file_error),
        None => Ok(None),
    }
}

/// The database a key file is created for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Database {
    /// One made after its key file (section 5.7).
    ToBeMade,
    /// A copy of a database, which its key file is put beside once it is whole (section 5.8).
    Copied,
}

/// Creates the key file at `key_path` for a `database` of `page_size`, with one slot for each
/// way to unlock it, and returns it unlocked. The file key is the one an app gives with no slot,
/// or random; the file id is random, or `new_file`'s when a challenge was answered for it. The
/// key file is written whole before it gets its name (section 5.1), before the database file is.
pub(super) fn create(
    platform: &dyn Platform,
    key_path: &Path,
    ways: &[Way],
    cost: PassphraseCost,
    new_file: Option<&NewFile>,
    page_size: u32,
    database: Database,
) -> Result<UnlockedKeyFile> {
    // Every new encrypted file comes here, the copy that turns encryption on included.
    if page_size < MIN_PAGE_SIZE {
        return Err(Error::new(
            ErrorKind::InvalidValue,
            format!(
                "an encrypted database needs pages of at least {MIN_PAGE_SIZE} bytes; this one's \
                 are {page_size}"
            ),
        ));
    }
    let file_key = match ways.iter().find_map(|way| match way {
        Way::FileKey(key) => Some(key.clone()),
        _ => None,
    }) {
        Some(key) => key,
        None => random::new_key()?,
    };
    let challenge_ways = ways
        .iter()
        .filter(|way| matches!(way, Way::Challenge { .. }))
        .count();
    // The file id fixed before the open is used only for the challenge it was made for: any
    // other key file gets a random one (section 5.1).
    let mut file_id = [0u8; 16];
    match new_file {
        Some(new_file) if challenge_ways > 0 => file_id = new_file.file_id(),
        _ => random::fill(&mut file_id)?,
    }
    if challenge_ways > 1 {
        return Err(Error::new(
            ErrorKind::InvalidValue,
            "a new database takes one challenge way: give the others once it is made",
        ));
    }
    let mut new = NewKeyFile::new(file_key.clone(), file_id, page_size).map_err(key_file_error)?;
    if database == Database::Copied {
        new = new.for_a_made_database();
    }
    for way in ways {
        if let Way::Challenge {
            identifier,
            answers,
        } = way
        {
            let new_file = new_file.ok_or_else(unanswered)?;
            let answer = answers
                .iter()
                .find(|a| a.challenge == new_file.challenge())
                .ok_or_else(unanswered)?;
            new.add_slot(
                NewSlot::Challenge {
                    identifier,
                    answer: &answer.answer,
                },
                SlotRandomness::with_slot_id(new_file.slot_id(), &OsRandom)?,
            )
            .map_err(key_file_error)?;
            continue;
        }
        let slot_random = SlotRandomness::generate(&OsRandom)?;
        let added = match way {
            Way::FileKey(_) | Way::Challenge { .. } => continue,
            Way::AppKey { identifier, key } => new.add_slot(
                NewSlot::Key {
                    identifier,
                    wrapping_key: key,
                },
                slot_random,
            ),
            Way::Passphrase(passphrase) => {
                new.add_slot(NewSlot::Passphrase { passphrase, cost }, slot_random)
            }
            Way::KeyStore { identifier, store } => {
                let key = if let Some(key) = store.get(identifier)? {
                    key
                } else {
                    let key = random::new_key()?;
                    store.put(identifier, &key)?;
                    key
                };
                new.add_slot(
                    NewSlot::Key {
                        identifier,
                        wrapping_key: &key,
                    },
                    slot_random,
                )
            }
        };
        added.map_err(key_file_error)?;
    }
    let bytes = new.to_bytes();
    platform.create_file(key_path, &bytes[..])?;
    KeyFile::read(&bytes[..])
        .and_then(|key_file| key_file.unlock(crypto::Unlock::FileKey(&file_key)))
        .map_err(key_file_error)
}

/// Unlocks `key_file` with the first of `ways` that opens it (section 5.2). A key the app
/// gives tries the key slots with its identifier; a passphrase, every passphrase slot.
///
/// # Errors
///
/// `storage` when a way was right but the key file is damaged; else `keyUnavailable` when a
/// key store has no key; else `wrongKey`.
pub(super) fn unlock(key_file: &KeyFile, ways: &[Way]) -> Result<UnlockedKeyFile> {
    let mut damage = None;
    let mut unavailable = None;
    let slots = |kind: SlotKind, identifier: Option<&[u8]>| {
        key_file
            .slots()
            .into_iter()
            .filter(move |slot| {
                slot.kind() == kind && identifier.is_none_or(|i| slot.identifier() == Some(i))
            })
            .map(crypto::Slot::id)
            .collect::<Vec<_>>()
    };
    for way in ways {
        let mut tries: Vec<crypto::Unlock<'_>> = Vec::new();
        let store_key;
        match way {
            Way::FileKey(key) => tries.push(crypto::Unlock::FileKey(key)),
            Way::AppKey { identifier, key } => {
                for slot_id in slots(SlotKind::Key, Some(identifier)) {
                    tries.push(crypto::Unlock::Key {
                        slot_id,
                        wrapping_key: key,
                    });
                }
            }
            Way::Passphrase(passphrase) => {
                for slot_id in slots(SlotKind::Passphrase, None) {
                    tries.push(crypto::Unlock::Passphrase {
                        slot_id,
                        passphrase,
                    });
                }
            }
            Way::Challenge {
                identifier,
                answers,
            } => {
                for slot_id in slots(SlotKind::Challenge, Some(identifier)) {
                    for answer in answers {
                        tries.push(crypto::Unlock::Challenge {
                            slot_id,
                            challenge: answer.challenge,
                            answer: &answer.answer,
                        });
                    }
                }
            }
            Way::KeyStore { identifier, store } => {
                let ids = slots(SlotKind::Key, Some(identifier));
                if ids.is_empty() {
                    continue;
                }
                store_key = store.get(identifier)?;
                let Some(key) = &store_key else {
                    unavailable = Some(Error::new(
                        ErrorKind::KeyUnavailable,
                        "the key store has no key for this database",
                    ));
                    continue;
                };
                for slot_id in ids {
                    tries.push(crypto::Unlock::Key {
                        slot_id,
                        wrapping_key: key,
                    });
                }
            }
        }
        for attempt in tries {
            match key_file.unlock(attempt) {
                Ok(unlocked) => return Ok(unlocked),
                Err(crypto::Error::WrongKey | crypto::Error::NoSuchSlot) => {}
                Err(e) => {
                    damage.get_or_insert(key_file_error(e));
                }
            }
        }
    }
    Err(damage.or(unavailable).unwrap_or_else(|| {
        Error::new(
            ErrorKind::WrongKey,
            "none of the keys or secrets given opens the database's key file",
        )
    }))
}

/// What [`repair`] found and did.
pub(super) enum Repair {
    /// Both copies are whole and equal.
    NotNeeded,
    /// The other copy was written again.
    Done,
    /// The other copy could not be written; the whole one is as it was.
    NotWritten(Error),
}

/// Reads the key file again and, if a copy is damaged or older than the other, rewrites it
/// from the newest whole copy, writing the copy not read first (sections 5.1 and 5.2). Called
/// only while the database's exclusive lock is held, so that two changes never start from one
/// read.
pub(super) fn repair(platform: &dyn Platform, key_path: &Path, file_key: &Key) -> Result<Repair> {
    let unlocked = read(platform, key_path)?
        .ok_or_else(|| Error::new(ErrorKind::Storage, "the key file is gone"))?
        .unlock(crypto::Unlock::FileKey(file_key))
        .map_err(key_file_error)?;
    if !unlocked.needs_repair() {
        return Ok(Repair::NotNeeded);
    }
    let change = unlocked.repair().map_err(key_file_error)?;
    for position in change.order() {
        if let Err(e) = platform.write_file_at(key_path, position.offset(), change.copy()) {
            return Ok(Repair::NotWritten(e));
        }
    }
    Ok(Repair::Done)
}

/// Raises a key file still at sequence number 1, now that its database is made, so that it is
/// never taken for one a creation left (section 5.7). Written as any change of the key file is,
/// so a stop leaves a whole copy, and the next open's [`repair`] finishes it. Called as `repair`
/// is, after it.
pub(super) fn raise(platform: &dyn Platform, key_path: &Path, file_key: &Key) -> Result<()> {
    let Some(read) = read(platform, key_path)? else {
        return Ok(());
    };
    if !read.is_as_created() {
        return Ok(());
    }
    let change = read
        .unlock(crypto::Unlock::FileKey(file_key))
        .and_then(UnlockedKeyFile::repair)
        .map_err(key_file_error)?;
    for position in change.order() {
        platform.write_file_at(key_path, position.offset(), change.copy())?;
    }
    Ok(())
}

/// Whether the database file at `path` is a creation that did not finish (section 5.7): at most
/// one page long, its page 1 does not open, its WAL holds no frame, and the key file's newest
/// whole copy has sequence number 1. A creation stops there only before the core wrote anything:
/// the core's first write goes to the WAL.
pub(super) fn creation_did_not_finish(
    platform: &dyn Platform,
    path: &Path,
    unlocked: &UnlockedKeyFile,
    page_key: &PageKey,
) -> Result<bool> {
    let page_size = usize::try_from(unlocked.page_size()).expect("a page size fits");
    if unlocked.sequence() != 1 {
        return Ok(false);
    }
    let Some(mut page) = platform.read_file(path, page_size + 1)? else {
        return Ok(false);
    };
    if page.is_empty() || page.len() > page_size {
        return Ok(false);
    }
    if page.len() == page_size && page_key.open_page(1, &mut page).is_ok() {
        return Ok(false);
    }
    // The stricter reading of "no WAL frame opens": no whole frame at all.
    let one_frame = 32 + WAL_FRAME_HEADER_LENGTH + page_size;
    let wal = platform.read_file(&wal_path(path), one_frame)?;
    Ok(wal.is_none_or(|wal| wal.len() < one_frame))
}

/// Whether there is no database at `path` yet: no main file, or an empty one with no WAL that
/// holds anything. The open then makes one (section 5.7).
///
/// # Errors
///
/// `invalidValue`, changing nothing, for an empty main file beside a WAL that is not empty: that
/// is no CairnDB database (`spec/data-model.md` section 2), and making one there would take the
/// WAL into it. `storage` when a file cannot be read.
pub(super) fn no_database(platform: &dyn Platform, path: &Path) -> Result<bool> {
    if platform
        .read_file(path, 1)?
        .is_some_and(|bytes| !bytes.is_empty())
    {
        return Ok(false);
    }
    if platform
        .read_file(&wal_path(path), 1)?
        .is_some_and(|bytes| !bytes.is_empty())
    {
        return Err(Error::new(
            ErrorKind::InvalidValue,
            "the file is not a CairnDB database: it is empty, beside a write-ahead log that \
             holds writes; it was left as it is",
        ));
    }
    Ok(true)
}

/// How many key files kept aside one key file's name can have: past it, a key file that does
/// not unlock is not replaced.
const MOST_KEPT_ASIDE: u32 = 1000;

/// Renames the key file at `key_path`, which may be that of a database moved elsewhere, to
/// `<key file>.replaced-<n>`, with the lowest `n` from 1 that names no file, and returns that
/// name (section 5.7). A database file moved away from it still opens with it, once it is
/// renamed back beside that file.
///
/// # Errors
///
/// `storage` when a file cannot be checked or renamed, or every name up to
/// `.replaced-1000` is taken.
pub(super) fn keep_aside(platform: &dyn Platform, key_path: &Path) -> Result<std::path::PathBuf> {
    for n in 1..=MOST_KEPT_ASIDE {
        let mut name = key_path.as_os_str().to_owned();
        name.push(format!(".replaced-{n}"));
        let aside = std::path::PathBuf::from(name);
        if !platform.file_exists(&aside)? {
            platform.rename_file(key_path, &aside)?;
            return Ok(aside);
        }
    }
    Err(Error::new(
        ErrorKind::Storage,
        "a key file that may be another database's was not replaced: too many key files are \
         already kept aside beside it",
    ))
}

/// What became of a key file with no database beside it ([`unlock_or_keep_aside`]).
pub(super) enum LeftKeyFile {
    /// A creation left it, and one of the ways unlocks it: the new database uses it.
    Unlocked(UnlockedKeyFile),
    /// It was kept aside, so a new one is to be made: the message to log as `keyFileReplaced`.
    KeptAside(String),
}

/// Unlocks `read`, the key file at `key_path` with no database beside it, for the new database if
/// a creation that did not finish left it (section 5.7). It is kept aside under a new name
/// ([`keep_aside`]) if its own database was made, whatever unlocks it, for that one may have been
/// moved elsewhere; or if none of the ways unlocks it (`wrongKey` or `keyUnavailable`). The caller
/// takes the message before it makes the new key file: `create_key_file` logs it at once, so the
/// rename is logged even when that fails; the open logs it once the database is open.
///
/// # Errors
///
/// As [`keep_aside`], and as [`unlock`] for a key file that is damaged, which is left as it is.
pub(super) fn unlock_or_keep_aside(
    platform: &dyn Platform,
    key_path: &Path,
    read: &KeyFile,
    ways: &[Way],
) -> Result<LeftKeyFile> {
    let why = if read.is_as_created() {
        match unlock(read, ways) {
            Ok(unlocked) => return Ok(LeftKeyFile::Unlocked(unlocked)),
            Err(e) if matches!(e.kind(), ErrorKind::WrongKey | ErrorKind::KeyUnavailable) => {
                format!("did not unlock ({})", e.kind().name())
            }
            Err(e) => return Err(e),
        }
    } else {
        "is that of a database that was moved elsewhere or lost".to_owned()
    };
    let aside = file_name(&keep_aside(platform, key_path)?);
    Ok(LeftKeyFile::KeptAside(format!(
        "a key file with no database beside it {why}: it was kept aside as {aside}, and a new \
         one made"
    )))
}

/// Keeps aside, under a new name, whatever is at the name `key_path` of a plain database's key
/// file ([`keep_aside`]) before encryption is turned on for it (section 5.8), and gives the
/// message to log as `keyFileReplaced`; `None` when nothing is there. A plain database has no key
/// file, so the one there may be that of a database moved elsewhere.
///
/// # Errors
///
/// As [`keep_aside`].
pub(super) fn keep_another_databases(
    platform: &dyn Platform,
    key_path: &Path,
) -> Result<Option<String>> {
    if !platform.file_exists(key_path)? {
        return Ok(None);
    }
    let aside = file_name(&keep_aside(platform, key_path)?);
    Ok(Some(format!(
        "a key file was beside a plain database, so it was not that database's: it was kept \
         aside as {aside} before encryption was turned on"
    )))
}

/// The file name of `path`, for a message.
fn file_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}

/// The WAL file beside the database file at `path`.
pub(super) fn wal_path(path: &Path) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push("-wal");
    name.into()
}

/// The key file beside the database file at `path`.
pub(super) fn key_path(path: &Path) -> std::path::PathBuf {
    FileChange::key_file(path)
}

/// The reserved bytes per page of an encrypted database, for SQLite.
pub(super) fn reserved_bytes() -> u8 {
    u8::try_from(PAGE_RESERVED_BYTES).expect("40 fits")
}

/// The error of an existing database file with no key file beside it (section 5.7).
pub(super) fn no_key_file() -> Error {
    Error::new(
        ErrorKind::InvalidValue,
        "the database file has no key file beside it, and was left as it is: it is not \
         encrypted, or it is an encrypted database whose key file is lost, which cannot be \
         opened",
    )
}

/// The error of a new challenge slot whose challenge was not answered.
fn unanswered() -> Error {
    Error::new(
        ErrorKind::InvalidValue,
        "a new database's challenge slot needs its challenge answered first: answer the \
         challenge that `challenges` gives, and give its new file",
    )
}

/// The core's error for a key file error of the cryptography crate, by its name.
pub(super) fn key_file_error(error: crypto::Error) -> Error {
    let kind = match error.name() {
        "wrongKey" => ErrorKind::WrongKey,
        "formatTooNew" => ErrorKind::FormatTooNew,
        "unsupportedSuite" => ErrorKind::UnsupportedSuite,
        "invalidValue" => ErrorKind::InvalidValue,
        _ => ErrorKind::Storage,
    };
    Error::new(kind, format!("the database's key file: {error}"))
}
