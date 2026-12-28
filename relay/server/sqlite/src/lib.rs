//! [`SqliteStore`]: the relay's store (`spec/sync.md` section 10.1) in one SQLite file.
//!
//! - **One owner.** The file is opened in SQLite's exclusive locking mode: one relay process
//!   holds it, and a second one fails to open it, since the relay keeps each database's device
//!   list in memory and assumes no one else writes the store.
//! - **Transactions.** [`RelayStore::begin`] starts an immediate transaction, so each request's
//!   reads and writes are serialisable. Outside a request, the relay groups its writes too: the
//!   deletion pass one transaction per database (and one for unfinished blobs), and the ends of
//!   the tokens when it stops; ending one connection's tokens and sweeping sessions and
//!   mailboxes are each their own transaction.
//! - **Durability.** Write-ahead log with `synchronous = FULL`: once a request's transaction
//!   is committed, its writes survive a crash or a power loss, so a device never learns that a
//!   batch was stored that the relay then loses. Only a transaction of sessions
//!   ([`RelayStore::begin_sessions`]: a login, or a dropped connection's tokens) does not wait
//!   for the disk. It survives a crash of the program; a power cut can take the newest of them,
//!   those after the last write that waited, since the log is read back in order up to its first
//!   gap, and each later write that waits flushes the whole log. A lost login is made again. A
//!   lost end of tokens is made good at the next start ([`Relay::start`]). A session never opens
//!   more than the device list and the database allow, and what changes those always waits.
//!
//!   [`Relay::start`]: cairndb_relay::Relay::start
//! - **Format.** The file says it is a relay store (`application_id`) and gives its format
//!   (`user_version`): another file, or a format this program does not know, is refused.
//! - **Blobs** are in the same file, in parts as they arrive, so that a blob's checks and its
//!   deletion are in the same transactions as the rest. Each blob's row keeps the SHA-256 state of
//!   its bytes so far, so the last part only finishes the hash. With an object storage, attachment
//!   content leaves the file once an object holds it (`objects`).

// On Cloudflare, the parts of `rusqlite` used here come from a crate of ours with the same names.
#[cfg(target_family = "wasm")]
extern crate cairndb_durable_sqlite as rusqlite;

/// How many tables and the like the file holds.
#[cfg(not(target_family = "wasm"))]
const COUNT_TABLES: &str = "SELECT COUNT(*) FROM sqlite_schema";
#[cfg(target_family = "wasm")]
use rusqlite::COUNT_TABLES;

mod accounts;
mod objects;
#[cfg(test)]
mod power_cut;

use std::collections::BTreeMap;
#[cfg(not(target_family = "wasm"))]
use std::path::Path;

use cairndb_relay::{
    AccountRecord, BlobInfo, BlobMark, DatabaseRecord, LowCutoff, RelayStore, Reports, Reserve,
    SessionRecord, StoredEntry, StoredSnapshot,
};
use cairndb_sync::device_list::{DeviceId, Fingerprint, Hash, SyncId};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

/// The relay's store in a SQLite file.
pub struct SqliteStore {
    db: Connection,
    /// Whether commits do not wait for the disk now: in a transaction of sessions.
    relaxed: bool,
    /// How many commits did not wait.
    #[cfg(test)]
    unflushed: u64,
}

/// What SQLite's `application_id` holds in a relay store: "CDBR".
const APPLICATION_ID: i64 = 0x4344_4252;
/// The store's format, in `user_version`. A later format comes with its upgrade from this one.
/// Formats 1 (before each blob kept its hash state) and 2 (before the deletion pass kept its
/// times) were never released, and are refused; formats 3 (before blobs kept their marks),
/// 4 (before grants were found by recipient and kept their epoch), 5 (before cut-offs that
/// are too low were kept), 6 (before the bytes of each database and account were kept) and 7
/// (before an object storage could hold attachment content) are upgraded at open.
const FORMAT: i64 = 8;

/// What format 3 lacks.
const MARKS: &str = "
CREATE TABLE IF NOT EXISTS blob_marks (
    sync_id BLOB NOT NULL,
    address BLOB NOT NULL,
    device BLOB NOT NULL,
    at INTEGER NOT NULL,
    PRIMARY KEY (sync_id, address, device)
) WITHOUT ROWID;
";

/// What format 5 lacks.
const LOW_CUTOFFS: &str = "
CREATE TABLE IF NOT EXISTS low_cutoffs (
    sync_id BLOB NOT NULL,
    signer BLOB NOT NULL,
    device BLOB,
    tried INTEGER NOT NULL,
    last INTEGER NOT NULL,
    PRIMARY KEY (sync_id, signer)
) WITHOUT ROWID;
";

/// What format 4's grants lack: the epoch whose key each holds, filled from its bytes by
/// [`fill_grant_epochs`].
const GRANT_EPOCHS: &str = "
ALTER TABLE grants ADD COLUMN epoch INTEGER NOT NULL DEFAULT 0;
";

/// What format 4 lacks: a recipient's grants, and their hashes, are read from the index alone,
/// and so are the counts of a recipient's grants of one epoch.
const GRANTS_BY_RECIPIENT: &str = "
CREATE INDEX IF NOT EXISTS grants_by_recipient ON grants (sync_id, recipient, seq, hash);
CREATE INDEX IF NOT EXISTS grants_by_epoch ON grants (sync_id, recipient, epoch);
";

/// Sets the epoch of each grant stored before grants kept it, from its bytes (encryption.md 8.2):
/// after the kind, the suite and the sync id, bytes 20 to 23 counted from 1, big-endian. Only
/// those four are read of each grant, since all the grants together may not fit in memory.
fn fill_grant_epochs(db: &Connection) -> rusqlite::Result<()> {
    let mut rows = db.prepare("SELECT sync_id, seq, substr(bytes, 20, 4) FROM grants")?;
    let grants = rows
        .query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Vec<u8>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut update = db.prepare("UPDATE grants SET epoch = ?3 WHERE sync_id = ?1 AND seq = ?2")?;
    for (sync_id, seq, bytes) in grants {
        let epoch = <[u8; 4]>::try_from(bytes).map_or(0, u32::from_be_bytes);
        update.execute(params![sync_id, seq, epoch])?;
    }
    Ok(())
}

