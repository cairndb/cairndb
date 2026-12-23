//! Encryption at rest in the encryption build (`spec/encryption.md` sections 5 and 11): the
//! package's `encryption` options read into the facade's [`Encryption`], the key file unlocked
//! ahead of the open one way at a time, and the copies that turn encryption on or off and change
//! the file key.
//!
//! The options are plain data, as the package sends them to the Worker:
//!
//! - `ways`: the ways to unlock, in the app's order, each an object with `kind`:
//!   - `"key"`: `{ identifier, key }`, a 32-byte wrapping key (a key slot); a key the app's key
//!     store gave comes as one too;
//!   - `"fileKey"`: `{ key }`, the file key itself, with no slot;
//!   - `"passphrase"`: `{ passphrase }` (a passphrase slot, stretched with Argon2id here);
//!   - `"challenge"`: `{ identifier, answers: [{ challenge, answer }] }`, the answers of a key the
//!     app or the platform keeps (a challenge slot), given before the open;
//! - `unlocked`: what [`unlock`] gave, to open with in place of `ways`;
//! - `newFile`: `{ fileId, slotId }`, what [`new_file_challenge`] gave for a database not made
//!   yet;
//! - `passphraseCost`: `{ memory, passes, lanes }`, the cost of new passphrase slots (memory in
//!   KiB).
//!
//! Every byte string is a `Uint8Array`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;

use cairndb::encryption::{
    Answer, Encryption, Key, NewFile, PassphraseCost, Unlock, UnlockedFile, change_file_key,
    create_key_file, decrypt_database_file, encrypt_database_file, key_file_challenges,
    key_file_for_open, key_file_has_key_slot, unlock_key_file,
};
use cairndb::{Error, OpenOptions};
use js_sys::{Array, Object, Uint8Array};
use wasm_bindgen::prelude::*;
use zeroize::Zeroizing;

use crate::callbacks::CallLog;
use crate::convert::{get, set, whole};
use crate::errors::{JsResult, invalid, js};
use crate::platform::WebPlatform;

thread_local! {
    /// The key files unlocked ahead of the open, by the number [`unlock`] gave, until
    /// [`forget_unlocked`]. Boxed, so that the map growing does not move a file key and leave a
    /// copy that is not wiped.
    static UNLOCKED: RefCell<(u32, HashMap<u32, Box<UnlockedFile>>)> =
        RefCell::new((0, HashMap::new()));
}

/// Adds the encrypting layer to `options` when `config` has `encryption`.
pub(crate) fn with_encryption(
    options: OpenOptions,
    config: &JsValue,
) -> Result<OpenOptions, Error> {
    let given = get(config, "encryption");
    if given.is_undefined() || given.is_null() {
        return Ok(options);
    }
    Ok(options.with_file_layer(Box::new(from_js(&given)?)))
}

