//! Encryption at rest in the encryption build (`spec/encryption.md` sections 5 and 11): the
//! package's `encryption` options read into the facade's [`Encryption`], the challenges a
//! challenge way answers before a database opens, and the copies that turn encryption on or
//! off and change the file key.
//!
//! The options are plain data, as the package sends them to the Worker:
//!
//! - `key`: `{ identifier, key }`, a 32-byte wrapping key the app gives (a key slot);
//! - `challenge`: `{ identifier, answers: [{ challenge, answer }] }`, the answers of a key the
//!   app or the platform keeps (a challenge slot), given before the open;
//! - `passphrase`: a passphrase (a passphrase slot, stretched with Argon2id here);
//! - `newFile`: `{ fileId, slotId }`, what [`challenges`] gave for a database not made yet;
//! - `passphraseCost`: `{ memory, passes, lanes }`, the cost of new passphrase slots (memory in
//!   KiB).
//!
//! Every byte string is a `Uint8Array`. The ways are tried in that order: key, challenge, then
//! passphrase, whose stretching takes longest.

use std::path::Path;

use cairndb::encryption::{
    Answer, Encryption, Key, NewFile, PassphraseCost, Unlock, change_file_key,
    decrypt_database_file, encrypt_database_file,
};
use cairndb::{Error, OpenOptions};
use js_sys::{Array, Object, Uint8Array};
use wasm_bindgen::prelude::*;
use zeroize::Zeroizing;

use crate::convert::{get, set, whole};
use crate::errors::{JsResult, invalid, js};
use crate::platform::WebPlatform;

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
    let mut ways = Vec::new();
    let key = get(value, "key");
    if !key.is_undefined() {
        ways.push(Unlock::app_key(
            bytes(&get(&key, "identifier"), "encryption.key.identifier")?,
            key32(&get(&key, "key"), "encryption.key.key")?,
        ));
    }
    let challenge = get(value, "challenge");
    if !challenge.is_undefined() {
        let mut answers = Vec::new();
        for item in Array::from(&get(&challenge, "answers")).iter() {
            let asked = bytes(&get(&item, "challenge"), "a challenge")?;
            let asked: [u8; 32] = asked
                .try_into()
                .map_err(|_| invalid("a challenge is 32 bytes"))?;
            answers.push(Answer::new(
                asked,
                key32(&get(&item, "answer"), "the answer to a challenge")?,
            ));
        }
        ways.push(Unlock::challenge(
            bytes(
                &get(&challenge, "identifier"),
                "encryption.challenge.identifier",
            )?,
            answers,
        ));
    }
    let passphrase = get(value, "passphrase");
    if !passphrase.is_undefined() {
        let text = passphrase
            .as_string()
            .ok_or_else(|| invalid("`encryption.passphrase` must be a string"))?;
        ways.push(Unlock::passphrase(text));
    }
    let mut ways = ways.into_iter();
    let Some(first) = ways.next() else {
        return Err(invalid(
            "`encryption` needs a way to unlock the database: `key`, `passphrase` or `challenge`",
        ));
    };
    let mut encryption = ways.fold(Encryption::new(first), Encryption::or);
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

/// The bytes of a `Uint8Array`.
fn bytes(value: &JsValue, what: &str) -> Result<Vec<u8>, Error> {
    value
        .dyn_ref::<Uint8Array>()
        .map(Uint8Array::to_vec)
        .ok_or_else(|| invalid(format!("{what} must be a Uint8Array")))
}

/// A 32-byte key from a `Uint8Array`, copied straight into memory that is cleared after use.
fn key32(value: &JsValue, what: &str) -> Result<Key, Error> {
    let array = value
        .dyn_ref::<Uint8Array>()
        .ok_or_else(|| invalid(format!("{what} must be a Uint8Array")))?;
    if array.length() != 32 {
        return Err(invalid(format!("{what} must be 32 bytes")));
    }
    let mut bytes = Zeroizing::new([0u8; 32]);
    array.copy_to(bytes.as_mut_slice());
    Ok(Key::from_bytes(*bytes))
}

/// `{ challenges, newFile? }` as JavaScript gets them.
fn challenges_to_js(challenges: &[[u8; 32]], new_file: Option<NewFile>) -> JsValue {
    let object = Object::new();
    let list: Array = challenges
        .iter()
        .map(|c| JsValue::from(Uint8Array::from(c.as_slice())))
        .collect();
    set(&object, "challenges", &list);
    if let Some(new_file) = new_file {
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
    }
    object.into()
}

/// The challenges a challenge way with `identifier` answers before the database file at `path`
/// opens: `{ challenges: Uint8Array[], newFile? }`, with `newFile` for a database not made yet,
/// to give back as `encryption.newFile`.
///
/// # Errors
///
/// `storage`, `formatTooNew` or `unsupportedSuite` when the key file cannot be read.
#[wasm_bindgen(js_name = encryptionChallenges)]
pub fn challenges(path: &str, identifier: &[u8]) -> JsResult<JsValue> {
    let platform = WebPlatform::in_memory(None);
    let asked = cairndb::encryption::challenges(Path::new(path), &platform, identifier)
        .map_err(|e| js(&e))?;
    Ok(challenges_to_js(&asked.challenges, asked.new_file))
}

/// The challenge of a new key file's challenge slot, for the target of a copy: `{ challenges:
/// [challenge], newFile }`.
///
/// # Errors
///
/// `storage` when there are no random bytes.
#[wasm_bindgen(js_name = newFileChallenge)]
pub fn new_file_challenge() -> JsResult<JsValue> {
    let new_file = NewFile::generate(&WebPlatform::in_memory(None)).map_err(|e| js(&e))?;
    Ok(challenges_to_js(&[new_file.challenge()], Some(new_file)))
}

/// Turns encryption on for the closed plain database at `path` (section 5.8).
///
/// # Errors
///
/// As the facade's `encrypt_database_file`.
#[wasm_bindgen(js_name = encryptDatabaseFile)]
pub fn encrypt(path: &str, encryption: &JsValue) -> JsResult<()> {
    let encryption = from_js(encryption).map_err(|e| js(&e))?;
    encrypt_database_file(Path::new(path), &WebPlatform::in_memory(None), &encryption)
        .map_err(|e| js(&e))
}

/// Turns encryption off for the closed encrypted database at `path`.
///
/// # Errors
///
/// As the facade's `decrypt_database_file`.
#[wasm_bindgen(js_name = decryptDatabaseFile)]
pub fn decrypt(path: &str, encryption: &JsValue) -> JsResult<()> {
    let encryption = from_js(encryption).map_err(|e| js(&e))?;
    decrypt_database_file(Path::new(path), &WebPlatform::in_memory(None), &encryption)
        .map_err(|e| js(&e))
}

/// Changes the file key of the closed encrypted database at `path`.
///
/// # Errors
///
/// As the facade's `change_file_key`.
#[wasm_bindgen(js_name = changeFileKey)]
pub fn change_key(path: &str, current: &JsValue, next: &JsValue) -> JsResult<()> {
    let current = from_js(current).map_err(|e| js(&e))?;
    let next = from_js(next).map_err(|e| js(&e))?;
    change_file_key(
        Path::new(path),
        &WebPlatform::in_memory(None),
        &current,
        &next,
    )
    .map_err(|e| js(&e))
}
