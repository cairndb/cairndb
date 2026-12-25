//! The core's calls for the attachments add-on (`spec/data-model.md` section 4.1,
//! `spec/storage.md` section 15.2), with the core's `attachments` feature.
//!
//! **For the attachments add-on only.** They take and give an attachment's key, address and
//! stream length, which never reach the app: the facade does not re-export this module, and its
//! add-on gives apps the calls of `spec/data-model.md` section 4.1 on top of these. They are free
//! functions, not methods of [`Database`] or [`Transaction`], so that the names the spec gives
//! the app stay free and these calls are not reachable through the facade's `Database`.

use std::collections::BTreeMap;

use crate::error::{ErrorKind, Result, err};
use crate::platform::DeviceId;
use crate::value::Value;
use crate::{Database, Transaction};

pub use super::content::{Downloaded, MAX_PART_BYTES, StoredContent};
pub use super::not_held::{AttachmentPlace, NotHeldPage};
pub use super::read::{AttachmentConflict, AttachmentInfo, AttachmentVersion};
pub use super::stream_length::stream_length;
pub use super::unused::DroppedPage;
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

/// Each attachment a record shows, in order of id, with what [`manifests`] gives for it, from one
/// read of the record: for a list, where a [`manifests`] of each would look the record up again
/// every time.
///
/// # Errors
///
/// As [`attachments`].
pub fn all_manifests(
    db: &Database,
    collection: &str,
    key: &str,
) -> Result<Vec<(AttachmentInfo, Vec<AttachmentManifest>)>> {
    Ok(db
        .all_attachment_manifests(collection, key)?
        .into_iter()
        .map(|(id, manifests)| (super::read::info(&id, &manifests[0]), manifests))
        .collect())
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
    // Without a remote store, a copy it once held cannot be downloaded again.
    Ok(super::content::has_store(db)? && db.content_release(address)?)
}

/// Whether the bytes the device store holds of the stream at `address`, held whole, are what the
/// address says. If not, they stay, but they are [damaged](is_damaged) until the database closes
/// or good ones are downloaded: a download of the stream keeps those beside them, and they take
/// their place once they are whole and match the address.
///
/// # Errors
///
/// `notFound` if the device store does not hold it whole; `storage` if SQLite fails.
pub fn check_stored(db: &Database, address: &[u8; 32]) -> Result<bool> {
    db.content_check(address)
}

/// Whether [`check_stored`] found the content at `address` damaged.
#[must_use]
pub fn is_damaged(db: &Database, address: &[u8; 32]) -> bool {
    db.content_is_damaged(address)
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
    if let Some(stored) = db.replacement_begin(address, length)? {
        return Ok(stored);
    }
    db.content_download_begin(address, length)
}

/// Adds 1 byte to [`MAX_PART_BYTES`] downloaded at `offset`, where the bytes held end, of the
/// stream of `length` bytes, once the remote store said that it holds a blob of that length.
/// The first part replaces what is held of an unfinished download at another length. The part
/// that ends the stream checks the whole stream's SHA-256 against `address` first: on a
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
    length: u64,
    offset: u64,
    bytes: &[u8],
) -> Result<Downloaded> {
    if let Some(done) = db.replacement_part(address, length, offset, bytes)? {
        return replaced(db, address, done);
    }
    db.content_download_part(address, length, offset, bytes)
}

/// Puts the good bytes of [damaged](is_damaged) content in their place when they came whole and
/// the storage failed to do that in [`download_part`]; `None` when there is nothing to do.
///
/// # Errors
///
/// `storage` or `storageFull` if SQLite fails again: the good bytes stay for the next call.
pub fn download_finish(
    db: &Database,
    address: &[u8; 32],
    length: u64,
) -> Result<Option<Downloaded>> {
    db.replacement_finish(address, length)?
        .map(|done| replaced(db, address, done))
        .transpose()
}

fn replaced(db: &Database, address: &[u8; 32], done: Downloaded) -> Result<Downloaded> {
    if done == Downloaded::Whole {
        forget_tampered(db, address)?;
    }
    Ok(done)
}

/// Forgets which attachments that name `address` a read found tampered: it read damaged bytes,
/// and there are others now.
fn forget_tampered(db: &Database, address: &[u8; 32]) -> Result<()> {
    let values = db
        .conn
        .prepare_cached("SELECT value FROM cairn_attachment_changes WHERE address = ?1")?
        .query_map([&address[..]], |r| r.get::<_, Vec<u8>>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for value in values {
        if let Ok(Some(attachment)) = AttachmentManifest::from_stored(&value) {
            db.tampered.borrow_mut().remove(&tamper_mark(&attachment));
        }
    }
    Ok(())
}

/// Removes what an unfinished download holds of the stream at `address` of `length` bytes;
/// does nothing to other content.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn download_drop(db: &Database, address: &[u8; 32], length: u64) -> Result<()> {
    db.end_replacement(address)?;
    db.content_download_drop(address, length)
}

