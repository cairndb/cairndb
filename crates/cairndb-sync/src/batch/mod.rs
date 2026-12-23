//! Sealed batches (`spec/encryption.md` section 9, `spec/sync.md` sections 7.5 and 7.6): the
//! objects that carry a device's transactions to the others, signed by the device and sealed
//! under the epoch's key.
//!
//! - `content`: the transactions as they travel, compressed or not (4.6, 9.1).
//! - `format`: the signed message and hash, the body and padding, the header, sealing (9.1 to
//!   9.3).
//! - `take_in`: taking a sealed batch in, every check of 9.4 in its order.
//! - `transaction`: the device id and write numbers read from a transaction's encoding.
//! - `own`: the end of a device's own chain under one device id: the next number and
//!   `previous`, and signing the next batch.
//! - `gather`: grouping a device's own transactions into batches by the batching window.
//!
//! Transactions travel as their canonical encodings (`spec/storage.md` section 5.6), the bytes
//! of the core's `Entry`: the core's `entries_since` gives a device's own, and its `apply` takes
//! in those of a batch that passed its checks. Batches of one device id are numbered from 1
//! with no holes, each naming the hash of the one before, so they form a chain.

mod content;
mod format;
mod gather;
mod own;
mod take_in;
#[cfg(test)]
mod tests;
mod transaction;
#[cfg(test)]
mod vectors;

pub use content::{Content, MAX_CONTENT_BYTES, Packing};
pub use format::{Batch, HEADER_LENGTH, Header, MAX_SEALED_BATCH_BYTES, MAX_TRANSACTION_BYTES};
pub use gather::{GatherOptions, Gatherer, MIN_BATCH_BYTES};
pub use own::OwnChain;
pub use take_in::{
    Devices, HeldBatches, Link, Opened, Received, Taken, Waiting, check_chain, check_writes,
    is_quarantined, open, take_in,
};
#[cfg(test)]
pub(crate) use transaction::tests::transaction as test_transaction;
pub(crate) use transaction::{span, span_and_saw};