/// The facade's [`Encryption`] for the package's options `value`.
fn from_js(value: &JsValue) -> Result<Encryption, Error> {
    if !value.is_object() {
        return Err(invalid("`encryption` must be an object"));
    }
    let unlocked = get(value, "unlocked");
    let mut ways = Vec::new();
    if unlocked.is_undefined() {
        for way in Array::from(&get(value, "ways")).iter() {
            ways.push(way_from_js(&way)?);
        }
    } else {
        let number = u32::try_from(whole(&unlocked, "encryption.unlocked")?)
            .map_err(|_| invalid("encryption.unlocked is not a number unlockKeyFile gave"))?;
        let way = UNLOCKED.with(|u| u.borrow().1.get(&number).map(|file| file.unlock()));
        ways.push(way.ok_or_else(|| {
            invalid("encryption.unlocked is not a number unlockKeyFile gave, or it was forgotten")
        })?);
    }
    let mut ways = ways.into_iter();
    let Some(first) = ways.next() else {
        return Err(invalid(
            "`encryption` needs a way to unlock the database: `key`, `passphrase` or `challenge`",
        ));
    };
    let mut encryption = ways.fold(Encryption::new(first), Encryption::or);
    if !unlocked.is_undefined() {
        encryption = encryption.only_existing_key_file();
    }
    let cost = get(value, "passphraseCost");
    if !cost.is_undefined() {
        let field = |name: &str| {
            let n = whole(
                &get(&cost, name),
                &format!("encryption.passphraseCost.{name}"),
            )?;
            u32::try_from(n)
                .map_err(|_| invalid(format!("encryption.passphraseCost.{name} is too large")))
        };
        let lanes = u8::try_from(field("lanes")?)
            .map_err(|_| invalid("encryption.passphraseCost.lanes is too large"))?;
        encryption = encryption.with_passphrase_cost(PassphraseCost {
            memory_kib: field("memory")?,
            passes: field("passes")?,
            lanes,
        });
    }
    let new_file = get(value, "newFile");
    if !new_file.is_undefined() {
        let file_id = bytes(&get(&new_file, "fileId"), "encryption.newFile.fileId")?
            .try_into()
            .map_err(|_| invalid("encryption.newFile.fileId is 16 bytes"))?;
        let slot_id = bytes(&get(&new_file, "slotId"), "encryption.newFile.slotId")?
            .try_into()
            .map_err(|_| invalid("encryption.newFile.slotId is 8 bytes"))?;
        encryption = encryption.with_new_file(NewFile::from_parts(file_id, slot_id));
    }
    Ok(encryption)
}

/// One way of `encryption.ways`.
fn way_from_js(way: &JsValue) -> Result<Unlock, Error> {
    let kind = get(way, "kind").as_string().unwrap_or_default();
    match kind.as_str() {
        "key" => Ok(Unlock::app_key(
            bytes(&get(way, "identifier"), "a key's identifier")?,
            key32(&get(way, "key"), "a key")?,
        )),
        "fileKey" => Ok(Unlock::file_key(key32(&get(way, "key"), "`fileKey`")?)),
        "passphrase" => {
            let text = get(way, "passphrase")
                .as_string()
                .ok_or_else(|| invalid("`passphrase` must be a string"))?;
            Ok(Unlock::passphrase(text))
        }
        "challenge" => {
            let mut answers = Vec::new();
            for item in Array::from(&get(way, "answers")).iter() {
                let asked = bytes(&get(&item, "challenge"), "a challenge")?;
                let asked: [u8; 32] = asked
                    .try_into()
                    .map_err(|_| invalid("a challenge is 32 bytes"))?;
                answers.push(Answer::new(
                    asked,
                    key32(&get(&item, "answer"), "the answer to a challenge")?,
                ));
            }
            Ok(Unlock::challenge(
                bytes(&get(way, "identifier"), "a challenge's identifier")?,
                answers,
            ))
        }
        other => Err(invalid(format!(
            "`{other}` is not a way to unlock a database"
        ))),
    }
}

/// The bytes of a `Uint8Array`.
fn bytes(value: &JsValue, what: &str) -> Result<Vec<u8>, Error> {
    value
        .dyn_ref::<Uint8Array>()
        .map(Uint8Array::to_vec)
        .ok_or_else(|| invalid(format!("{what} must be a Uint8Array")))
}

/// A 32-byte key from a `Uint8Array`, copied straight into memory that is cleared after use.
pub(crate) fn key32(value: &JsValue, what: &str) -> Result<Key, Error> {
    let array = value
        .dyn_ref::<Uint8Array>()
        .ok_or_else(|| invalid(format!("{what} must be a Uint8Array")))?;
    if array.length() != 32 {
        return Err(invalid(format!("{what} must be 32 bytes")));
    }
    let mut bytes = Zeroizing::new([0u8; 32]);
    array.copy_to(bytes.as_mut_slice());
    Ok(Key::copy_from(&bytes))
}

