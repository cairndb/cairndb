//! The bytes each database and each account uses, accounts' limits, and the removal of a deleted
//! account's content (`spec/sync.md` section 10.4).
//!
//! The bytes are kept by triggers, in the transaction of the write that changes them: whatever
//! statement stores or deletes something counted, the sums follow, and a request reads one row
//! instead of adding up everything stored.

use cairndb_relay::{AccountRecord, Reserve};
use cairndb_sync::device_list::{Hash, SyncId};
use rusqlite::{Connection, OptionalExtension, params};

/// What a database's bytes are (section 10.3): each table, and the size of its row. `length` of a
/// blob column reads its size, not its bytes.
const COUNTED: [(&str, &str); 5] = [
    ("batches", "length({row}bytes)"),
    ("reports", "length({row}bytes)"),
    ("grants", "length({row}bytes)"),
    ("snapshots", "length({row}header)"),
    // A blob counts at its full size from its first part.
    ("blobs", "{row}size"),
];

/// The tables of a database's content whose rows are large or many, each with the size of a row:
/// they are removed in parts, by row id.
const IN_PARTS: [(&str, &str); 6] = [
    ("blob_parts", "length(bytes)"),
    ("batches", "length(bytes)"),
    ("grants", "length(bytes)"),
    ("entries", "length(bytes)"),
    ("snapshots", "length(header)"),
    ("reports", "length(bytes)"),
];
/// Those whose rows are small, may be many and have no row id: they are removed in parts too, by
/// address.
const BY_ADDRESS: [&str; 2] = ["blob_marks", "blobs"];
/// The other tables of a database's content, with at most a few rows for each of its devices:
/// each is removed in one go, after those.
const AT_ONCE: [&str; 2] = ["deleted", "low_cutoffs"];

/// The most rows, and about the most bytes, that one part of a removal takes.
const PURGE_ROWS: usize = 1_000;
const PURGE_BYTES: u64 = 32 << 20;

