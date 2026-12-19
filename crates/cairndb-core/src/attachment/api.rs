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

pub use super::content::{Downloaded, MAX_PART_BYTES, StoredContent};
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

/// Starts, or goes on with, downloading the stream at `address` of `length` bytes, and
/// returns how many of its bytes, from the start, the device holds (`spec/sync.md` section
/// 7.10). The stream counts as whole only once [`download_part`] has checked it against its
/// address.
///
/// # Errors
///
/// `notFound` if no record shows content at `address`; `invalidValue` if the device store
/// holds it at another length; `storage` if SQLite fails.
pub fn download_begin(db: &Database, address: &[u8; 32], length: u64) -> Result<u64> {
    db.content_download_begin(address, length)
}

/// Adds 1 byte to [`MAX_PART_BYTES`] downloaded at `offset`, where the bytes held end. The
/// part that ends the stream checks the whole stream's SHA-256 against `address` first: on a
/// mismatch every part is removed.
///
/// # Errors
///
/// `invalidValue` for a part of another size, or bytes that do not start where the bytes
/// held end or go past the stream's length; `notFound` if no download of it was begun;
/// `storage` if SQLite fails.
pub fn download_part(
    db: &Database,
    address: &[u8; 32],
    offset: u64,
    bytes: &[u8],
) -> Result<Downloaded> {
    db.content_download_part(address, offset, bytes)
}

/// Removes what an unfinished download holds of the stream at `address`; does nothing to
/// other content.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn download_drop(db: &Database, address: &[u8; 32]) -> Result<()> {
    db.content_download_drop(address)
}

/// The addresses and stream lengths of the content to upload, oldest first: content this
/// device prepared, that a committed write of a collection that syncs names, and that the
/// remote store is not known to hold; at most `limit` of them.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn to_upload(db: &Database, limit: usize) -> Result<Vec<([u8; 32], u64)>> {
    db.content_to_upload(limit)
}

/// The remote store holds the stream at `address` whole.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn uploaded(db: &Database, address: &[u8; 32]) -> Result<()> {
    db.content_uploaded(address)
}

/// Asks sync to download the stream of `attachment` (`spec/sync.md` section 7.10): a read
/// found its content is not on the device. Sync takes the request with [`take_wanted`].
pub fn want_download(db: &Database, attachment: &AttachmentManifest) {
    db.transfers
        .borrow_mut()
        .wanted
        .insert(attachment.address, attachment.length);
}

/// The downloads reads asked for since the last call, by address with the stream's length.
pub fn take_wanted(db: &Database) -> Vec<([u8; 32], u64)> {
    std::mem::take(&mut db.transfers.borrow_mut().wanted)
        .into_iter()
        .collect()
}

/// The attachments records show with content at `address`, as (collection, key, attachment
/// id): one lookup in the address index of `cairn_attachments`, for telling the app which
/// attachments a transfer was about.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn shown_at(db: &Database, address: &[u8; 32]) -> Result<Vec<(String, String, String)>> {
    db.content_shown_at(address)
}

/// Marks the stream at `address` of `length` bytes as missing from the remote store
/// (`missing`), or found again: a download found the store does not hold it, holds it at
/// another size, or holds wrong bytes. The mark is per length, since two attachments may
/// name one address with two lengths, and only one can be right. It lasts until the
/// database closes or a download of it ends.
pub fn mark_missing(db: &Database, address: &[u8; 32], length: u64, missing: bool) {
    let mut transfers = db.transfers.borrow_mut();
    if missing {
        transfers.missing.insert((*address, length));
    } else {
        transfers.missing.remove(&(*address, length));
    }
}

/// Sets whether sync can download now (its host runs, has a session, and its last download
/// reached the relay); while it cannot, a read of content not held fails with `offline`.
pub fn set_reachable(db: &Database, reachable: bool) {
    db.transfers.borrow_mut().reachable = reachable;
}

/// Whether sync can download now, as its host last said.
#[must_use]
pub fn is_reachable(db: &Database) -> bool {
    db.transfers.borrow().reachable
}

/// Whether a download found the stream at `address` of `length` bytes missing from the
/// remote store.
#[must_use]
pub fn is_missing(db: &Database, address: &[u8; 32], length: u64) -> bool {
    db.transfers.borrow().missing.contains(&(*address, length))
}

/// Whether the database syncs: it has a sync id, so content not on the device may be in the
/// remote store.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn syncs(db: &Database) -> Result<bool> {
    super::content::syncs(db)
}

/// Whether the stream at `address` waits to be uploaded: the database syncs, this device
/// prepared it, a committed write of a collection that syncs names it, and the remote store
/// is not known to hold it.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn uploading(db: &Database, address: &[u8; 32]) -> Result<bool> {
    Ok(super::content::syncs(db)? && db.content_uploading(address)?)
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
