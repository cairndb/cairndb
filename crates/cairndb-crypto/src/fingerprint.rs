//! Fingerprints of public keys (`spec/encryption.md` section 4.3).

use sha2::{Digest, Sha256};

/// The length of an Ed25519 public key, in bytes.
pub const ED25519_PUBLIC_KEY_LENGTH: usize = 32;
/// The length of an ML-DSA-65 public key, in bytes.
pub const MLDSA65_PUBLIC_KEY_LENGTH: usize = 1952;
/// The length of an X-Wing public key, in bytes.
pub const XWING_PUBLIC_KEY_LENGTH: usize = 1216;

/// The fingerprint of a device's or the identity's public keys:
/// `SHA-256("cairndb/s1/key-fingerprint" || 0x00 || ed25519 || mldsa65 || xwing)`.
#[must_use]
pub fn fingerprint(
    ed25519: &[u8; ED25519_PUBLIC_KEY_LENGTH],
    mldsa65: &[u8; MLDSA65_PUBLIC_KEY_LENGTH],
    xwing: &[u8; XWING_PUBLIC_KEY_LENGTH],
) -> [u8; 32] {
    Sha256::new()
        .chain_update("cairndb/s1/key-fingerprint")
        .chain_update([0])
        .chain_update(ed25519)
        .chain_update(mldsa65)
        .chain_update(xwing)
        .finalize()
        .into()
}