/// `{ challenges: [challenge], newFile }` as JavaScript gets them.
fn new_file_to_js(new_file: NewFile) -> JsValue {
    let object = Object::new();
    let list: Array = std::iter::once(JsValue::from(Uint8Array::from(
        new_file.challenge().as_slice(),
    )))
    .collect();
    set(&object, "challenges", &list);
    let file = Object::new();
    set(
        &file,
        "fileId",
        &Uint8Array::from(new_file.file_id().as_slice()),
    );
    set(
        &file,
        "slotId",
        &Uint8Array::from(new_file.slot_id().as_slice()),
    );
    set(&object, "newFile", &file);
    object.into()
}

/// What is at the location of the database file `path`, read as the open will read it (an
/// interrupted change of the files is finished first): `{ database, keyFile? }`, whether a
/// database is there (its main file is not empty) and the key file's bytes if there is one. An
/// empty main file beside a WAL that holds writes is refused with `invalidValue`.
///
/// # Errors
///
/// `invalidValue`, `databaseLocked` or `storage`, as the facade's `key_file_for_open`.
#[wasm_bindgen(js_name = keyFileForOpen)]
pub fn key_file_for_open_js(path: &str) -> JsResult<JsValue> {
    let at =
        key_file_for_open(Path::new(path), &WebPlatform::in_memory(None)).map_err(|e| js(&e))?;
    let found = Object::new();
    set(&found, "database", &JsValue::from_bool(at.database));
    if let Some(bytes) = at.key_file {
        set(
            &found,
            "keyFile",
            &Uint8Array::from(bytes.as_slice()).into(),
        );
    }
    Ok(found.into())
}

/// The challenges of the key file `key_file`'s challenge slots with `identifier`, newest copy's
/// first.
///
/// # Errors
///
/// `storage`, `formatTooNew` or `unsupportedSuite` when the key file cannot be read.
#[wasm_bindgen(js_name = keyFileChallenges)]
pub fn challenges(key_file: &[u8], identifier: &[u8]) -> JsResult<Array> {
    let asked = key_file_challenges(key_file, identifier).map_err(|e| js(&e))?;
    Ok(asked
        .iter()
        .map(|c| JsValue::from(Uint8Array::from(c.as_slice())))
        .collect())
}

/// Whether the key file `key_file` has a key slot with `identifier`.
///
/// # Errors
///
/// `storage`, `formatTooNew` or `unsupportedSuite` when the key file cannot be read.
#[wasm_bindgen(js_name = keyFileHasKeySlot)]
pub fn has_key_slot(key_file: &[u8], identifier: &[u8]) -> JsResult<bool> {
    key_file_has_key_slot(key_file, identifier).map_err(|e| js(&e))
}

/// Unlocks the key file `key_file` with the ways of `encryption`, in their order, without opening
/// the database. Gives a number to open with (`encryption.unlocked`); the file key stays here,
/// in memory wiped when it is forgotten ([`forget_unlocked`]).
///
/// # Errors
///
/// As the open: `wrongKey`, `keyUnavailable`, `storage`, `formatTooNew`, `unsupportedSuite`, or
/// `invalidValue` for an empty key file.
#[wasm_bindgen(js_name = unlockKeyFile)]
pub fn unlock(key_file: &[u8], encryption: &JsValue) -> JsResult<u32> {
    let encryption = from_js(encryption).map_err(|e| js(&e))?;
    let unlocked = unlock_key_file(key_file, &encryption).map_err(|e| js(&e))?;
    Ok(keep(unlocked))
}

