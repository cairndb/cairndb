//! Where encryption at rest takes its random bytes (`spec/encryption.md` section 2): always the
//! operating system's generator, the cryptography crate's [`cairndb_crypto::OsRandom`]
//! (`crypto.getRandomValues` in WebAssembly), and never the app's
//! [`Platform`](cairndb_core::Platform). An app may give its own platform, whose random source
//! serves only ids that are not secret; the file key, the file id, slot ids, salts and nonces
//! never come from it, so a weak platform cannot weaken them.

use cairndb_core::{Error, ErrorKind, Result};
use cairndb_crypto::{Key, RandomSource};

/// The operating system's secure random source, with the core's error.
pub(super) struct OsRandom;

impl RandomSource for OsRandom {
    type Error = Error;

    fn fill_random(&self, bytes: &mut [u8]) -> Result<()> {
        cairndb_crypto::OsRandom
            .fill_random(bytes)
            .map_err(|e| Error::new(ErrorKind::Storage, format!("no secure random source: {e}")))
    }
}

/// Fills `bytes` from the operating system's secure random source.
pub(super) fn fill(bytes: &mut [u8]) -> Result<()> {
    OsRandom.fill_random(bytes)
}

/// A new random 32-byte key.
pub(super) fn new_key() -> Result<Key> {
    Key::random(&OsRandom)
}