/// The addresses and stream lengths of the content to upload, oldest first: content this
/// device prepared, that a committed write of a collection that syncs names, and that the
/// remote store is not known to hold; at most `limit` of them.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn to_upload(db: &Database, limit: usize) -> Result<Vec<([u8; 32], u64)>> {
    if !super::content::has_store(db)? {
        return Ok(Vec::new());
    }
    db.content_to_upload(limit)
}

/// Content that records show and the device does not hold, for the sync option
/// `attachmentDownload`: among the next `scan` such attachments after `after`, in collections
/// that sync, the streams of those whose content is at most `up_to` bytes.
///
/// # Errors
///
/// `storage` if SQLite fails, or a value of the log does not fit its form.
pub fn not_held(
    db: &Database,
    up_to: u64,
    after: Option<&AttachmentPlace>,
    scan: usize,
) -> Result<NotHeldPage> {
    db.content_not_held(up_to, after, scan)
}

/// Whether a write named content the device does not hold since the last call: [`not_held`] may give more.
pub fn take_named(db: &Database) -> bool {
    std::mem::take(&mut db.transfers.borrow_mut().named)
}

/// The addresses whose content is dropped (`spec/sync.md` section 7.10, "Deleting content"),
/// among at most `scan` rows of `cairn_unused` after `after`: out of use, and every write this
/// device holds of every record whose writes name them is in a stable batch, as `stable` gives
/// each device id's last write in one. Content whose deletion was already asked under `keys`
/// is left out. None while this device holds a quarantined transaction; the caller checks the
/// other devices' reports. The page says where the next look goes on.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn dropped(
    db: &Database,
    stable: &BTreeMap<DeviceId, u64>,
    keys: &[u8; 32],
    after: Option<&[u8; 32]>,
    scan: usize,
) -> Result<DroppedPage> {
    db.content_dropped(stable, keys, after, scan)
}

/// The remote store deleted dropped content, or does not hold it: the address leaves
/// `cairn_unused`, and the content the device store. Content in use again is left as it is;
/// returns whether it was not.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn deleted(db: &Database, address: &[u8; 32]) -> Result<bool> {
    db.content_deleted(address)
}

/// The remote store marked dropped content for deletion later, asked under `keys`: the content
/// leaves the device store, and the address stays in `cairn_unused`, to be asked again under
/// other keys. Content in use again is left as it is; returns whether it was not.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn marked(db: &Database, address: &[u8; 32], keys: &[u8; 32]) -> Result<bool> {
    db.content_marked(address, keys)
}

/// Whether sync may still ask the remote store to delete the content at `address`, just
/// before it does: it is dropped, no record uses it again, and this device holds no
/// quarantined transaction.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn still_dropped(db: &Database, address: &[u8; 32]) -> Result<bool> {
    db.content_still_dropped(address)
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
    let mut transfers = db.transfers.borrow_mut();
    let stream = (attachment.address, attachment.length);
    transfers.wanted.insert(stream);
    transfers.failed.remove(&stream);
    transfers.asked.insert(stream);
}

/// Whether the download of the stream of `attachment` was asked for and is not over.
#[must_use]
pub fn is_asked(db: &Database, attachment: &AttachmentManifest) -> bool {
    db.transfers
        .borrow()
        .asked
        .contains(&(attachment.address, attachment.length))
}

/// A download that was asked for is over with nothing downloaded: no record shows the content
/// any more, or the device holds it. A read that still waits asks again.
pub fn download_over(db: &Database, address: &[u8; 32], length: u64) {
    db.transfers.borrow_mut().asked.remove(&(*address, length));
}

/// A download that was asked for is over: this device could not store it (`storageFull`, say).
pub fn download_failed(db: &Database, address: &[u8; 32], length: u64, error: &crate::Error) {
    let mut transfers = db.transfers.borrow_mut();
    transfers.asked.remove(&(*address, length));
    transfers.failed.insert((*address, length), error.clone());
}

/// The error of the last download of the stream of `attachment`, if this device could not
/// store it and it was not asked for since.
#[must_use]
pub fn failure(db: &Database, attachment: &AttachmentManifest) -> Option<crate::Error> {
    let stream = (attachment.address, attachment.length);
    db.transfers.borrow().failed.get(&stream).cloned()
}

/// A new sync host starts: what an earlier one was asked for is asked again by the reads that
/// still wait.
pub fn forget_asked(db: &Database) {
    let mut transfers = db.transfers.borrow_mut();
    transfers.asked.clear();
    transfers.failed.clear();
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
    transfers.asked.remove(&(*address, length));
    transfers.failed.remove(&(*address, length));
    if missing {
        transfers.missing.insert((*address, length));
    } else {
        transfers.missing.remove(&(*address, length));
    }
}

/// Sets whether sync can download now: `host`, a handle the sync host keeps alive while it
/// lives, when it runs, has a session, and its last download reached the relay; `None` when it
/// cannot. While none can, a read of content not held fails with `offline`, also once the host
/// that last said it can is dropped.
pub fn set_reachable(db: &Database, host: Option<std::sync::Weak<()>>) {
    db.transfers.borrow_mut().reachable = host;
}

