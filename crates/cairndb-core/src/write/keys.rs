//! New record keys (`spec/data-model.md` section 5).

use std::fmt::Write as _;

use crate::database::Database;
use crate::error::{Error, ErrorKind, Result};

/// The app's function giving the key of a record inserted without one
/// ([`crate::OpenOptions::with_key_generator`]): it gets the collection's name and returns the
/// key, or a message saying why it gave none. Called inside the insert's transaction, so it must
/// not use the database.
pub type KeyGenerator = dyn Fn(&str) -> std::result::Result<String, String> + Send + Sync;

/// The key of a record inserted into `collection` without one: the app's key generator's, or a
/// new `UUIDv7`. The caller checks it as any key.
pub(super) fn new_key(db: &Database, collection: &str) -> Result<String> {
    match &db.key_generator {
        Some(generate) => generate(collection).map_err(|message| {
            Error::new(
                ErrorKind::InvalidValue,
                format!("the key generator gave no key for collection `{collection}`: {message}"),
            )
        }),
        None => uuid_v7(db),
    }
}

/// Makes a new key: a `UUIDv7` in lower case with hyphens (`spec/data-model.md` section 5).
pub(crate) fn uuid_v7(db: &Database) -> Result<String> {
    let mut bytes = [0u8; 16];
    db.platform.fill_random(&mut bytes[6..])?;
    let time = u64::try_from(db.platform.now()).unwrap_or(0) & 0xffff_ffff_ffff;
    bytes[..6].copy_from_slice(&time.to_be_bytes()[2..]);
    bytes[6] = 0x70 | (bytes[6] & 0x0f);
    bytes[8] = 0x80 | (bytes[8] & 0x3f);
    let mut out = String::with_capacity(36);
    for (i, b) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}
