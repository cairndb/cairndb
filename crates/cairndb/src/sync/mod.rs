//! Sync (`spec/sync.md`), the `sync` feature: [`SyncHost`] runs one database's sync. It drives
//! the sync crate's state machine, carries out each of its actions against the database (taking
//! in transactions, setting aside and taking back, snapshots), keeps what sync must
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
//! - `host`: [`SyncHost`], its making, its status, and what each call does after.
//! - `calls`: the app's calls on a host.
//! - `own`: this device's own ids, keys and transactions.
//! - `left_ids`: what the files hold of an id left to another copy, once its keys are removed.
//! - `actions`: carrying out the machine's actions.
//! - `record`: what sync keeps in the database file, and reading it back to resume.
//! - `keys`: the device's keys in the key store.
//! - `start_over`: this device's records kept as the start of a new database.
//! - `transport`: [`Transport`], what the app gives the host to move bytes.
//! - `attachments`: attachment content uploaded to, downloaded from and deleted from the relay,
//!   with the `attachments` feature.

mod actions;
#[cfg(feature = "attachments")]
mod attachments;
mod calls;
mod host;
mod keys;
mod left_ids;
mod own;
mod record;
mod start_over;
mod transport;

/// What sync keeps in the database file, for reading it ([`crate::Database::read_sync`]).
pub use cairndb_core::{SyncMeta, SyncRecord};
pub use cairndb_sync::device_list::{Fingerprint, SyncId};
pub use cairndb_sync::protocol::{
    AttachmentDownload, AttachmentStore, ChangeKind, ChangeWait, CodeInput, CodeKind, ErrorCode,
    FoundDatabase, Notice, PairingCode, PairingError, PairingId, PairingUpdate, PendingAttachments,
    PendingChange, RecoveryError, RecoveryUpdate, SessionToken, State, Status, SyncOptions,
};
#[cfg(feature = "attachments")]
pub use cairndb_sync::protocol::{AttachmentRef, NotUploaded};
pub use host::{HostUpdate, NewSync, SyncHost};
pub use keys::forget_device_keys;
/// For a key store that seals its keys again; not part of the API.
#[doc(hidden)]
pub use keys::read_earlier_keys;
pub use start_over::{RemovedBy, SetAsideDevice, StartOver, StartOverOptions, StartOverReport};
pub use transport::{Blob, BlobAnswer, BlobRequest, Transport};
