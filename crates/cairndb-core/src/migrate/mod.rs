//! Data migrations (`spec/migrations.md`, `spec/storage.md` section 13).
//!
//! A schema version may declare migration steps per collection. A migration never writes:
//! each write made under an older version is **translated** into the newer version's shape
//! when its record is computed, and the translated writes merge like any others.
//!
//! - [`steps`]: the steps as a schema declares them, and the checks on them.
//! - [`run`]: running one step: built-in expressions, custom functions, examples.
//! - [`translate`]: a record's writes in their shapes at each version, the merge with them,
//!   and the derived rows of `cairn_migrated`, `cairn_migrated_changes` and
//!   `cairn_migration_failures`.
//! - [`stand_in`]: what stands for a long output whose value is not kept.
//! - [`moving`]: moving to a version with steps: translating in batches before the move's
//!   last transaction, progress, development mode, the functions build and retries.
//! - [`functions`]: the custom functions the app registers.
//! - [`reports`]: progress and failures, as the app is told them.
//! - [`state`]: the functions, settings and reports a database holds while open.
//!
//! Custom steps call functions the app registers by name ([`Migrations`]), as custom merge
//! rules do.

mod functions;
#[cfg(test)]
mod long_logs_tests;
pub(crate) mod moving;
#[cfg(test)]
mod outputs_tests;
mod reports;
pub(crate) mod run;
pub(crate) mod stand_in;
mod state;
pub(crate) mod steps;
pub(crate) mod translate;

pub use functions::{MigrationFunction, Migrations};
pub use reports::{MigrationFailure, MigrationProgress, ProgressHandler};
pub(crate) use state::State;
pub use steps::Step;
#[cfg(test)]
pub(crate) use translate::Translating;
pub(crate) use translate::{Reuse, compute, held_rows, write_rows};
