//! The keys that the operator shares with the app's server: how they are written, and the check of
//! an account key on a request. [`read_secret`] reads any secret at start, from a variable or a
//! file: these keys, and the object storage's.

use cairndb_crypto::Key;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

/// The keys of the app's server for the requests about accounts. Only the SHA-256 of each is
/// kept: comparing those tells nothing of a key by the time it takes, and none is left to leak.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct AccountKeys(Vec<[u8; 32]>);

impl AccountKeys {
    /// These keys, each 32 random bytes.
    #[must_use]
    pub fn new(keys: &[Key]) -> Self {
        let hash = |key: &Key| Sha256::digest(key.as_bytes()).into();
        Self(keys.iter().map(hash).collect())
    }

    /// Whether there is no key: the requests about accounts are then not served.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether `key` is one of them.
    pub(crate) fn accept(&self, key: &[u8; 32]) -> bool {
        self.0.contains(&Sha256::digest(key).into())
    }
}

impl std::fmt::Debug for AccountKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AccountKeys({} keys)", self.0.len())
    }
}

/// The keys in the variable `name`, or in the file that `name` with `_FILE` names; `None` when
/// neither is set. Adds to `warnings` when other users can read the file.
pub(crate) fn read_keys(
    variable: &impl Fn(&str) -> Option<String>,
    name: &str,
    warnings: &mut Vec<String>,
) -> Result<Option<Vec<Key>>, String> {
    read_secret(variable, name, warnings)?
        .map(|(name, text)| parse_keys(&name, &text))
        .transpose()
}

/// The text in the variable `name`, or in the file that `name` with `_FILE` names, with the name
/// of the variable that gave it; `None` when neither is set. The text is wiped from memory once
/// dropped. Adds to `warnings` when other users can read the file.
pub(crate) fn read_secret(
    variable: &impl Fn(&str) -> Option<String>,
    name: &str,
    warnings: &mut Vec<String>,
) -> Result<Option<(String, Zeroizing<String>)>, String> {
    let file = format!("{name}_FILE");
    match (variable(name).map(Zeroizing::new), variable(&file)) {
        (None, None) => Ok(None),
        (Some(text), None) => Ok(Some((name.to_owned(), text))),
        (None, Some(path)) => {
            let text = std::fs::read_to_string(&path)
                .map(Zeroizing::new)
                .map_err(|e| format!("{file}: {path}: {e}"))?;
            if shared_with_others(&path) {
                warnings.push(format!(
                    "{file}: {path} can be read by users other than its owner; \
                     make it readable by the relay's user only (chmod 600)"
                ));
            }
            Ok(Some((file, text)))
        }
        (Some(_), Some(_)) => Err(format!("{name} and {file}: set only one")),
    }
}

/// Whether the file at `path` can be read by its group or by others (Unix only).
#[cfg(unix)]
fn shared_with_others(path: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o044 != 0)
}

/// Other systems have no mode bits to look at.
#[cfg(not(unix))]
fn shared_with_others(_: &str) -> bool {
    false
}

/// The keys in `text`, at least one: each 64 hexadecimal digits, separated by commas, spaces or
/// lines. The message never shows a key.
fn parse_keys(name: &str, text: &str) -> Result<Vec<Key>, String> {
    let keys = text
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .map(|part| hexadecimal_key(part).map(|key| Key::copy_from(&key)))
        .collect::<Option<Vec<_>>>()
        .ok_or(format!(
            "{name}: each key is 64 hexadecimal digits (32 bytes, as `openssl rand -hex 32` gives)"
        ))?;
    if keys.is_empty() {
        return Err(format!("{name}: no key"));
    }
    Ok(keys)
}

/// The 32 bytes that `text` gives as 64 hexadecimal digits.
pub(crate) fn hexadecimal_key(text: &str) -> Option<Zeroizing<[u8; 32]>> {
    let digits = text.as_bytes();
    if digits.len() != 64 || !digits.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let mut key = Zeroizing::new([0; 32]);
    for (byte, pair) in key.iter_mut().zip(digits.chunks(2)) {
        let pair = std::str::from_utf8(pair).ok()?;
        *byte = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(key)
}
