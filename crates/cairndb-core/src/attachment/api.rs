//! The core's calls for the attachments add-on (`spec/data-model.md` section 4.1,
//! `spec/storage.md` section 15.2), with the core's `attachments` feature.
//!
//! **For the attachments add-on only.** They take and give an attachment's key, address and
//! stream length, which never reach the app: the facade does not re-export this module, and its
//! add-on gives apps the calls of `spec/data-model.md` section 4.1 on top of these. They are free
//! functions, not methods of [`Database`] or [`Transaction`], so that the names the spec gives
//! the app stay free and these calls are not reachable through the facade's `Database`.

use std::collections::BTreeMap;

use crate::error::Result;
use crate::value::Value;
use crate::{Database, Transaction};

pub use super::read::{AttachmentConflict, AttachmentInfo, AttachmentVersion};
pub use super::stream_length::stream_length;
pub use super::write::AttachmentChoice;
pub use super::{AttachmentKey, AttachmentManifest, MAX_ATTACHMENT_SIZE};

/// Inserts a record with attachments, and returns its key. `attachments` maps each attachment
/// id to the attachment to put.
///
/// # Errors
///
/// As [`Transaction::insert`], and `invalidValue` if the collection does not turn attachments
/// on, or an id or attachment does not fit (`spec/data-model.md` section 4.1).
pub fn insert(
    tx: &mut Transaction<'_>,
    collection: &str,
    record: &BTreeMap<String, Value>,
    attachments: &BTreeMap<String, AttachmentManifest>,
) -> Result<String> {
    tx.insert_with_attachments(collection, record, attachments)
}

/// Puts an attachment on a record that exists, under `id`, or under a new `UUIDv7` when `id` is
/// `None`, replacing the one with that id. Returns the id.
///
/// # Errors
///
/// - `notFound` if the record does not exist;
/// - `invalidValue` if the collection does not turn attachments on, the id is not 1 to 255
///   bytes without U+0000, the media type does not fit, the size is above the collection's
///   `maxSize`, or the stream length is not one the size allows.
pub fn put(
    tx: &mut Transaction<'_>,
    collection: &str,
    key: &str,
    id: Option<&str>,
    attachment: &AttachmentManifest,
) -> Result<String> {
    tx.put_attachment(collection, key, id, attachment)
}

/// Removes an attachment. With an open conflict on it, this closes the conflict.
///
/// # Errors
///
/// - `notFound` if the record does not exist, or shows no attachment `id` and has no open
///   conflict on it;
/// - `invalidValue` if the collection does not turn attachments on.
pub fn remove(tx: &mut Transaction<'_>, collection: &str, key: &str, id: &str) -> Result<()> {
    tx.remove_attachment(collection, key, id)
}

/// Resolves an attachment's conflict (`spec/merge-rules.md` section 7) with one of its
/// versions, a new attachment, or none.
///
/// # Errors
///
/// - `noConflict` if the attachment has no open conflict on this device;
/// - `notFound` if the record does not exist, or a version names a write that is not one of the
///   conflict's versions;
/// - `invalidValue` as [`put`] for a new attachment.
pub fn resolve(
    tx: &mut Transaction<'_>,
    collection: &str,
    key: &str,
    id: &str,
    choice: AttachmentChoice<'_>,
) -> Result<()> {
    tx.resolve_attachment(collection, key, id, choice)
}

/// The attachments a record shows, in order of id: each one's id, media type, size and hash.
/// An attachment in conflict shows its latest version, or nothing when that is a removal.
///
/// # Errors
///
/// `notFound` if the record does not exist; `invalidValue` if there is no such collection.
pub fn attachments(db: &Database, collection: &str, key: &str) -> Result<Vec<AttachmentInfo>> {
    db.attachments(collection, key)
}

/// A record's open attachment conflicts, by attachment id (`spec/merge-rules.md` section 5.7).
///
/// # Errors
///
/// As [`attachments`].
pub fn conflicts(
    db: &Database,
    collection: &str,
    key: &str,
) -> Result<BTreeMap<String, AttachmentConflict>> {
    db.attachment_conflicts(collection, key)
}

/// The attachment a record shows under `id`, then every current version equal to it, the latest
/// first: the contents a read may use, in the order it tries them (`spec/storage.md`
/// section 15.2).
///
/// # Errors
///
/// `notFound` if the record does not exist or shows no attachment of that id; `invalidValue` if
/// there is no such collection.
pub fn manifests(
    db: &Database,
    collection: &str,
    key: &str,
    id: &str,
) -> Result<Vec<AttachmentManifest>> {
    db.attachment_manifests(collection, key, id)
}
