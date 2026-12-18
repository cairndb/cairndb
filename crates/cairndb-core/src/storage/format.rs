//! Storage format upgrades (`spec/storage.md` section 4.6).
//!
//! The format number in `cairn_meta` says how the file is laid out. On opening, a database in
//! an older format is upgraded, one format at a time, in one SQLite transaction: either every
//! step is made or none is. A database in a newer format is refused with `formatTooNew` before
//! anything in it is touched.

use rusqlite::Connection;

use crate::database::{SqlTransaction, meta_i64, set_meta};
use crate::error::{ErrorKind, Result, err};
use crate::log::{LogLevel, log_to};
use crate::platform::Platform;
use crate::storage::{
    CREATE_ATTACHMENT_TABLES, CREATE_SYNC_TABLES, CREATE_WRITES_DELETES_INDEX,
    CREATE_WRITES_TXN_INDEX, FORMAT,
};

/// Checks the format of an open database file and upgrades it to [`FORMAT`] if it is older.
pub(crate) fn check_and_upgrade(
    conn: &Connection,
    platform: &dyn Platform,
    database: &str,
) -> Result<()> {
    let format = meta_i64(conn, "format")?;
    if format > FORMAT {
        return err(
            ErrorKind::FormatTooNew,
            format!(
                "the database uses storage format {format}; this version of CairnDB knows up to {FORMAT}"
            ),
        );
    }
    if format < 1 {
        return err(
            ErrorKind::Storage,
            format!("cairn_meta holds storage format {format}, which never existed"),
        );
    }
    if format == FORMAT {
        // Format 2 files made before the indexes `cairn_writes_txn` and `cairn_writes_deletes`
        // were part of the format gain them here. They change nothing an older core of format 2
        // would misread.
        conn.execute_batch(CREATE_WRITES_TXN_INDEX)?;
        conn.execute_batch(CREATE_WRITES_DELETES_INDEX)?;
        let tx = SqlTransaction::begin(conn)?;
        add_sync_layout(conn)?;
        conn.execute_batch(CREATE_ATTACHMENT_TABLES)?;
        return tx.commit();
    }
    let tx = SqlTransaction::begin(conn)?;
    for from in format..FORMAT {
        upgrade_from(conn, platform, from)?;
    }
    // Also after an upgrade from an early format 2 file, once there is a format 3.
    conn.execute_batch(CREATE_WRITES_TXN_INDEX)?;
    conn.execute_batch(CREATE_WRITES_DELETES_INDEX)?;
    add_sync_layout(conn)?;
    conn.execute_batch(CREATE_ATTACHMENT_TABLES)?;
    set_meta(conn, "format", FORMAT)?;
    tx.commit()?;
    log_to(platform, database, LogLevel::Info, "formatUpgraded", |_| {
        format!("upgraded storage format {format} to {FORMAT}")
    });
    Ok(())
}

/// The part of the step from format 1 to 2 for data migrations: the three tables of section 13,
/// and `cairn_conflicts` made again with role 4 allowed, its rows kept; then the index of
/// section 5 that finds a transaction's writes.
const MIGRATIONS_1_TO_2: &str = "
CREATE TABLE cairn_migrated (
  dev    INTEGER NOT NULL,
  number INTEGER NOT NULL,
  shape  INTEGER NOT NULL,
  kind   INTEGER NOT NULL,
  PRIMARY KEY (dev, number, shape)
) STRICT, WITHOUT ROWID;

CREATE TABLE cairn_migrated_changes (
  dev    INTEGER NOT NULL,
  number INTEGER NOT NULL,
  shape  INTEGER NOT NULL,
  field  INTEGER NOT NULL,
  rule   INTEGER NOT NULL,
  value  BLOB NOT NULL,
  made   INTEGER NOT NULL,
  step   INTEGER NOT NULL,
  PRIMARY KEY (dev, number, shape, field)
) STRICT, WITHOUT ROWID;

CREATE TABLE cairn_migration_failures (
  dev     INTEGER NOT NULL,
  number  INTEGER NOT NULL,
  shape   INTEGER NOT NULL,
  version INTEGER NOT NULL,
  step    INTEGER NOT NULL,
  PRIMARY KEY (dev, number, shape, version, step)
) STRICT, WITHOUT ROWID;

CREATE TABLE cairn_conflicts_2 (
  collection INTEGER NOT NULL,
  key        TEXT NOT NULL,
  field      INTEGER NOT NULL,
  role       INTEGER NOT NULL,
  dev        INTEGER,
  number     INTEGER,
  value      BLOB,
  CHECK ((role IN (1, 2) AND dev IS NOT NULL AND number IS NOT NULL AND value IS NULL)
      OR (role = 3 AND dev IS NULL AND number IS NULL AND value IS NOT NULL)
      OR (role = 4 AND dev IS NOT NULL AND number IS NOT NULL AND value IS NOT NULL))
) STRICT;
INSERT INTO cairn_conflicts_2 SELECT collection, key, field, role, dev, number, value
  FROM cairn_conflicts;
DROP TABLE cairn_conflicts;
ALTER TABLE cairn_conflicts_2 RENAME TO cairn_conflicts;
CREATE INDEX cairn_conflicts_record ON cairn_conflicts (collection, key, field);
CREATE INDEX cairn_writes_txn ON cairn_writes (txn, number);
";

/// What sync keeps in the file (`spec/storage.md` section 15.1): the `own`, `claimed`,
/// `pending` and `capped` columns of `cairn_devices` (`own` set for the device id in use), and
/// the sync tables. Format 2 files made
/// before them gain them here; they change nothing an older core of format 2 would misread, and
/// no core that writes format 2 has been released (section 4.6).
fn add_sync_layout(conn: &Connection) -> Result<()> {
    let has_own: bool = conn.query_row(
        "SELECT count(*) FROM pragma_table_info('cairn_devices') WHERE name = 'own'",
        [],
        |r| r.get::<_, i64>(0).map(|n| n > 0),
    )?;
    if !has_own {
        conn.execute_batch(
            "ALTER TABLE cairn_devices ADD COLUMN own INTEGER NOT NULL DEFAULT 0;
             UPDATE cairn_devices SET own = 1
               WHERE dev = (SELECT value FROM cairn_meta WHERE name = 'device');",
        )?;
    }
    for column in ["claimed", "pending", "capped"] {
        let has: bool = conn.query_row(
            "SELECT count(*) FROM pragma_table_info('cairn_devices') WHERE name = ?1",
            [column],
            |r| r.get::<_, i64>(0).map(|n| n > 0),
        )?;
        if !has {
            conn.execute_batch(&format!(
                "ALTER TABLE cairn_devices ADD COLUMN {column} INTEGER NOT NULL DEFAULT 0"
            ))?;
        }
    }
    conn.execute_batch(CREATE_SYNC_TABLES)?;
    Ok(())
}

/// One step: from format `from` to the next.
fn upgrade_from(conn: &Connection, platform: &dyn Platform, from: i64) -> Result<()> {
    match from {
        // Format 2 adds the local id of local-only collections (section 4.7), the tables of
        // migrated writes with computed versions in `cairn_conflicts` (section 13), and the
        // index that finds a transaction's writes (section 5).
        1 => {
            conn.execute_batch(
                "ALTER TABLE cairn_devices ADD COLUMN local INTEGER NOT NULL DEFAULT 0",
            )?;
            crate::database::local_id::add_local_device(conn, platform)?;
            conn.execute_batch(MIGRATIONS_1_TO_2)?;
            Ok(())
        }
        _ => err(
            ErrorKind::Storage,
            format!("no upgrade from storage format {from}"),
        ),
    }
}
