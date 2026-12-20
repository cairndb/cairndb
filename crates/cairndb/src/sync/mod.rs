//! Sync (`spec/sync.md`), the `sync` feature: [`SyncHost`] runs one database's sync. It drives
//! the sync crate's state machine, carries out each of its actions against the database (taking
//! in transactions, setting aside and taking back, snapshots, compaction), keeps what sync must
//! keep across a restart in the database file, and keeps the device's keys in the platform's
//! key store ([`KeyStore`](crate::encryption::KeyStore)), never in the file.
//!
//! The host has no thread, socket or clock of its own. The app gives it a [`Transport`] that
//! moves its messages and blobs, tells it when the connection opens or closes, hands it what
//! arrives, and calls [`SyncHost::tick`] at the time [`SyncHost::wakes_at`] gives. Every call
//! takes the time in milliseconds and the database it syncs, so a WebAssembly build can drive it
//! from JavaScript's WebSocket and timers.
//!
//! Every random byte sync uses (keys, sync ids, nonces, snapshot ids) comes from the operating
//! system ([`cairndb_crypto::OsRandom`]), never from the app's platform.
//!
//! **Unstable**: the host's API may change in any version.
//!
//! - `host`: [`SyncHost`], its making and its calls.
//! - `actions`: carrying out the machine's actions.
//! - `record`: what sync keeps in the database file, and reading it back to resume.
//! - `keys`: the device's keys in the key store.
//! - `transport`: [`Transport`], what the app gives the host to move bytes.
//! - `attachments`: attachment content uploaded to and downloaded from the relay, with the
//!   `attachments` feature.

mod actions;
#[cfg(feature = "attachments")]
mod attachments;
mod host;
mod keys;
mod record;
mod transport;

/// What sync keeps in the database file, for reading it ([`crate::Database::read_sync`]).
pub use cairndb_core::{SyncMeta, SyncRecord};
pub use cairndb_sync::device_list::{Fingerprint, SyncId};
#[cfg(feature = "attachments")]
pub use cairndb_sync::protocol::AttachmentRef;
pub use cairndb_sync::protocol::{
    CodeInput, CodeKind, ErrorCode, Notice, PairingCode, PairingError, PairingId, PairingUpdate,
    PendingAttachments, SessionToken, State, Status, SyncOptions,
};
pub use host::{HostUpdate, NewSync, SyncHost};
pub use keys::forget_device_keys;
pub use transport::{Blob, BlobAnswer, BlobRequest, Transport};
