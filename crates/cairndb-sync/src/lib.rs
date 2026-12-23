//! CairnDB's sync (`spec/sync.md`, ADR 0012), as a state machine over bytes: it reads no clock,
//! network or file, and takes random bytes only from the caller ([`cairndb_crypto::RandomSource`]).
//!
//! For now it holds:
//!
//! - [`device_list`]: the device list (section 6): entries, their checks on receipt and their
//!   authorisation, and the state of a set of entries: which devices are current, the cut-offs
//!   of removed ones, the current epoch, and which snapshots' signers count.
//! - [`keys`]: the database keys held, by epoch, and the batch and report keys from them.
//! - [`batch`]: sealed batches of transactions (`spec/encryption.md` section 9): signing,
//!   sealing, taking one in with every check of 9.4, and gathering a device's transactions into
//!   batches by the batching window (7.5).
//! - [`report`]: reports (8.1) and stability (8.2).
//! - [`protocol`]: the protocol's messages (section 5) and a device's state machine for one
//!   relay (12.1): logging in, creating and joining a database, learning what is new, sending
//!   and taking in batches, sending and reading reports (8.1), removing devices, leaving, a
//!   reset with the recovery words and new keys for a copied database (7.7 to 7.9), with the
//!   status (15), options (16) and error codes (13), snapshots: fetching, checking, making
//!   and putting them, joining from one, the late rule and the compaction gate (8.3, 8.4), and
//!   pairing a new device over the relay's mailbox, on both sides (section 9).
//! - [`pairing`]: pairing codes, scanned and typed, and what goes in the mailbox's slots (9.1,
//!   9.2).
//! - [`snapshot`]: snapshot headers (8.4), which snapshots count, the late rule, and the
//!   frontier of a snapshot to make.
//!
//! Compaction itself and a snapshot's content are the core's; the relay comes later.

pub mod batch;
mod cbor;
mod compression;
pub mod device_list;
mod error;
pub mod keys;
mod padded;
pub mod pairing;
pub mod protocol;
pub mod report;
pub mod snapshot;
#[cfg(test)]
mod testing;

pub use compression::Compression;
pub use error::{Error, SendError};
