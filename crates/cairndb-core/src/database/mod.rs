//! A database: opening and creating it, moving it to newer schema versions, and reading records
//! (`spec/storage.md` sections 4, 7 and 10).
//!
//! - [`open`]: opening and creating a database, with its options, and closing it.
//! - [`settings`]: the SQLite settings an app chooses: durability, checkpoints, cache, page size.
//! - [`path`]: database paths as SQLite is given them: file paths, never URIs.
//! - [`probe`]: telling a CairnDB database from another file before opening or deleting it.
//! - [`meta`]: the settings in `cairn_meta`.
//! - [`missing_pages`]: noticing a write-ahead log that is not the database file's own.
//! - [`moves`]: moving a database to a newer schema version.
//! - [`read`]: reading records, and the version vector.
//! - [`copies`]: a copy of the file open beside the original takes a new device id.
//! - [`local_id`]: the second device id, of local-only collections.
//! - [`delete`]: deleting a whole database.
//! - [`layer`]: a layer the database's files go through (encryption at rest), and its connection.
//! - [`swap`]: changing the database's files by copying them into new ones.
//! - `sealed`: what sync records outside the file beside the write number: the batch number
//!   sealed last, claimed before a batch is sent, and the report sequence (feature `sync`).
//! - `sync_record`: what sync keeps in the file across a restart, and this device's own ids
//!   (feature `sync`).
//! - `take_id`: a device id sync gives, with the transactions never sent moved under it
//!   (feature `sync`).

mod copies;
mod delete;
mod layer;
pub(crate) mod local_id;
mod meta;
mod missing_pages;
mod moves;
mod open;
mod path;
mod probe;
mod read;
#[cfg(feature = "sync")]
mod sealed;
mod settings;
mod swap;
#[cfg(feature = "sync")]
mod sync_record;
#[cfg(feature = "sync")]
mod take_id;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::Connection;

use crate::error::Result;
use crate::merge::custom::{RuleFailures, RuleFunction};
use crate::merge::quarantine::QuarantineReport;
use crate::platform::{DeviceId, Platform};
use crate::schema::CollectionDef;
use crate::schema::chain::{Chain, CollectionId, FieldId};
use local_id::LocalDevice;

pub use layer::{FileLayer, LayerSettings};
pub(crate) use meta::{meta_i64, set_meta, write_number_to_i64};
#[cfg(test)]
pub(crate) use moves::WRITES_NEWER_THAN;
pub use open::OpenOptions;
pub use settings::{Checkpoint, Durability};
pub use swap::FileChange;
#[cfg(feature = "sync")]
pub use sync_record::{SyncBatch, SyncChange, SyncMeta, SyncRecord, SyncSent};

/// Where a database is stored.
#[derive(Clone, Copy, Debug)]
pub enum Location<'a> {
    /// In memory, gone when the database is closed.
    Memory,
    /// In a file. On the web, a path in the platform's SQLite file system. The path is always a
    /// file path, never a SQLite URI: one that starts with `file:` names a file of that name.
    File(&'a Path),
}

/// One CairnDB database on one device.
///
/// It is opened with the app's full list of schema versions, oldest first, and moves itself to
/// the newest. All writes go through [`Database::write`] or its one-write shorthands.
pub struct Database {
    pub(crate) conn: Connection,
    pub(crate) platform: Box<dyn Platform>,
    pub(crate) chain: Chain,
    pub(crate) version: u32,
    /// This device's id, which its writes are numbered under (`spec/storage.md` section 4.5).
    pub(crate) device: DeviceId,
    /// The row of [`Database::device`] in `cairn_devices`: the number the log stores its
    /// writes under.
    pub(crate) device_row: i64,
    /// The highest write number this device has used under its id.
    pub(crate) held: u64,
    /// This device's last clock reading, wall and count (`spec/merge-rules.md` section 3.2).
    pub(crate) clock: (i64, i64),
    /// Custom rules the app registered, by name.
    pub(crate) rules: BTreeMap<String, Arc<RuleFunction>>,
    /// Custom rule failures not yet taken by the app.
    pub(crate) rule_failures: RefCell<RuleFailures>,
    /// Quarantines not yet taken by the app.
    pub(crate) quarantine_reports: Vec<QuarantineReport>,
    pub(crate) query_options: crate::query::ActiveQueryOptions,
    /// The live queries subscribed (`spec/query.md` section 11).
    pub(crate) live: crate::live::Live,
    /// Migration functions, settings and reports (`spec/migrations.md`).
    pub(crate) migrations: crate::migrate::State,
    /// The database's name, as the app gave it when opening.
    pub(crate) name: String,
    /// The database file, or `None` in memory.
    pub(crate) path: Option<PathBuf>,
    /// The device id of local-only collections (`spec/storage.md` section 4.7).
    pub(crate) local: LocalDevice,
    /// How durable a commit is, as the app opened it.
    pub(crate) durability: Durability,
    /// The app's function giving the key of a record inserted without one.
    pub(crate) key_generator: Option<Box<crate::write::KeyGenerator>>,
    /// The staged imports under way ([`Database::import_begin`]).
    pub(crate) staged_imports: crate::import::StagedImports,
    /// Whether a take of a device id that did not reach the file left records it could not
    /// put back (`spec/storage.md` section 15.1): until they go back, nothing is written or
    /// claimed under the current id.
    #[cfg(feature = "sync")]
    pub(crate) take_unsettled: bool,
    /// Whether this open made the database: its file held no CairnDB database before.
    #[cfg(feature = "raw-entries")]
    pub(crate) created: bool,
    /// A mark of each attachment a read found does not fit the stream at its address: every
    /// later read of it fails with `tampered`. Kept in memory, not in the file (`spec/storage.md` section
    /// 15.2).
    #[cfg(feature = "attachments")]
    pub(crate) tampered: std::cell::RefCell<std::collections::BTreeSet<[u8; 32]>>,
    /// The downloads of attachment content reads asked for, and what a download found
    /// missing. Kept in memory (`spec/sync.md` section 7.10).
    #[cfg(feature = "attachments")]
    pub(crate) transfers: std::cell::RefCell<crate::attachment::transfers::Transfers>,
    /// How many local edits took the shortcut of `spec/storage.md` section 9.1, for tests.
    #[cfg(test)]
    pub(crate) local_edits: std::cell::Cell<u64>,
    /// How many received writes took the same shortcut (`spec/storage.md` section 9.2), for
    /// tests.
    #[cfg(test)]
    pub(crate) received_edits: std::cell::Cell<u64>,
    /// How many records received transactions left to compute from their whole log
    /// (`spec/storage.md` section 9.2), for tests.
    #[cfg(test)]
    pub(crate) received_computes: std::cell::Cell<u64>,
    /// What translating writes took (`spec/migrations.md` section 4), for tests.
    #[cfg(test)]
    pub(crate) translating: std::cell::Cell<crate::migrate::Translating>,
    /// How many times `apply` tried an entry, for tests.
    #[cfg(test)]
    pub(crate) apply_tries: std::cell::Cell<usize>,
    /// The records the received transactions of the running SQLite transaction left to compute,
    /// each once, before it commits (`spec/storage.md` section 9.2). Empty between calls.
    pub(crate) to_compute: crate::merge::exchange::ToCompute,
    /// The layer the database's files go through, if any. It comes after the connection, so
    /// that it is dropped after the connection that uses it.
    pub(crate) layer: Option<Box<dyn FileLayer>>,
    /// The database's [lock](crate::FileChange::lock_file), on a platform that has one. It is
    /// the last field, so that it is released once the connection is closed.
    pub(crate) files_lock: Option<Box<dyn std::any::Any + Send>>,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database")
            .field("version", &self.version)
            .field("device", &self.device)
            .field("held", &self.held)
            .finish_non_exhaustive()
    }
}

