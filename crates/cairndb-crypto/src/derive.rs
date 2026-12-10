//! Key derivation (`spec/encryption.md` section 3): HKDF-SHA-256 with an empty salt and a label.

use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::Zeroize;

use crate::key::{KEY_LENGTH, Key};

/// The labels of `derive`, one per purpose (`spec/encryption.md` section 3).
///
/// Each label is used with one fixed length of context, which its documentation names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeriveLabel {
    /// The 32-byte recovery root from a 16-byte one. No context.
    RootFrom16,
    /// The identity's Ed25519 private key (seed), from the recovery root. No context.
    IdentityEd25519,
    /// The identity's ML-DSA-65 seed, from the recovery root. No context.
    IdentityMldsa65,
    /// The identity's X-Wing private key, from the recovery root. No context.
    IdentityXwing,
    /// The key of an epoch's batches, from a database key. Context: sync id, epoch (`u32`).
    BatchKey,
    /// An epoch's key check value, from a database key. Context: sync id, epoch (`u32`).
    DatabaseKeyCheck,
    /// Reserved for backups, from a database key. Context: sync id, epoch (`u32`).
    BackupKey,
    /// The key of an epoch's reports, from a database key. Context: sync id, epoch (`u32`).
    ReportKey,
    /// The attachment key of a snapshot's content, from a database key. Context: sync id,
    /// epoch (`u32`), snapshot id.
    SnapshotKey,
    /// A pairing mailbox id (its first 16 bytes), from a pairing secret. No context.
    PairingMailbox,
    /// The MAC key of a scanned pairing code's slots, from a pairing secret. No context.
    PairingMac,
    /// The key that seals pages and WAL frames, from a file key. Context: file id.
    FilePages,
    /// The key file's key check value, from a file key. Context: file id.
    FileKeyCheck,
    /// The key that MACs each copy of the key file, from a file key. Context: file id.
    KeyFileMac,
    /// The key that seals the file key in a key slot, from what unlocks the slot. Context:
    /// file id, slot id.
    SlotKey,
    /// The cipher key of the committed seal, from an object key. No context.
    SealEncrypt,
    /// The commitment key of the committed seal, from an object key. No context.
    SealCommit,
    /// The cipher key of an attachment's stream, from an attachment key. No context.
    StreamEncrypt,
    /// The commitment key of an attachment's stream, from an attachment key. No context.
    StreamCommit,
}

impl DeriveLabel {
    /// The label's text, as it appears in the HKDF info.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RootFrom16 => "root-from-16",
            Self::IdentityEd25519 => "identity-ed25519",
            Self::IdentityMldsa65 => "identity-mldsa65",
            Self::IdentityXwing => "identity-xwing",
            Self::BatchKey => "batch-key",
            Self::DatabaseKeyCheck => "database-key-check",
            Self::BackupKey => "backup-key",
            Self::ReportKey => "report-key",
            Self::SnapshotKey => "snapshot-key",
            Self::PairingMailbox => "pairing-mailbox",
            Self::PairingMac => "pairing-mac",
            Self::FilePages => "file-pages",
            Self::FileKeyCheck => "file-key-check",
            Self::KeyFileMac => "key-file-mac",
            Self::SlotKey => "slot-key",
            Self::SealEncrypt => "seal-encrypt",
            Self::SealCommit => "seal-commit",
            Self::StreamEncrypt => "stream-encrypt",
            Self::StreamCommit => "stream-commit",
        }
    }

    /// The one length of context this label is used with, in bytes (`spec/encryption.md`
    /// section 3): sync id 16, epoch 4, snapshot id 16, file id 16, slot id 8.
    #[must_use]
    pub fn context_length(self) -> usize {
        match self {
            Self::RootFrom16
            | Self::IdentityEd25519
            | Self::IdentityMldsa65
            | Self::IdentityXwing
            | Self::PairingMailbox
            | Self::PairingMac
            | Self::SealEncrypt
            | Self::SealCommit
            | Self::StreamEncrypt
            | Self::StreamCommit => 0,
            Self::FilePages | Self::FileKeyCheck | Self::KeyFileMac => 16,
            Self::BatchKey | Self::DatabaseKeyCheck | Self::BackupKey | Self::ReportKey => 20,
            Self::SlotKey => 24,
            Self::SnapshotKey => 36,
        }
    }
}

/// `derive(key, label, context)`: HKDF-SHA-256 with an empty salt, input key `key`, info
/// `"cairndb/s1/" || label || 0x00 || context`, and 32 bytes of output.
///
/// # Panics
///
/// When `context` is not [`DeriveLabel::context_length`] bytes: each label has one length of
/// context, so that two uses never give the same info. A wrong length is a bug in the caller.
#[must_use]
pub fn derive(key: &[u8], label: DeriveLabel, context: &[u8]) -> Key {
    assert_eq!(
        context.len(),
        label.context_length(),
        "the context of {label:?} is {} bytes",
        label.context_length()
    );
    // Extract, then wipe the pseudorandom key: it would give every key derived from `key`.
    let (mut prk, hkdf) = Hkdf::<Sha256>::extract(None, key);
    prk.as_mut_slice().zeroize();
    let mut output = Key::from_bytes([0; KEY_LENGTH]);
    hkdf.expand_multi_info(
        &[b"cairndb/s1/", label.as_str().as_bytes(), &[0], context],
        output.as_mut_bytes(),
    )
    .expect("HKDF-SHA-256 gives up to 8,160 bytes, so 32 never fails");
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_family = "wasm")]
    use wasm_bindgen_test::wasm_bindgen_test as test;

    // `snapshot-key` has no vector yet; this pins its text and context.
    #[test]
    fn the_snapshot_label() {
        assert_eq!(DeriveLabel::SnapshotKey.as_str(), "snapshot-key");
        assert_eq!(DeriveLabel::SnapshotKey.context_length(), 16 + 4 + 16);
    }

    #[test]
    #[should_panic(expected = "the context of BatchKey is 20 bytes")]
    fn a_context_of_another_length_is_a_bug() {
        let _ = derive(&[1; 32], DeriveLabel::BatchKey, &[0; 16]);
    }
}
