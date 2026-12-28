//! Blobs (`spec/sync.md` section 4.1): uploads, resumed from where they stopped, checked against
//! their address; how much of one is stored; downloads by range; and `DELETE`, which removes
//! at once a blob not yet whole, or snapshot content that its first uploader, while current,
//! asks to drop and that no stored snapshot header names, and only marks attachment content,
//! deleted after the grace period unless its device is removed first. The server maps each
//! call to its HTTP request; requests carry the session's token, and the app's token if the request has one: the app's access hook
//! ([`Access::blob`]) runs on every call, so that a signed-out user's transfers stop too.

use cairndb_sync::device_list::{Fingerprint, Hash, SyncId};
use cairndb_sync::protocol::ErrorCode;
use cairndb_sync::snapshot::SnapshotHeader;
use sha2::digest::common::hazmat::{SerializableState, SerializedState};
use sha2::{Digest, Sha256};

use crate::access::Access;
use crate::relay::{Relay, sha256};
use crate::store::{BlobInfo, BlobMark, RelayStore};
use crate::transaction::failed;

/// The most bytes of a blob one download answers: the client asks again for the rest.
pub const MAX_BLOB_READ: usize = 4 << 20;

/// What a `DELETE` did (4.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deleted {
    /// The blob is gone (HTTP 204).
    Gone,
    /// The blob is attachment content: it is marked, and deleted after the grace period
    /// unless the asking device is removed first (HTTP 202).
    Marked,
}

/// The bytes a download answers with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlobBytes {
    /// These, from the store.
    Stored(Vec<u8>),
    /// `length` bytes from `start` of an object in the operator's object storage, which the server
    /// reads itself: reading it may take long, and must not hold other requests up.
    InObject {
        /// The object, as [`BlobMove::object`](crate::BlobMove::object) named it.
        object: String,
        /// Where they start.
        start: u64,
        /// How many they are.
        length: usize,
    },
}

/// One part of an upload: `bytes` from `offset` of a blob of `size` bytes.
#[derive(Clone, Copy, Debug)]
pub struct BlobUpload<'a> {
    /// Where the part starts: the bytes already stored, when resuming.
    pub offset: u64,
    /// The blob's full size.
    pub size: u64,
    /// The part's bytes.
    pub bytes: &'a [u8],
    /// Whether the upload says it is snapshot content (`?snapshot=1`).
    pub snapshot: bool,
}

impl<S: RelayStore, A: Access> Relay<S, A> {
    /// `PUT /v1/blobs/{syncId}/{address}`: stores a part of a blob. Returns the bytes stored
    /// so far; once they are all there, they are checked against the address. The device that
    /// uploads first is recorded, with whether it said the blob is snapshot content; a later
    /// upload of the same address changes neither. Any upload to a blob clears its marks: a
    /// current device still needs it.
    ///
    /// # Errors
    ///
    /// `unauthenticated` for a token that is not valid for the database, `deviceRemoved` when
    /// its device is not current; `malformed` when the part does not start where the stored
    /// bytes end or goes past `size`; `tooLarge` for a size over the relay's largest blob;
    /// `quotaExceeded`; `addressMismatch` when the whole blob's
    /// SHA-256 is not its address (what was stored of it is dropped); `internal`.
    pub fn put_blob(
        &mut self,
        token: &[u8; 32],
        app_token: Option<&[u8]>,
        sync_id: &SyncId,
        address: &Hash,
        upload: BlobUpload<'_>,
        now: u64,
    ) -> Result<u64, ErrorCode> {
        let uploader = self.blob_device(token, app_token, sync_id, now)?;
        // A blob that does not match its address is dropped, and the drop kept: the outer
        // result is the transaction's, the inner one the upload's.
        self.atomically(|relay| {
            relay.store.unmark_blob(sync_id, address).map_err(failed)?;
            let info = match relay.store.blob(sync_id, address).map_err(failed)? {
                Some(info) if info.is_complete() => return Ok(Ok(info.size)),
                Some(info) => info,
                None => {
                    // A refused upload stores nothing (10.3): checked before the blob starts.
                    if upload.bytes.len() as u64 > upload.size {
                        return Err(ErrorCode::Malformed);
                    }
                    relay.may_start(sync_id, upload.offset, upload.size)?;
                    let info = BlobInfo {
                        stored: 0,
                        size: upload.size,
                        uploader,
                        snapshot: upload.snapshot,
                        hash_state: Sha256::new().serialize().to_vec(),
                        touched: now,
                        object: None,
                    };
                    relay
                        .store
                        .create_blob(sync_id, address, info.clone())
                        .map_err(failed)?;
                    info
                }
            };
            let end = upload.offset.checked_add(upload.bytes.len() as u64);
            if upload.offset != info.stored
                || upload.size != info.size
                || end.is_none_or(|end| end > info.size)
            {
                return Err(ErrorCode::Malformed);
            }
            // The hash goes on from where the parts before left it, so the last part only
            // finishes it: no part reads the blob back.
            let state =
                SerializedState::<Sha256>::try_from(info.hash_state.as_slice()).map_err(failed)?;
            let mut hasher = Sha256::deserialize(&state).map_err(failed)?;
            hasher.update(upload.bytes);
            relay
                .store
                .append_blob(sync_id, address, upload.bytes, &hasher.serialize(), now)
                .map_err(failed)?;
            let stored = info.stored + upload.bytes.len() as u64;
            if stored == info.size && Hash::from(hasher.finalize()) != *address {
                relay.store.delete_blob(sync_id, address).map_err(failed)?;
                return Ok(Err(ErrorCode::AddressMismatch));
            }
            Ok(Ok(stored))
        })?
    }

