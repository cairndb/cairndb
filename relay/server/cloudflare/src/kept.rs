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

/// Whether the operator's `CAIRNDB_RELAY_ACCEPT_CLOCK=1` is new: it holds for one deletion pass, and
/// the relay reads its variables again each time it wakes. Taking the variable away and setting it
/// again makes it new again.
pub fn accept_clock(db: &Connection, is_set: bool) -> Result<bool> {
    let before = get(db, "accept_clock")?.is_some_and(|kept| kept[0] == 1);
    if before != is_set {
        put(db, "accept_clock", [u8::from(is_set); 32])?;
    }
    Ok(is_set && !before)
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
