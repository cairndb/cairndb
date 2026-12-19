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

pub use super::content::{MAX_PART_BYTES, StoredContent};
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
pub fn insert<M: std::borrow::Borrow<AttachmentManifest>>(
    tx: &mut Transaction<'_>,
    collection: &str,
    record: &BTreeMap<String, Value>,
    attachments: &BTreeMap<String, M>,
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

/// Prepared content in the device store, by its local number (`spec/storage.md` section
/// 15.2). It names nothing outside this database and this device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContentId(pub(crate) i64);

/// Checks content to prepare for `collection` as a put of it will be checked: the collection
/// turns attachments on, the media type fits, and `size` is at most its `maxSize`.
///
/// # Errors
///
/// `invalidValue` if there is no such collection, or one of these does not hold.
pub fn check_prepare(db: &Database, collection: &str, media_type: &str, size: u64) -> Result<()> {
    let view = db.view(collection)?;
    super::write::check_content(super::write::settings(&view)?, media_type, size)
}

/// Checks that `collection` exists and turns attachments on.
///
/// # Errors
///
/// `invalidValue` if not.
pub fn check_collection(db: &Database, collection: &str) -> Result<()> {
    let view = db.view(collection)?;
    super::write::settings(&view).map(|_| ())
}

/// Starts preparing a stream of `length` bytes in the device store, in a SQLite transaction of
/// its own: outside any app transaction.
///
/// # Errors
///
/// `invalidValue` for a length above 2^63; `storage` if SQLite fails (also inside an open
/// SQLite transaction).
pub fn prepare_begin(db: &Database, length: u64) -> Result<ContentId> {
    db.content_begin(length).map(ContentId)
}

/// Adds the next 1 byte to [`MAX_PART_BYTES`] of a stream being prepared, in a SQLite
/// transaction of its own.
///
/// # Errors
///
/// `invalidValue` for a part of another size, or bytes past the stream's length or after it
/// ended; `notFound` for content that is not in the device store.
pub fn prepare_part(db: &Database, content: ContentId, bytes: &[u8]) -> Result<()> {
    db.content_append(content.0, bytes)
}

/// Ends a stream being prepared: every byte is held, and `address` is the stream's SHA-256.
///
/// # Errors
///
/// `invalidValue` if the stream is not whole, or ended already; `notFound` as
/// [`prepare_part`].
pub fn prepare_end(db: &Database, content: ContentId, address: &[u8; 32]) -> Result<()> {
    db.content_finish(content.0, address)
}

/// Removes prepared content `content` with `address` (or with none yet) that no committed
/// write names; does nothing to content one names, or to content of another address.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn discard(db: &Database, content: ContentId, address: Option<&[u8; 32]>) -> Result<()> {
    db.content_discard(content.0, address)
}

/// What the device store holds of the stream at `address`, if anything.
///
/// # Errors
///
/// `storage` if SQLite fails, or the row does not fit its form.
pub fn content(db: &Database, address: &[u8; 32]) -> Result<Option<StoredContent>> {
    db.content_state(address)
}

/// Appends to `out` the stream's bytes at `address` from `offset`, up to the end of the part
/// that holds `offset`: nothing past what the device holds.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn read(db: &Database, address: &[u8; 32], offset: u64, out: &mut Vec<u8>) -> Result<()> {
    db.content_read(address, offset, out)
}

/// Removes the device's copy of the stream at `address` if the remote store holds it whole
/// (`spec/storage.md` section 15.2, "Releasing"), and says whether it did.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn release(db: &Database, address: &[u8; 32]) -> Result<bool> {
    db.content_release(address)
}

/// Marks `attachment` as not fitting the stream at its address, until the database closes.
/// The mark is the attachment's, not the address's: another attachment may name the same
/// stream with the right key (`spec/encryption.md` section 10).
pub fn mark_tampered(db: &Database, attachment: &AttachmentManifest) {
    db.tampered.borrow_mut().insert(tamper_mark(attachment));
}

/// Whether a read found `attachment` does not fit the stream at its address, since the
/// database opened.
#[must_use]
pub fn is_tampered(db: &Database, attachment: &AttachmentManifest) -> bool {
    db.tampered.borrow().contains(&tamper_mark(attachment))
}

/// What the tampered set holds of an attachment: a SHA-256 of all that a read checks, so the
/// set holds no key.
fn tamper_mark(attachment: &AttachmentManifest) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::new()
        .chain_update(attachment.address)
        .chain_update(attachment.key.as_bytes())
        .chain_update(attachment.size.to_be_bytes())
        .chain_update(attachment.hash)
        .chain_update(attachment.length.to_be_bytes())
        .finalize()
        .into()
}

/// Whether the device store holds the prepared content `content` whole, with `address`: what
/// a put of it needs. Content of another database, or removed since (the database opened
/// again), is not held.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn is_prepared(tx: &Transaction<'_>, content: ContentId, address: &[u8; 32]) -> Result<bool> {
    tx.db.content_is_prepared(content.0, address)
}

/// Whether a write of the log, committed or in `tx`, names `address`: a prepared attachment is
/// put by one write only.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn is_named(tx: &Transaction<'_>, address: &[u8; 32]) -> Result<bool> {
    tx.db.is_named(address)
}
