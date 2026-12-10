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
//!
//! The protocol's messages, compaction, snapshots and the relay come later.

pub mod batch;
mod cbor;
pub mod device_list;
mod error;
pub mod keys;
mod padded;
pub mod report;
#[cfg(test)]
mod testing;

pub use error::{Error, SendError};
