//! Snapshots (`spec/sync.md` sections 8.3 and 8.4): the signed header, the key of the content,
//! which snapshots count, and the frontier of a snapshot to make. Pure functions and values; the state machine that fetches, makes and puts snapshots is
//! in [`protocol`](crate::protocol).
//!
//! - `header`: a header's fields, its deterministic CBOR, the signed message and the content's
//!   key.
//! - `content`: a content in the stream, compressed in blocks or as it is.
//! - `counts`: whether a snapshot counts on a device, and what it holds of a frontier.
//! - `frontier`: choosing a snapshot frontier from stability.
//!
//! The content itself (the log in its export form) is the core's
//! (`spec/storage.md` section 5.9): the state machine asks its caller for it through actions.

mod content;
mod counts;
mod frontier;
mod header;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod vectors;

pub use content::{ContentForm, ContentReader, ContentWriter};
pub use counts::{FrontierHeld, counts, frontier_held, frontier_writes};
pub use frontier::{FrontierInputs, choose_frontier};
pub use header::{
    Frontier, HeaderBody, MAX_SNAPSHOT_HEADER_BYTES, SnapshotHeader, SnapshotId, snapshot_key,
};