/// A view of one collection in the schema version the device runs.
pub(crate) struct View<'a> {
    pub id: CollectionId,
    pub name: &'a str,
    pub def: &'a CollectionDef,
    pub ids: &'a BTreeMap<String, FieldId>,
}

impl View<'_> {
    /// The fields that have a column, with their ids.
    pub fn value_fields(
        &self,
    ) -> impl Iterator<Item = (&String, FieldId, &crate::schema::FieldDef)> {
        self.def
            .fields
            .iter()
            .filter(|(_, f)| f.has_value())
            .map(|(path, f)| (path, self.ids[path], f))
    }
}

/// An SQLite transaction that rolls back unless committed.
pub(crate) struct SqlTransaction<'c> {
    conn: &'c Connection,
    done: bool,
}

impl<'c> SqlTransaction<'c> {
    pub fn begin(conn: &'c Connection) -> Result<Self> {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(Self { conn, done: false })
    }

    pub fn commit(mut self) -> Result<()> {
        self.conn.execute_batch("COMMIT")?;
        self.done = true;
        Ok(())
    }
}

impl Drop for SqlTransaction<'_> {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

impl Database {
    /// Whether this open made the database, rather than opening one its file held: a binding
    /// gives the raw change log of a test database only when the test made it (it is not an
    /// app's own file opened as a test database).
    ///
    /// **Unstable**: it may change or go in any version, without notice. Only with
    /// `raw-entries`, as the calls it guards.
    #[cfg(feature = "raw-entries")]
    #[must_use]
    pub fn created_on_open(&self) -> bool {
        self.created
    }

    /// This device's id.
    #[must_use]
    pub fn device_id(&self) -> DeviceId {
        self.device
    }

    /// How durable a commit is, as the database was opened. Sync needs
    /// [`Durability::Full`] (`spec/storage.md` section 4.5).
    #[must_use]
    pub fn durability(&self) -> Durability {
        self.durability
    }

    /// Whether the database's file is plain on disk: it is a file, and no file layer that
    /// encrypts it ([`FileLayer::encrypts`]) goes between it and the disk. Sync refuses such a
    /// database unless the app says it keeps it plain on purpose (`spec/encryption.md`
    /// section 11).
    #[must_use]
    pub fn plain_on_disk(&self) -> bool {
        self.path.is_some() && !self.layer.as_ref().is_some_and(|layer| layer.encrypts())
    }

    /// The schema version the database runs.
    #[must_use]
    pub fn schema_version(&self) -> u32 {
        self.version
    }
}

/// The tables that hold a write's rows by its device and write number: what moves when a
/// write moves to another device id.
pub(crate) const WRITE_TABLES: [&str; 6] = [
    "cairn_writes",
    "cairn_changes",
    "cairn_attachment_changes",
    "cairn_migrated",
    "cairn_migrated_changes",
    "cairn_migration_failures",
];

/// Gives the file's free pages back to the file system, in a file made with incremental vacuum
/// (`spec/storage.md` section 3); the file shrinks at the next checkpoint. A file made without
/// it keeps them for later writes.
pub(crate) fn give_back_free_pages(conn: &rusqlite::Connection) -> Result<()> {
    let vacuum: i64 = conn.query_row("PRAGMA auto_vacuum", [], |r| r.get(0))?;
    if vacuum == 2 {
        // It frees one page each step: step it to the end.
        let mut statement = conn.prepare("PRAGMA incremental_vacuum")?;
        let mut rows = statement.query([])?;
        while rows.next()?.is_some() {}
    }
    Ok(())
}