    /// The checks of [`Relay::put_blob`] for an upload of a blob of `size` bytes from `offset`,
    /// made before the server reads any of its bytes, so that an upload refused is refused at
    /// once. `Some` with the blob's size when the blob is already whole: the upload has nothing
    /// to add, and, as any upload to a blob, it clears the blob's marks. `None` when the
    /// upload's bytes are to be read and given to [`Relay::put_blob`], which checks again.
    ///
    /// # Errors
    ///
    /// As [`Relay::put_blob`], but for `addressMismatch`.
    pub fn start_blob_upload(
        &mut self,
        token: &[u8; 32],
        app_token: Option<&[u8]>,
        sync_id: &SyncId,
        address: &Hash,
        (offset, size): (u64, u64),
        now: u64,
    ) -> Result<Option<u64>, ErrorCode> {
        self.blob_device(token, app_token, sync_id, now)?;
        self.atomically(|relay| {
            relay.store.unmark_blob(sync_id, address).map_err(failed)?;
            match relay.store.blob(sync_id, address).map_err(failed)? {
                Some(info) if info.is_complete() => Ok(Some(info.size)),
                Some(info) if offset != info.stored || size != info.size => {
                    Err(ErrorCode::Malformed)
                }
                Some(_) => Ok(None),
                None => relay.may_start(sync_id, offset, size).map(|()| None),
            }
        })
    }

    /// Whether a blob of `size` bytes not stored yet may start with a part at `offset`:
    /// `malformed` unless it starts at 0, `tooLarge` over the relay's largest blob, and
    /// `quotaExceeded` when its whole size does not fit the database's quota and its account's
    /// limit, against which it counts from its first part.
    fn may_start(&mut self, sync_id: &SyncId, offset: u64, size: u64) -> Result<(), ErrorCode> {
        if offset != 0 {
            return Err(ErrorCode::Malformed);
        }
        if size > self.settings.max_blob_bytes {
            return Err(ErrorCode::TooLarge);
        }
        let room = self
            .make_room_for(sync_id, size)
            .map_err(|refusal| refusal.code)?;
        if !room.fits(size) {
            return Err(ErrorCode::QuotaExceeded);
        }
        Ok(())
    }

    /// `HEAD /v1/blobs/{syncId}/{address}`: the bytes stored of a blob and its full size, or
    /// `None` when there is none.
    ///
    /// # Errors
    ///
    /// As [`Relay::put_blob`] for the token; `internal`.
    pub fn blob_length(
        &mut self,
        token: &[u8; 32],
        app_token: Option<&[u8]>,
        sync_id: &SyncId,
        address: &Hash,
        now: u64,
    ) -> Result<Option<(u64, u64)>, ErrorCode> {
        self.blob_device(token, app_token, sync_id, now)?;
        let blob = self.store.blob(sync_id, address).map_err(failed)?;
        Ok(blob.map(|b| (b.stored, b.size)))
    }

    /// `GET /v1/blobs/{syncId}/{address}`: the bytes of a whole blob from `start` to `end`
    /// (exclusive; the blob's end when `None` or past it), at least one, at most 4 MiB of them at a time (a shorter
    /// answer than asked for; the client asks again for the rest), with the blob's size.
    ///
    /// # Errors
    ///
    /// As [`Relay::put_blob`] for the token; `blobNotFound` when the blob is not all there;
    /// `malformed` for a range with no byte of it; `internal`.
    ///
    /// `unavailable` when an object storage holds them: a program that has blobs moved there
    /// ([`Relay::start_blob_move`]) calls [`Relay::find_blob_bytes`] instead.
    pub fn get_blob(
        &mut self,
        token: &[u8; 32],
        app_token: Option<&[u8]>,
        sync_id: &SyncId,
        address: &Hash,
        range: (u64, Option<u64>),
        now: u64,
    ) -> Result<(Vec<u8>, u64), ErrorCode> {
        match self.find_blob_bytes(token, app_token, sync_id, address, range, now)? {
            (BlobBytes::Stored(bytes), size) => Ok((bytes, size)),
            (BlobBytes::InObject { .. }, _) => Err(ErrorCode::Unavailable),
        }
    }

