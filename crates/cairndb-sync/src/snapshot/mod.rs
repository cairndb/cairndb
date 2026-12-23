//! Snapshots (`spec/sync.md` sections 8.3 and 8.4): the signed header, the key of the content,
//! which snapshots count, which transactions they make late, and the frontier of a snapshot to
//! make. Pure functions and values; the state machine that fetches, makes and puts snapshots is
//! in [`protocol`](crate::protocol).
//!
//! - `header`: a header's fields, its deterministic CBOR, the signed message and the content's
//!   key.
//! - `content`: a content in the stream, compressed in blocks or as it is.
//! - `counts`: whether a snapshot counts on a device, what it holds of a frontier, and the late
//!   rule.
//! - `frontier`: choosing a snapshot frontier from stability and the settled reports.
//!
//! The content itself (the compacted log in its export form) and compaction are the core's
//! (`spec/storage.md` section 15): the state machine asks its caller for them through actions.

mod content;
mod counts;
mod frontier;
mod header;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod vectors;

pub use content::{ContentForm, ContentReader, ContentWriter};
pub use counts::{FrontierHeld, counts, frontier_held, frontier_writes, is_late};
pub use frontier::{FrontierInputs, choose_frontier};
pub use header::{
    Frontier, HeaderBody, MAX_SNAPSHOT_HEADER_BYTES, SnapshotHeader, SnapshotId, snapshot_key,
};
