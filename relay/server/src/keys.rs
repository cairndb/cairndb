//! The keys an operator shares with the app's server: how they are written, and those of the
//! requests about accounts (`spec/sync.md` section 10.4).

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
    #[must_use]
    pub fn accept(&self, key: &[u8; 32]) -> bool {
        self.0.contains(&Sha256::digest(key).into())
    }
}

impl std::fmt::Debug for AccountKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "AccountKeys({} keys)", self.0.len())
    }
}

/// The keys in `text`, at least one: each 64 hexadecimal digits, separated by commas, spaces or
/// lines. The message never shows a key.
///
/// # Errors
///
/// A message naming `name`: a key is not written so, or there is none.
pub fn parse_keys(name: &str, text: &str) -> Result<Vec<Key>, String> {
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
#[must_use]
pub fn hexadecimal_key(text: &str) -> Option<Zeroizing<[u8; 32]>> {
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
