//! The database's settings in `cairn_meta` (`spec/storage.md` section 4.1).

use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::{Error, ErrorKind, Result, err};

pub(super) fn meta(conn: &Connection, name: &str) -> Result<Option<SqlValue>> {
    Ok(conn
        .query_row(
            "SELECT value FROM cairn_meta WHERE name = ?1",
            [name],
            |r| r.get(0),
        )
        .optional()?)
}

pub(crate) fn meta_i64(conn: &Connection, name: &str) -> Result<i64> {
    match meta(conn, name)? {
        Some(SqlValue::Integer(n)) => Ok(n),
        _ => err(
            ErrorKind::Storage,
            format!("cairn_meta has no whole number `{name}`"),
        ),
    }
}

pub(crate) fn set_meta(conn: &Connection, name: &str, value: impl rusqlite::ToSql) -> Result<()> {
    conn.execute(
        "INSERT INTO cairn_meta (name, value) VALUES (?1, ?2)
         ON CONFLICT (name) DO UPDATE SET value = excluded.value",
        params![name, value],
    )?;
    Ok(())
}

pub(super) fn to_u64(n: i64) -> Result<u64> {
    u64::try_from(n).map_err(|_| {
        Error::new(
            ErrorKind::Storage,
            "a negative write number in the database",
        )
    })
}

pub(crate) fn write_number_to_i64(n: u64) -> Result<i64> {
    i64::try_from(n).map_err(|_| Error::new(ErrorKind::Storage, "a write number beyond 64 bits"))
}
