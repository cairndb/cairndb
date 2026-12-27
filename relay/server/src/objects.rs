//! Attachment content in an object storage of the operator's (`spec/sync.md` section 10.1): the
//! rules of moving a blob there and of deleting its object, so that no crash and no second upload
//! loses content. The program carries the bytes; this says what the store holds before and after
//! each step.
//!
//! A whole attachment blob is in one of two states: its bytes are in the store, or its row names
//! the **object** that holds them. One transaction takes it from the first to the second, once the
//! storage confirmed the object, and nothing takes it back.
//!
//! The store also keeps a list of the objects to delete. An object is on it from before the first
//! byte is sent until a blob's row names it, and again from when that row is deleted, in the same
//! transaction. So whatever step a crash comes after, each object is named by a row or on the
//! list. Each move makes an object with a name of its own: deleting one, however late, never
//! touches what a later upload of the same address stored.

use std::fmt::Write as _;

use cairndb_sync::device_list::{Hash, SyncId};
use cairndb_sync::protocol::ErrorCode;

use crate::access::Access;
use crate::blobs::MAX_BLOB_READ;
use crate::relay::Relay;
use crate::store::RelayStore;
use crate::transaction::failed;

/// The largest blob that is moved: what S3-compatible storage takes in one request. A larger one
/// stays in the store.
const MAX_OBJECT_BYTES: u64 = 5 << 30;

/// A move of an attachment blob from the store to an object, begun.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobMove {
    /// The database.
    pub sync_id: SyncId,
    /// The blob's address, the SHA-256 of its bytes.
    pub address: Hash,
    /// Its size.
    pub size: u64,
    /// The object to make, `{syncId}/{address}/{id}` in lower-case hexadecimal.
    pub object: String,
}

impl<S: RelayStore, A: Access> Relay<S, A> {
    /// Begins the move of the next whole attachment blob whose bytes are in the store: the one
    /// after `after`, or else the first. The object it names, with the random `id`, is on the list
    /// of those to delete until [`Relay::finish_blob_move`]. `None` when there is none to move.
    ///
    /// # Errors
    ///
    /// `internal` when the store fails.
    pub fn start_blob_move(
        &mut self,
        after: Option<&BlobMove>,
        id: [u8; 8],
    ) -> Result<Option<BlobMove>, ErrorCode> {
        let after = after.map(|last| (&last.sync_id, &last.address));
        let mut next = self
            .store
            .blob_to_move(after, MAX_OBJECT_BYTES)
            .map_err(failed)?;
        if next.is_none() && after.is_some() {
            next = self
                .store
                .blob_to_move(None, MAX_OBJECT_BYTES)
                .map_err(failed)?;
        }
        let Some((sync_id, address, size)) = next else {
            return Ok(None);
        };
        let object = format!("{}/{}/{}", hex(&sync_id), hex(&address), hex(&id));
        self.atomically(|relay| relay.store.list_object(&object).map_err(failed))?;
        Ok(Some(BlobMove {
            sync_id,
            address,
            size,
            object,
        }))
    }

    /// The bytes of the blob from `start`, at most 4 MiB. Fewer than are left to its size means
    /// that it was deleted meanwhile.
    ///
    /// # Errors
    ///
    /// `internal` when the store fails.
    pub fn read_blob_move(&self, blob: &BlobMove, start: u64) -> Result<Vec<u8>, ErrorCode> {
        self.store
            .read_blob(&blob.sync_id, &blob.address, start, MAX_BLOB_READ)
            .map_err(failed)
    }

    /// Ends a move whose object the storage confirmed to hold every byte: in one transaction the
    /// blob's row names the object, the object leaves the list of those to delete, and the bytes
    /// leave the store. Returns false, with nothing changed, when the blob was deleted meanwhile:
    /// the object stays on the list.
    ///
    /// # Errors
    ///
    /// `internal` when the store fails: nothing is changed then.
    pub fn finish_blob_move(&mut self, blob: &BlobMove) -> Result<bool, ErrorCode> {
        self.atomically(|relay| {
            relay
                .store
                .move_blob(&blob.sync_id, &blob.address, &blob.object)
                .map_err(failed)
        })
    }

    /// The next object to delete: the one after `after` by name, or else the first. Never one that
    /// a blob's row names; it may be the one of a move that is not finished, so the program does
    /// not delete while it moves.
    ///
    /// # Errors
    ///
    /// `internal` when the store fails.
    pub fn object_to_delete(&self, after: &str) -> Result<Option<String>, ErrorCode> {
        match self.store.listed_object(after).map_err(failed)? {
            None if !after.is_empty() => self.store.listed_object("").map_err(failed),
            next => Ok(next),
        }
    }

    /// Takes `object`, which the storage no longer holds, off the list of those to delete.
    ///
    /// # Errors
    ///
    /// `internal` when the store fails.
    pub fn object_deleted(&mut self, object: &str) -> Result<(), ErrorCode> {
        self.atomically(|relay| relay.store.unlist_object(object).map_err(failed))
    }
}

/// `bytes` in lower-case hexadecimal.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}
