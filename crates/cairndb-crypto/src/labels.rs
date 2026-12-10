//! The labels of signed messages and labelled hashes (`spec/encryption.md` section 3.1).

use sha2::{Digest, Sha256};

/// The labels that start signed messages, one per use. A signed message is the label, a zero
/// byte and the signed fields; the ML-DSA signature takes the label as its context string.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SignatureLabel {
    /// Signs a batch.
    Batch,
    /// Signs a grant.
    Grant,
    /// Signs a device list entry.
    DeviceList,
    /// Signs a login to a relay.
    Login,
    /// Signs a report.
    Report,
    /// Signs a snapshot header.
    Snapshot,
}

impl SignatureLabel {
    /// The label's whole text, `"cairndb/s1/"` included, as the spec writes it and as a
    /// signature takes it. (The labels of `derive` and of [`labelled_hash`] are the part after
    /// `"cairndb/s1/"`, which those functions add.)
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Batch => "cairndb/s1/batch",
            Self::Grant => "cairndb/s1/grant",
            Self::DeviceList => "cairndb/s1/device-list",
            Self::Login => "cairndb/s1/login",
            Self::Report => "cairndb/s1/report",
            Self::Snapshot => "cairndb/s1/snapshot",
        }
    }
}

/// The labels of [`labelled_hash`], one per use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HashLabel {
    /// A device's id from its fingerprint.
    DeviceId,
    /// A typed pairing code's commitment.
    PairingCommit,
    /// A typed pairing code.
    PairingCode,
}

impl HashLabel {
    /// The label's text, without the `"cairndb/s1/"` that the hash puts before it.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeviceId => "device-id",
            Self::PairingCommit => "pairing-commit",
            Self::PairingCode => "pairing-code",
        }
    }
}

/// The labelled hash `H(label, x)` = `SHA-256("cairndb/s1/" || label || 0x00 || x)`.
#[must_use]
pub fn labelled_hash(label: HashLabel, x: &[u8]) -> [u8; 32] {
    Sha256::new()
        .chain_update("cairndb/s1/")
        .chain_update(label.as_str())
        .chain_update([0])
        .chain_update(x)
        .finalize()
        .into()
}

/// The challenge of a key slot whose key the platform keeps (`spec/encryption.md` section 5.1):
/// `SHA-256("cairndb/s1/slot-challenge" || 0x00 || file id || slot id)`.
#[must_use]
pub fn slot_challenge(file_id: &[u8; 16], slot_id: &[u8; 8]) -> [u8; 32] {
    Sha256::new()
        .chain_update("cairndb/s1/slot-challenge")
        .chain_update([0])
        .chain_update(file_id)
        .chain_update(slot_id)
        .finalize()
        .into()
}
