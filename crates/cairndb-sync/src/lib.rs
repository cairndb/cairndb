//! CairnDB's sync (`spec/sync.md`, ADR 0012), as a state machine over bytes: it reads no clock,
//! network or file, and takes random bytes only from the caller ([`cairndb_crypto::RandomSource`]).
//!
//! For now it holds the device list (section 6): entries, their checks on receipt and their
//! authorisation, and the state of a set of entries: which devices are current, the cut-offs of
//! removed ones, the current epoch, and which snapshots' signers count. Batches, the protocol's
//! messages and the relay come later.

mod cbor;
pub mod device_list;
mod error;

pub use error::Error;
