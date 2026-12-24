//! A database's device keys in the platform's key store (`spec/storage.md` section 15.1): the
//! three seeds of each key set, each under an identifier made of the keys' fingerprint and the
//! seed's name (a device makes new keys for each database, so a fingerprint names one). The
//! database file keeps only the fingerprints (`cairn_meta` `syncKeys` and `syncPreviousKeys`),
//! so a copy of the file holds no key.

use cairndb_core::{Database, Error, ErrorKind, Result, SyncChange, SyncMeta, SyncRecord};
use cairndb_crypto::{OsRandom, PrivateKeys, Seeds};
use cairndb_sync::device_list::Fingerprint;

use crate::encryption::KeyStore;

const PARTS: [&str; 3] = ["ed25519", "mldsa65", "xwing"];

/// The most keys `syncPendingKeys` names at once.
const MAX_PENDING: usize = 64;

/// New device keys for `db`, from the operating system's random source, their seeds kept in
/// `store` before they are returned. Their fingerprint is first added to the pending
/// keys kept in the file (`syncPendingKeys`, one fingerprint after another: a new device may
/// pair with several codes at once), so that seeds left in `store` when the step that takes
/// them fails part way, or the process dies, are found and forgotten ([`forget_pending`]).
/// The step that takes them clears the row in the same SQLite transaction.
pub(super) fn make_pending(db: &mut Database, store: &dyn KeyStore) -> Result<PrivateKeys> {
    let seeds = generate()?;
    let fingerprint = PrivateKeys::from_seeds(&seeds).public_keys().fingerprint();
    let mut pending = db
        .read_sync()?
        .meta(SyncMeta::PendingKeys)
        .map(<[u8]>::to_vec)
        .unwrap_or_default();
    // At most this many at once: each is a pairing under way, or a change of keys.
    if pending.len() / 32 >= MAX_PENDING {
        return Err(Error::new(
            ErrorKind::InvalidValue,
            "too many device keys are being made at once",
        ));
    }
    if !pending.as_chunks::<32>().0.contains(&fingerprint) {
        pending.extend_from_slice(&fingerprint);
    }
    db.write_sync(&[SyncChange::Meta(SyncMeta::PendingKeys, Some(&pending))])?;
    put(store, &seeds)
}

/// Forgets the pending keys `db` names, except its keys and old keys, and clears the row.
pub(super) fn forget_pending(db: &mut Database, store: &dyn KeyStore) -> Result<()> {
    let record = db.read_sync()?;
    let Some(pending) = record.meta(SyncMeta::PendingKeys) else {
        return Ok(());
    };
    if pending.is_empty() || pending.len() % 32 != 0 {
        return Err(Error::new(
            ErrorKind::Storage,
            "a row of the sync state has the wrong length",
        ));
    }
    let (fingerprints, _) = pending.as_chunks::<32>();
    for fingerprint in fingerprints {
        let named = |name| record.meta(name) == Some(fingerprint.as_slice());
        if !named(SyncMeta::Keys) && !named(SyncMeta::PreviousKeys) {
            forget(store, fingerprint)?;
        }
    }
    db.write_sync(&[SyncChange::Meta(SyncMeta::PendingKeys, None)])
}

fn generate() -> Result<Seeds> {
    Seeds::generate(&OsRandom).map_err(|_| {
        Error::new(
            ErrorKind::Storage,
            "the operating system gave no random bytes",
        )
    })
}

/// Keeps `seeds` in `store`, and returns their keys.
fn put(store: &dyn KeyStore, seeds: &Seeds) -> Result<PrivateKeys> {
    let keys = PrivateKeys::from_seeds(seeds);
    let fingerprint = keys.public_keys().fingerprint();
    for (part, seed) in PARTS
        .iter()
        .zip([&seeds.ed25519, &seeds.mldsa65, &seeds.xwing])
    {
        store.put(&identifier(&fingerprint, part), seed)?;
    }
    Ok(keys)
}

/// The keys of `fingerprint`, read from `store`.
pub(super) fn load(store: &dyn KeyStore, fingerprint: &Fingerprint) -> Result<PrivateKeys> {
    let get = |part: &str| {
        store.get(&identifier(fingerprint, part))?.ok_or_else(|| {
            Error::new(
                ErrorKind::KeyUnavailable,
                "the key store has no device keys for this synced database",
            )
        })
    };
    let seeds = Seeds {
        ed25519: get(PARTS[0])?,
        mldsa65: get(PARTS[1])?,
        xwing: get(PARTS[2])?,
    };
    let keys = PrivateKeys::from_seeds(&seeds);
    if keys.public_keys().fingerprint() != *fingerprint {
        return Err(Error::new(
            ErrorKind::Storage,
            "the key store's device keys are not the ones the database names",
        ));
    }
    Ok(keys)
}

