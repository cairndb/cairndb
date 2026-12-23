//! Where the device keys' seeds are kept: the write-number record, never the database file,
//! each value plain or sealed under a wrapping key.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use cairndb::encryption::{Key, KeyStore};
use cairndb::{Error, ErrorKind};
use cairndb_crypto::{OsRandom, open_key, seal};
use wasm_bindgen::prelude::*;

use super::{no_random, optional_bytes};
use crate::convert::get;
use crate::database::{DatabasePlatform, WasmDatabase};
use crate::errors::invalid;
use crate::platform::WebPlatform;

/// The key store for `db`'s device keys: its write-number record, or memory for a test
/// database; sealed with `config.keyWrap` when the driver gives one, and otherwise with `given`.
/// `former` is the key that may have sealed them before the app gave its own.
pub(super) fn key_store(
    db: &WasmDatabase,
    config: &JsValue,
    given: Option<Key>,
    former: Option<Key>,
) -> Result<Arc<dyn KeyStore>, Error> {
    let wrap = match optional_bytes(&get(config, "keyWrap"), "keyWrap")? {
        None => given,
        Some(bytes) => {
            let bytes = zeroize::Zeroizing::new(bytes);
            let array: &[u8; 32] = bytes
                .as_slice()
                .try_into()
                .map_err(|_| invalid("`keyWrap` must be 32 bytes"))?;
            Some(Key::copy_from(array))
        }
    };
    let backing = match &db.platform {
        DatabasePlatform::Web(platform) => Backing::Record(Arc::clone(platform)),
        DatabasePlatform::Test(_) => Backing::Memory(Mutex::new(HashMap::new())),
    };
    Ok(Arc::new(RecordKeyStore {
        backing,
        wrap,
        former,
    }))
}

/// The device keys' store: the seeds, under the identifiers the host names, in the database's
/// write-number record (`platform::WebPlatform::key`), or in memory for a test database.
pub(super) struct RecordKeyStore {
    backing: Backing,
    /// Seals each seed, with its identifier as associated data, when given.
    wrap: Option<Key>,
    /// Tried once on a seed `wrap` does not open, which is then sealed again under `wrap`.
    former: Option<Key>,
}

/// The first byte of a value in the key store: the seed as it is.
const PLAIN: u8 = 0;
/// The first byte of a value in the key store: the seed sealed under the wrapping key with
/// suite 1's committed seal (`spec/encryption.md` section 4.2), its identifier the associated
/// data.
const SEALED_SUITE_1: u8 = 1;

fn damaged() -> Error {
    Error::new(
        ErrorKind::Storage,
        "a device key in the write-number record is damaged or of a newer version",
    )
}

enum Backing {
    Record(Arc<WebPlatform>),
    Memory(Mutex<HashMap<Vec<u8>, Vec<u8>>>),
}

impl RecordKeyStore {
    fn read(&self, identifier: &[u8]) -> cairndb::Result<Option<Vec<u8>>> {
        match &self.backing {
            Backing::Record(platform) => platform.key(identifier),
            Backing::Memory(map) => Ok(map
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(identifier)
                .cloned()),
        }
    }

    fn write(&self, identifier: &[u8], value: Option<&[u8]>) -> cairndb::Result<()> {
        match &self.backing {
            Backing::Record(platform) => platform.set_key(identifier, value),
            Backing::Memory(map) => {
                let mut map = map.lock().unwrap_or_else(PoisonError::into_inner);
                match value {
                    Some(value) => map.insert(identifier.to_vec(), value.to_vec()),
                    None => map.remove(identifier),
                };
                Ok(())
            }
        }
    }
}

impl KeyStore for RecordKeyStore {
    fn get(&self, identifier: &[u8]) -> cairndb::Result<Option<Key>> {
        let Some(value) = self.read(identifier)? else {
            return Ok(None);
        };
        let value = zeroize::Zeroizing::new(value);
        match (value.split_first(), &self.wrap) {
            (Some((&PLAIN, seed)), wrap) => {
                let array: &[u8; 32] = seed.try_into().map_err(|_| damaged())?;
                let key = Key::copy_from(array);
                // Kept unsealed before the app gave a key: sealed from now on.
                if wrap.is_some() {
                    self.put(identifier, &key)?;
                }
                Ok(Some(key))
            }
            (Some((&SEALED_SUITE_1, sealed)), Some(wrap)) => {
                if let Ok(key) = open_key(wrap, identifier, sealed) {
                    return Ok(Some(key));
                }
                if let Some(former) = &self.former
                    && let Ok(key) = open_key(former, identifier, sealed)
                {
                    // Kept under the browser's own key before the app gave one: under the
                    // app's from now on.
                    self.put(identifier, &key)?;
                    return Ok(Some(key));
                }
                Err(Error::new(
                    ErrorKind::KeyUnavailable,
                    "the device keys of this synced database were sealed with another key: \
                     the key that seals them is gone or another was given",
                ))
            }
            (Some((&SEALED_SUITE_1, _)), None) => Err(Error::new(
                ErrorKind::KeyUnavailable,
                "the device keys of this synced database are sealed, and no key to open them \
                 was given",
            )),
            _ => Err(damaged()),
        }
    }

    fn put(&self, identifier: &[u8], key: &Key) -> cairndb::Result<()> {
        let mut value = zeroize::Zeroizing::new(Vec::with_capacity(1 + 32 + 72));
        if let Some(wrap) = &self.wrap {
            let sealed =
                seal(wrap, identifier, key.as_bytes(), &OsRandom).map_err(|_| no_random())?;
            value.push(SEALED_SUITE_1);
            value.extend_from_slice(&sealed);
        } else {
            value.push(PLAIN);
            value.extend_from_slice(key.as_bytes());
        }
        self.write(identifier, Some(&value))
    }

    fn remove(&self, identifier: &[u8]) -> cairndb::Result<()> {
        self.write(identifier, None)
    }
}