/// Makes the key file of the database not made yet at `path` with the ways of `encryption`, and
/// gives a number to open with, as [`unlock`] does. The database is then made with `pageSize`
/// bytes a page, the key file's; `name` is the database's, for the log. A key file there whose
/// database was made, or that none of the ways opens, is kept aside and replaced, and
/// `keyFileReplaced` goes to `log` (`{ level, recordData, notify }`), if given.
///
/// # Errors
///
/// As the facade's `create_key_file`: `invalidValue`, `databaseLocked`, `storage`,
/// `formatTooNew` or `unsupportedSuite`.
#[wasm_bindgen(js_name = createKeyFile)]
pub fn create(
    path: &str,
    name: &str,
    encryption: &JsValue,
    page_size: u32,
    log: &JsValue,
) -> JsResult<u32> {
    let encryption = from_js(encryption).map_err(|e| js(&e))?;
    let (_log, logger) = CallLog::start(log).map_err(|e| js(&e))?;
    let platform = WebPlatform::in_memory(logger);
    let made = create_key_file(Path::new(path), name, &platform, &encryption, page_size)
        .map_err(|e| js(&e))?;
    Ok(keep(made))
}

/// Keeps `unlocked` until [`forget_unlocked`], under a new number.
fn keep(unlocked: UnlockedFile) -> u32 {
    UNLOCKED.with(|u| {
        let (next, files) = &mut *u.borrow_mut();
        *next = next.wrapping_add(1);
        files.insert(*next, Box::new(unlocked));
        *next
    })
}

/// Forgets what [`unlock`] gave as `number`, wiping the file key from memory.
#[wasm_bindgen(js_name = forgetUnlocked)]
pub fn forget_unlocked(number: u32) {
    UNLOCKED.with(|u| u.borrow_mut().1.remove(&number));
}

/// The challenge of a new key file's challenge slot, for the target of a copy: `{ challenges:
/// [challenge], newFile }`.
///
/// # Errors
///
/// `storage` when there are no random bytes.
#[wasm_bindgen(js_name = newFileChallenge)]
pub fn new_file_challenge() -> JsResult<JsValue> {
    let new_file = NewFile::generate().map_err(|e| js(&e))?;
    Ok(new_file_to_js(new_file))
}

/// Turns encryption on for the closed plain database at `path` (section 5.8); `name` is the
/// database's, for the log. Log entries go to `log` (`{ level, recordData, notify }`), if given,
/// as for every copy below.
///
/// # Errors
///
/// As the facade's `encrypt_database_file`.
#[wasm_bindgen(js_name = encryptDatabaseFile)]
pub fn encrypt(path: &str, name: &str, encryption: &JsValue, log: &JsValue) -> JsResult<()> {
    let encryption = from_js(encryption).map_err(|e| js(&e))?;
    let (_log, logger) = CallLog::start(log).map_err(|e| js(&e))?;
    encrypt_database_file(
        Path::new(path),
        name,
        &WebPlatform::in_memory(logger),
        &encryption,
    )
    .map_err(|e| js(&e))
}

/// Turns encryption off for the closed encrypted database at `path`.
///
/// # Errors
///
/// As the facade's `decrypt_database_file`.
#[wasm_bindgen(js_name = decryptDatabaseFile)]
pub fn decrypt(path: &str, encryption: &JsValue, log: &JsValue) -> JsResult<()> {
    let encryption = from_js(encryption).map_err(|e| js(&e))?;
    let (_log, logger) = CallLog::start(log).map_err(|e| js(&e))?;
    decrypt_database_file(
        Path::new(path),
        &WebPlatform::in_memory(logger),
        &encryption,
    )
    .map_err(|e| js(&e))
}

/// Changes the file key of the closed encrypted database at `path`.
///
/// # Errors
///
/// As the facade's `change_file_key`.
#[wasm_bindgen(js_name = changeFileKey)]
pub fn change_key(path: &str, current: &JsValue, next: &JsValue, log: &JsValue) -> JsResult<()> {
    let current = from_js(current).map_err(|e| js(&e))?;
    let next = from_js(next).map_err(|e| js(&e))?;
    let (_log, logger) = CallLog::start(log).map_err(|e| js(&e))?;
    change_file_key(
        Path::new(path),
        &WebPlatform::in_memory(logger),
        &current,
        &next,
    )
    .map_err(|e| js(&e))
}
