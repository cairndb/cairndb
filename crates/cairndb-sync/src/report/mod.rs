//! Reports, stability, compaction and snapshots (`spec/sync.md` section 8), as far as this
//! version goes: reports and stability.
//!
//! - `format`: a report's header, content, signed message, padding and seal, and reading one
//!   back with the checks of 8.1.
//! - `stability`: settled reports and stable batches from the reports a device keeps (8.2).
//!
//! Which snapshots count as far as the device list decides is the device list's
//! ([`State::snapshot_signer_counts`](crate::device_list::State::snapshot_signer_counts)).

mod format;
mod stability;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod vectors;

pub use format::{Content, MAX_REPORT_BYTES, REPORT_HEADER_LENGTH, Report, ReportHeader};
pub use stability::{Stability, devices_of, is_usable, stability};
