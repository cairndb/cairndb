//! The SQLite settings an app may choose when it opens a database: how durable a commit is, when
//! the write-ahead log is copied back into the file, how much memory the page cache takes, and
//! the page size of a new file. Each is a trade-off for the app; the defaults are SQLite's own
//! (`spec/storage.md` section 3).

use rusqlite::Connection;

use crate::error::{ErrorKind, Result, err};

/// How durable a committed transaction is ([`OpenOptions::with_durability`]).
///
/// [`OpenOptions::with_durability`]: super::OpenOptions::with_durability
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Durability {
    /// Every commit is on the disk before it returns (SQLite's `synchronous = FULL`). The default.
    #[default]
    Full,
    /// A commit returns before it is on the disk (SQLite's `synchronous = NORMAL` in WAL mode).
    /// Writes are faster; a power cut or a crash of the operating system may lose the
    /// transactions since the last checkpoint (with [`Checkpoint`] `pages` 0, since the database
    /// opened), never corrupt the file. Only SQLite's own wait for the disk goes: the
    /// platform still puts the write-number record on the disk before each commit. A crash of a
    /// native app alone, with the operating system still running, loses nothing. If its own transactions
    /// were lost, the database takes a new device id when it opens (`spec/storage.md` section 4.5);
    /// lost writes to local-only collections keep the id, and their write ids are given again.
    ///
    /// A database that syncs needs [`Durability::Full`] (`spec/storage.md` section 4.5): a
    /// received transaction lost after this device reported holding it would go unnoticed.
    /// Not used for a database in memory.
    Normal,
}

/// When SQLite copies the write-ahead log back into the database file
/// ([`OpenOptions::with_checkpoint`]).
///
/// [`OpenOptions::with_checkpoint`]: super::OpenOptions::with_checkpoint
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Checkpoint {
    /// Copy the log back once it holds about this many pages (SQLite's `wal_autocheckpoint`).
    /// 1000 by default. 0 never copies it while the database is open, only when it closes, so
    /// the log grows with every write until then.
    pub pages: u32,
    /// The size in bytes the log file is cut back to after it was copied back (SQLite's
    /// `journal_size_limit`), or `None` (the default) to leave it at the largest size it reached.
    pub size_limit: Option<u64>,
}

impl Checkpoint {
    /// SQLite's defaults: 1000 pages, no size limit.
    pub const DEFAULT: Self = Self {
        pages: 1000,
        size_limit: None,
    };

    /// Settings with these values.
    #[must_use]
    pub const fn new(pages: u32, size_limit: Option<u64>) -> Self {
        Self { pages, size_limit }
    }
}

impl Default for Checkpoint {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The page cache's size in KiB by default: SQLite's own default (about 2 MB).
pub(super) const DEFAULT_CACHE_SIZE: u32 = 2000;

/// The page size of a new database file by default: SQLite's own default.
pub(super) const DEFAULT_PAGE_SIZE: u32 = 4096;

/// The settings of [`OpenOptions`](super::OpenOptions) that become SQLite pragmas.
#[derive(Clone, Copy, Debug)]
pub(super) struct FileSettings {
    pub durability: Durability,
    pub checkpoint: Checkpoint,
    pub cache_size: u32,
    pub page_size: u32,
}

impl FileSettings {
    /// Refuses a value SQLite would not take, with `invalidValue` naming the option, before
    /// anything is opened.
    pub fn check(&self) -> Result<()> {
        if !self.page_size.is_power_of_two() || !(512..=65_536).contains(&self.page_size) {
            return err(
                ErrorKind::InvalidValue,
                format!(
                    "`page_size` must be a power of two from 512 to 65536; got {}",
                    self.page_size
                ),
            );
        }
        if i32::try_from(self.checkpoint.pages).is_err() {
            return err(
                ErrorKind::InvalidValue,
                format!(
                    "`checkpoint.pages` must be at most {}; got {}",
                    i32::MAX,
                    self.checkpoint.pages
                ),
            );
        }
        if let Some(limit) = self.checkpoint.size_limit
            && i64::try_from(limit).is_err()
        {
            return err(
                ErrorKind::InvalidValue,
                format!(
                    "`checkpoint.size_limit` must be at most {}; got {limit}",
                    i64::MAX
                ),
            );
        }
        if i32::try_from(self.cache_size).is_err() {
            return err(
                ErrorKind::InvalidValue,
                format!(
                    "`cache_size` must be at most {} KiB; got {}",
                    i32::MAX,
                    self.cache_size
                ),
            );
        }
        Ok(())
    }

