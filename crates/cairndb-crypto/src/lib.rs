//! The cryptography of CairnDB's encryption suite 1 (`spec/encryption.md`), behind one crate whose
//! public API shows none of the cryptography crates' types (ADR 0011 section 7).
//!
//! It holds the symmetric building blocks of sections 3 and 4 (key derivation and its labels, the
//! labels of signatures and hashes, the committed seal, fingerprints, padding and the kind
//! bytes), the key file, its slots and the passphrase slot's Argon2id (5.1, 5.2), sealed pages
//! and WAL frames (5.3, 5.4), the recovery root and its words (6), a device's or the identity's
//! keys (6.2), hybrid signatures (7), grants (8), an attachment's stream (10), the MAC of a
//! scanned pairing code's slots (`spec/sync.md` section 9.1) and the MAC of a relay's admission
//! token (10.3). Random bytes come from a [`RandomSource`] the caller gives: the operating
//! system's generator (`OsRandom`, feature `os-random`), never an app's platform; the crate
//! draws from no generator the caller did not give.
//!
//! ```
//! use cairndb_crypto::{DeriveLabel, Key, RandomSource, derive, open, seal};
//!
//! # struct Counter;
//! # impl RandomSource for Counter {
//! #     type Error = std::convert::Infallible;
//! #     fn fill_random(&self, bytes: &mut [u8]) -> Result<(), Self::Error> {
//! #         bytes.iter_mut().enumerate().for_each(|(i, b)| *b = i as u8);
//! #         Ok(())
//! #     }
//! # }
//! # let random = Counter; // in production, `OsRandom`: the operating system's generator
//! let database_key = Key::from_bytes([7; 32]);
//! let object_key = derive(database_key.as_bytes(), DeriveLabel::BatchKey, &[0; 20]);
//!
//! let sealed = seal(&object_key, b"header", b"the plaintext", &random)?;
//! assert_eq!(open(&object_key, b"header", &sealed)?, b"the plaintext");
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

mod admission;
mod at_rest;
mod derive;
mod error;
mod fingerprint;
mod grant;
mod key;
mod key_file;
mod keys;
mod kind;
#[cfg(test)]
mod known_answers;
mod labels;
mod nfc;
mod padding;
mod pairing;
mod passphrase;
mod random;
mod recovery;
mod seal;
mod signature;
mod stream;

pub use admission::{admission_mac, verify_admission_mac};
pub use at_rest::{PAGE_RESERVED_BYTES, PageKey, WAL_FRAME_HEADER_LENGTH};
pub use derive::{DeriveLabel, derive};
pub use error::Error;
pub use fingerprint::{
    ED25519_PUBLIC_KEY_LENGTH, MLDSA65_PUBLIC_KEY_LENGTH, XWING_PUBLIC_KEY_LENGTH, fingerprint,
};
pub use grant::{
    GRANT_HEADER_LENGTH, GRANT_LENGTH, GrantHeader, SUITE_1, check_values_match,
    database_key_check, make_grant, open_grant, verify_grant,
};
pub use key::{KEY_LENGTH, Key};
pub use key_file::{
    COPY_LENGTH, CopyPosition, KEY_FILE_LENGTH, KEY_FILE_MAGIC, KeyFile, KeyFileChange,
    MAX_SLOT_IDENTIFIER_LENGTH, MAX_SLOTS, NewKeyFile, NewSlot, Slot, SlotKind, SlotRandomness,
    Unlock, UnlockedKeyFile,
};
pub use keys::{PrivateKeys, PublicKeys, Seeds};
pub use kind::{AtRestKind, ObjectKind};
pub use labels::{HashLabel, SignatureLabel, labelled_hash, slot_challenge};
pub use padding::{DEFAULT_PADDING_MINIMUM, padded_length, padding_minimum_allowed, padme};
pub use pairing::{pairing_mac, verify_pairing_mac};
pub use passphrase::{PassphraseCost, passphrase_secret};
#[cfg(feature = "os-random")]
pub use random::OsRandom;
pub use random::RandomSource;
pub use recovery::{RecoveryRoot, RecoveryWords, WordCount};
pub use seal::{NONCE_LENGTH, SEAL_OVERHEAD, open, open_key, seal};
pub use signature::SIGNATURE_LENGTH;
pub use stream::{
    STREAM_CHUNK_LENGTH, STREAM_HEADER_LENGTH, STREAM_TAG_LENGTH, StreamOpener, StreamSealer,
    StreamSize, decrypt_stream, encrypt_stream,
};
