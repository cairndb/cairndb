//! Moving to a schema version with migration steps (`spec/migrations.md` section 5.2,
//! `spec/storage.md` sections 4.4 and 10), and trying failed translations again.
//!
//! Before the move's last SQLite transaction, the writes to translate are translated in
//! batches, each batch in its own transaction, as **pending** rows: rows of
//! `cairn_migrated`, `cairn_migrated_changes` and `cairn_migration_failures` whose shape is the
//! version moved to, which reads ignore until the move completes. The move records the version,
//! its chained hash and the functions build in `cairn_meta` first; after a crash, the next move
//! keeps the pending rows only if all three are the same. The last transaction computes every
//! record with writes to translate again, reusing the pending rows, and clears the record.

use std::collections::BTreeSet;

use rusqlite::{OptionalExtension, params};

use crate::database::{Database, SqlTransaction, set_meta};
use crate::error::{ErrorKind, Result, err};
use crate::merge::quarantine;
use crate::migrate::MigrationProgress;
use crate::migrate::translate::{Reuse, Rows, compute_at, replace_rows};
use crate::schema::chain::CollectionId;
use crate::storage::derived;

/// The collections with steps in `version`, by id.
fn collections_with_steps(db: &Database, version: u32) -> Vec<CollectionId> {
    db.chain
        .version_ids(version)
        .collections
        .values()
        .copied()
        .filter(|&id| !db.steps_at(version, id).is_empty())
        .collect()
}

/// The records of collection `?1` with writes made under a schema version below `?2`, and how
/// many each has.
pub(crate) const RECORDS_BELOW: &str =
    "SELECT w.key, count(*) FROM cairn_writes w JOIN cairn_transactions t ON t.txn = w.txn
     WHERE w.collection = ?1 AND t.schema < ?2 GROUP BY w.key ORDER BY w.key";

/// The records of `collection` with writes made under a version older than `version`, and how
/// many such writes each has.
fn records_to_translate(
    db: &Database,
    collection: CollectionId,
    version: u32,
) -> Result<Vec<(String, u64)>> {
    let mut statement = db.conn.prepare(RECORDS_BELOW)?;
    let rows = statement
        .query_map(params![collection, version], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .map(|(key, n)| (key, u64::try_from(n).unwrap_or(0)))
        .collect())
}

/// How many of a record's writes made under a version older than `version` have a pending
/// row for it.
fn pending_count(db: &Database, collection: CollectionId, key: &str, version: u32) -> Result<u64> {
    let n: i64 = db.conn.query_row(
        "SELECT count(*) FROM cairn_migrated m JOIN cairn_writes w
           ON w.dev = m.dev AND w.number = m.number
         JOIN cairn_transactions t ON t.txn = w.txn
         WHERE w.collection = ?1 AND w.key = ?2 AND m.shape = ?3 AND t.schema < ?3",
        params![collection, key, version],
        |r| r.get(0),
    )?;
    Ok(u64::try_from(n).unwrap_or(0))
}

/// Removes every pending row: rows whose shape is above the version the database runs.
fn remove_pending(db: &Database) -> Result<()> {
    for table in [
        "cairn_migrated",
        "cairn_migrated_changes",
        "cairn_migration_failures",
    ] {
        db.conn.execute(
            &format!("DELETE FROM {table} WHERE shape > ?1"),
            [db.version],
        )?;
    }
    for name in ["migrating", "migratingHash", "migratingBuild"] {
        db.conn
            .execute("DELETE FROM cairn_meta WHERE name = ?1", [name])?;
    }
    Ok(())
}

/// The move under way that a crash left, if any: its version, hash and functions build.
fn under_way(db: &Database) -> Result<Option<(i64, Vec<u8>, String)>> {
    use rusqlite::types::Value as V;
    let get = |name: &str| -> Result<Option<rusqlite::types::Value>> {
        Ok(db
            .conn
            .query_row(
                "SELECT value FROM cairn_meta WHERE name = ?1",
                [name],
                |r| r.get(0),
            )
            .optional()?)
    };
    Ok(
        match (
            get("migrating")?,
            get("migratingHash")?,
            get("migratingBuild")?,
        ) {
            (Some(V::Integer(v)), Some(V::Blob(h)), Some(V::Text(b))) => Some((v, h, b)),
            (None, None, None) => None,
            _ => Some((0, Vec::new(), String::new())),
        },
    )
}