    /// Sets durability, checkpoints and the cache on `conn`, once it is in WAL mode.
    pub fn apply(&self, conn: &Connection) -> Result<()> {
        let synchronous = match self.durability {
            Durability::Full => "FULL",
            Durability::Normal => "NORMAL",
        };
        let size_limit = self
            .checkpoint
            .size_limit
            .map_or(-1, |limit| i64::try_from(limit).unwrap_or(i64::MAX));
        conn.execute_batch(&format!(
            "PRAGMA synchronous = {synchronous}; PRAGMA cache_size = -{};",
            self.cache_size
        ))?;
        // These two answer with a row.
        conn.query_row(
            &format!("PRAGMA wal_autocheckpoint = {}", self.checkpoint.pages),
            [],
            |_| Ok(()),
        )?;
        conn.query_row(
            &format!("PRAGMA journal_size_limit = {size_limit}"),
            [],
            |_| Ok(()),
        )?;
        Ok(())
    }
}

/// Sets the page size of a new, empty database file, before anything is written to it, and
/// incremental vacuum, so that pages a later version frees can be given back to the file system
/// (`spec/storage.md` section 3). On a file that holds pages SQLite keeps what it has, so this
/// does nothing.
pub(super) fn set_new_page_size(conn: &Connection, page_size: u32) -> Result<()> {
    let pages: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
    if pages == 0 {
        conn.execute_batch(&format!(
            "PRAGMA page_size = {page_size}; PRAGMA auto_vacuum = INCREMENTAL"
        ))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{Checkpoint, Durability};
    use crate::database::{Database, Location, OpenOptions};
    use crate::schema::Schema;
    use crate::test_platform::TestPlatform;

    fn pragma(db: &Database, name: &str) -> i64 {
        db.conn
            .query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
            .unwrap()
    }

    fn open(path: &std::path::Path, options: OpenOptions) -> Database {
        let schema = Schema::from_json(&serde_json::json!({
            "version": 1,
            "collections": { "items": {
                "primaryKey": "id", "fields": { "id": { "type": "string" } }
            } }
        }))
        .unwrap();
        Database::open_with(
            Location::File(path),
            "test",
            &[schema],
            Box::new(Arc::new(TestPlatform::new(1_000, 1))),
            options,
        )
        .unwrap()
    }

    /// A database is made by the open that finds its file empty or missing, and by an open in
    /// memory; reopening its file does not make it.
    #[test]
    fn created_on_open_tells_a_new_database_from_one_reopened() {
        let dir = std::env::temp_dir().join(format!("cairndb-created-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // One platform, so that reopening finds the write-number record it left.
        let platform = Arc::new(TestPlatform::new(1_000, 2));
        let schema = Schema::parse(
            r#"{"version": 1, "collections": {"items": {"primaryKey": "id",
                "fields": {"id": {"type": "string"}}}}}"#,
        )
        .unwrap();
        let at = |location: Location<'_>| {
            Database::open(
                location,
                "test",
                std::slice::from_ref(&schema),
                Box::new(Arc::clone(&platform)),
            )
            .unwrap()
        };
        let path = dir.join("made.db");
        let first = at(Location::File(&path));
        assert!(first.created_on_open());
        drop(first);
        assert!(!at(Location::File(&path)).created_on_open());
        let empty = dir.join("empty.db");
        std::fs::write(&empty, b"").unwrap();
        assert!(at(Location::File(&empty)).created_on_open());
        assert!(at(Location::Memory).created_on_open());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_settings_reach_sqlite_and_the_defaults_are_sqlites() {
        let dir = std::env::temp_dir().join(format!("cairndb-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let db = open(&dir.join("default.db"), OpenOptions::default());
        // synchronous: 2 is FULL, 1 is NORMAL
        assert_eq!(pragma(&db, "synchronous"), 2);
        assert_eq!(pragma(&db, "wal_autocheckpoint"), 1000);
        assert_eq!(pragma(&db, "journal_size_limit"), -1);
        assert_eq!(pragma(&db, "cache_size"), -2000);
        assert_eq!(pragma(&db, "page_size"), 4096);
        db.close().unwrap();

        let db = open(
            &dir.join("chosen.db"),
            OpenOptions::default()
                .with_durability(Durability::Normal)
                .with_checkpoint(Checkpoint::new(0, Some(65_536)))
                .with_cache_size(8192)
                .with_page_size(8192),
        );
        assert_eq!(pragma(&db, "synchronous"), 1);
        assert_eq!(pragma(&db, "wal_autocheckpoint"), 0);
        assert_eq!(pragma(&db, "journal_size_limit"), 65_536);
        assert_eq!(pragma(&db, "cache_size"), -8192);
        assert_eq!(pragma(&db, "page_size"), 8192);
        db.close().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