/// The `paddingMinimum` the database's sync host was last made with (`cairn_meta`
/// `syncPaddingMinimum`, `spec/encryption.md` section 11), if one was: content prepared is
/// padded at least that much.
///
/// # Errors
///
/// `storage` if SQLite fails, or the value kept is not 8 bytes naming an allowed minimum:
/// padding less than sync asked would show more of a file's size.
pub fn padding_minimum(db: &Database) -> Result<Option<u64>> {
    let value: Option<rusqlite::types::Value> = db
        .conn
        .prepare_cached("SELECT value FROM cairn_meta WHERE name = 'syncPaddingMinimum'")?
        .query_row([], |r| r.get(0))
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e),
        })?;
    let Some(value) = value else {
        return Ok(None);
    };
    let bytes = match value {
        rusqlite::types::Value::Blob(bytes) => <[u8; 8]>::try_from(bytes.as_slice()).ok(),
        _ => None,
    };
    match bytes.map(u64::from_be_bytes) {
        // A power of two from 4,096 to 1,048,576 bytes (`spec/encryption.md` section 11).
        Some(minimum) if minimum.is_power_of_two() && (4_096..=1 << 20).contains(&minimum) => {
            Ok(Some(minimum))
        }
        _ => err(
            ErrorKind::Storage,
            "`syncPaddingMinimum` is not an allowed padding minimum",
        ),
    }
}

/// Whether sync can download now, as its host last said, and that host still lives.
#[must_use]
pub fn is_reachable(db: &Database) -> bool {
    db.transfers
        .borrow()
        .reachable
        .as_ref()
        .is_some_and(|host| host.strong_count() > 0)
}

/// Whether a download found the stream at `address` of `length` bytes missing from the
/// remote store.
#[must_use]
pub fn is_missing(db: &Database, address: &[u8; 32], length: u64) -> bool {
    db.transfers.borrow().missing.contains(&(*address, length))
}

/// Whether attachment content has a remote store: the database syncs, and the sync option
/// `attachmentStore` is not `none`. Content not on the device may be in it.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn has_store(db: &Database) -> Result<bool> {
    super::content::has_store(db)
}

/// Whether the stream at `address` waits to be uploaded: there is a remote store, this device
/// prepared it, a committed write of a collection that syncs names it, and the remote store
/// is not known to hold it.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn uploading(db: &Database, address: &[u8; 32]) -> Result<bool> {
    Ok(super::content::has_store(db)? && db.content_uploading(address)?)
}

/// Marks `attachment` as not fitting the stream at its address, until the database closes.
/// The mark is the attachment's, not the address's: another attachment may name the same
/// stream with the right key (`spec/encryption.md` section 10).
pub fn mark_tampered(db: &Database, attachment: &AttachmentManifest) {
    if db.tampered.borrow_mut().insert(tamper_mark(attachment)) {
        db.transfers.borrow_mut().tampered.push(attachment.address);
    }
}

/// The attachments (collection, key, id) a version of which names the stream at `address`
/// and was found tampered by a read in this opening: not those that name the same stream
/// with the right key. A version whose stored value does not read is left out.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn tampered_at(db: &Database, address: &[u8; 32]) -> Result<Vec<(String, String, String)>> {
    let mut statement = db.conn.prepare_cached(
        "SELECT DISTINCT a.collection, a.key, a.id, c.value FROM cairn_attachments a
         JOIN cairn_attachment_changes c ON c.dev = a.dev AND c.number = a.number AND c.id = a.id
         WHERE a.address = ?1 AND a.role = 2 ORDER BY a.collection, a.key, a.id",
    )?;
    let rows = statement
        .query_map([&address[..]], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out: Vec<(String, String, String)> = Vec::new();
    for (collection, key, id, value) in rows {
        let Ok(Some(manifest)) = AttachmentManifest::from_stored(&value) else {
            continue;
        };
        if manifest.address != *address || !is_tampered(db, &manifest) {
            continue;
        }
        let Some(view) = db.view_by_id(collection) else {
            continue;
        };
        let named = (view.name.to_owned(), key, id);
        if !out.contains(&named) {
            out.push(named);
        }
    }
    Ok(out)
}

/// The addresses of the attachments reads found tampered since the last call, each attachment
/// once per opening of the database: what sync tells the app (`attachmentNotDownloaded`).
pub fn take_tampered(db: &Database) -> Vec<[u8; 32]> {
    std::mem::take(&mut db.transfers.borrow_mut().tampered)
}

/// How many streams [`to_upload`] would give, all of them, and their bytes: sync's
/// `pendingAttachments`.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn upload_totals(db: &Database) -> Result<(u64, u64)> {
    if !super::content::has_store(db)? {
        return Ok((0, 0));
    }
    db.content_upload_totals()
}

/// Whether a record shows any content that [`to_upload`] would give: what the other devices
/// would miss if this one stopped now.
///
/// # Errors
///
/// `storage` if SQLite fails.
pub fn shown_to_upload(db: &Database) -> Result<bool> {
    Ok(super::content::has_store(db)? && db.content_shown_to_upload()?)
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
