//! Attachment content moved to the operator's object storage (`cairndb_relay::BlobMove`): which
//! object holds a blob's bytes, and the objects to delete.
//!
//! A trigger lists the object of each blob row that is deleted, in the transaction that deletes
//! it: whatever statement does it, such as the removal of a deleted account's content or a blob
//! put in place of another, no object is forgotten.

use cairndb_sync::device_list::{Hash, SyncId};
use rusqlite::{Connection, OptionalExtension, params};

/// The most rows, and about the most bytes, that one step takes from the parts of a moved blob.
const STEP_ROWS: usize = 1_000;
const STEP_BYTES: u64 = 8 << 20;

/// What format 7 lacks. `parts_left` is 1 while a moved blob may still have parts here: it is on
/// the blob's row, so that it goes with the blob and never holds for a later upload.
/// `objects_to_delete` has no sync id of its own: its rows outlive the
/// database they come from.
const OBJECTS: &str = "
ALTER TABLE blobs ADD COLUMN object TEXT;
ALTER TABLE blobs ADD COLUMN parts_left INTEGER NOT NULL DEFAULT 0;
CREATE INDEX moved_blobs_with_parts ON blobs (sync_id, address) WHERE parts_left = 1;
CREATE INDEX blobs_to_move ON blobs (sync_id, address)
    WHERE object IS NULL AND snapshot = 0 AND stored = size AND size > 0;
CREATE TABLE objects_to_delete (
    object TEXT PRIMARY KEY
) WITHOUT ROWID;
CREATE TRIGGER object_of_deleted_blob AFTER DELETE ON blobs
WHEN old.object IS NOT NULL BEGIN
    INSERT OR IGNORE INTO objects_to_delete (object) VALUES (old.object);
END;
";

/// Adds them to a new store, or to one of an older format.
pub(super) fn add(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(OBJECTS)
}

/// Whether an object holds any blob's bytes: the store is not whole without the object storage.
pub(super) fn any_moved(db: &Connection) -> rusqlite::Result<bool> {
    db.prepare("SELECT 1 FROM blobs WHERE object IS NOT NULL LIMIT 1")?
        .exists([])
}

pub(super) fn blob_to_move(
    db: &Connection,
    after: Option<(&SyncId, &Hash)>,
) -> rusqlite::Result<Option<(SyncId, Hash, u64)>> {
    // No sync id is empty, so without `after` every blob comes after it.
    let (sync_id, address): (&[u8], &[u8]) = after.map_or((&[], &[]), |(id, a)| (id, a));
    db.prepare_cached(
        "SELECT sync_id, address, size FROM blobs
         WHERE object IS NULL AND snapshot = 0 AND stored = size AND size > 0
           AND (sync_id, address) > (?1, ?2)
           AND sync_id NOT IN (SELECT sync_id FROM dropped)
         ORDER BY sync_id, address LIMIT 1",
    )?
    .query_row(params![sync_id, address], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })
    .optional()
}

pub(super) fn move_blob(
    db: &Connection,
    sync_id: &SyncId,
    address: &Hash,
    object: &str,
) -> rusqlite::Result<bool> {
    let moved = db
        .prepare_cached(
            "UPDATE blobs SET object = ?3, parts_left = 1
             WHERE sync_id = ?1 AND address = ?2
               AND object IS NULL AND snapshot = 0 AND stored = size
               AND EXISTS (SELECT 1 FROM objects_to_delete WHERE object = ?3)",
        )?
        .execute(params![sync_id, address, object])?;
    if moved == 0 {
        return Ok(false);
    }
    remove_to_delete(db, object)?;
    Ok(true)
}

/// Removes up to [`STEP_ROWS`] parts, and about [`STEP_BYTES`], of one moved blob; false when no
/// moved blob has any left.
pub(super) fn remove_moved_bytes(db: &Connection) -> rusqlite::Result<bool> {
    let blob: Option<(SyncId, Hash)> = db
        .prepare_cached("SELECT sync_id, address FROM blobs WHERE parts_left = 1 LIMIT 1")?
        .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let Some((sync_id, address)) = blob else {
        return Ok(false);
    };
    let mut query = db.prepare_cached(
        "SELECT rowid, length(bytes) FROM blob_parts WHERE sync_id = ?1 AND address = ?2 LIMIT ?3",
    )?;
    let mut found = query.query(params![sync_id, address, STEP_ROWS])?;
    let (mut parts, mut bytes) = (Vec::<i64>::new(), 0);
    while bytes < STEP_BYTES
        && let Some(row) = found.next()?
    {
        parts.push(row.get(0)?);
        bytes += row.get::<_, u64>(1)?;
    }
    drop(found);
    if parts.is_empty() {
        db.prepare_cached("UPDATE blobs SET parts_left = 0 WHERE sync_id = ?1 AND address = ?2")?
            .execute(params![sync_id, address])?;
    }
    let mut delete = db.prepare_cached("DELETE FROM blob_parts WHERE rowid = ?1")?;
    for part in parts {
        delete.execute([part])?;
    }
    Ok(true)
}

