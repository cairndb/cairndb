//! What migrations tell the app: the progress of a move, and the failures of migration
//! functions (`spec/migrations.md` section 5).

use crate::database::Database;
use crate::merge::WriteId;

/// A handler of [`MigrationProgress`] events.
pub type ProgressHandler = dyn FnMut(&MigrationProgress) + Send;

/// The progress of a move to a schema version with migration steps (`migrationProgress`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MigrationProgress {
    /// The version the database moves to.
    pub version: u32,
    /// How many writes are translated so far.
    pub translated: u64,
    /// How many writes the move translates in all.
    pub total: u64,
}

/// A translation whose step failed (`migrationFailed`, `spec/migrations.md` section 4.4). The
/// step's outputs keep older values for that write until a retry succeeds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationFailure {
    /// The schema version of the step.
    pub version: u32,
    /// The collection.
    pub collection: String,
    /// The record's key.
    pub key: String,
    /// The step's place in that version's `migrate` list as the app wrote it, from 0.
    pub step: u32,
    /// The write whose translation failed.
    pub write: WriteId,
    /// What went wrong.
    pub message: String,
}

impl Database {
    /// The failed translations found since the last call, oldest first (`migrationFailed`).
    pub fn take_migration_failures(&self) -> Vec<MigrationFailure> {
        std::mem::take(&mut *self.migrations.failures.borrow_mut())
    }

    /// Sets the handler told the progress of later moves to versions with migration steps.
    pub fn on_migration_progress<F>(&mut self, handler: F)
    where
        F: FnMut(&MigrationProgress) + Send + 'static,
    {
        *self.migrations.progress.borrow_mut() = Some(Box::new(handler));
    }

    pub(crate) fn report_migration_failure(&self, failure: MigrationFailure) {
        self.migrations
            .reported
            .set(self.migrations.reported.get() + 1);
        self.migrations.failures.borrow_mut().push(failure);
    }
}
