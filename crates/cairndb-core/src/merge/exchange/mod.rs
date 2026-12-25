//! Exchanging change log entries between devices, in one process (`spec/storage.md` sections
//! 5.5, 5.6 and 9.2).
//!
//! An [`Entry`] is one transaction in its canonical encoding: the bytes whose SHA-256 is the
//! transaction's digest. A device tells another what it holds with its version vector
//! ([`Database::version_vector`]); the other answers with the entries it lacks
//! ([`Database::entries_since`], or in parts with [`Database::entries_page`]); the first applies
//! them ([`Database::apply`]). Applying is idempotent and does not depend on the order the
//! entries come in. This is the interface sync will use; framing, signing and sending them is
//! the wire format's job (phase 2).
//!
//! - [`entry`]: an entry's canonical encoding, written from the log and read back, and the
//!   entries a device lacks.
//! - [`apply`]: applying entries, each in a savepoint of one SQLite transaction.
//! - [`queue`]: the order entries are tried in, each once it holds what it needs.
//! - `copied_batch`: how much of a batch that a copy of the machine sent this device holds too
//!   (feature `sync`).
//! - `left_unsent`: whether what an id left to another copy never sent may move (feature `sync`).
//! - [`set_aside`]: quarantine and take-back for sync's cut-offs.
//! - `set_aside_work`: what each device's set-aside transactions hold, for a person to judge
//!   (feature `sync`).
//! - [`snapshot`]: a snapshot's content, made from the log and taken in by an empty database,
//!   or by one that starts again from it.
//! - [`to_compute`]: the records taken-in transactions leave to compute once, at the end.
//! - [`checks`]: the checks a received entry's writes must pass (`spec/storage.md` section 5.5).

mod apply;
mod checks;
#[cfg(feature = "sync")]
mod copied_batch;
#[cfg(all(test, feature = "sync"))]
mod copied_batch_tests;
mod entry;
#[cfg(feature = "sync")]
mod left_unsent;
#[cfg(all(test, feature = "sync"))]
mod left_unsent_tests;
mod queue;
#[cfg(test)]
mod removed_fields_tests;
mod set_aside;
#[cfg(feature = "sync")]
mod set_aside_work;
mod snapshot;
#[cfg(test)]
mod stated_version_tests;
mod to_compute;
#[cfg(all(test, feature = "sync"))]
mod unsent_tests;

#[cfg(feature = "sync")]
pub(crate) use apply::{Partly, TouchedRecords};
pub(crate) use checks::check_change;
#[cfg(test)]
pub(crate) use entry::with_saw;
pub(crate) use entry::{
    MAX_ENTRY_BYTES, attachments_bound, count_log_move, encode_transaction, transaction_bound,
    write_bound,
};
#[cfg(feature = "sync")]
pub use left_unsent::LeftUnsent;
pub use set_aside::SetAsideReport;
#[cfg(feature = "sync")]
pub(crate) use set_aside::{MovedWrites, cap, raise};
#[cfg(feature = "sync")]
pub use set_aside_work::SetAsideWork;
#[cfg(feature = "raw-entries")]
pub use snapshot::{SNAPSHOT_FORMAT, SnapshotLoad, SnapshotReport};
pub(crate) use to_compute::ToCompute;

use std::collections::BTreeMap;

use crate::error::{Error, ErrorKind};

/// One transaction of the change log, in its canonical encoding (`spec/storage.md` section 5.6).
///
/// **Unstable**, as [`Database::entries_since`] and [`Database::apply`] are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    bytes: Vec<u8>,
}

#[cfg_attr(
    not(feature = "raw-entries"),
    allow(dead_code, reason = "the calls that use it need `raw-entries`")
)]
impl Entry {
    /// An entry from its bytes, as another device sent them. Nothing is checked until it is
    /// applied.
    #[must_use]
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }

    /// The entry's bytes: the transaction's canonical encoding.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The entry's bytes, taken out.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

/// A part of the entries another device lacks, as [`Database::entries_page`] gives it.
///
/// **Unstable**, as [`Database::entries_page`] is.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct EntryPage {
    /// The entries, in an order in which they can be applied.
    pub entries: Vec<Entry>,
    /// Where the next part starts; `None` when this part holds the last entries. (Unlike a
    /// query's cursor, the end is known here, so `None` means no part is left.)
    pub next: Option<EntryCursor>,
}

/// Where the next part of [`Database::entries_page`] starts: the last entry given, and how far
/// each device's entries were given. It is valid for the database that gave it.
///
/// **Unstable**, as [`Database::entries_page`] is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryCursor {
    txn: i64,
    digest: Vec<u8>,
    /// The log's `logMoves` count when it was given.
    moves: i64,
    given: BTreeMap<crate::DeviceId, u64>,
}

/// What applying a list of entries did.
///
/// **Unstable**, as [`Database::apply`] is.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct ApplyReport {
    /// Entries taken in.
    pub applied: usize,
    /// Entries this device already held: sent again, and ignored.
    pub already_held: usize,
    /// Entries not taken in yet, because this device lacks a transaction before them or one
    /// they saw. They are not stored; send them again later.
    pub held_back: usize,
    /// Entries not taken in because the cut-offs sync gave exclude them
    /// (`spec/storage.md` section 5.7). They are not stored; there is no use sending them
    /// again until those change.
    pub excluded: usize,
    /// Entries refused, by their place in the list, with the reason: `invalidEncoding`,
    /// `schemaMismatch`, `invalidValue` or `writeIdReused`. Nothing of them is stored.
    pub refused: Vec<(usize, Error)>,
}

fn encoding(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidEncoding, message)
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidValue, message)
}
