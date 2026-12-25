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
    CREATE_ATTACHMENT_ADDRESS_INDEXES, CREATE_ATTACHMENT_TABLES, CREATE_SYNC_TABLES,
    CREATE_WRITES_DELETES_INDEX, DROP_WRITES_TXN_INDEX, FORMAT,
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
        // Format 2 files made before the first release: they lose the index `cairn_writes_txn`
        // and gain `cairn_writes_deletes` here. That changes nothing an older core of format 2
        // would misread.
        conn.execute_batch(DROP_WRITES_TXN_INDEX)?;
        conn.execute_batch(CREATE_WRITES_DELETES_INDEX)?;
        let tx = SqlTransaction::begin(conn)?;
        add_sync_layout(conn)?;
        conn.execute_batch(CREATE_ATTACHMENT_TABLES)?;
        add_attachment_addresses(conn)?;
        add_unused_asked(conn)?;
        return tx.commit();
    }
    let tx = SqlTransaction::begin(conn)?;
    for from in format..FORMAT {
        upgrade_from(conn, platform, from)?;
    }
    // Also after an upgrade from an early format 2 file, once there is a format 3.
    conn.execute_batch(DROP_WRITES_TXN_INDEX)?;
    conn.execute_batch(CREATE_WRITES_DELETES_INDEX)?;
    add_sync_layout(conn)?;
    conn.execute_batch(CREATE_ATTACHMENT_TABLES)?;
    add_attachment_addresses(conn)?;
    add_unused_asked(conn)?;
    set_meta(conn, "format", FORMAT)?;
    tx.commit()?;
    log_to(platform, database, LogLevel::Info, "formatUpgraded", |_| {
        format!("upgraded storage format {format} to {FORMAT}")
    });
    Ok(())
}

/// The part of the step from format 1 to 2 for data migrations: the three tables of section 13,
/// and `cairn_conflicts` made again with role 4 allowed, its rows kept.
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
";

/// What sync keeps in the file (`spec/storage.md` section 15.1): the `own`, `claimed`,
/// `pending`, `capped`, `brought`, `dropped` and `moved` columns of `cairn_devices` (`own` set
/// for the device id in use), and the sync tables. Format 2 files made before them gain them here; they change nothing an older core of format 2 would misread, and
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
    for column in [
        "claimed", "pending", "capped", "brought", "dropped", "moved",
    ] {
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
    // A column these tables had before the first release, which nothing fills any more.
    let has_counted: bool = conn.query_row(
        "SELECT count(*) FROM pragma_table_info('cairn_snapshots') WHERE name = 'counted'",
        [],
        |r| r.get::<_, i64>(0).map(|n| n > 0),
    )?;
    if has_counted {
        conn.execute_batch("ALTER TABLE cairn_snapshots DROP COLUMN counted")?;
    }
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

/// Gives `cairn_unused` of a format 2 file made before it kept who asked the remote store to
/// delete its content later its `asked` column, empty (`spec/storage.md` section 4.6).
fn add_unused_asked(conn: &Connection) -> Result<()> {
    let has: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('cairn_unused') WHERE name = 'asked')",
        [],
        |r| r.get(0),
    )?;
    if !has {
        conn.execute_batch("ALTER TABLE cairn_unused ADD COLUMN asked BLOB")?;
    }
    Ok(())
}

/// Gives the attachment tables of a format 2 file made before they kept addresses their
/// `address` columns, filled from each row's attachment, then makes their indexes
/// (`spec/storage.md` section 4.6). Files that have the columns only gain missing indexes.
fn add_attachment_addresses(conn: &Connection) -> Result<()> {
    let mut added = false;
    for table in ["cairn_attachment_changes", "cairn_attachments"] {
        let has: bool = conn.query_row(
            &format!(
                "SELECT EXISTS (SELECT 1 FROM pragma_table_info('{table}') WHERE name = 'address')"
            ),
            [],
            |r| r.get(0),
        )?;
        if !has {
            conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN address BLOB"))?;
            added = true;
        }
    }
    if !added {
        conn.execute_batch(CREATE_ATTACHMENT_ADDRESS_INDEXES)?;
        return Ok(());
    }
    let mut statement = conn.prepare(
        "SELECT dev, number, id, value FROM cairn_attachment_changes WHERE address IS NULL",
    )?;
    let rows = statement
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (dev, number, id, value) in rows {
        if let Some(address) = crate::attachment::address_of(&value)? {
            conn.execute(
                "UPDATE cairn_attachment_changes SET address = ?1 WHERE dev = ?2 AND number = ?3 AND id = ?4",
                rusqlite::params![&address[..], dev, number, id],
            )?;
        }
    }
    conn.execute(
        "UPDATE cairn_attachments SET address = (SELECT c.address FROM cairn_attachment_changes c
           WHERE c.dev = cairn_attachments.dev AND c.number = cairn_attachments.number
             AND c.id = cairn_attachments.id)
         WHERE address IS NULL",
        [],
    )?;
    conn.execute_batch(CREATE_ATTACHMENT_ADDRESS_INDEXES)?;
    Ok(())
}
