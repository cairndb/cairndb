//! Attachment content in an object storage of the operator's (`spec/sync.md` section 10.1): the
//! rules of moving a blob there and of deleting its object, so that no crash and no second upload
//! loses content. The program carries the bytes; this says what the store holds before and after
//! each step.
//!
//! A whole attachment blob is in one of two states: its bytes are in the store, or its row names
//! the **object** that holds them. One transaction takes it from the first to the second, once the
//! storage confirmed the object, and nothing takes it back. The bytes then leave the store in small
//! transactions: a gigabyte at once would hold every other request up for seconds.
//!
//! The store also keeps a list of the objects to delete. An object is on it from before the first
//! byte is sent until a blob's row names it, and again from when that row is deleted, in the same
//! transaction. So whatever step a crash comes after, each object is named by a row or on the
//! list. Each move makes an object with a name of its own: deleting one, however late, never
//! touches what a later upload of the same address stored.
//!
//! One case leaves an object that nothing names or lists: the storage carries out a request to
//! store only after a later one to delete the same object, whose move had failed. It takes room
//! until the operator deletes it, and no content is lost.

use std::fmt::Write as _;

use cairndb_sync::device_list::{Hash, SyncId};
use cairndb_sync::protocol::ErrorCode;

use crate::access::Access;
use crate::blobs::MAX_BLOB_READ;
use crate::relay::Relay;
use crate::store::RelayStore;
use crate::transaction::failed;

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
        let mut next = self.store.blob_to_move(after).map_err(failed)?;
        if next.is_none() && after.is_some() {
            next = self.store.blob_to_move(None).map_err(failed)?;
        }
        let Some((sync_id, address, size)) = next else {
            return Ok(None);
        };
        let object = format!("{}/{}/{}", hex(&sync_id), hex(&address), hex(&id));
        self.atomically(|relay| relay.store.add_object_to_delete(&object).map_err(failed))?;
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
    /// blob's row names the object, and the object leaves the list of those to delete. The bytes
    /// then leave the store with [`Relay::remove_moved_bytes`]. Returns false, with nothing changed, when the blob was deleted meanwhile:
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

    /// Removes a part of the bytes that moved blobs still have in the store, and returns whether any
    /// may be left. The program calls it until none is, after each move and at its start.
    ///
    /// # Errors
    ///
    /// `internal` when the store fails.
    pub fn remove_moved_bytes(&mut self) -> Result<bool, ErrorCode> {
        self.atomically(|relay| relay.store.remove_moved_bytes().map_err(failed))
    }

    /// The next object to delete: the one after `after` by name, or else the first. Never one that
    /// a blob's row names; it may be the one of a move that is not finished, so the program does
    /// not delete while it moves.
    ///
    /// # Errors
    ///
    /// `internal` when the store fails.
    pub fn object_to_delete(&self, after: &str) -> Result<Option<String>, ErrorCode> {
        match self.store.next_object_to_delete(after).map_err(failed)? {
            None if !after.is_empty() => self.store.next_object_to_delete("").map_err(failed),
            next => Ok(next),
        }
    }

    /// Takes `object`, which the storage no longer holds, off the list of those to delete.
    ///
    /// # Errors
    ///
    /// `internal` when the store fails.
    pub fn object_deleted(&mut self, object: &str) -> Result<(), ErrorCode> {
        self.atomically(|relay| relay.store.remove_object_to_delete(object).map_err(failed))
    }
}

/// `bytes` in lower-case hexadecimal.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}