/// What format 6 lacks: `limit_bytes` is null for an account with no limit of its own, and
/// `dropped` names the deleted databases whose content is still there.
const TABLES: &str = "
ALTER TABLE databases ADD COLUMN used INTEGER NOT NULL DEFAULT 0;
CREATE TABLE accounts (
    account BLOB PRIMARY KEY,
    used INTEGER NOT NULL DEFAULT 0,
    limit_bytes INTEGER,
    reserve_used INTEGER NOT NULL DEFAULT 0,
    reserve_limit INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE TABLE dropped (
    sync_id BLOB PRIMARY KEY
) WITHOUT ROWID;
";

/// An account's bytes follow those of its databases.
const ACCOUNT_TRIGGERS: &str = "
CREATE TRIGGER account_of_new_database AFTER INSERT ON databases
WHEN new.admission IS NOT NULL BEGIN
    INSERT OR IGNORE INTO accounts (account) VALUES (new.admission);
    UPDATE accounts SET used = used + new.used WHERE account = new.admission;
END;
CREATE TRIGGER account_of_changed_database AFTER UPDATE OF used ON databases
WHEN new.admission IS NOT NULL BEGIN
    UPDATE accounts SET used = used + new.used - old.used WHERE account = new.admission;
END;
CREATE TRIGGER account_of_deleted_database AFTER DELETE ON databases
WHEN old.admission IS NOT NULL BEGIN
    UPDATE accounts SET used = used - old.used WHERE account = old.admission;
END;
";

/// Adds the tables and triggers to a new store, or to one of an older format, whose bytes it adds
/// up once.
pub(super) fn add(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(TABLES)?;
    let sums: Vec<String> = COUNTED
        .iter()
        .map(|(table, size)| {
            let size = size.replace("{row}", "");
            format!(
                "(SELECT COALESCE(SUM({size}), 0) FROM {table} WHERE sync_id = databases.sync_id)"
            )
        })
        .collect();
    db.execute_batch(&format!(
        "UPDATE databases SET used = {};
         INSERT INTO accounts (account, used)
         SELECT admission, SUM(used) FROM databases WHERE admission IS NOT NULL GROUP BY admission;",
        sums.join(" + ")
    ))?;
    for (table, size) in COUNTED {
        for (event, row, sign) in [("INSERT", "new.", '+'), ("DELETE", "old.", '-')] {
            let size = size.replace("{row}", row);
            db.execute_batch(&format!(
                "CREATE TRIGGER {table}_used_after_{event} AFTER {event} ON {table} BEGIN
                     UPDATE databases SET used = used {sign} {size} WHERE sync_id = {row}sync_id;
                 END;"
            ))?;
        }
    }
    db.execute_batch(ACCOUNT_TRIGGERS)
}

pub(super) fn read(db: &Connection, account: &Hash) -> rusqlite::Result<AccountRecord> {
    db.prepare_cached(
        "SELECT used, limit_bytes, reserve_used, reserve_limit FROM accounts WHERE account = ?1",
    )?
    .query_row([account], |row| {
        Ok(AccountRecord {
            used: row.get(0)?,
            limit: row.get(1)?,
            reserve: Reserve {
                used: row.get(2)?,
                limit: row.get(3)?,
            },
        })
    })
    .optional()
    .map(Option::unwrap_or_default)
}

pub(super) fn set_limit(
    db: &Connection,
    account: &Hash,
    limit: Option<u64>,
) -> rusqlite::Result<()> {
    db.prepare_cached(
        "INSERT INTO accounts (account, limit_bytes) VALUES (?1, ?2)
         ON CONFLICT (account) DO UPDATE SET limit_bytes = ?2",
    )?
    .execute(params![account, limit])?;
    Ok(())
}

pub(super) fn set_reserve(
    db: &Connection,
    account: &Hash,
    reserve: Reserve,
) -> rusqlite::Result<()> {
    db.prepare_cached(
        "INSERT INTO accounts (account, reserve_used, reserve_limit) VALUES (?1, ?2, ?3)
         ON CONFLICT (account) DO UPDATE SET reserve_used = ?2, reserve_limit = ?3",
    )?
    .execute(params![account, reserve.used, reserve.limit])?;
    Ok(())
}

/// Deletes the rows of the account and of its databases, which hides their content from every
/// read, and lists the databases in `dropped`, for [`purge`].
pub(super) fn drop_account(db: &Connection, account: &Hash) -> rusqlite::Result<Vec<SyncId>> {
    let dropped: Vec<SyncId> = db
        .prepare_cached("SELECT sync_id FROM databases WHERE admission = ?1")?
        .query_map([account], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    db.prepare_cached("INSERT INTO dropped SELECT sync_id FROM databases WHERE admission = ?1")?
        .execute([account])?;
    db.prepare_cached("DELETE FROM databases WHERE admission = ?1")?
        .execute([account])?;
    db.prepare_cached("DELETE FROM accounts WHERE account = ?1")?
        .execute([account])?;
    Ok(dropped)
}

pub(super) fn is_dropped(db: &Connection, sync_id: &SyncId) -> rusqlite::Result<bool> {
    db.prepare_cached("SELECT 1 FROM dropped WHERE sync_id = ?1")?
        .exists([sync_id])
}

/// Removes up to [`PURGE_ROWS`] rows, and about [`PURGE_BYTES`], of one deleted database, and
/// returns whether any deleted database is left.
pub(super) fn purge(db: &Connection) -> rusqlite::Result<bool> {
    let next = |db: &Connection| -> rusqlite::Result<Option<SyncId>> {
        db.prepare_cached("SELECT sync_id FROM dropped LIMIT 1")?
            .query_row([], |row| row.get(0))
            .optional()
    };
    let Some(sync_id) = next(db)? else {
        return Ok(false);
    };
    let (mut rows, mut bytes) = (0, 0);
    for (table, size) in IN_PARTS {
        let mut query = db.prepare_cached(&format!(
            "SELECT rowid, {size} FROM {table} WHERE sync_id = ?1 LIMIT ?2"
        ))?;
        let mut found = query.query(params![sync_id, PURGE_ROWS - rows])?;
        let mut doomed: Vec<i64> = Vec::new();
        while bytes < PURGE_BYTES
            && let Some(row) = found.next()?
        {
            doomed.push(row.get(0)?);
            bytes += row.get::<_, u64>(1)?;
        }
        rows += doomed.len();
        let mut delete = db.prepare_cached(&format!("DELETE FROM {table} WHERE rowid = ?1"))?;
        for row in doomed {
            delete.execute([row])?;
        }
        if rows >= PURGE_ROWS || bytes >= PURGE_BYTES {
            return Ok(true);
        }
    }
    for table in BY_ADDRESS {
        rows += db
            .prepare_cached(&format!(
                "DELETE FROM {table} WHERE sync_id = ?1 AND address IN
                 (SELECT address FROM {table} WHERE sync_id = ?1 LIMIT ?2)"
            ))?
            .execute(params![sync_id, PURGE_ROWS - rows])?;
        if rows >= PURGE_ROWS {
            return Ok(true);
        }
    }
    for table in AT_ONCE {
        db.prepare_cached(&format!("DELETE FROM {table} WHERE sync_id = ?1"))?
            .execute([sync_id])?;
    }
    db.prepare_cached("DELETE FROM dropped WHERE sync_id = ?1")?
        .execute([sync_id])?;
    next(db).map(|left| left.is_some())
}

/// Takes away what [`add`] adds, which leaves a store of format 6.
#[cfg(test)]
pub(super) fn remove(db: &Connection) -> rusqlite::Result<()> {
    let triggers: Vec<String> = db
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'trigger'")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for trigger in triggers {
        db.execute_batch(&format!("DROP TRIGGER {trigger}"))?;
    }
    db.execute_batch(
        "DROP TABLE accounts; DROP TABLE dropped; ALTER TABLE databases DROP COLUMN used;",
    )
}

#[cfg(test)]
mod tests {
    use cairndb_crypto::{Key, OsRandom, PrivateKeys, Seeds};
    use cairndb_relay::{BlobInfo, DatabaseRecord, Output, Relay, RelayStore, Settings};
    use cairndb_sync::protocol::{Body, DatabaseSync, ErrorCode, Message, NewDatabase};
    use sha2::{Digest, Sha256};

    use super::super::SqliteStore;
    use super::*;

    const ACCOUNT: Hash = [3; 32];
    const ONE: SyncId = [1; 16];
    const TWO: SyncId = [2; 16];
    const OTHERS: SyncId = [9; 16];

    fn database(sync_id: SyncId, admission: Option<Hash>) -> DatabaseRecord {
        DatabaseRecord {
            sync_id,
            identity: [2; 32],
            created: 5,
            admission,
        }
    }

    fn blob(size: u64) -> BlobInfo {
        BlobInfo {
            stored: 0,
            size,
            uploader: [9; 32],
            snapshot: false,
            hash_state: Vec::new(),
            touched: 1,
            object: None,
        }
    }

    /// Two databases of the account and one of nobody's, each with one of everything.
    fn filled() -> SqliteStore {
        let mut store = SqliteStore::in_memory().unwrap();
        for (id, account) in [(ONE, Some(ACCOUNT)), (TWO, Some(ACCOUNT)), (OTHERS, None)] {
            store.put_database(database(id, account)).unwrap();
            let entry = cairndb_relay::StoredEntry {
                bytes: b"entry".to_vec(),
                stored: 1,
            };
            store.put_entry(&id, entry).unwrap();
            for number in 1..=3 {
                store.put_batch(&id, &[4; 16], number, &[0; 100]).unwrap();
            }
            store.put_grant(&id, &[7; 32], 1, &[0; 50]).unwrap();
            store.put_report(&id, &[6; 32], 1, &[0; 10]).unwrap();
            store.set_snapshot(&id, Some(&[0; 20]), 1).unwrap();
            store.create_blob(&id, &[5; 32], blob(1_000)).unwrap();
            store.append_blob(&id, &[5; 32], &[0; 400], &[], 1).unwrap();
        }
        store
    }

    /// The bytes added up from what is stored, as a store of format 6 did.
    fn added_up(store: &SqliteStore, sync_id: &SyncId) -> u64 {
        COUNTED
            .iter()
            .map(|(table, size)| {
                let size = size.replace("{row}", "");
                let sum =
                    format!("SELECT COALESCE(SUM({size}), 0) FROM {table} WHERE sync_id = ?1");
                let sum: u64 = store
                    .db
                    .query_row(&sum, [sync_id], |row| row.get(0))
                    .unwrap();
                sum
            })
            .sum()
    }

    fn check_sums(store: &SqliteStore) {
        let one = store.used(&ONE).unwrap();
        let two = store.used(&TWO).unwrap();
        assert_eq!(one, added_up(store, &ONE));
        assert_eq!(two, added_up(store, &TWO));
        assert_eq!(store.account(&ACCOUNT).unwrap().used, one + two);
    }

    #[test]
    fn the_bytes_follow_every_write_and_deletion() {
        let mut store = filled();
        assert_eq!(store.used(&ONE).unwrap(), 300 + 50 + 10 + 20 + 1_000);
        check_sums(&store);
        // Put in place of what was there: only the difference counts.
        store.put_report(&ONE, &[6; 32], 2, &[0; 700]).unwrap();
        store.put_batch(&ONE, &[4; 16], 1, &[0; 60]).unwrap();
        store.create_blob(&ONE, &[5; 32], blob(2_000)).unwrap();
        assert_eq!(store.used(&ONE).unwrap(), 260 + 50 + 700 + 20 + 2_000);
        check_sums(&store);
        // The same grant again stores nothing.
        store.put_grant(&ONE, &[7; 32], 1, &[0; 50]).unwrap();
        check_sums(&store);
        store.set_snapshot(&ONE, Some(&[1; 30]), 2).unwrap();
        store.delete_snapshot(&ONE, &[0; 20]).unwrap();
        store.delete_batches_through(&ONE, &[4; 16], 1, 10).unwrap();
        store.delete_batches_above(&TWO, &[4; 16], 1, 10).unwrap();
        store.delete_blob(&TWO, &[5; 32]).unwrap();
        check_sums(&store);
        assert_eq!(store.delete_unfinished_blobs_until(1, 10).unwrap(), 2);
        check_sums(&store);
        store.begin().unwrap();
        store.put_batch(&ONE, &[4; 16], 9, &[0; 100]).unwrap();
        store.rollback();
        check_sums(&store);
    }

    #[test]
    fn a_store_of_format_6_adds_its_bytes_up_once() {
        let store = filled();
        let used = store.used(&ONE).unwrap();
        remove(&store.db).unwrap();
        add(&store.db).unwrap();
        assert_eq!(store.used(&ONE).unwrap(), used);
        check_sums(&store);
    }

    #[test]
    fn limits_are_kept_and_go_with_the_account() {
        let mut store = SqliteStore::in_memory().unwrap();
        assert_eq!(store.account(&ACCOUNT).unwrap(), AccountRecord::default());
        store.set_account_limit(&ACCOUNT, Some(7)).unwrap();
        let reserve = Reserve { used: 5, limit: 7 };
        store.set_account_reserve(&ACCOUNT, reserve).unwrap();
        store.put_database(database(ONE, Some(ACCOUNT))).unwrap();
        store.put_batch(&ONE, &[4; 16], 1, &[0; 3]).unwrap();
        let kept = AccountRecord {
            used: 3,
            limit: Some(7),
            reserve,
        };
        assert_eq!(store.account(&ACCOUNT).unwrap(), kept);
        store.set_account_limit(&ACCOUNT, None).unwrap();
        assert_eq!(store.account(&ACCOUNT).unwrap().limit, None);
        assert_eq!(store.drop_account(&ACCOUNT).unwrap(), [ONE]);
        assert_eq!(store.account(&ACCOUNT).unwrap(), AccountRecord::default());
    }

    #[test]
    fn a_deleted_accounts_content_is_removed_in_parts_and_no_one_elses() {
        let mut store = filled();
        for number in 4..=2_500_u32 {
            store
                .put_batch(&ONE, &[4; 16], number.into(), &[0; 10])
                .unwrap();
            let mut address = [0; 32];
            address[..4].copy_from_slice(&number.to_be_bytes());
            store.create_blob(&ONE, &address, blob(1)).unwrap();
        }
        let others = store.used(&OTHERS).unwrap();
        let mut gone = store.drop_account(&ACCOUNT).unwrap();
        gone.sort_unstable();
        assert_eq!(gone, [ONE, TWO]);
        assert_eq!(store.database(&ONE).unwrap(), None);
        assert_eq!(store.admitted(&ACCOUNT).unwrap(), 0);
        assert!(store.is_dropped(&ONE).unwrap());
        let mut parts = 1;
        while store.purge_dropped().unwrap() {
            parts += 1;
        }
        assert!((5..=7).contains(&parts), "{parts}");
        assert!(!store.is_dropped(&ONE).unwrap());
        assert!(!store.purge_dropped().unwrap(), "nothing left");
        let mut tables: Vec<&str> = IN_PARTS.iter().map(|(table, _)| *table).collect();
        tables.extend(BY_ADDRESS);
        tables.extend(AT_ONCE);
        for table in tables {
            let left = format!("SELECT COUNT(*) FROM {table} WHERE sync_id != ?1");
            let left: i64 = store
                .db
                .query_row(&left, [OTHERS], |row| row.get(0))
                .unwrap();
            assert_eq!(left, 0, "{table}");
        }
        assert_eq!(store.used(&OTHERS).unwrap(), others);
        assert_eq!(added_up(&store, &OTHERS), others);
    }

    /// The relay removes the content in parts and goes on after a restart; until it is gone, no
    /// database may take its sync id, whose old content it would show.
    #[test]
    fn a_relay_purges_in_parts_and_keeps_the_sync_id_until_then() {
        let user = b"user";
        let hash: Hash = Sha256::digest(user).into();
        let folder = std::env::temp_dir().join(format!("cairndb-purge-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("relay.sqlite3");
        let mut store = SqliteStore::open(&path).unwrap();
        store.put_database(database(ONE, Some(hash))).unwrap();
        store.begin().unwrap();
        for number in 1..=2_500 {
            store.put_batch(&ONE, &[4; 16], number, &[0; 10]).unwrap();
        }
        store.commit().unwrap();
        let open = |store| Relay::new(Settings::new("https://relay.example.org"), store);
        let mut relay = open(store);
        let now = 1_000_000;
        assert_eq!(relay.wakes_at(), None);
        relay.delete_account(user, now).unwrap();
        assert_eq!(relay.wakes_at(), Some(now));
        relay.tick(now);
        assert_eq!(relay.wakes_at(), Some(now + 100), "the next part");
        drop(relay);

        let mut relay = open(SqliteStore::open(&path).unwrap());
        let mut time = now + 1_000;
        let refused = create(&mut relay, 1, time);
        assert!(
            matches!(refused, Body::Error { code, .. } if code == ErrorCode::RateLimited.code()),
            "{refused:?}"
        );
        for _ in 0..5 {
            relay.tick(time);
            time += 100;
        }
        assert_eq!(create(&mut relay, 2, time), Body::Ok);
        assert_eq!(
            relay.account(user).unwrap().used,
            0,
            "nothing of the old one"
        );
        assert_eq!(relay.account(user).unwrap().databases, 1);
        drop(relay);
        std::fs::remove_dir_all(&folder).unwrap();
    }

    /// The reply to a `createDatabase` of [`ONE`] on the new connection `connection`.
    fn create(relay: &mut Relay<SqliteStore>, connection: u64, now: u64) -> Body {
        let keys = || PrivateKeys::from_seeds(&Seeds::generate(&OsRandom).unwrap());
        let new = NewDatabase {
            sync_id: ONE,
            identity: &keys(),
            device: keys(),
            device_ids: vec![[1; 16]],
            epoch_key: Key::from_bytes([1; 32]),
            admission: None,
        };
        let sync = DatabaseSync::create(new, &OsRandom).unwrap();
        let list = sync.device_list();
        let head = *list.state().heads().first().unwrap();
        let body = Body::CreateDatabase {
            sync_id: ONE,
            entry: list.entry(&head).unwrap().encode(),
            grants: Vec::new(),
            admission: Some(b"user".to_vec()),
        };
        let address = std::net::Ipv4Addr::LOCALHOST.into();
        relay
            .connect(connection, address, None, now, &OsRandom)
            .unwrap();
        let out = relay.receive(connection, &Message::new(1, body).encode(), now, &OsRandom);
        out.into_iter()
            .find_map(|output| match output {
                Output::Send { message, .. } => Message::decode(&message).ok(),
                Output::Close { .. } => None,
            })
            .unwrap()
            .body
    }

    /// Every table with a database's rows is emptied: one added later must be named here too.
    #[test]
    fn no_table_of_a_database_is_forgotten() {
        let store = SqliteStore::in_memory().unwrap();
        let mut with_sync_id: Vec<String> = store
            .db
            .prepare(
                "SELECT m.name FROM sqlite_schema m, pragma_table_info(m.name) c
                 WHERE m.type = 'table' AND c.name = 'sync_id'
                   AND m.name NOT IN ('databases', 'dropped')",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        with_sync_id.sort_unstable();
        let mut named: Vec<&str> = IN_PARTS.iter().map(|(table, _)| *table).collect();
        named.extend(BY_ADDRESS);
        named.extend(AT_ONCE);
        named.sort_unstable();
        assert_eq!(with_sync_id, named);
    }
}
