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
use crate::storage::FORMAT;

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
        return Ok(());
    }
    let tx = SqlTransaction::begin(conn)?;
    for from in format..FORMAT {
        upgrade_from(conn, platform, from)?;
    }
    set_meta(conn, "format", FORMAT)?;
    tx.commit()?;
    log_to(platform, database, LogLevel::Info, "formatUpgraded", |_| {
        format!("upgraded storage format {format} to {FORMAT}")
    });
    Ok(())
}

/// One step: from format `from` to the next.
fn upgrade_from(conn: &Connection, platform: &dyn Platform, from: i64) -> Result<()> {
    match from {
        // Format 2 adds the local id of local-only collections (section 4.7).
        1 => {
            conn.execute_batch(
                "ALTER TABLE cairn_devices ADD COLUMN local INTEGER NOT NULL DEFAULT 0",
            )?;
            crate::local::add_local_device(conn, platform)
        }
        _ => err(
            ErrorKind::Storage,
            format!("no upgrade from storage format {from}"),
        ),
    }
}
