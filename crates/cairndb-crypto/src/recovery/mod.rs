//! The recovery root (`spec/encryption.md` section 6): 32 random bytes (or 16, with the option
//! of 12 words) that give the identity's keys, and the recovery words that write it down.

mod words;

use zeroize::Zeroize;

use crate::derive::{DeriveLabel, derive};
use crate::error::Error;
use crate::key::Key;
use crate::keys::Seeds;
use crate::random::RandomSource;

/// How many recovery words a root has: 24 for a 32-byte root, 12 for a 16-byte one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WordCount {
    /// 12 words, for a 16-byte root.
    Twelve,
    /// 24 words, for a 32-byte root.
    TwentyFour,
}

impl WordCount {
    /// The length of the root these words encode, in bytes.
    #[must_use]
    pub fn root_length(self) -> usize {
        match self {
            Self::Twelve => 16,
            Self::TwentyFour => 32,
        }
    }
}

/// A recovery root, as made and returned once to the app: 32 bytes, or 16 with the option of 12
/// words. Wiped from memory when dropped; `Debug` does not show it.
pub struct RecoveryRoot {
    bytes: [u8; 32],
    count: WordCount,
}

impl RecoveryRoot {
    /// A new root of random bytes, the length `count` asks for.
    ///
    /// # Errors
    ///
    /// When `random` has no random bytes to give; its error is returned unchanged.
    pub fn generate<R: RandomSource + ?Sized>(
        count: WordCount,
        random: &R,
    ) -> Result<Self, R::Error> {
        let mut root = Self {
            bytes: [0; 32],
            count,
        };
        random.fill_random(&mut root.bytes[..count.root_length()])?;
        Ok(root)
    }

    /// The root with these bytes, 16 or 32 of them.
    ///
    /// # Errors
    ///
    /// [`Error::RootLength`] when `bytes` is neither 16 nor 32 bytes long.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        let count = match bytes.len() {
            16 => WordCount::Twelve,
            32 => WordCount::TwentyFour,
            _ => return Err(Error::RootLength),
        };
        let mut root = Self {
            bytes: [0; 32],
            count,
        };
        root.bytes[..bytes.len()].copy_from_slice(bytes);
        Ok(root)
    }

    /// The root that recovery words encode (section 6.1): 12 or 24 words of the BIP-39 English
    /// list, ASCII capitals read as lower case, separated by any white space, each word whole or
    /// its first four letters, with a matching checksum. BIP-39's stretching into a seed is not
    /// used.
    ///
    /// # Errors
    ///
    /// [`Error::WordCharacter`], [`Error::WrongWordCount`], [`Error::UnknownWord`] or
    /// [`Error::WordChecksum`]: the rule that failed. Each is `invalidValue`.
    pub fn from_words(words: &str) -> Result<Self, Error> {
        let mut root = Self {
            bytes: [0; 32],
            count: WordCount::TwentyFour,
        };
        root.count = words::decode(words, &mut root.bytes)?;
        Ok(root)
    }

    /// The root's bytes: 16 or 32 of them.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.count.root_length()]
    }

    /// How many words the root has.
    #[must_use]
    pub fn word_count(&self) -> WordCount {
        self.count
    }

    /// The root's recovery words (section 6.1), separated by single spaces.
    #[must_use]
    pub fn to_words(&self) -> RecoveryWords {
        RecoveryWords(words::encode(self.as_bytes()))
    }

    /// The 32-byte root that the identity's keys come from: the root itself, or
    /// `derive(root, "root-from-16", "")` for a 16-byte root.
    #[must_use]
    pub fn root32(&self) -> Key {
        match self.count {
            WordCount::TwentyFour => Key::from_bytes(self.bytes),
            WordCount::Twelve => derive(self.as_bytes(), DeriveLabel::RootFrom16, &[]),
        }
    }

    /// The identity's seeds (section 6.2), from [`root32`](Self::root32).
    #[must_use]
    pub fn identity_seeds(&self) -> Seeds {
        Seeds::identity(&self.root32())
    }
}

impl Drop for RecoveryRoot {
    fn drop(&mut self) {
        self.bytes.zeroize();
    }
}

impl std::fmt::Debug for RecoveryRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RecoveryRoot(..)")
    }
}

/// A root's recovery words. Wiped from memory when dropped; `Debug` does not show them.
pub struct RecoveryWords(String);

impl RecoveryWords {
    /// The words, separated by single spaces.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Drop for RecoveryWords {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl std::fmt::Debug for RecoveryWords {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RecoveryWords(..)")
    }
}