pub(super) fn add_to_delete(db: &Connection, object: &str) -> rusqlite::Result<()> {
    db.prepare_cached("INSERT OR IGNORE INTO objects_to_delete (object) VALUES (?1)")?
        .execute([object])?;
    Ok(())
}

pub(super) fn next_to_delete(db: &Connection, after: &str) -> rusqlite::Result<Option<String>> {
    db.prepare_cached(
        "SELECT object FROM objects_to_delete WHERE object > ?1 ORDER BY object LIMIT 1",
    )?
    .query_row([after], |row| row.get(0))
    .optional()
}

pub(super) fn remove_to_delete(db: &Connection, object: &str) -> rusqlite::Result<()> {
    db.prepare_cached("DELETE FROM objects_to_delete WHERE object = ?1")?
        .execute([object])?;
    Ok(())
}

/// Takes away what [`add`] adds, which leaves a store of format 7.
#[cfg(test)]
pub(super) fn remove(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "DROP TRIGGER object_of_deleted_blob; DROP TABLE objects_to_delete;
         DROP INDEX blobs_to_move; DROP INDEX moved_blobs_with_parts;
         ALTER TABLE blobs DROP COLUMN object; ALTER TABLE blobs DROP COLUMN parts_left;",
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use cairndb_relay::{BlobInfo, BlobMove, DatabaseRecord, Relay, RelayStore, Settings};

    use super::super::SqliteStore;

    const ONE: [u8; 16] = [1; 16];
    const TWO: [u8; 16] = [2; 16];
    const ADDRESS: [u8; 32] = [5; 32];
    const ACCOUNT: [u8; 32] = [3; 32];

    fn put(store: &mut SqliteStore, sync_id: [u8; 16], address: [u8; 32], snapshot: bool) {
        let info = BlobInfo {
            stored: 0,
            size: 10,
            uploader: [9; 32],
            snapshot,
            hash_state: Vec::new(),
            touched: 1,
            object: None,
        };
        store.create_blob(&sync_id, &address, info).unwrap();
        store
            .append_blob(&sync_id, &address, b"0123", &[], 1)
            .unwrap();
        store
            .append_blob(&sync_id, &address, b"456789", &[], 1)
            .unwrap();
    }

    /// A store's file, removed at the end. Closing the store and opening it again is what a crash
    /// between two transactions leaves.
    struct File(PathBuf);

    impl File {
        fn new(name: &str) -> Self {
            let name = format!("cairndb-objects-{name}-{}", std::process::id());
            let folder = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&folder);
            std::fs::create_dir_all(&folder).unwrap();
            Self(folder)
        }

        fn open(&self) -> SqliteStore {
            SqliteStore::open(&self.0.join("relay.sqlite3")).unwrap()
        }

        fn reopen(&self, relay: Relay<SqliteStore>) -> SqliteStore {
            drop(relay);
            self.open()
        }
    }

    impl Drop for File {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Two databases of an account, each with one whole attachment.
    fn filled(mut store: SqliteStore) -> SqliteStore {
        for sync_id in [ONE, TWO] {
            store
                .put_database(DatabaseRecord {
                    sync_id,
                    identity: [2; 32],
                    created: 5,
                    admission: Some(ACCOUNT),
                })
                .unwrap();
            put(&mut store, sync_id, ADDRESS, false);
        }
        store
    }

    fn store() -> SqliteStore {
        filled(SqliteStore::in_memory().unwrap())
    }

    fn relay(store: SqliteStore) -> Relay<SqliteStore> {
        Relay::new(Settings::new("https://relay.example.org"), store)
    }

    fn moved(relay: &mut Relay<SqliteStore>, after: Option<&BlobMove>, id: u8) -> BlobMove {
        let blob = relay.start_blob_move(after, [id; 8]).unwrap().unwrap();
        assert_eq!(relay.read_blob_move(&blob, 0).unwrap(), b"0123456789");
        assert!(relay.finish_blob_move(&blob).unwrap());
        while relay.remove_moved_bytes().unwrap() {}
        blob
    }

    /// Every object the store names: those of blobs, and those to delete.
    fn objects(store: &SqliteStore) -> (Vec<String>, Vec<String>) {
        let all = |sql: &str| {
            store
                .db
                .prepare(sql)
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<String>>>()
                .unwrap()
        };
        (
            all("SELECT object FROM blobs WHERE object IS NOT NULL ORDER BY object"),
            all("SELECT object FROM objects_to_delete ORDER BY object"),
        )
    }

    fn parts(store: &SqliteStore) -> i64 {
        store
            .db
            .query_row("SELECT COUNT(*) FROM blob_parts", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn a_move_takes_the_bytes_away_and_keeps_the_sums() {
        let mut relay = relay(store());
        let used = relay.store().used(&ONE).unwrap();
        let account = relay.store().account(&ACCOUNT).unwrap();
        let blob = relay.start_blob_move(None, [7; 8]).unwrap().unwrap();
        assert_eq!(
            blob.object,
            format!("{}/{}/{}", "01".repeat(16), "05".repeat(32), "07".repeat(8))
        );
        // Before the end, the bytes are here and the object is one to delete: a crash now loses
        // nothing and leaves no object behind.
        assert_eq!(objects(relay.store()), (vec![], vec![blob.object.clone()]));
        assert_eq!(parts(relay.store()), 4);
        assert_eq!(relay.read_blob_move(&blob, 4).unwrap(), b"456789");
        assert!(relay.finish_blob_move(&blob).unwrap());
        assert_eq!(objects(relay.store()), (vec![blob.object.clone()], vec![]));
        while relay.remove_moved_bytes().unwrap() {}
        assert_eq!(parts(relay.store()), 2);
        assert_eq!(relay.store().used(&ONE).unwrap(), used);
        assert_eq!(relay.store().account(&ACCOUNT).unwrap(), account);
        let info = relay.store().blob(&ONE, &ADDRESS).unwrap().unwrap();
        assert_eq!((info.size, info.is_complete()), (10, true));
        assert_eq!(info.object, Some(blob.object.clone()));
        // Told twice, it changes nothing.
        assert!(!relay.finish_blob_move(&blob).unwrap());
        assert_eq!(objects(relay.store()), (vec![blob.object], vec![]));
    }

    #[test]
    fn only_whole_attachments_move_each_in_its_turn() {
        let mut store = store();
        put(&mut store, ONE, [4; 32], true);
        let unfinished = BlobInfo {
            stored: 0,
            size: 10,
            uploader: [9; 32],
            snapshot: false,
            hash_state: Vec::new(),
            touched: 1,
            object: None,
        };
        store
            .create_blob(&ONE, &[6; 32], unfinished.clone())
            .unwrap();
        let empty = BlobInfo {
            size: 0,
            ..unfinished
        };
        store.create_blob(&ONE, &[7; 32], empty).unwrap();
        let mut relay = relay(store);
        let first = relay.start_blob_move(None, [1; 8]).unwrap().unwrap();
        let second = relay
            .start_blob_move(Some(&first), [2; 8])
            .unwrap()
            .unwrap();
        assert_eq!((first.sync_id, second.sync_id), (ONE, TWO));
        // One that fails does not hold the others up, and comes again after them.
        let again = relay
            .start_blob_move(Some(&second), [3; 8])
            .unwrap()
            .unwrap();
        assert_eq!((again.sync_id, again.address), (ONE, ADDRESS));
        moved(&mut relay, None, 4);
        moved(&mut relay, None, 5);
        assert_eq!(relay.start_blob_move(None, [6; 8]).unwrap(), None);
        // The three moves that were not finished are to delete.
        assert_eq!(objects(relay.store()).1.len(), 3);
    }

    #[test]
    fn a_blob_deleted_during_its_move_leaves_its_object_to_delete() {
        let mut store = store();
        let object = "one".to_owned();
        store.add_object_to_delete(&object).unwrap();
        store.delete_blob(&ONE, &ADDRESS).unwrap();
        assert!(!store.move_blob(&ONE, &ADDRESS, &object).unwrap());
        assert_eq!(objects(&store), (vec![], vec![object.clone()]));
        // Uploaded again, it is another upload, whose bytes the object holds as well: the
        // address is their hash.
        put(&mut store, ONE, ADDRESS, false);
        assert!(store.move_blob(&ONE, &ADDRESS, &object).unwrap());
        // An object that is not listed may be deleted already: no row ever names it.
        assert!(!store.move_blob(&TWO, &ADDRESS, "gone").unwrap());
        while store.remove_moved_bytes().unwrap() {}
        assert_eq!(objects(&store), (vec![object], vec![]));
        assert_eq!(parts(&store), 2);
    }

    #[test]
    fn deleting_an_object_never_touches_a_second_uploads() {
        let file = File::new("second");
        let mut relay = relay(filled(file.open()));
        let first = moved(&mut relay, None, 1);
        let mut store = file.reopen(relay);
        store.delete_blob(&ONE, &ADDRESS).unwrap();
        assert_eq!(objects(&store), (vec![], vec![first.object.clone()]));
        put(&mut store, ONE, ADDRESS, false);
        let mut relay = self::relay(store);
        let second = moved(&mut relay, None, 2);
        assert_eq!(second.address, first.address);
        assert_ne!(second.object, first.object);
        assert_eq!(
            relay.object_to_delete("").unwrap(),
            Some(first.object.clone())
        );
        // After the last comes the first again.
        assert_eq!(
            relay.object_to_delete("~").unwrap(),
            Some(first.object.clone())
        );
        relay.object_deleted(&first.object).unwrap();
        assert_eq!(relay.object_to_delete("").unwrap(), None);
        assert_eq!(objects(relay.store()), (vec![second.object], vec![]));
    }

    /// The bytes of a moved blob go in steps, also across a crash; those of a second upload to its
    /// address stay.
    #[test]
    fn a_moved_blobs_bytes_go_in_steps_and_a_second_uploads_stay() {
        let file = File::new("steps");
        let mut store = file.open();
        let part = vec![7; 4 << 20];
        let put = |store: &mut SqliteStore| {
            let info = BlobInfo {
                stored: 0,
                size: 5 * part.len() as u64,
                uploader: [9; 32],
                snapshot: false,
                hash_state: Vec::new(),
                touched: 1,
                object: None,
            };
            store.create_blob(&ONE, &ADDRESS, info).unwrap();
            for _ in 0..5 {
                store.append_blob(&ONE, &ADDRESS, &part, &[], 1).unwrap();
            }
        };
        put(&mut store);
        let mut relay = relay(store);
        let blob = relay.start_blob_move(None, [1; 8]).unwrap().unwrap();
        assert!(relay.finish_blob_move(&blob).unwrap());
        assert_eq!(parts(relay.store()), 5, "none in the move itself");
        assert!(relay.remove_moved_bytes().unwrap());
        assert_eq!(parts(relay.store()), 3);
        let mut store = file.reopen(relay);
        assert!(store.remove_moved_bytes().unwrap());
        assert_eq!(parts(&store), 1);
        // Deleted and uploaded again before the last step.
        store.delete_blob(&ONE, &ADDRESS).unwrap();
        put(&mut store);
        assert!(!store.remove_moved_bytes().unwrap());
        assert_eq!(parts(&store), 5);
        // Moved as well, all of it goes in the end.
        let mut relay = self::relay(store);
        let blob = relay.start_blob_move(None, [2; 8]).unwrap().unwrap();
        assert!(relay.finish_blob_move(&blob).unwrap());
        while relay.remove_moved_bytes().unwrap() {}
        assert_eq!(parts(relay.store()), 0);
        assert_eq!(objects(relay.store()).0, [blob.object]);
    }

    /// Each way a blob's row goes lists its object: one deleted, one put in place of another, one
    /// of a deleted account.
    #[test]
    fn every_deletion_of_a_blob_lists_its_object() {
        let file = File::new("deletions");
        let mut relay = relay(filled(file.open()));
        let one = moved(&mut relay, None, 1);
        let two = moved(&mut relay, None, 2);
        let mut store = file.reopen(relay);
        assert!(store.any_moved().unwrap());
        put(&mut store, ONE, ADDRESS, false);
        assert_eq!(objects(&store).1, std::slice::from_ref(&one.object));
        store.drop_account(&ACCOUNT).unwrap();
        assert_eq!(
            store.blob_to_move(None).unwrap(),
            None,
            "of a deleted account"
        );
        while store.purge_dropped().unwrap() {}
        assert!(!store.any_moved().unwrap());
        assert_eq!(objects(&store), (vec![], vec![one.object, two.object]));
    }
}