/// Forgets the keys of `fingerprint` in `store`.
pub(super) fn forget(store: &dyn KeyStore, fingerprint: &Fingerprint) -> Result<()> {
    for part in PARTS {
        store.remove(&identifier(fingerprint, part))?;
    }
    Ok(())
}

/// `cairndb-sync-device/{fingerprint}/{part}`, the fingerprint in lower-case hexadecimal.
fn identifier(fingerprint: &Fingerprint, part: &str) -> Vec<u8> {
    format!("cairndb-sync-device/{}/{part}", hex(fingerprint)).into_bytes()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Reads from `key_store` the keys the database `db` had before its own, which sync keeps for a
/// copy of the file but never reads. A key store that seals a key again when it reads it (the
/// JavaScript one, once the app gives `deviceKeysKey`) then has none left as it was. One that is
/// gone, or that the store cannot read or keep, stops nothing: sync does not need it.
///
/// # Errors
///
/// `storage` when the database fails or its sync state does not read.
#[doc(hidden)]
pub fn read_earlier_keys(db: &Database, key_store: &dyn KeyStore) -> Result<()> {
    let record = db.read_sync()?;
    for fingerprint in earlier_keys(&record)? {
        for part in PARTS {
            let _ = key_store.get(&identifier(&fingerprint, part));
        }
    }
    Ok(())
}

/// The fingerprints of the earlier keys that the kept sync state names.
fn earlier_keys(record: &SyncRecord) -> Result<Vec<Fingerprint>> {
    let state = super::record::state(record)?;
    Ok(state.earlier_keys.iter().map(|(f, _)| *f).collect())
}

/// Forgets every device key the database `db` names in `key_store`: its keys, keys being made,
/// and its old and earlier keys, but not old or earlier keys the device list kept in the file
/// shows current (`spec/storage.md` section 15.1). For an app that deletes the database, before
/// it does: nothing can use them after.
///
/// A copy of the database on this machine that shares `key_store` may use some of the same
/// keys: earlier keys of this file that the list shows current are kept for it, but keys this
/// file uses now are forgotten all the same. Do not call it for a copy that still holds the
/// keys of another copy in use, such as one copied before either made keys of its own.
///
/// # Errors
///
/// `storage` when the database or the key store fails.
pub fn forget_device_keys(db: &Database, key_store: &dyn KeyStore) -> Result<()> {
    for fingerprint in &named(&db.read_sync()?)? {
        forget(key_store, fingerprint)?;
    }
    Ok(())
}

/// The device keys `record` names that no other copy on this machine is known to use: its keys,
/// keys being made, and its old and earlier keys that the device list does not show current.
fn named(record: &SyncRecord) -> Result<Vec<Fingerprint>> {
    let current = super::record::current_keys(record)?;
    let earlier = replaced(record)?;
    let mut named = in_use(record);
    named.extend(earlier.iter().filter(|f| !current.contains(*f)));
    Ok(named)
}

/// Every device key `record` names, those that another copy on this machine may use too.
pub(super) fn all_named(record: &SyncRecord) -> Result<Vec<Fingerprint>> {
    let mut named = in_use(record);
    named.extend(replaced(record)?);
    Ok(named)
}

/// The keys `record` names as its own now, and those being made.
fn in_use(record: &SyncRecord) -> Vec<Fingerprint> {
    let mut named: Vec<Fingerprint> = Vec::new();
    for name in [SyncMeta::Keys, SyncMeta::PendingKeys] {
        if let Some(bytes) = record.meta(name) {
            named.extend(bytes.as_chunks::<32>().0.iter().copied());
        }
    }
    named
}

/// The keys this device had before those it has now.
pub(super) fn replaced(record: &SyncRecord) -> Result<Vec<Fingerprint>> {
    let mut earlier: Vec<Fingerprint> = Vec::new();
    if let Some(bytes) = record.meta(SyncMeta::PreviousKeys) {
        earlier.extend(bytes.as_chunks::<32>().0.iter().copied());
    }
    earlier.extend(earlier_keys(record)?);
    Ok(earlier)
}
