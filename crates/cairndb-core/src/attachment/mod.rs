//! Attachments as the change log holds them (`spec/storage.md` section 15.2,
//! `spec/data-model.md` section 4.1): an attachment's metadata, its CBOR, and the checks on ids,
//! media types and stream lengths.
//!
//! The core keeps attachment changes in the log and merges them, whether or not the app uses
//! attachments. Their content, its encryption and its transfer belong to the attachments add-on.

#[cfg(feature = "attachments")]
pub mod api;
#[cfg_attr(
    not(feature = "attachments"),
    allow(dead_code, reason = "only the add-on's calls use it")
)]
mod content;
#[cfg(test)]
mod content_tests;
#[cfg(feature = "attachments")]
mod damaged;
#[cfg(feature = "attachments")]
mod not_held;
#[cfg(test)]
mod not_held_tests;
#[cfg_attr(
    not(feature = "attachments"),
    allow(dead_code, reason = "only the add-on's calls use it")
)]
mod read;
mod stream_length;
#[cfg(test)]
mod tests;
#[cfg(feature = "attachments")]
pub(crate) mod transfers;
#[cfg(test)]
mod transfers_tests;
#[cfg_attr(
    not(feature = "attachments"),
    allow(dead_code, reason = "only the add-on's calls use it")
)]
mod unused;
#[cfg(test)]
mod unused_tests;
#[cfg_attr(
    not(feature = "attachments"),
    allow(dead_code, reason = "only the add-on's calls use it")
)]
mod write;

use std::fmt;

use zeroize::Zeroizing;

pub(crate) use content::address_of;
pub(crate) use read::any_conflict;
#[cfg(feature = "attachments")]
pub(crate) use read::info;
pub(crate) use stream_length::length_allowed;
pub(crate) use unused::{left_use, named_out_of_use};

use crate::encoding::cbor::{Encoder, Item};
use crate::error::{ErrorKind, Result, err};

/// The largest content an attachment can have: 4 GiB (`spec/data-model.md` section 4.1).
pub const MAX_ATTACHMENT_SIZE: u64 = 1 << 32;

/// The most bytes an attachment id holds.
pub(crate) const MAX_ID_BYTES: usize = 255;

/// One attachment as the log holds it: what the app sees (media type, size, hash) and what
/// only the core and the attachments add-on see (key, address, stream length).
///
/// The key, the address and the length never reach the app (`spec/data-model.md` section
/// 4.1). Its `Debug` form leaves the key out. It is not `Clone`, so that its key is not copied
/// by accident; compare two with [`AttachmentManifest::same_content`].
pub struct AttachmentManifest {
    /// The media type, as the app gave it.
    pub media_type: String,
    /// The content's length in bytes.
    pub size: u64,
    /// The SHA-256 of the content.
    pub hash: [u8; 32],
    /// The attachment key.
    pub key: AttachmentKey,
    /// The SHA-256 of the encrypted stream: where a store keeps it.
    pub address: [u8; 32],
    /// The encrypted stream's length in bytes.
    pub length: u64,
}

impl fmt::Debug for AttachmentManifest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachmentManifest")
            .field("media_type", &self.media_type)
            .field("size", &self.size)
            .field("length", &self.length)
            .finish_non_exhaustive()
    }
}

impl AttachmentManifest {
    /// Its CBOR as the log holds it: `[mediaType, size, hash, key, address, length]`.
    #[must_use]
    pub fn to_cbor(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        e.array(6);
        e.text(&self.media_type);
        e.unsigned(self.size);
        e.bytes(&self.hash);
        e.bytes(self.key.as_bytes());
        e.bytes(&self.address);
        e.unsigned(self.length);
        e.into_bytes()
    }

    /// Reads an attachment from its decoded CBOR, if it has the form and values of
    /// `spec/storage.md` section 15.2 (check 3 of a received one).
    pub(crate) fn from_item(item: &Item) -> Option<Self> {
        let Item::Array(parts) = item else {
            return None;
        };
        let [
            Item::Text(media_type),
            Item::Unsigned(size),
            Item::Bytes(hash),
            Item::Bytes(key),
            Item::Bytes(address),
            Item::Unsigned(length),
        ] = parts.as_slice()
        else {
            return None;
        };
        let manifest = Self {
            media_type: media_type.clone(),
            size: *size,
            hash: hash.as_slice().try_into().ok()?,
            key: AttachmentKey::copy_from(key.as_slice().try_into().ok()?),
            address: address.as_slice().try_into().ok()?,
            length: *length,
        };
        (media_type_fits(&manifest.media_type)
            && manifest.size <= MAX_ATTACHMENT_SIZE
            && length_allowed(manifest.size, manifest.length))
        .then_some(manifest)
    }

    /// Reads an attachment the log holds, from its CBOR.
    pub(crate) fn from_cbor(bytes: &[u8]) -> Option<Self> {
        Self::from_item(&crate::encoding::cbor::decode(bytes).ok()?)
    }

    /// Reads an attachment change's value as the log holds it: `None` for a removal (CBOR
    /// `null`). A value of neither form is `storage`: the log was checked when it was written.
    pub(crate) fn from_stored(bytes: &[u8]) -> Result<Option<Self>> {
        if bytes == NULL {
            return Ok(None);
        }
        Self::from_cbor(bytes).map(Some).ok_or_else(|| {
            crate::error::Error::new(
                ErrorKind::Storage,
                "the change log holds an attachment that does not fit its form",
            )
        })
    }

    /// Whether two puts are equal (`spec/merge-rules.md` section 5.7): the same media type,
    /// size and hash, whatever their keys and addresses.
    #[must_use]
    pub fn same_content(&self, other: &Self) -> bool {
        self.media_type == other.media_type && self.size == other.size && self.hash == other.hash
    }
}

/// An attachment key: 32 bytes, wiped when dropped, never copied by `Clone`, and left out of
/// `Debug`.
pub struct AttachmentKey(Zeroizing<[u8; 32]>);

impl AttachmentKey {
    /// A key with a copy of these bytes, made in place in memory that is wiped, with no
    /// separate array of them left behind on the way (moving the key may still copy it).
    #[must_use]
    pub fn copy_from(bytes: &[u8; 32]) -> Self {
        let mut key = Self(Zeroizing::new([0; 32]));
        key.0.copy_from_slice(bytes);
        key
    }

    /// Its bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for AttachmentKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AttachmentKey(..)")
    }
}

/// CBOR `null`: the value of a removal.
pub(crate) const NULL: [u8; 1] = [0xf6];

/// Whether two attachment changes are equal (`spec/merge-rules.md` sections 5.7 and 10): two
/// puts of the same content, or two removals.
pub(crate) fn same_change(a: Option<&AttachmentManifest>, b: Option<&AttachmentManifest>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.same_content(b),
        (None, None) => true,
        _ => false,
    }
}

/// Whether a media type has the form of `spec/data-model.md` section 4.1: 3 to 255 characters
/// from U+0020 to U+007E, with a `/`.
pub(crate) fn media_type_fits(media_type: &str) -> bool {
    (3..=255).contains(&media_type.len())
        && media_type.bytes().all(|b| (0x20..=0x7e).contains(&b))
        && media_type.contains('/')
}

/// Checks an attachment id: 1 to 255 bytes of UTF-8, without U+0000.
pub(crate) fn check_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > MAX_ID_BYTES || id.contains('\0') {
        return err(
            ErrorKind::InvalidValue,
            "an attachment id is 1 to 255 bytes, without U+0000",
        );
    }
    Ok(())
}
