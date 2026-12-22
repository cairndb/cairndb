//! What the app gives the host to move bytes (`spec/sync.md` section 4): one connection to the
//! relay for messages, and blob requests over HTTPS. Each call only starts the work; the app
//! answers later with the host's calls ([`SyncHost::connected`](super::SyncHost::connected),
//! [`SyncHost::closed`](super::SyncHost::closed), [`SyncHost::received`](super::SyncHost::received)
//! and [`SyncHost::blob_answer`](super::SyncHost::blob_answer)), so it may be asynchronous, as a
//! browser's WebSocket and `fetch` are.

use cairndb_sync::device_list::SyncId;
use cairndb_sync::protocol::{ErrorCode, SessionToken};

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
    /// It should time the request out and answer [`BlobAnswer::Failed`] before the sync
    /// option `transferTimeout` passes (five minutes by default): an attachment transfer's
    /// request with no answer by then is forgotten, and a late answer is ignored.
    fn blob(&mut self, request: BlobRequest);
}

/// A blob request for the [`Transport`].
#[derive(Clone, PartialEq, Eq)]
pub struct BlobRequest {
    /// The request's id, to give back with its answer.
    pub id: u64,
    /// The session token the request carries (`Authorization: Bearer`, in unpadded base64url).
    /// Its bytes are wiped from memory when the request is dropped. A request of many parts asks
    /// [`SyncHost::session_token`](super::SyncHost::session_token) for the one that holds then.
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
    /// Answer with [`BlobAnswer::Failed`] if the relay cannot be reached, refuses, or the
    /// connection breaks, and with [`BlobAnswer::BrokenOff`] if some of the bytes came before
    /// that: the host then waits longer each time. It may first go on from the bytes it holds, a
    /// bounded number of times. If its answer is complete but wrong (another size, or more or fewer
    /// bytes than it says), stop, and answer with the bytes that came: the host finds that they
    /// are not the blob, and asks for it less and less often.
    Get {
        /// Its size.
        size: u64,
    },
    /// Delete it (`DELETE`): snapshot content this device uploaded and will not put, or an
    /// attachment's blob that another device started with other bytes. Answer
    /// [`BlobAnswer::Done`] (200, or 404: none to delete), [`BlobAnswer::Marked`] (202) or
    /// [`BlobAnswer::Refused`].
    Delete,
    /// Ask how many bytes of the blob the relay stores, and its size (`HEAD`). Answer
    /// [`BlobAnswer::Length`], or [`BlobAnswer::Refused`] with `blobNotFound` for a 404.
    Head,
    /// Upload part of an attachment's stream: `bytes` from `offset` of a blob of `size` bytes
    /// (`PUT` with `Content-Range: bytes {offset}-{last}/{size}`). Answer
    /// [`BlobAnswer::Stored`] with the bytes the relay holds after it (from `HEAD` after a
    /// 202), or [`BlobAnswer::Refused`].
    PutPart {
        /// Where the bytes start in the blob.
        offset: u64,
        /// The blob's size.
        size: u64,
        /// The bytes: at most 1 MiB.
        bytes: Vec<u8>,
    },
    /// Download at most `length` bytes of the blob from `offset` (`GET` with
    /// `Range: bytes={offset}-{offset + length - 1}`). Answer [`BlobAnswer::Part`] with the
    /// bytes the relay sent and the blob's size from `Content-Range`, or
    /// [`BlobAnswer::Refused`]. Read at most `length` bytes, whatever the relay sends. If the
    /// connection breaks part way, answer with the bytes that came, if any: the host goes on
    /// from them, where a failure would have it ask for the same bytes again. When
    /// `Content-Range` names another size than `size`, the bytes are of no use: cancel the body
    /// and answer with that size and no bytes, so that a false length in an attachment costs no
    /// traffic.
    GetPart {
        /// Where the bytes start.
        offset: u64,
        /// The most bytes to read: at most 1 MiB.
        length: u64,
        /// The blob's size, as the attachment says.
        size: u64,
    },
}

impl std::fmt::Debug for Blob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Put { bytes, snapshot } => {
                write!(f, "Put({} bytes, snapshot {snapshot})", bytes.len())
            }
            Self::Get { size } => write!(f, "Get({size} bytes)"),
            Self::Delete => f.write_str("Delete"),
            Self::Head => f.write_str("Head"),
            Self::PutPart {
                offset,
                size,
                bytes,
            } => write!(f, "PutPart({} bytes at {offset} of {size})", bytes.len()),
            Self::GetPart {
                offset,
                length,
                size,
            } => write!(f, "GetPart({length} bytes at {offset} of {size})"),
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
    /// `Get`: the same, after some of the blob's bytes came.
    BrokenOff,
    /// `Head`: the bytes the relay stores of the blob, from the start, and its size.
    Length {
        /// The bytes stored.
        stored: u64,
        /// The blob's size.
        size: u64,
    },
    /// `PutPart`: the bytes the relay stores of the blob, from the start.
    Stored(u64),
    /// `GetPart`: the bytes the relay sent, and the blob's size.
    Part {
        /// The bytes, at most as many as asked for; none if the blob has another size.
        bytes: Vec<u8>,
        /// The blob's size, from `Content-Range`.
        size: u64,
        /// Whether the transport's own time limit cut the part short: the others that wait go
        /// before the next part of this one.
        out_of_time: bool,
    },
    /// `Delete`: the relay marked the blob, to delete it after its grace period (202).
    Marked,
    /// The relay refused the request with this error (`spec/sync.md` section 4.1).
    Refused(ErrorCode),
}

impl std::fmt::Debug for BlobAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Done => f.write_str("Done"),
            Self::Bytes(bytes) => write!(f, "Bytes({})", bytes.len()),
            Self::Failed => f.write_str("Failed"),
            Self::BrokenOff => f.write_str("BrokenOff"),
            Self::Length { stored, size } => write!(f, "Length({stored} of {size})"),
            Self::Stored(stored) => write!(f, "Stored({stored})"),
            Self::Part { bytes, size, .. } => write!(f, "Part({} bytes of {size})", bytes.len()),
            Self::Marked => f.write_str("Marked"),
            Self::Refused(code) => write!(f, "Refused({code:?})"),
        }
    }
}
