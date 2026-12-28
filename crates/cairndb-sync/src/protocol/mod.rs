//! The device side of the sync protocol (`spec/sync.md` sections 5, 7 and 12 to 16), as a
//! state machine with no input or output of its own.
//!
//! - `connection`: [`Connection`], a device's state machine for one relay (12.1): connecting,
//!   logging in each database, routing replies, keepalive and backoff.
//! - `database`: [`DatabaseSync`], one database's sync on a connection: creating (7.2),
//!   joining (7.3), learning what is new (7.4), sending (7.5), taking in (7.6), removing a
//!   device (7.7), a reset (7.8), new keys (7.9), reports (8.1), and snapshots (8.2 to
//!   8.4).
//! - `events`: what the caller gives the machine ([`Event`]) and what it gets back
//!   ([`Action`]).
//! - `message`: the protocol's messages, written and read in sync's deterministic CBOR, with
//!   the limits of section 14.
//! - `login`: the signed login message (7.1).
//! - `pace`: how much goes in one message, and how long to wait for it, on a slow link (4.2).
//! - `pairing`: pairing a new device through the relay's mailbox (section 9), on both sides.
//! - `recovery`: finding a database with the recovery words alone (7.3).
//! - `codes`: the error codes of section 13, with what a device does about each.
//! - `options` and `status`: the options of section 16 and the status of section 15.
//! - `state`: [`SyncState`], the small parts of a database's sync the caller keeps across a
//!   restart, and their encoding (`spec/storage.md` section 15.1).

mod change;
mod codes;
mod connection;
mod database;
mod events;
mod login;
mod message;
mod options;
mod pace;
mod pairing;
mod recovery;
mod state;
mod status;
#[cfg(test)]
mod tests;

pub use change::{AskedChange, ChangeKind, ChangeWait, NotUploaded, PendingChange};
pub use codes::{ErrorCode, Handling};
pub use connection::{Connection, ConnectionState, SessionToken};
pub use database::{AdmissionValue, DatabaseSync, Joining, LeftId, NewDatabase, Stored};
pub use events::{
    Action, ContentKey, Event, Failed, LoggedBatch, NewKeysReason, NotLoaded, QuarantineReason,
    SealingHeld, Unacknowledged,
};
pub use login::{check_login, login, login_fields};
pub use message::{
    Body, DatabaseHeads, MAX_APPEND_ENTRIES, MAX_APPEND_GRANTS, MAX_FETCH_BYTES, MAX_FETCH_HASHES,
    MAX_GRANT_HASHES, MAX_LOGIN_SYNC_IDS, MAX_MAILBOX_BYTES, MAX_MESSAGE_BYTES, MAX_PUT_BATCHES,
    Message, Outcome, Value,
};
pub use options::{
    AttachmentDownload, AttachmentStore, Backoff, MIN_CATCH_UP_MEMORY, MIN_INTERVAL,
    MIN_REPORT_INTERVAL, SyncOptions, When,
};
pub use pairing::{CodeInput, CodeKind, PairingCode, PairingError, PairingId, PairingUpdate};
pub use recovery::{FoundDatabase, RecoveryError, RecoveryUpdate};
pub use state::{RelayFaults, RemovedWork, SyncState};
pub use status::{
    AttachmentRef, DeviceStatus, Notice, PendingAttachments, State, Status, StatusError, WaitingFor,
};