    /// As [`Relay::get_blob`], but of bytes that an object holds it says where they are, for the
    /// program to read them there.
    ///
    /// # Errors
    ///
    /// As [`Relay::get_blob`], without `unavailable`.
    pub fn find_blob_bytes(
        &mut self,
        token: &[u8; 32],
        app_token: Option<&[u8]>,
        sync_id: &SyncId,
        address: &Hash,
        (start, end): (u64, Option<u64>),
        now: u64,
    ) -> Result<(BlobBytes, u64), ErrorCode> {
        self.blob_device(token, app_token, sync_id, now)?;
        let info = self
            .store
            .blob(sync_id, address)
            .map_err(failed)?
            .filter(BlobInfo::is_complete)
            .ok_or(ErrorCode::BlobNotFound)?;
        // A range past the end is cut at it (RFC 9110 section 14.1.2); one that starts at or
        // after the end has no byte to give, unless the blob is empty.
        let end = end.map_or(info.size, |end| end.min(info.size));
        let length = end.checked_sub(start).ok_or(ErrorCode::Malformed)?;
        if length == 0 && info.size > 0 {
            return Err(ErrorCode::Malformed);
        }
        let length = length.min(MAX_BLOB_READ as u64);
        let length = usize::try_from(length).map_err(|_| ErrorCode::Malformed)?;
        let bytes = match info.object {
            Some(object) => BlobBytes::InObject {
                object,
                start,
                length,
            },
            None => BlobBytes::Stored(
                self.store
                    .read_blob(sync_id, address, start, length)
                    .map_err(failed)?,
            ),
        };
        Ok((bytes, info.size))
    }

    /// `DELETE /v1/blobs/{syncId}/{address}` (4.1): deletes a blob not yet whole, for any
    /// current device, and snapshot content that the session's device uploaded first, while
    /// that device is current, and that no snapshot header the relay stores names. Any other
    /// whole blob is attachment content: it is marked with the asking device and the time,
    /// and the deletion pass deletes it after
    /// [`Settings::attachment_grace`](crate::Settings::attachment_grace), counted from the first
    /// mark still standing. The checks and the deletion are one transaction, as `putSnapshot`'s
    /// check that the blob is stored is.
    ///
    /// # Errors
    ///
    /// As [`Relay::put_blob`] for the token; `blobNotFound`; `conflict` (HTTP 409) for
    /// snapshot content it may not delete, and any blob a stored snapshot header names, which
    /// are kept; `internal`.
    pub fn delete_blob(
        &mut self,
        token: &[u8; 32],
        app_token: Option<&[u8]>,
        sync_id: &SyncId,
        address: &Hash,
        now: u64,
    ) -> Result<Deleted, ErrorCode> {
        let device = self.blob_device(token, app_token, sync_id, now)?;
        let grace = self.settings.attachment_grace;
        self.atomically(|relay| {
            let blob = relay
                .store
                .blob(sync_id, address)
                .map_err(failed)?
                .ok_or(ErrorCode::BlobNotFound)?;
            // A blob not yet whole may be deleted by any current device: that cancels an
            // upload another device started with other bytes at the address (7.10).
            if !blob.is_complete() {
                relay.store.delete_blob(sync_id, address).map_err(failed)?;
                return Ok(Deleted::Gone);
            }
            let named = relay
                .store
                .snapshots(sync_id)
                .map_err(failed)?
                .iter()
                .filter_map(|s| SnapshotHeader::decode(&s.header).ok())
                .any(|h| h.body().address == *address);
            if named {
                return Err(ErrorCode::Conflict);
            }
            if blob.snapshot {
                if blob.uploader != device {
                    return Err(ErrorCode::Conflict);
                }
                relay.store.delete_blob(sync_id, address).map_err(failed)?;
                return Ok(Deleted::Gone);
            }
            relay
                .store
                .mark_blob(
                    sync_id,
                    BlobMark {
                        address: *address,
                        device,
                        at: now,
                    },
                )
                .map_err(failed)?;
            relay
                .sweep_by(sync_id, now.saturating_add(grace))
                .map_err(|r| r.code)?;
            Ok(Deleted::Marked)
        })
    }

    /// The current device whose session `token` opened `sync_id`, if the app's access hook lets
    /// it through.
    fn blob_device(
        &mut self,
        token: &[u8; 32],
        app_token: Option<&[u8]>,
        sync_id: &SyncId,
        now: u64,
    ) -> Result<Fingerprint, ErrorCode> {
        let token = sha256(token);
        let session = self
            .store
            .session(&token)
            .map_err(failed)?
            .filter(|s| now < s.expires && !s.identity && self.token_stands(&token, now))
            .ok_or(ErrorCode::Unauthenticated)?;
        let device = *session
            .signers
            .get(sync_id)
            .ok_or(ErrorCode::Unauthenticated)?;
        if !self.access.blob(app_token, &device, sync_id) {
            return Err(ErrorCode::Unauthenticated);
        }
        let current = self
            .database(sync_id)
            .map_err(|r| r.code)?
            .list
            .state()
            .is_current(&device);
        if current {
            Ok(device)
        } else {
            Err(ErrorCode::DeviceRemoved)
        }
    }
}
