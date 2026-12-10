//! The committed seal (`spec/encryption.md` section 4.2): XChaCha20-Poly1305 under a derived key,
//! with an HMAC-SHA-256 commitment to the key and the associated data.

use chacha20poly1305::{AeadInOut, KeyInit, Tag, XChaCha20Poly1305, XNonce};
use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::derive::{DeriveLabel, derive};
use crate::error::Error;
use crate::key::{KEY_LENGTH, Key};
use crate::random::RandomSource;

/// The length of a seal's nonce, in bytes.
pub const NONCE_LENGTH: usize = 24;
const COMMITMENT_LENGTH: usize = 32;
const TAG_LENGTH: usize = 16;

/// How many bytes the seal adds to its plaintext: the nonce, the commitment and the tag.
pub const SEAL_OVERHEAD: usize = NONCE_LENGTH + COMMITMENT_LENGTH + TAG_LENGTH;

/// Seals `plaintext` under the object key `key`, with associated data `aad`: the bytes
/// `nonce || commitment || ciphertext || tag`, [`SEAL_OVERHEAD`] bytes more than `plaintext`.
/// The nonce is 24 bytes from `random`, picked anew for each seal.
///
/// # Errors
///
/// When `random` has no random bytes to give; its error is returned unchanged.
///
/// # Panics
///
/// When `plaintext` is longer than XChaCha20-Poly1305 allows (256 GiB).
pub fn seal<R: RandomSource + ?Sized>(
    key: &Key,
    aad: &[u8],
    plaintext: &[u8],
    random: &R,
) -> Result<Vec<u8>, R::Error> {
    let mut nonce = [0; NONCE_LENGTH];
    random.fill_random(&mut nonce)?;

    let mut sealed = Vec::with_capacity(plaintext.len() + SEAL_OVERHEAD);
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(&commitment(key, &nonce, aad));
    sealed.extend_from_slice(plaintext);
    let tag = cipher(key)
        .encrypt_inout_detached(
            &XNonce::from(nonce),
            aad,
            (&mut sealed[NONCE_LENGTH + COMMITMENT_LENGTH..]).into(),
        )
        .expect("XChaCha20-Poly1305 encrypts any length that fits in memory");
    sealed.extend_from_slice(&tag);
    Ok(sealed)
}

/// Opens bytes made by [`seal`] under the object key `key`, with associated data `aad`, and
/// returns the plaintext. The commitment is checked, in constant time, before anything is
/// decrypted.
///
/// # Errors
///
/// [`Error::TooShort`] when `sealed` is shorter than [`SEAL_OVERHEAD`]; [`Error::Commitment`]
/// when the commitment does not match (another key, or other associated data);
/// [`Error::Tag`] when the commitment matches but the tag does not (changed or damaged
/// ciphertext). No plaintext is returned in any of these cases.
pub fn open(key: &Key, aad: &[u8], sealed: &[u8]) -> Result<Vec<u8>, Error> {
    let parts = Parts::check(key, aad, sealed)?;
    let mut plaintext = parts.ciphertext.to_vec();
    parts.decrypt(key, aad, &mut plaintext)?;
    Ok(plaintext)
}

/// Opens bytes made by [`seal`] whose plaintext is a 32-byte key (the database key in a grant,
/// the file key in a key slot), and returns it as a [`Key`], so that no copy is left unwiped.
///
/// # Errors
///
/// As [`open`], and [`Error::Length`] when the commitment matches but the plaintext is not
/// 32 bytes.
pub fn open_key(key: &Key, aad: &[u8], sealed: &[u8]) -> Result<Key, Error> {
    let parts = Parts::check(key, aad, sealed)?;
    if parts.ciphertext.len() != KEY_LENGTH {
        return Err(Error::Length);
    }
    let mut opened = Key::from_bytes([0; KEY_LENGTH]);
    opened.as_mut_bytes().copy_from_slice(parts.ciphertext);
    parts.decrypt(key, aad, opened.as_mut_bytes())?;
    Ok(opened)
}

/// Sealed bytes cut into their parts, with the commitment checked.
struct Parts<'a> {
    nonce: &'a [u8; NONCE_LENGTH],
    ciphertext: &'a [u8],
    tag: &'a [u8; TAG_LENGTH],
}

impl<'a> Parts<'a> {
    /// Cuts `sealed` into its parts and checks the commitment, in constant time, before anything
    /// is decrypted.
    fn check(key: &Key, aad: &[u8], sealed: &'a [u8]) -> Result<Self, Error> {
        if sealed.len() < SEAL_OVERHEAD {
            return Err(Error::TooShort);
        }
        let (nonce, rest) = sealed
            .split_first_chunk::<NONCE_LENGTH>()
            .ok_or(Error::TooShort)?;
        let (stored_commitment, rest) = rest.split_at(COMMITMENT_LENGTH);
        let (ciphertext, tag) = rest
            .split_last_chunk::<TAG_LENGTH>()
            .ok_or(Error::TooShort)?;
        commitment_mac(key, nonce, aad)
            .verify_slice(stored_commitment)
            .map_err(|_| Error::Commitment)?;
        Ok(Self {
            nonce,
            ciphertext,
            tag,
        })
    }

    /// Decrypts `buffer`, which holds a copy of the ciphertext, in place. The tag is checked
    /// before anything is decrypted; on failure `buffer` still holds the ciphertext.
    fn decrypt(&self, key: &Key, aad: &[u8], buffer: &mut [u8]) -> Result<(), Error> {
        cipher(key)
            .decrypt_inout_detached(
                &XNonce::from(*self.nonce),
                aad,
                buffer.into(),
                &Tag::from(*self.tag),
            )
            .map_err(|_| Error::Tag)
    }
}

/// The cipher under `derive(key, "seal-encrypt", "")`.
fn cipher(key: &Key) -> XChaCha20Poly1305 {
    let encrypt_key = derive(key.as_bytes(), DeriveLabel::SealEncrypt, &[]);
    // Borrowed, not copied, so that no copy of the key outlives `encrypt_key`.
    XChaCha20Poly1305::new(<&chacha20poly1305::Key>::from(encrypt_key.as_bytes()))
}

/// `HMAC-SHA-256(derive(key, "seal-commit", ""), nonce || aad)`.
fn commitment(key: &Key, nonce: &[u8], aad: &[u8]) -> [u8; COMMITMENT_LENGTH] {
    commitment_mac(key, nonce, aad)
        .finalize()
        .into_bytes()
        .into()
}

/// The commitment's MAC, given the nonce and the associated data, not yet finalized.
fn commitment_mac(key: &Key, nonce: &[u8], aad: &[u8]) -> Hmac<Sha256> {
    let commit_key = derive(key.as_bytes(), DeriveLabel::SealCommit, &[]);
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(commit_key.as_bytes())
        .expect("HMAC takes a key of any length");
    mac.update(nonce);
    mac.update(aad);
    mac
}
