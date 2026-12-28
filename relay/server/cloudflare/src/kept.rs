//! What the object keeps for this server itself, beside the relay's store: small values by name.

use cairndb_durable_sqlite::{Connection, OptionalExtension, Result, params};

/// The key that makes the labels of client addresses: `fresh` the first time.
pub fn label_key(db: &Connection, fresh: [u8; 32]) -> Result<[u8; 32]> {
    if let Some(key) = get(db, "label_key")? {
        return Ok(key);
    }
    put(db, "label_key", fresh)?;
    Ok(fresh)
}

/// Whether the operator's `CAIRNDB_RELAY_ACCEPT_CLOCK=1` still holds: it is for one deletion pass,
/// and the relay reads its variables again each time it wakes. Taking the variable away and setting
/// it again makes it hold again.
pub fn accepts_clock(db: &Connection, is_set: bool) -> Result<bool> {
    let is_used = get(db, "clock_accepted")?.is_some_and(|kept| kept[0] == 1);
    if is_used && !is_set {
        put(db, "clock_accepted", [0; 32])?;
    }
    Ok(is_set && !is_used)
}

/// A deletion pass ran with the clock accepted.
pub fn clock_accepted(db: &Connection) -> Result<()> {
    put(db, "clock_accepted", [1; 32])
}

fn get(db: &Connection, name: &str) -> Result<Option<[u8; 32]>> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS cairndb_kept (name TEXT PRIMARY KEY, value BLOB NOT NULL)",
    )?;
    db.prepare("SELECT value FROM cairndb_kept WHERE name = ?1")?
        .query_row([name], |row| row.get(0))
        .optional()
}

fn put(db: &Connection, name: &str, value: [u8; 32]) -> Result<()> {
    db.prepare("INSERT OR REPLACE INTO cairndb_kept VALUES (?1, ?2)")?
        .execute(params![name, value])?;
    Ok(())
}
