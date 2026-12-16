//! Reports and stability (`spec/sync.md` sections 8.1 and 8.2). Snapshots, which build on them,
//! are in [`snapshot`](crate::snapshot).
//!
//! - `format`: a report's header, content, signed message, padding and seal, and reading one
//!   back with the checks of 8.1.
//! - `stability`: settled reports and stable batches from the reports a device keeps (8.2).

mod format;
mod stability;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod vectors;

pub use format::{Content, MAX_REPORT_BYTES, REPORT_HEADER_LENGTH, Report, ReportHeader};
pub use stability::{Stability, devices_of, is_usable, stability};