impl Database {
    /// Before the database moves to the versions in its chain: removes the pending rows of a
    /// move a crash left, unless the chain moves to that version now with the same hash and
    /// functions build.
    pub(crate) fn check_pending(&self) -> Result<()> {
        let Some((version, hash, build)) = under_way(self)? else {
            return Ok(());
        };
        let same = u32::try_from(version).is_ok_and(|v| {
            v > self.version
                && v <= self.chain.newest()
                && self.chain.hash(v).as_slice() == hash.as_slice()
                && build == self.migrations.build
        });
        if !same {
            let tx = SqlTransaction::begin(&self.conn)?;
            remove_pending(self)?;
            tx.commit()?;
        }
        Ok(())
    }

    fn progress(&self, progress: MigrationProgress) {
        if let Some(handler) = self.migrations.progress.borrow_mut().as_mut() {
            handler(&progress);
        }
    }

    /// Translates, in batches, the writes a move to `version` translates, as pending rows
    /// (`spec/storage.md` section 10). Does nothing for a version without steps. The records of
    /// transactions the move will quarantine are left to its last transaction.
    pub(crate) fn translate_ahead(&self, version: u32) -> Result<()> {
        let collections = collections_with_steps(self, version);
        if collections.is_empty() {
            return Ok(());
        }
        let hash = self.chain.hash(version).to_vec();
        let kept = under_way(self)?.is_some_and(|(v, h, b)| {
            v == i64::from(version) && h == hash && b == self.migrations.build
        });
        let tx = SqlTransaction::begin(&self.conn)?;
        if !kept {
            remove_pending(self)?;
        }
        set_meta(&self.conn, "migrating", version)?;
        set_meta(&self.conn, "migratingHash", hash)?;
        set_meta(&self.conn, "migratingBuild", self.migrations.build.as_str())?;
        tx.commit()?;
        let bad = quarantine::bad_records(self, version, self.version)?;
        let mut work = Vec::new();
        let (mut total, mut translated) = (0, 0);
        for &collection in &collections {
            for (key, writes) in records_to_translate(self, collection, version)? {
                let record = (collection, key);
                if bad.contains(&record) {
                    continue;
                }
                let (_, key) = record;
                total += writes;
                let pending = pending_count(self, collection, &key, version)?;
                translated += pending;
                if pending < writes {
                    work.push((collection, key, writes - pending));
                }
            }
        }
        self.progress(MigrationProgress {
            version,
            translated,
            total,
        });
        let mut batch = Vec::new();
        let mut size = 0;
        let last = work.len();
        for (i, item) in work.into_iter().enumerate() {
            size += item.2;
            batch.push(item);
            if size < self.migrations.batch_writes as u64 && i + 1 < last {
                continue;
            }
            let tx = SqlTransaction::begin(&self.conn)?;
            for (collection, key, _) in &batch {
                let Some(view) = self.view_at(version, *collection) else {
                    continue;
                };
                let derived = compute_at(self, &view, key, version, Reuse::All, false)?;
                replace_rows(self, &view, key, &derived, Rows::Pending(version))?;
                // Development mode stops at the first step of this version that fails.
                if self.migrations.development
                    && let Some(&(dev, number, _, failed, step)) =
                        derived.failures.iter().find(|f| f.3 == version)
                {
                    let message = derived
                        .failure_messages
                        .get(&(dev, number, failed, step))
                        .cloned()
                        .unwrap_or_default();
                    let step = super::translate::written_step(self, version, view.id, step)?;
                    return err(
                        ErrorKind::MigrationFailed,
                        format!(
                            "a migration function failed while moving up: version {version}, collection `{}`, record `{key}`, step {step}: {message}",
                            view.name
                        ),
                    );
                }
            }
            tx.commit()?;
            translated += size;
            self.progress(MigrationProgress {
                version,
                translated,
                total,
            });
            batch.clear();
            size = 0;
        }
        Ok(())
    }

    /// In development mode, fails with `migrationFailed` if a failure was reported after
    /// `reported` failures.
    fn check_development(&self, reported: u64) -> Result<()> {
        if !self.migrations.development || self.migrations.reported.get() == reported {
            return Ok(());
        }
        let failures = self.migrations.failures.borrow();
        let message = failures.last().map_or_else(String::new, |f| {
            format!(
                ": version {}, collection `{}`, record `{}`, step {}: {}",
                f.version, f.collection, f.key, f.step, f.message
            )
        });
        err(
            ErrorKind::MigrationFailed,
            format!("a migration function failed while moving up{message}"),
        )
    }

