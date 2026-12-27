//! Downloads of attachments whose bytes an object of the operator's object storage holds.
//!
//! They have places of their own, apart from the memory and the limits of other transfers, so that
//! a storage that is slow or silent holds up nothing else.

use std::net::IpAddr;
use std::sync::Arc;

use cairndb_sync::protocol::ErrorCode;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

use crate::actor::{BlobKey, Command};
use crate::http::limits::{Transfer, Transfers};
use crate::http::{Shared, ask};
use crate::object_storage::{MOVED_READ, ObjectStorage, StorageError};

/// The object storage, and the places for downloads from it.
pub(in crate::http) struct MovedBlobs {
    storage: Arc<ObjectStorage>,
    /// One for each download at once, whose answer takes up to [`MOVED_READ`] bytes: held until
    /// the answer is written.
    places: Arc<Semaphore>,
    transfers: Transfers,
}

impl MovedBlobs {
    /// Downloads from `storage` that hold at most `bytes` of memory, a quarter of it for one
    /// client address.
    pub(in crate::http) fn new(storage: Arc<ObjectStorage>, bytes: usize) -> Self {
        let places = bytes / MOVED_READ;
        Self {
            storage,
            places: Arc::new(Semaphore::new(places)),
            transfers: Transfers::new((places / 4).max(1)),
        }
    }
}

/// `length` bytes from `start` of a blob of `size` bytes that `object` holds.
pub(super) struct Part {
    pub(super) object: String,
    pub(super) start: u64,
    pub(super) length: usize,
    pub(super) size: u64,
}

/// The bytes of `part`, at most [`MOVED_READ`], with their places. When the storage does not give
/// them, the device asks again: later for anything when the storage is down (`unavailable`), later
/// for this blob when only it failed (`internal`).
pub(super) async fn read(
    shared: &Shared,
    key: BlobKey,
    address: IpAddr,
    part: Part,
) -> Result<(Vec<u8>, OwnedSemaphorePermit, Transfer), ErrorCode> {
    let moved = shared.moved.as_ref().ok_or(ErrorCode::Internal)?;
    let transfer = moved.transfers.take(address, key.token)?;
    if moved.storage.is_down() {
        return Err(ErrorCode::Unavailable);
    }
    let place = moved.places.clone().acquire_owned().await;
    let place = place.map_err(|_| ErrorCode::Internal)?;
    // The downloads that had the places may have found it down.
    if moved.storage.is_down() {
        return Err(ErrorCode::Unavailable);
    }
    let (reply, answer) = oneshot::channel();
    let storage = moved.storage.clone();
    tokio::task::spawn_blocking(move || {
        let length = part.length.min(MOVED_READ);
        // `reply` is closed once the client has gone: the read ends then, and only after it are
        // the places free again.
        let read = storage.get(&part.object, part.start, length, part.size, || {
            !reply.is_closed()
        });
        let _ = reply.send((read, place, transfer));
    });
    let (read, place, transfer) = answer.await.map_err(|_| ErrorCode::Internal)?;
    // The read took a while: the device may have lost its access, or the blob may be deleted.
    let (reply, answer) = oneshot::channel();
    let still_there = ask(shared, Command::BlobLength { key, reply }, answer).await?;
    if still_there.is_none() {
        return Err(ErrorCode::BlobNotFound);
    }
    let error = match read {
        Ok(Some(bytes)) => return Ok((bytes, place, transfer)),
        // Only when nobody waits for this answer.
        Ok(None) => return Err(ErrorCode::Unavailable),
        Err(error) => error,
    };
    moved.storage.tell(&error);
    Err(match error {
        StorageError::Unavailable(_) => ErrorCode::Unavailable,
        StorageError::Failed(_) | StorageError::Gone(_) => ErrorCode::Internal,
    })
}