/// The tables. Ids, fingerprints and hashes are blobs of their bytes; times are milliseconds
/// since the Unix epoch.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS databases (
    sync_id BLOB PRIMARY KEY,
    identity BLOB NOT NULL,
    created INTEGER NOT NULL,
    admission BLOB,
    report_count INTEGER NOT NULL DEFAULT 0,
    sweep_at INTEGER
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS databases_by_identity ON databases (identity);
CREATE INDEX IF NOT EXISTS databases_by_sweep ON databases (sweep_at) WHERE sweep_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS databases_by_admission ON databases (admission);
CREATE TABLE IF NOT EXISTS entries (
    sync_id BLOB NOT NULL,
    seq INTEGER NOT NULL,
    bytes BLOB NOT NULL,
    stored INTEGER NOT NULL,
    PRIMARY KEY (sync_id, seq)
);
CREATE TABLE IF NOT EXISTS grants (
    sync_id BLOB NOT NULL,
    seq INTEGER NOT NULL,
    recipient BLOB NOT NULL,
    hash BLOB NOT NULL,
    bytes BLOB NOT NULL,
    epoch INTEGER NOT NULL,
    PRIMARY KEY (sync_id, seq),
    UNIQUE (sync_id, hash)
);
CREATE TABLE IF NOT EXISTS batches (
    sync_id BLOB NOT NULL,
    device_id BLOB NOT NULL,
    number INTEGER NOT NULL,
    bytes BLOB NOT NULL,
    PRIMARY KEY (sync_id, device_id, number)
);
CREATE TABLE IF NOT EXISTS deleted (
    sync_id BLOB NOT NULL,
    device_id BLOB NOT NULL,
    number INTEGER NOT NULL,
    PRIMARY KEY (sync_id, device_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS reports (
    sync_id BLOB NOT NULL,
    device BLOB NOT NULL,
    sequence INTEGER NOT NULL,
    bytes BLOB NOT NULL,
    PRIMARY KEY (sync_id, device)
);
CREATE TABLE IF NOT EXISTS snapshots (
    sync_id BLOB NOT NULL,
    seq INTEGER NOT NULL,
    header BLOB NOT NULL,
    made INTEGER NOT NULL,
    replaced INTEGER,
    PRIMARY KEY (sync_id, seq)
);
CREATE TABLE IF NOT EXISTS blobs (
    sync_id BLOB NOT NULL,
    address BLOB NOT NULL,
    size INTEGER NOT NULL,
    stored INTEGER NOT NULL,
    uploader BLOB NOT NULL,
    snapshot INTEGER NOT NULL,
    hash_state BLOB NOT NULL,
    touched INTEGER NOT NULL,
    PRIMARY KEY (sync_id, address)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS unfinished_blobs ON blobs (touched) WHERE stored < size;
CREATE TABLE IF NOT EXISTS blob_parts (
    sync_id BLOB NOT NULL,
    address BLOB NOT NULL,
    start INTEGER NOT NULL,
    bytes BLOB NOT NULL,
    PRIMARY KEY (sync_id, address, start)
);
CREATE TABLE IF NOT EXISTS sessions (
    token_hash BLOB PRIMARY KEY,
    signers BLOB NOT NULL,
    identity INTEGER NOT NULL,
    expires INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS sessions_by_expiry ON sessions (expires);
CREATE TABLE IF NOT EXISTS mailboxes (
    mailbox BLOB PRIMARY KEY,
    created INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS mailboxes_by_creation ON mailboxes (created);
CREATE TABLE IF NOT EXISTS last_sweep (
    one INTEGER PRIMARY KEY CHECK (one = 1),
    time INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS mailbox_slots (
    mailbox BLOB NOT NULL,
    slot INTEGER NOT NULL,
    body BLOB NOT NULL,
    PRIMARY KEY (mailbox, slot)
) WITHOUT ROWID;
";

impl SqliteStore {
    /// Opens the store at `path`, creating it if there is none, and takes it for this process.
    ///
    /// # Errors
    ///
    /// SQLite's error: the file cannot be opened or created, or another process holds it.
    #[cfg(not(target_family = "wasm"))]
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let db = Connection::open(path)?;
        // Another process holding the store is an error at once, not after a wait.
        db.busy_timeout(std::time::Duration::ZERO)?;
        Self::prepare(db)
    }

    /// The store in the SQLite of the Durable Object that `db` reaches.
    ///
    /// # Errors
    ///
    /// The platform's error, or it holds something else than a store of this format.
    #[cfg(target_family = "wasm")]
    pub fn of_object(db: Connection) -> rusqlite::Result<Self> {
        Self::prepare(db)
    }

    /// A store in memory, gone with the process.
    #[cfg(test)]
    pub(crate) fn in_memory() -> rusqlite::Result<Self> {
        Self::prepare(Connection::open_in_memory()?)
    }

    fn prepare(db: Connection) -> rusqlite::Result<Self> {
        db.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
        db.pragma_update(None, "foreign_keys", "OFF")?;
        // So that a row that `INSERT OR REPLACE` takes away counts as deleted (`accounts`).
        db.pragma_update(None, "recursive_triggers", "ON")?;
        #[cfg(not(target_family = "wasm"))]
        {
            // Taking the write lock now makes a second process fail here, not at its first write.
            db.execute_batch("BEGIN IMMEDIATE;")?;
            let result = Self::create_or_check(&db);
            db.execute_batch(if result.is_ok() {
                "COMMIT;"
            } else {
                "ROLLBACK;"
            })?;
            result?;
        }
        #[cfg(target_family = "wasm")]
        {
            let mut result = Ok(());
            db.transaction(&mut || {
                result = Self::create_or_check(&db);
                result.is_ok()
            })?;
            result?;
        }
        // Only once the file is known to be a relay store: the journal mode stays in the file.
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "FULL")?;
        // The write-ahead log is cut back to 64 MiB after each checkpoint.
        db.pragma_update(None, "journal_size_limit", 64_i64 << 20)?;
        Ok(Self {
            db,
            relaxed: false,
            #[cfg(test)]
            unflushed: 0,
        })
    }

    /// Makes commits wait for the disk, or not. SQLite changes this only between transactions.
    fn relax(&mut self, relaxed: bool) -> rusqlite::Result<()> {
        if self.relaxed != relaxed {
            let level = if relaxed { "NORMAL" } else { "FULL" };
            self.db.pragma_update(None, "synchronous", level)?;
            self.relaxed = relaxed;
        }
        Ok(())
    }

    /// Creates the tables in an empty file, or checks that the file is a relay store of a
    /// format this program reads: another file, or a newer format, is refused untouched. It runs
    /// in the one transaction [`SqliteStore::prepare`] opens, the pragmas `application_id` and
    /// `user_version` included: a crash or an error part way leaves the file as it was, which
    /// the next open creates or upgrades again.
    fn create_or_check(db: &Connection) -> rusqlite::Result<()> {
        let application: i64 = db.query_row("PRAGMA application_id", [], |row| row.get(0))?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        let tables: i64 = db.query_row(COUNT_TABLES, [], |row| row.get(0))?;
        if application == 0 && version == 0 && tables == 0 {
            db.execute_batch(SCHEMA)?;
            db.execute_batch(MARKS)?;
            db.execute_batch(LOW_CUTOFFS)?;
            db.execute_batch(GRANTS_BY_RECIPIENT)?;
            accounts::add(db)?;
            objects::add(db)?;
            db.pragma_update(None, "application_id", APPLICATION_ID)?;
            db.pragma_update(None, "user_version", FORMAT)?;
            return Ok(());
        }
        if application == APPLICATION_ID && (3..=7).contains(&version) {
            db.execute_batch(MARKS)?;
            db.execute_batch(LOW_CUTOFFS)?;
            if version < 5 {
                db.execute_batch(GRANT_EPOCHS)?;
                fill_grant_epochs(db)?;
                db.execute_batch(GRANTS_BY_RECIPIENT)?;
            }
            if version < 7 {
                accounts::add(db)?;
            }
            objects::add(db)?;
            db.pragma_update(None, "user_version", FORMAT)?;
            return Ok(());
        }
        if application != APPLICATION_ID || version != FORMAT {
            return Err(rusqlite::Error::InvalidParameterName(format!(
                "not a relay store of format {FORMAT} (application id {application}, version {version})"
            )));
        }
        Ok(())
    }

    /// Whether an object storage holds any blob's bytes: the relay then needs it.
    ///
    /// # Errors
    ///
    /// SQLite's error: the file cannot be read.
    pub fn any_moved(&self) -> rusqlite::Result<bool> {
        objects::any_moved(&self.db)
    }
}

impl SqliteStore {
    /// Keeps `number` as the highest batch deleted for `device_id`, if above the one kept.
    fn keep_deleted(
        &self,
        sync_id: &SyncId,
        device_id: &DeviceId,
        number: i64,
    ) -> rusqlite::Result<()> {
        self.db
            .prepare_cached(
                "INSERT INTO deleted (sync_id, device_id, number) VALUES (?1, ?2, ?3)
                 ON CONFLICT (sync_id, device_id) DO UPDATE SET number = MAX(number, ?3)",
            )?
            .execute(params![sync_id, device_id, number])?;
        Ok(())
    }
}

impl RelayStore for SqliteStore {
    type Error = rusqlite::Error;

    fn begin(&mut self) -> rusqlite::Result<()> {
        self.relax(false)?;
        self.db.execute_batch("BEGIN IMMEDIATE")
    }

    fn begin_sessions(&mut self) -> rusqlite::Result<()> {
        self.relax(true)?;
        let begun = self.db.execute_batch("BEGIN IMMEDIATE");
        if begun.is_err() {
            self.relax(false)?;
        }
        begun
    }

    fn commit(&mut self) -> rusqlite::Result<()> {
        self.db.execute_batch("COMMIT")?;
        #[cfg(test)]
        {
            self.unflushed += u64::from(self.relaxed);
        }
        self.relax(false)
    }

    fn rollback(&mut self) {
        // A failed rollback leaves no transaction open: SQLite rolls back by itself then.
        let _ = self.db.execute_batch("ROLLBACK");
        // If this fails, `begin` tries again before the next transaction.
        let _ = self.relax(false);
    }

    /// A Durable Object takes a transaction only as a function.
    #[cfg(target_family = "wasm")]
    fn transaction<H>(
        holder: &mut H,
        store: fn(&mut H) -> &mut Self,
        _: cairndb_relay::Writes,
        work: &mut dyn FnMut(&mut H) -> bool,
    ) -> rusqlite::Result<()> {
        let db = store(holder).db.clone();
        db.transaction(&mut || work(holder))
    }

    fn database(&self, sync_id: &SyncId) -> rusqlite::Result<Option<DatabaseRecord>> {
        self.db
            .prepare_cached(
                "SELECT identity, created, admission FROM databases WHERE sync_id = ?1",
            )?
            .query_row([sync_id], |row| {
                Ok(DatabaseRecord {
                    sync_id: *sync_id,
                    identity: row.get(0)?,
                    created: row.get(1)?,
                    admission: row.get(2)?,
                })
            })
            .optional()
    }

    fn databases_of(&self, identity: &Fingerprint) -> rusqlite::Result<Vec<SyncId>> {
        let mut query = self
            .db
            .prepare_cached("SELECT sync_id FROM databases WHERE identity = ?1 ORDER BY sync_id")?;
        let rows = query.query_map([identity], |row| row.get(0))?;
        rows.collect()
    }

    fn admitted(&self, admission: &Hash) -> rusqlite::Result<u64> {
        self.db
            .prepare_cached("SELECT COUNT(*) FROM databases WHERE admission = ?1")?
            .query_row([admission], |row| row.get(0))
    }

    fn put_database(&mut self, record: DatabaseRecord) -> rusqlite::Result<()> {
        self.db
            .prepare_cached(
                "INSERT INTO databases (sync_id, identity, created, admission)
                 VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![
                record.sync_id,
                record.identity,
                record.created,
                record.admission
            ])?;
        Ok(())
    }

    fn account(&self, account: &Hash) -> rusqlite::Result<AccountRecord> {
        accounts::read(&self.db, account)
    }

    fn set_account_limit(&mut self, account: &Hash, limit: Option<u64>) -> rusqlite::Result<()> {
        accounts::set_limit(&self.db, account, limit)
    }

    fn set_account_reserve(&mut self, account: &Hash, reserve: Reserve) -> rusqlite::Result<()> {
        accounts::set_reserve(&self.db, account, reserve)
    }

    fn drop_account(&mut self, account: &Hash) -> rusqlite::Result<Vec<SyncId>> {
        accounts::drop_account(&self.db, account)
    }

    fn is_dropped(&self, sync_id: &SyncId) -> rusqlite::Result<bool> {
        accounts::is_dropped(&self.db, sync_id)
    }

    fn purge_dropped(&mut self) -> rusqlite::Result<bool> {
        accounts::purge(&self.db)
    }

    fn entries(&self, sync_id: &SyncId) -> rusqlite::Result<Vec<StoredEntry>> {
        let mut query = self
            .db
            .prepare_cached("SELECT bytes, stored FROM entries WHERE sync_id = ?1 ORDER BY seq")?;
        let rows = query.query_map([sync_id], |row| {
            Ok(StoredEntry {
                bytes: row.get(0)?,
                stored: row.get(1)?,
            })
        })?;
        rows.collect()
    }

    fn put_entry(&mut self, sync_id: &SyncId, entry: StoredEntry) -> rusqlite::Result<()> {
        self.db
            .prepare_cached(
                "INSERT INTO entries (sync_id, seq, bytes, stored)
                 SELECT ?1, COALESCE(MAX(seq), 0) + 1, ?2, ?3 FROM entries WHERE sync_id = ?1",
            )?
            .execute(params![sync_id, entry.bytes, entry.stored])?;
        Ok(())
    }

    fn grant_hashes(
        &self,
        sync_id: &SyncId,
        recipient: &Fingerprint,
    ) -> rusqlite::Result<Vec<Hash>> {
        let mut query = self.db.prepare_cached(
            "SELECT hash FROM grants WHERE sync_id = ?1 AND recipient = ?2 ORDER BY seq",
        )?;
        let rows = query.query_map(params![sync_id, recipient], |row| row.get(0))?;
        rows.collect()
    }

    fn grant_count(&self, sync_id: &SyncId, recipient: &Fingerprint) -> rusqlite::Result<u64> {
        self.db
            .prepare_cached("SELECT COUNT(*) FROM grants WHERE sync_id = ?1 AND recipient = ?2")?
            .query_row(params![sync_id, recipient], |row| row.get(0))
    }

    fn grant_count_in_epoch(
        &self,
        sync_id: &SyncId,
        recipient: &Fingerprint,
        epoch: u32,
    ) -> rusqlite::Result<u64> {
        self.db
            .prepare_cached(
                "SELECT COUNT(*) FROM grants WHERE sync_id = ?1 AND recipient = ?2 AND epoch = ?3",
            )?
            .query_row(params![sync_id, recipient, epoch], |row| row.get(0))
    }

    fn grant(&self, sync_id: &SyncId, hash: &Hash) -> rusqlite::Result<Option<Vec<u8>>> {
        self.db
            .prepare_cached("SELECT bytes FROM grants WHERE sync_id = ?1 AND hash = ?2")?
            .query_row(params![sync_id, hash], |row| row.get(0))
            .optional()
    }

    fn put_grant(
        &mut self,
        sync_id: &SyncId,
        recipient: &Fingerprint,
        epoch: u32,
        grant: &[u8],
    ) -> rusqlite::Result<bool> {
        let hash: Hash = Sha256::digest(grant).into();
        let added = self
            .db
            .prepare_cached(
                "INSERT OR IGNORE INTO grants (sync_id, seq, recipient, hash, bytes, epoch)
                 SELECT ?1, COALESCE(MAX(seq), 0) + 1, ?2, ?3, ?4, ?5 FROM grants WHERE sync_id = ?1",
            )?
            .execute(params![sync_id, recipient, hash, grant, epoch])?;
        Ok(added == 1)
    }

    fn batch(
        &self,
        sync_id: &SyncId,
        device_id: &DeviceId,
        number: u64,
    ) -> rusqlite::Result<Option<Vec<u8>>> {
        // No batch is stored above `i64::MAX`: the relay takes numbers one after another.
        let Ok(number) = i64::try_from(number) else {
            return Ok(None);
        };
        self.db
            .prepare_cached(
                "SELECT bytes FROM batches WHERE sync_id = ?1 AND device_id = ?2 AND number = ?3",
            )?
            .query_row(params![sync_id, device_id, number], |row| row.get(0))
            .optional()
    }

    fn batches_from(
        &self,
        sync_id: &SyncId,
        device_id: &DeviceId,
        from: u64,
        (count, bytes): (usize, usize),
    ) -> rusqlite::Result<Vec<Vec<u8>>> {
        let mut query = self.db.prepare_cached(
            "SELECT bytes FROM batches WHERE sync_id = ?1 AND device_id = ?2 AND number >= ?3
             ORDER BY number LIMIT ?4",
        )?;
        let Ok(from) = i64::try_from(from) else {
            return Ok(Vec::new());
        };
        let limit = i64::try_from(count).unwrap_or(i64::MAX);
        let mut rows = query.query(params![sync_id, device_id, from, limit])?;
        let (mut batches, mut read) = (Vec::new(), 0);
        while read <= bytes
            && let Some(row) = rows.next()?
        {
            let batch: Vec<u8> = row.get(0)?;
            read += batch.len();
            batches.push(batch);
        }
        Ok(batches)
    }

    fn batch_heads(&self, sync_id: &SyncId) -> rusqlite::Result<BTreeMap<DeviceId, u64>> {
        let mut query = self.db.prepare_cached(
            "SELECT device_id, MAX(number) FROM batches WHERE sync_id = ?1 GROUP BY device_id",
        )?;
        let rows = query.query_map([sync_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    }

    fn deleted(&self, sync_id: &SyncId) -> rusqlite::Result<BTreeMap<DeviceId, u64>> {
        let mut query = self
            .db
            .prepare_cached("SELECT device_id, number FROM deleted WHERE sync_id = ?1")?;
        let rows = query.query_map([sync_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect()
    }

    fn put_batch(
        &mut self,
        sync_id: &SyncId,
        device_id: &DeviceId,
        number: u64,
        batch: &[u8],
    ) -> rusqlite::Result<()> {
        self.db
            .prepare_cached(
                "INSERT OR REPLACE INTO batches (sync_id, device_id, number, bytes)
                 VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![sync_id, device_id, number, batch])?;
        Ok(())
    }

    fn delete_batches_through(
        &mut self,
        sync_id: &SyncId,
        device_id: &DeviceId,
        number: u64,
        limit: usize,
    ) -> rusqlite::Result<usize> {
        // The relay deletes only batches a snapshot names. It names none above what the relay had
        // or a reset names, and an entry that names a number above `i64::MAX` does not decode.
        debug_assert!(
            i64::try_from(number).is_ok(),
            "batch {number} is out of range"
        );
        let number = bits(number);
        // The lowest first, so that every batch at or below the highest deleted is gone.
        let doomed: Vec<i64> = self
            .db
            .prepare_cached(
                "SELECT number FROM batches WHERE sync_id = ?1 AND device_id = ?2
                 AND number <= ?3 ORDER BY number LIMIT ?4",
            )?
            .query_map(params![sync_id, device_id, number, limit], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let Some(&highest) = doomed.last() else {
            return self.keep_deleted(sync_id, device_id, number).map(|()| 0);
        };
        self.db
            .prepare_cached(
                "DELETE FROM batches WHERE sync_id = ?1 AND device_id = ?2 AND number <= ?3",
            )?
            .execute(params![sync_id, device_id, highest])?;
        let gone = if doomed.len() < limit {
            number
        } else {
            highest
        };
        self.keep_deleted(sync_id, device_id, gone)?;
        Ok(doomed.len())
    }

    fn delete_batches_above(
        &mut self,
        sync_id: &SyncId,
        device_id: &DeviceId,
        number: u64,
        limit: usize,
    ) -> rusqlite::Result<usize> {
        // No batch is stored above `i64::MAX`.
        let Ok(number) = i64::try_from(number) else {
            return Ok(0);
        };
        self.db
            .prepare_cached(
                "DELETE FROM batches WHERE sync_id = ?1 AND device_id = ?2 AND number IN
                   (SELECT number FROM batches WHERE sync_id = ?1 AND device_id = ?2
                    AND number > ?3 ORDER BY number DESC LIMIT ?4)",
            )?
            .execute(params![sync_id, device_id, number, limit])
    }

    fn used(&self, sync_id: &SyncId) -> rusqlite::Result<u64> {
        self.db
            .prepare_cached("SELECT used FROM databases WHERE sync_id = ?1")?
            .query_row([sync_id], |row| row.get(0))
            .optional()
            .map(Option::unwrap_or_default)
    }

    fn reports(&self, sync_id: &SyncId) -> rusqlite::Result<Reports> {
        let mut query = self.db.prepare_cached(
            "SELECT device, CAST(sequence AS TEXT), bytes FROM reports WHERE sync_id = ?1",
        )?;
        let rows = query.query_map([sync_id], |row| {
            Ok((
                row.get(0)?,
                (number(exact(&row.get::<_, String>(1)?)?), row.get(2)?),
            ))
        })?;
        rows.collect()
    }

    fn report_count(&self, sync_id: &SyncId) -> rusqlite::Result<u64> {
        self.db
            .prepare_cached("SELECT report_count FROM databases WHERE sync_id = ?1")?
            .query_row([sync_id], |row| row.get(0))
            .optional()
            .map(Option::unwrap_or_default)
    }

    fn put_report(
        &mut self,
        sync_id: &SyncId,
        device: &Fingerprint,
        sequence: u64,
        report: &[u8],
    ) -> rusqlite::Result<()> {
        self.db
            .prepare_cached(
                "INSERT OR REPLACE INTO reports (sync_id, device, sequence, bytes)
                 VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![sync_id, device, bits(sequence), report])?;
        self.db
            .prepare_cached(
                "UPDATE databases SET report_count = report_count + 1 WHERE sync_id = ?1",
            )?
            .execute([sync_id])?;
        Ok(())
    }

    fn snapshot(&self, sync_id: &SyncId) -> rusqlite::Result<Option<Vec<u8>>> {
        self.db
            .prepare_cached("SELECT header FROM snapshots WHERE sync_id = ?1 AND replaced IS NULL")?
            .query_row([sync_id], |row| row.get(0))
            .optional()
    }

    fn snapshots(&self, sync_id: &SyncId) -> rusqlite::Result<Vec<StoredSnapshot>> {
        let mut query = self.db.prepare_cached(
            "SELECT header, made, replaced FROM snapshots WHERE sync_id = ?1 ORDER BY seq",
        )?;
        let rows = query.query_map([sync_id], |row| {
            Ok(StoredSnapshot {
                header: row.get(0)?,
                made: row.get(1)?,
                replaced: row.get(2)?,
            })
        })?;
        rows.collect()
    }

    fn set_snapshot(
        &mut self,
        sync_id: &SyncId,
        header: Option<&[u8]>,
        now: u64,
    ) -> rusqlite::Result<()> {
        self.db
            .prepare_cached(
                "UPDATE snapshots SET replaced = ?2 WHERE sync_id = ?1 AND replaced IS NULL",
            )?
            .execute(params![sync_id, now])?;
        if let Some(header) = header {
            self.db
                .prepare_cached(
                    "INSERT INTO snapshots (sync_id, seq, header, made, replaced)
                     SELECT ?1, COALESCE(MAX(seq), 0) + 1, ?2, ?3, NULL
                     FROM snapshots WHERE sync_id = ?1",
                )?
                .execute(params![sync_id, header, now])?;
        }
        Ok(())
    }

    fn delete_snapshot(&mut self, sync_id: &SyncId, header: &[u8]) -> rusqlite::Result<()> {
        self.db
            .prepare_cached(
                "DELETE FROM snapshots
                 WHERE sync_id = ?1 AND header = ?2 AND replaced IS NOT NULL",
            )?
            .execute(params![sync_id, header])?;
        Ok(())
    }

    fn blob(&self, sync_id: &SyncId, address: &Hash) -> rusqlite::Result<Option<BlobInfo>> {
        self.db
            .prepare_cached(
                "SELECT stored, size, uploader, snapshot, hash_state, touched, object FROM blobs
                 WHERE sync_id = ?1 AND address = ?2",
            )?
            .query_row(params![sync_id, address], |row| {
                Ok(BlobInfo {
                    stored: row.get(0)?,
                    size: row.get(1)?,
                    uploader: row.get(2)?,
                    snapshot: row.get(3)?,
                    hash_state: row.get(4)?,
                    touched: row.get(5)?,
                    object: row.get(6)?,
                })
            })
            .optional()
    }

    fn create_blob(
        &mut self,
        sync_id: &SyncId,
        address: &Hash,
        info: BlobInfo,
    ) -> rusqlite::Result<()> {
        self.db
            .prepare_cached(
                "INSERT OR REPLACE INTO blobs
                 (sync_id, address, size, stored, uploader, snapshot, hash_state, touched)
                 VALUES (?1, ?2, ?3, 0, ?4, ?5, ?6, ?7)",
            )?
            .execute(params![
                sync_id,
                address,
                info.size,
                info.uploader,
                info.snapshot,
                info.hash_state,
                info.touched
            ])?;
        Ok(())
    }

    fn append_blob(
        &mut self,
        sync_id: &SyncId,
        address: &Hash,
        bytes: &[u8],
        hash_state: &[u8],
        now: u64,
    ) -> rusqlite::Result<()> {
        let Some(info) = self.blob(sync_id, address)? else {
            return Ok(());
        };
        if bytes.is_empty() {
            return Ok(());
        }
        self.db
            .prepare_cached(
                "INSERT INTO blob_parts (sync_id, address, start, bytes) VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![sync_id, address, info.stored, bytes])?;
        self.db
            .prepare_cached(
                "UPDATE blobs SET stored = ?3, hash_state = ?4, touched = ?5
                 WHERE sync_id = ?1 AND address = ?2",
            )?
            .execute(params![
                sync_id,
                address,
                info.stored + bytes.len() as u64,
                hash_state,
                now
            ])?;
        Ok(())
    }

    fn read_blob(
        &self,
        sync_id: &SyncId,
        address: &Hash,
        start: u64,
        length: usize,
    ) -> rusqlite::Result<Vec<u8>> {
        let end = start.saturating_add(length as u64);
        // The parts that overlap [start, end): the one that holds `start`, and those after it.
        let mut query = self.db.prepare_cached(
            "SELECT start, bytes FROM blob_parts
             WHERE sync_id = ?1 AND address = ?2 AND start < ?4
               AND start + length(bytes) > ?3
             ORDER BY start",
        )?;
        let mut rows = query.query(params![sync_id, address, start, end])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let at: u64 = row.get(0)?;
            let bytes: Vec<u8> = row.get(1)?;
            let from = usize::try_from(start.saturating_sub(at)).unwrap_or(usize::MAX);
            let to = usize::try_from(end - at)
                .unwrap_or(usize::MAX)
                .min(bytes.len());
            if from < to {
                out.extend_from_slice(&bytes[from..to]);
            }
        }
        Ok(out)
    }

    fn delete_blob(&mut self, sync_id: &SyncId, address: &Hash) -> rusqlite::Result<()> {
        self.unmark_blob(sync_id, address)?;
        self.db
            .prepare_cached("DELETE FROM blob_parts WHERE sync_id = ?1 AND address = ?2")?
            .execute(params![sync_id, address])?;
        self.db
            .prepare_cached("DELETE FROM blobs WHERE sync_id = ?1 AND address = ?2")?
            .execute(params![sync_id, address])?;
        Ok(())
    }

    fn blob_to_move(
        &self,
        after: Option<(&SyncId, &Hash)>,
    ) -> rusqlite::Result<Option<(SyncId, Hash, u64)>> {
        objects::blob_to_move(&self.db, after)
    }

    fn move_blob(
        &mut self,
        sync_id: &SyncId,
        address: &Hash,
        object: &str,
    ) -> rusqlite::Result<bool> {
        objects::move_blob(&self.db, sync_id, address, object)
    }

    fn remove_moved_bytes(&mut self) -> rusqlite::Result<bool> {
        objects::remove_moved_bytes(&self.db)
    }

    fn add_object_to_delete(&mut self, object: &str) -> rusqlite::Result<()> {
        objects::add_to_delete(&self.db, object)
    }

    fn next_object_to_delete(&self, after: &str) -> rusqlite::Result<Option<String>> {
        objects::next_to_delete(&self.db, after)
    }

    fn remove_object_to_delete(&mut self, object: &str) -> rusqlite::Result<()> {
        objects::remove_to_delete(&self.db, object)
    }

    fn blob_marks(&self, sync_id: &SyncId) -> rusqlite::Result<Vec<BlobMark>> {
        self.db
            .prepare_cached("SELECT address, device, at FROM blob_marks WHERE sync_id = ?1")?
            .query_map([sync_id], |row| {
                Ok(BlobMark {
                    address: row.get(0)?,
                    device: row.get(1)?,
                    at: row.get(2)?,
                })
            })?
            .collect()
    }

    fn mark_blob(&mut self, sync_id: &SyncId, mark: BlobMark) -> rusqlite::Result<()> {
        self.db
            .prepare_cached(
                "INSERT OR IGNORE INTO blob_marks (sync_id, address, device, at)
                 VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![sync_id, mark.address, mark.device, mark.at])?;
        Ok(())
    }

    fn unmark_blob(&mut self, sync_id: &SyncId, address: &Hash) -> rusqlite::Result<()> {
        self.db
            .prepare_cached("DELETE FROM blob_marks WHERE sync_id = ?1 AND address = ?2")?
            .execute(params![sync_id, address])?;
        Ok(())
    }

    fn unmark_device(&mut self, sync_id: &SyncId, device: &Fingerprint) -> rusqlite::Result<()> {
        self.db
            .prepare_cached("DELETE FROM blob_marks WHERE sync_id = ?1 AND device = ?2")?
            .execute(params![sync_id, device])?;
        Ok(())
    }

    fn low_cutoff(
        &self,
        sync_id: &SyncId,
        signer: &Fingerprint,
    ) -> rusqlite::Result<Option<LowCutoff>> {
        self.db
            .prepare_cached(
                "SELECT device, tried, last FROM low_cutoffs WHERE sync_id = ?1 AND signer = ?2",
            )?
            .query_row(params![sync_id, signer], |row| {
                Ok(LowCutoff {
                    device: row.get(0)?,
                    tried: row.get(1)?,
                    last: row.get(2)?,
                })
            })
            .optional()
    }

    fn put_low_cutoff(
        &mut self,
        sync_id: &SyncId,
        signer: &Fingerprint,
        cutoff: LowCutoff,
    ) -> rusqlite::Result<()> {
        self.db
            .prepare_cached(
                "INSERT OR REPLACE INTO low_cutoffs (sync_id, signer, device, tried, last)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute(params![
                sync_id,
                signer,
                cutoff.device,
                cutoff.tried,
                cutoff.last
            ])?;
        Ok(())
    }

    fn forget_low_cutoff(
        &mut self,
        sync_id: &SyncId,
        signer: &Fingerprint,
    ) -> rusqlite::Result<()> {
        self.db
            .prepare_cached("DELETE FROM low_cutoffs WHERE sync_id = ?1 AND signer = ?2")?
            .execute(params![sync_id, signer])?;
        Ok(())
    }

    fn delete_unfinished_blobs_until(
        &mut self,
        time: u64,
        limit: usize,
    ) -> rusqlite::Result<usize> {
        let doomed: Vec<(SyncId, Hash)> = self
            .db
            .prepare_cached(
                "SELECT sync_id, address FROM blobs WHERE stored < size AND touched <= ?1
                 ORDER BY touched LIMIT ?2",
            )?
            .query_map(params![time, limit], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (sync_id, address) in &doomed {
            self.delete_blob(sync_id, address)?;
        }
        Ok(doomed.len())
    }

    fn last_sweep(&self) -> rusqlite::Result<Option<u64>> {
        self.db
            .prepare_cached("SELECT time FROM last_sweep")?
            .query_row([], |row| row.get(0))
            .optional()
    }

    fn set_last_sweep(&mut self, time: u64) -> rusqlite::Result<()> {
        self.db
            .prepare_cached(
                "INSERT INTO last_sweep (one, time) VALUES (1, ?1)
                 ON CONFLICT (one) DO UPDATE SET time = ?1",
            )?
            .execute([time])?;
        Ok(())
    }

    fn sweep_at(&self, sync_id: &SyncId) -> rusqlite::Result<Option<u64>> {
        self.db
            .prepare_cached("SELECT sweep_at FROM databases WHERE sync_id = ?1")?
            .query_row([sync_id], |row| row.get(0))
            .optional()
            .map(Option::flatten)
    }

    fn set_sweep_at(&mut self, sync_id: &SyncId, at: Option<u64>) -> rusqlite::Result<()> {
        self.db
            .prepare_cached("UPDATE databases SET sweep_at = ?2 WHERE sync_id = ?1")?
            .execute(params![sync_id, at])?;
        Ok(())
    }

    fn sweeps_due(&self, time: u64, count: usize) -> rusqlite::Result<Vec<SyncId>> {
        let mut query = self.db.prepare_cached(
            "SELECT sync_id FROM databases WHERE sweep_at IS NOT NULL AND sweep_at <= ?1
             ORDER BY sweep_at LIMIT ?2",
        )?;
        let count = i64::try_from(count).unwrap_or(i64::MAX);
        let rows = query.query_map(params![time, count], |row| row.get(0))?;
        rows.collect()
    }

    fn session(&self, token_hash: &Hash) -> rusqlite::Result<Option<SessionRecord>> {
        self.db
            .prepare_cached(
                "SELECT signers, identity, expires FROM sessions WHERE token_hash = ?1",
            )?
            .query_row([token_hash], |row| {
                let signers: Vec<u8> = row.get(0)?;
                Ok(SessionRecord {
                    signers: decode_signers(&signers),
                    identity: row.get(1)?,
                    expires: row.get(2)?,
                })
            })
            .optional()
    }

    fn put_session(&mut self, token_hash: &Hash, session: SessionRecord) -> rusqlite::Result<()> {
        self.db
            .prepare_cached(
                "INSERT OR REPLACE INTO sessions (token_hash, signers, identity, expires)
                 VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![
                token_hash,
                encode_signers(&session.signers),
                session.identity,
                session.expires
            ])?;
        Ok(())
    }

    fn sessions_after(&self, time: u64) -> rusqlite::Result<Vec<Hash>> {
        self.db
            .prepare_cached("SELECT token_hash FROM sessions WHERE expires > ?1")?
            .query_map([time], |row| row.get(0))?
            .collect()
    }

    fn delete_sessions_until(&mut self, time: u64) -> rusqlite::Result<()> {
        self.db
            .prepare_cached("DELETE FROM sessions WHERE expires <= ?1")?
            .execute([time])?;
        Ok(())
    }

    fn mailbox_created(&self, mailbox: &[u8; 16]) -> rusqlite::Result<Option<u64>> {
        self.db
            .prepare_cached("SELECT created FROM mailboxes WHERE mailbox = ?1")?
            .query_row([mailbox], |row| row.get(0))
            .optional()
    }

    fn mailbox_slot(&self, mailbox: &[u8; 16], slot: u64) -> rusqlite::Result<Option<Vec<u8>>> {
        self.db
            .prepare_cached("SELECT body FROM mailbox_slots WHERE mailbox = ?1 AND slot = ?2")?
            .query_row(params![mailbox, slot], |row| row.get(0))
            .optional()
    }

    fn put_mailbox_slot(
        &mut self,
        mailbox: &[u8; 16],
        slot: u64,
        body: &[u8],
        now: u64,
    ) -> rusqlite::Result<()> {
        self.db
            .prepare_cached("INSERT OR IGNORE INTO mailboxes (mailbox, created) VALUES (?1, ?2)")?
            .execute(params![mailbox, now])?;
        self.db
            .prepare_cached(
                "INSERT OR IGNORE INTO mailbox_slots (mailbox, slot, body) VALUES (?1, ?2, ?3)",
            )?
            .execute(params![mailbox, slot, body])?;
        Ok(())
    }

    fn oldest_mailbox(&self) -> rusqlite::Result<Option<u64>> {
        self.db
            .prepare_cached("SELECT created FROM mailboxes ORDER BY created LIMIT 1")?
            .query_row([], |row| row.get(0))
            .optional()
    }

    fn delete_mailboxes_until(&mut self, time: u64) -> rusqlite::Result<()> {
        self.db
            .prepare_cached(
                "DELETE FROM mailbox_slots WHERE mailbox IN
                 (SELECT mailbox FROM mailboxes WHERE created <= ?1)",
            )?
            .execute([time])?;
        self.db
            .prepare_cached("DELETE FROM mailboxes WHERE created <= ?1")?
            .execute([time])?;
        Ok(())
    }
}

/// A report's sequence, which the device chooses, as SQLite's signed integer of the same bits:
/// any `u64` is kept, and only Rust compares them.
fn bits(value: u64) -> i64 {
    i64::from_ne_bytes(value.to_ne_bytes())
}

fn number(stored: i64) -> u64 {
    u64::from_ne_bytes(stored.to_ne_bytes())
}

/// A number that a device chose, as text: a Durable Object gives numbers as JavaScript's, which are
/// exact only to 2^53.
fn exact(text: &str) -> rusqlite::Result<i64> {
    text.parse()
        .map_err(|_| rusqlite::Error::InvalidParameterName(format!("not a number: {text}")))
}

/// A session's signers as stored: each sync id (16 bytes) then its signer (32 bytes).
fn encode_signers(signers: &BTreeMap<SyncId, Fingerprint>) -> Vec<u8> {
    signers
        .iter()
        .flat_map(|(sync_id, signer)| sync_id.iter().chain(signer).copied())
        .collect()
}

fn decode_signers(bytes: &[u8]) -> BTreeMap<SyncId, Fingerprint> {
    bytes
        .as_chunks::<48>()
        .0
        .iter()
        .map(|pair| {
            let (sync_id, signer) = pair.split_at(16);
            (
                sync_id.try_into().expect("16 bytes"),
                signer.try_into().expect("32 bytes"),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYNC_ID: SyncId = [1; 16];

    fn store() -> SqliteStore {
        let mut store = SqliteStore::in_memory().unwrap();
        store
            .put_database(DatabaseRecord {
                sync_id: SYNC_ID,
                identity: [2; 32],
                created: 5,
                admission: Some([3; 32]),
            })
            .unwrap();
        store
    }

    #[test]
    fn a_rollback_drops_the_transactions_writes() {
        let mut store = store();
        store.begin().unwrap();
        store.put_batch(&SYNC_ID, &[4; 16], 1, b"one").unwrap();
        store.rollback();
        assert_eq!(store.batch(&SYNC_ID, &[4; 16], 1).unwrap(), None);
        store.begin().unwrap();
        store.put_batch(&SYNC_ID, &[4; 16], 1, b"one").unwrap();
        store.commit().unwrap();
        assert_eq!(
            store.batch(&SYNC_ID, &[4; 16], 1).unwrap(),
            Some(b"one".to_vec())
        );
    }

    #[test]
    fn databases_entries_grants_and_batches_come_back_as_stored() {
        let mut store = store();
        assert_eq!(store.databases_of(&[2; 32]).unwrap(), [SYNC_ID]);
        assert_eq!(store.admitted(&[3; 32]).unwrap(), 1);
        for (bytes, stored) in [(b"e1", 10), (b"e2", 11)] {
            let entry = StoredEntry {
                bytes: bytes.to_vec(),
                stored,
            };
            store.put_entry(&SYNC_ID, entry).unwrap();
        }
        let entries = store.entries(&SYNC_ID).unwrap();
        assert_eq!(entries[1].bytes, b"e2");
        assert!(store.put_grant(&SYNC_ID, &[7; 32], 2, b"g").unwrap());
        assert!(!store.put_grant(&SYNC_ID, &[8; 32], 2, b"g").unwrap());
        let hash: Hash = Sha256::digest(b"g").into();
        assert_eq!(store.grant_hashes(&SYNC_ID, &[7; 32]).unwrap(), [hash]);
        assert_eq!(
            store.grant_hashes(&SYNC_ID, &[8; 32]).unwrap(),
            Vec::<Hash>::new()
        );
        assert_eq!(store.grant_count(&SYNC_ID, &[7; 32]).unwrap(), 1);
        assert_eq!(
            store.grant_count_in_epoch(&SYNC_ID, &[7; 32], 2).unwrap(),
            1
        );
        assert_eq!(
            store.grant_count_in_epoch(&SYNC_ID, &[7; 32], 1).unwrap(),
            0
        );
        assert_eq!(store.grant(&SYNC_ID, &hash).unwrap(), Some(b"g".to_vec()));
        assert_eq!(store.grant(&SYNC_ID, &[0; 32]).unwrap(), None);
        for number in 1..=3 {
            store.put_batch(&SYNC_ID, &[4; 16], number, b"bb").unwrap();
        }
        assert_eq!(
            store
                .batches_from(&SYNC_ID, &[4; 16], 2, (5, 1 << 20))
                .unwrap()
                .len(),
            2
        );
        assert_eq!(store.batch_heads(&SYNC_ID).unwrap()[&[4; 16]], 3);
        assert_eq!(store.batch(&SYNC_ID, &[4; 16], u64::MAX).unwrap(), None);
        let one = store.batches_from(&SYNC_ID, &[4; 16], 1, (5, 1)).unwrap();
        assert_eq!(one.len(), 1, "none after the one that passes the bytes");
        let above = store
            .batches_from(&SYNC_ID, &[4; 16], u64::MAX, (5, 1 << 20))
            .unwrap();
        assert_eq!(above, Vec::<Vec<u8>>::new());
        assert_eq!(store.used(&SYNC_ID).unwrap(), 6 + 1);
    }

    #[test]
    fn a_blob_reads_back_across_its_parts() {
        let mut store = store();
        let info = BlobInfo {
            stored: 0,
            size: 10,
            uploader: [9; 32],
            snapshot: true,
            hash_state: vec![1],
            touched: 1,
            object: None,
        };
        store.create_blob(&SYNC_ID, &[5; 32], info).unwrap();
        store
            .append_blob(&SYNC_ID, &[5; 32], b"0123", &[2], 2)
            .unwrap();
        store
            .append_blob(&SYNC_ID, &[5; 32], b"456789", &[3, 3], 3)
            .unwrap();
        let blob = store.blob(&SYNC_ID, &[5; 32]).unwrap().unwrap();
        assert!(blob.is_complete());
        assert_eq!((blob.hash_state, blob.touched), (vec![3, 3], 3));
        assert_eq!(store.read_blob(&SYNC_ID, &[5; 32], 2, 5).unwrap(), b"23456");
        assert_eq!(store.read_blob(&SYNC_ID, &[5; 32], 8, 100).unwrap(), b"89");
        assert_eq!(store.used(&SYNC_ID).unwrap(), 10);
        store.delete_blob(&SYNC_ID, &[5; 32]).unwrap();
        assert_eq!(store.blob(&SYNC_ID, &[5; 32]).unwrap(), None);
    }

    #[test]
    fn marks_keep_their_first_time_and_go_with_their_blob_or_device() {
        let mut store = store();
        let mark = |address: u8, device: u8, at| BlobMark {
            address: [address; 32],
            device: [device; 32],
            at,
        };
        store.mark_blob(&SYNC_ID, mark(5, 1, 10)).unwrap();
        store.mark_blob(&SYNC_ID, mark(5, 1, 20)).unwrap();
        store.mark_blob(&SYNC_ID, mark(5, 2, 30)).unwrap();
        store.mark_blob(&SYNC_ID, mark(6, 2, 40)).unwrap();
        let mut marks = store.blob_marks(&SYNC_ID).unwrap();
        marks.sort_by_key(|m| m.at);
        assert_eq!(marks, [mark(5, 1, 10), mark(5, 2, 30), mark(6, 2, 40)]);
        store.unmark_device(&SYNC_ID, &[2; 32]).unwrap();
        assert_eq!(store.blob_marks(&SYNC_ID).unwrap(), [mark(5, 1, 10)]);
        store.delete_blob(&SYNC_ID, &[5; 32]).unwrap();
        assert_eq!(store.blob_marks(&SYNC_ID).unwrap(), []);
        store.mark_blob(&SYNC_ID, mark(6, 1, 50)).unwrap();
        store.unmark_blob(&SYNC_ID, &[6; 32]).unwrap();
        assert_eq!(store.blob_marks(&SYNC_ID).unwrap(), []);
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "one store of each format, checked in full"
    )]
    fn older_formats_gain_what_they_lack_at_open() {
        let dir = std::env::temp_dir().join(format!("cairndb-relay-f3-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for format in [3, 4, 5, 6, 7] {
            let path = dir.join(format!("format{format}.sqlite3"));
            drop(SqliteStore::open(&path).unwrap());
            let old = Connection::open(&path).unwrap();
            if format < 6 {
                old.execute_batch("DROP TABLE low_cutoffs").unwrap();
            }
            objects::remove(&old).unwrap();
            if format < 7 {
                accounts::remove(&old).unwrap();
            }
            if format < 5 {
                // The grants table as format 4 kept it, without epochs, holding one grant of
                // epoch 3.
                old.execute_batch(
                    "DROP TABLE grants;
                     CREATE TABLE grants (
                         sync_id BLOB NOT NULL,
                         seq INTEGER NOT NULL,
                         recipient BLOB NOT NULL,
                         hash BLOB NOT NULL,
                         bytes BLOB NOT NULL,
                         PRIMARY KEY (sync_id, seq),
                         UNIQUE (sync_id, hash)
                     );",
                )
                .unwrap();
            }
            // A database of an account, before what it stores, as format 7 keeps the sum.
            old.execute(
                "INSERT INTO databases (sync_id, identity, created, admission)
                 VALUES (?1, ?2, 1, ?3)",
                params![SYNC_ID, [2_u8; 32], [3_u8; 32]],
            )
            .unwrap();
            let mut grant = vec![0; 100];
            grant[19..23].copy_from_slice(&3_u32.to_be_bytes());
            let epoch = if format < 5 { "" } else { ", 3" };
            old.execute(
                &format!("INSERT INTO grants VALUES (?1, 1, ?2, ?3, ?4{epoch})"),
                params![SYNC_ID, [7_u8; 32], [9_u8; 32], grant],
            )
            .unwrap();
            if format == 3 {
                old.execute_batch("DROP TABLE blob_marks").unwrap();
            }
            // A batch of 40 bytes.
            old.execute(
                "INSERT INTO batches (sync_id, device_id, number, bytes) VALUES (?1, ?2, 1, ?3)",
                params![SYNC_ID, [4_u8; 16], [0_u8; 40].as_slice()],
            )
            .unwrap();
            // An attachment of 5 bytes.
            old.execute(
                "INSERT INTO blobs
                 (sync_id, address, size, stored, uploader, snapshot, hash_state, touched)
                 VALUES (?1, ?2, 5, 5, ?3, 0, x'', 1)",
                params![SYNC_ID, [6_u8; 32], [1_u8; 32]],
            )
            .unwrap();
            old.pragma_update(None, "user_version", format).unwrap();
            drop(old);
            let mut store = SqliteStore::open(&path).unwrap();
            for (number, used) in [(2, 145), (3, 155)] {
                assert_eq!(store.used(&SYNC_ID).unwrap(), used, "format {format}");
                assert_eq!(store.account(&[3; 32]).unwrap().used, used);
                store
                    .put_batch(&SYNC_ID, &[4; 16], number, &[0; 10])
                    .unwrap();
            }
            // The attachment stored before can move, and its object is listed once it is deleted.
            assert_eq!(
                store.blob_to_move(None).unwrap(),
                Some((SYNC_ID, [6; 32], 5))
            );
            store.add_object_to_delete("object").unwrap();
            assert!(store.move_blob(&SYNC_ID, &[6; 32], "object").unwrap());
            store.delete_blob(&SYNC_ID, &[6; 32]).unwrap();
            assert_eq!(
                store.next_object_to_delete("").unwrap().as_deref(),
                Some("object")
            );
            let mark = BlobMark {
                address: [5; 32],
                device: [1; 32],
                at: 1,
            };
            store.mark_blob(&SYNC_ID, mark).unwrap();
            assert_eq!(store.blob_marks(&SYNC_ID).unwrap(), [mark]);
            let low = LowCutoff {
                device: None,
                tried: 4,
                last: 9,
            };
            store.put_low_cutoff(&SYNC_ID, &[1; 32], low).unwrap();
            assert_eq!(store.low_cutoff(&SYNC_ID, &[1; 32]).unwrap(), Some(low));
            store.forget_low_cutoff(&SYNC_ID, &[1; 32]).unwrap();
            assert_eq!(store.low_cutoff(&SYNC_ID, &[1; 32]).unwrap(), None);
            assert_eq!(
                store.grant_count_in_epoch(&SYNC_ID, &[7; 32], 3).unwrap(),
                1
            );
            assert_eq!(
                store.grant_count_in_epoch(&SYNC_ID, &[7; 32], 0).unwrap(),
                0
            );
            drop(store);
            let file = Connection::open(&path).unwrap();
            let version: i64 = file
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .unwrap();
            assert_eq!(version, FORMAT, "format {format}");
            let indexes: i64 = file
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_schema
                     WHERE name IN ('grants_by_recipient', 'grants_by_epoch')",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(indexes, 2, "format {format}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn snapshots_sessions_reports_and_mailboxes() {
        let mut store = store();
        store.set_snapshot(&SYNC_ID, Some(b"h1"), 1).unwrap();
        store.set_snapshot(&SYNC_ID, Some(b"h2"), 2).unwrap();
        assert_eq!(store.snapshot(&SYNC_ID).unwrap(), Some(b"h2".to_vec()));
        let replaced = StoredSnapshot {
            header: b"h1".to_vec(),
            made: 1,
            replaced: Some(2),
        };
        let current = StoredSnapshot {
            header: b"h2".to_vec(),
            made: 2,
            replaced: None,
        };
        assert_eq!(
            store.snapshots(&SYNC_ID).unwrap(),
            [replaced, current.clone()]
        );
        store.delete_snapshot(&SYNC_ID, b"h2").unwrap();
        store.delete_snapshot(&SYNC_ID, b"h1").unwrap();
        assert_eq!(
            store.snapshots(&SYNC_ID).unwrap(),
            [current],
            "only replaced ones go"
        );
        let session = SessionRecord {
            signers: BTreeMap::from([(SYNC_ID, [6; 32])]),
            identity: false,
            expires: 100,
        };
        store.put_session(&[1; 32], session.clone()).unwrap();
        assert_eq!(store.session(&[1; 32]).unwrap(), Some(session));
        store.delete_sessions_until(100).unwrap();
        assert_eq!(store.session(&[1; 32]).unwrap(), None);
        store.put_report(&SYNC_ID, &[6; 32], 1, b"r").unwrap();
        store
            .put_report(&SYNC_ID, &[6; 32], u64::MAX, b"rr")
            .unwrap();
        assert_eq!(store.report_count(&SYNC_ID).unwrap(), 2);
        assert_eq!(
            store.reports(&SYNC_ID).unwrap()[&[6; 32]],
            (u64::MAX, b"rr".to_vec())
        );
        store.put_mailbox_slot(&[1; 16], 1, b"m", 50).unwrap();
        assert_eq!(store.mailbox_created(&[1; 16]).unwrap(), Some(50));
        store.put_mailbox_slot(&[2; 16], 1, b"m", 60).unwrap();
        assert_eq!(store.oldest_mailbox().unwrap(), Some(50));
        store.delete_mailboxes_until(50).unwrap();
        assert_eq!(store.oldest_mailbox().unwrap(), Some(60));
        assert_eq!(store.mailbox_slot(&[1; 16], 1).unwrap(), None);
    }

    #[test]
    fn the_deletion_pass_deletes_batches_and_unfinished_blobs() {
        let mut store = store();
        assert_eq!(store.last_sweep().unwrap(), None);
        store.set_last_sweep(5).unwrap();
        store.set_last_sweep(7).unwrap();
        assert_eq!(store.last_sweep().unwrap(), Some(7));
        for number in 1..=5 {
            store.put_batch(&SYNC_ID, &[4; 16], number, b"bb").unwrap();
        }
        // A limit reached leaves the rest; the highest deleted is kept after each part.
        assert_eq!(
            store
                .delete_batches_through(&SYNC_ID, &[4; 16], 2, 1)
                .unwrap(),
            1
        );
        assert_eq!(store.deleted(&SYNC_ID).unwrap()[&[4; 16]], 1);
        assert_eq!(
            store
                .delete_batches_through(&SYNC_ID, &[4; 16], 2, 1)
                .unwrap(),
            1
        );
        assert_eq!(store.deleted(&SYNC_ID).unwrap()[&[4; 16]], 2);
        assert_eq!(
            store
                .delete_batches_through(&SYNC_ID, &[4; 16], 2, 1)
                .unwrap(),
            0
        );
        store
            .delete_batches_through(&SYNC_ID, &[4; 16], 1, 10)
            .unwrap();
        assert_eq!(
            store.deleted(&SYNC_ID).unwrap()[&[4; 16]],
            2,
            "never lowered"
        );
        assert_eq!(
            store
                .delete_batches_above(&SYNC_ID, &[4; 16], 4, 10)
                .unwrap(),
            1
        );
        let left = store
            .batches_from(&SYNC_ID, &[4; 16], 0, (10, 1 << 20))
            .unwrap();
        assert_eq!(left.len(), 2, "batches 3 and 4");
        assert_eq!(store.batch_heads(&SYNC_ID).unwrap()[&[4; 16]], 4);
        for (address, size, touched) in [([5; 32], 10, 100), ([6; 32], 10, 101), ([7; 32], 2, 0)] {
            let info = BlobInfo {
                stored: 0,
                size,
                uploader: [9; 32],
                snapshot: false,
                hash_state: Vec::new(),
                touched,
                object: None,
            };
            store.create_blob(&SYNC_ID, &address, info).unwrap();
            store
                .append_blob(&SYNC_ID, &address, b"01", &[], touched)
                .unwrap();
        }
        assert_eq!(store.delete_unfinished_blobs_until(100, 10).unwrap(), 1);
        assert_eq!(store.blob(&SYNC_ID, &[5; 32]).unwrap(), None);
        assert!(
            store.blob(&SYNC_ID, &[6; 32]).unwrap().is_some(),
            "touched later"
        );
        assert!(store.blob(&SYNC_ID, &[7; 32]).unwrap().is_some(), "whole");
        let parts: i64 = store
            .db
            .query_row("SELECT COUNT(*) FROM blob_parts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(parts, 2, "the deleted blob's part went with it");
        assert_eq!(store.sweep_at(&SYNC_ID).unwrap(), None);
        store.set_sweep_at(&SYNC_ID, Some(50)).unwrap();
        assert_eq!(store.sweeps_due(49, 10).unwrap(), Vec::<SyncId>::new());
        assert_eq!(store.sweeps_due(50, 10).unwrap(), [SYNC_ID]);
        store.set_sweep_at(&SYNC_ID, None).unwrap();
        assert_eq!(
            store.sweeps_due(u64::MAX >> 1, 10).unwrap(),
            Vec::<SyncId>::new()
        );
    }

    #[test]
    fn a_second_process_or_another_file_cannot_be_opened() {
        let dir = std::env::temp_dir().join(format!("cairndb-relay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lock.sqlite3");
        let held = SqliteStore::open(&path).unwrap();
        assert!(SqliteStore::open(&path).is_err());
        drop(held);
        assert!(SqliteStore::open(&path).is_ok(), "the store opens again");
        let other = dir.join("other.sqlite3");
        Connection::open(&other)
            .unwrap()
            .execute_batch("CREATE TABLE notes (text TEXT)")
            .unwrap();
        assert!(
            SqliteStore::open(&other).is_err(),
            "another file is refused"
        );
        let journal: String = Connection::open(&other)
            .unwrap()
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal, "delete", "and left as it was");
        let newer = dir.join("newer.sqlite3");
        drop(SqliteStore::open(&newer).unwrap());
        Connection::open(&newer)
            .unwrap()
            .pragma_update(None, "user_version", FORMAT + 1)
            .unwrap();
        assert!(
            SqliteStore::open(&newer).is_err(),
            "a newer format is refused"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
