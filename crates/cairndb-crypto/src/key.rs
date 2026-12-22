//! A 32-byte symmetric key, wiped from memory when it is dropped.

use zeroize::Zeroize;

/// The length of every key, hash and fingerprint of suite 1, in bytes.
pub const KEY_LENGTH: usize = 32;

/// A 32-byte key: an object key for the seal, or a key that `derive` gives.
///
/// Its bytes are wiped when it is dropped, and `Debug` does not show them.
#[derive(Clone)]
pub struct Key([u8; KEY_LENGTH]);

impl Key {
    /// A key with these bytes.
    #[must_use]
    pub fn from_bytes(bytes: [u8; KEY_LENGTH]) -> Self {
        Self(bytes)
    }

    /// A key with a copy of these bytes, made in place, with no separate array of them left
    /// behind (moving the key may still copy it, as the crate's README says).
    #[must_use]
    pub fn copy_from(bytes: &[u8; KEY_LENGTH]) -> Self {
        let mut key = Self([0; KEY_LENGTH]);
        key.0.copy_from_slice(bytes);
        key
    }

    /// The key's bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; KEY_LENGTH] {
        &self.0
    }

    /// A new key of 32 bytes from `random`, filled in place, with no separate array of its bytes
    /// left behind (moving the key may still copy it, as the crate's README says).
    ///
    /// # Errors
    ///
    /// When `random` has no random bytes to give; its error is returned unchanged.
    pub fn random<R: crate::RandomSource + ?Sized>(random: &R) -> Result<Self, R::Error> {
        let mut key = Self([0; KEY_LENGTH]);
        random.fill_random(key.as_mut_bytes())?;
        Ok(key)
    }

    pub(crate) fn as_mut_bytes(&mut self) -> &mut [u8; KEY_LENGTH] {
        &mut self.0
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    #[test]
    fn debug_hides_the_bytes() {
        assert_eq!(
            format!("{:?}", Key::from_bytes([0xab; KEY_LENGTH])),
            "Key(..)"
        );
    }
}
