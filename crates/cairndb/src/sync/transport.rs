//! What the app gives the host to move bytes (`spec/sync.md` section 4): one connection to the
//! relay for messages, and blob requests over HTTPS. Each call only starts the work; the app
//! answers later with the host's calls ([`SyncHost::connected`](super::SyncHost::connected),
//! [`SyncHost::closed`](super::SyncHost::closed), [`SyncHost::received`](super::SyncHost::received)
//! and [`SyncHost::blob_answer`](super::SyncHost::blob_answer)), so it may be asynchronous, as a
//! browser's WebSocket and `fetch` are.

use cairndb_sync::device_list::SyncId;
use cairndb_sync::protocol::SessionToken;

/// Moves the host's bytes. It holds no state the host needs: the host tells it what to do and
/// learns the outcome from the app.
pub trait Transport {
    /// Opens the connection to the relay (`GET /v1/sync`, a WebSocket). Then the app calls
    /// [`SyncHost::connected`](super::SyncHost::connected), or
    /// [`SyncHost::closed`](super::SyncHost::closed) if it could not be opened.
    fn connect(&mut self);

    /// Closes the connection. The app need not call [`SyncHost::closed`](super::SyncHost::closed)
    /// for it.
    fn close(&mut self);

    /// Sends one message on the open connection, as one binary WebSocket message.
    fn send(&mut self, message: Vec<u8>);

    /// Starts a blob request (`/v1/blobs/...`). The app answers with
    /// [`SyncHost::blob_answer`](super::SyncHost::blob_answer), giving the request's `id`.
    fn blob(&mut self, request: BlobRequest);
}

/// A blob request for the [`Transport`].
#[derive(Clone, PartialEq, Eq)]
pub struct BlobRequest {
    /// The request's id, to give back with its answer.
    pub id: u64,
    /// The session token the request carries (`Authorization: Bearer`, in unpadded base64url).
    /// Its bytes are wiped from memory when the request is dropped.
    pub token: SessionToken,
    /// The database.
    pub sync_id: SyncId,
    /// The blob's address: the SHA-256 of its bytes.
    pub address: [u8; 32],
    /// What to do.
    pub blob: Blob,
}

impl std::fmt::Debug for BlobRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlobRequest")
            .field("id", &self.id)
            .field("sync_id", &self.sync_id)
            .field("address", &self.address)
            .field("blob", &self.blob)
            .finish_non_exhaustive()
    }
}

/// What a [`BlobRequest`] does.
#[derive(Clone, PartialEq, Eq)]
pub enum Blob {
    /// Upload these bytes (`PUT`), resuming from what the relay holds if it stops part way.
    /// `snapshot` says it is snapshot content (`?snapshot=1`).
    Put {
        /// The bytes.
        bytes: Vec<u8>,
        /// Whether it is snapshot content.
        snapshot: bool,
    },
    /// Download the blob (`GET`, in ranges): `size` bytes, as a header the relay served said.
    /// Stop with a failure if the relay sends more.
    Get {
        /// Its size.
        size: u64,
    },
    /// Delete it (`DELETE`): snapshot content this device uploaded and will not put.
    Delete,
}

impl std::fmt::Debug for Blob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Put { bytes, snapshot } => {
                write!(f, "Put({} bytes, snapshot {snapshot})", bytes.len())
            }
            Self::Get { size } => write!(f, "Get({size} bytes)"),
            Self::Delete => f.write_str("Delete"),
        }
    }
}

/// The outcome of a [`BlobRequest`].
#[derive(Clone, PartialEq, Eq)]
pub enum BlobAnswer {
    /// The blob is stored (`Put`) or deleted (`Delete`).
    Done,
    /// The blob's bytes (`Get`), all of them.
    Bytes(Vec<u8>),
    /// The request failed: the network, or the relay refused it. Sync tries again later.
    Failed,
}

impl std::fmt::Debug for BlobAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Done => f.write_str("Done"),
            Self::Bytes(bytes) => write!(f, "Bytes({})", bytes.len()),
            Self::Failed => f.write_str("Failed"),
        }
    }
}