    /// In the move's last transaction, before records are computed again: removes the rows of
    /// writes quarantine took out of the log, and gives the records whose writes a move to
    /// `version` translates (`spec/storage.md` section 10, step 6).
    ///
    /// Until the move ends, failures are new, and reported, unless a version before `version`
    /// had them: the pending ones were never reported.
    pub(crate) fn records_to_translate(
        &self,
        version: u32,
    ) -> Result<BTreeSet<(CollectionId, String)>> {
        for table in [
            "cairn_migrated",
            "cairn_migrated_changes",
            "cairn_migration_failures",
        ] {
            self.conn.execute(
                &format!(
                    "DELETE FROM {table} WHERE NOT EXISTS (SELECT 1 FROM cairn_writes w
                     WHERE w.dev = {table}.dev AND w.number = {table}.number)"
                ),
                [],
            )?;
        }
        self.migrations.reported_up_to.set(Some(version - 1));
        let mut out = BTreeSet::new();
        for collection in collections_with_steps(self, version) {
            for (key, _) in records_to_translate(self, collection, version)? {
                out.insert((collection, key));
            }
        }
        Ok(out)
    }

    /// At the end of the move's last transaction: clears the move's record in `cairn_meta`,
    /// and in development mode fails if a migration function failed during the move.
    pub(crate) fn finish_move(&self, reported: u64) -> Result<()> {
        self.migrations.reported_up_to.set(None);
        self.check_development(reported)?;
        for name in ["migrating", "migratingHash", "migratingBuild"] {
            self.conn
                .execute("DELETE FROM cairn_meta WHERE name = ?1", [name])?;
        }
        Ok(())
    }

    /// After a move failed: in development mode, removes its pending rows, in a transaction of
    /// their own. Otherwise they stay for the next try, as after a crash.
    pub(crate) fn abandon_move(&self, error: &crate::error::Error, failures: usize) {
        self.migrations.reported_up_to.set(None);
        // The failures the last transaction reported were rolled back with it.
        self.migrations.failures.borrow_mut().truncate(failures);
        if error.kind() != ErrorKind::MigrationFailed {
            return;
        }
        if let Ok(tx) = SqlTransaction::begin(&self.conn)
            && remove_pending(self).is_ok()
        {
            let _ = tx.commit();
        }
    }

    /// After opening: if the app gives another functions build than the last opening did,
    /// stores it and tries the failed translations again (`spec/storage.md` section 4.4,
    /// step 5).
    pub(crate) fn check_functions_build(&mut self) -> Result<()> {
        let stored: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM cairn_meta WHERE name = 'functionsBuild'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if stored.as_deref() == Some(self.migrations.build.as_str()) {
            return Ok(());
        }
        // The new build and the work it calls for commit together: if the work fails, the
        // next opening finds the old build and tries again. A new build may come with new
        // merge rules, so the records they merge are computed again too.
        let tx = SqlTransaction::begin(&self.conn)?;
        set_meta(&self.conn, "functionsBuild", self.migrations.build.as_str())?;
        if stored.is_some() {
            recompute_failed(self)?;
            self.recompute_given_rules()?;
        }
        tx.commit()
    }
}

/// Computes again every record with a failed translation in use, keeping the results that
/// neither failed nor read a failure (`spec/migrations.md` section 4.4), and every record with
/// a conflict whose base could not be worked out again (`spec/storage.md` section 13).
pub(crate) fn retry(db: &Database) -> Result<()> {
    let tx = SqlTransaction::begin(&db.conn)?;
    recompute_failed(db)?;
    tx.commit()
}

/// [`retry`] inside a SQLite transaction the caller holds.
fn recompute_failed(db: &Database) -> Result<()> {
    let records = db
        .conn
        .prepare(
            "SELECT DISTINCT w.collection, w.key FROM cairn_migration_failures f
             JOIN cairn_writes w ON w.dev = f.dev AND w.number = f.number
             WHERE f.shape <= ?1
             UNION SELECT c.collection, c.key FROM cairn_conflicts c
             JOIN cairn_migrated_changes m
               ON m.dev = c.dev AND m.number = c.number AND m.field = c.field
             WHERE m.shape <= ?1 AND substr(m.value, 1, 1) = x'ff'
             UNION SELECT collection, key FROM cairn_conflicts WHERE value = x'ff'",
        )?
        .query_map([db.version], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    derived::recompute_with(db, records, Reuse::Succeeded)
}
