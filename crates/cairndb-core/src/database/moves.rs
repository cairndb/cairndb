//! Moving a database to a newer schema version (`spec/storage.md` section 10): the ids of the
//! new version, translating writes, and the move's last transaction.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params};

use super::meta::set_meta;
use super::open::check_held_versions;
use super::read::any_conflict_on;
use super::{Database, SqlTransaction};
use crate::error::Result;
use crate::log::LogLevel;
use crate::merge::quarantine::{self, QuarantineReport};
use crate::schema::chain::{Chain, CollectionId, FieldId};
use crate::schema::{CollectionDef, Schema};
use crate::storage;
use crate::storage::derived;

/// The records with writes made under a schema version newer than `?1`. Read from the
/// transactions (`CROSS JOIN` keeps that order): few are newer, and the log has many writes.
pub(crate) const WRITES_NEWER_THAN: &str = "SELECT DISTINCT w.collection, w.key
     FROM cairn_transactions t
     CROSS JOIN cairn_writes w ON w.dev = t.dev AND w.number BETWEEN t.first AND t.last
     WHERE t.schema > ?1";

impl Database {
    /// Moves the database to the newest of `schemas`, the app's full list of schema versions,
    /// which must hold every version the database already has, unchanged.
    ///
    /// # Errors
    ///
    /// As [`Database::open`]: `invalidSchema`, `schemaChangeNotAllowed`, `schemaTooOld`.
    pub fn migrate(&mut self, schemas: &[Schema]) -> Result<()> {
        let chain = Chain::build(schemas)?;
        check_held_versions(&self.conn, &chain)?;
        self.migrations.check(&chain)?;
        // The new list holds every version the database has, unchanged, so it can replace the
        // old one before the moves: a move that fails leaves the database on the version before.
        self.chain = chain;
        self.check_pending()?;
        let before = self.version;
        let mut moved = Ok(());
        for version in self.version + 1..=self.chain.newest() {
            moved = self.move_to(version);
            if moved.is_err() {
                break;
            }
        }
        if self.version != before {
            // Every result can change, and a live query can become invalid.
            self.notify_live(&crate::live::Touched::everything());
        }
        moved
    }

    /// Moves the database to the next schema version (`spec/storage.md` section 10): writes
    /// with migration steps to translate are translated in batches first, then one SQLite
    /// transaction makes the move.
    pub(super) fn move_to(&mut self, version: u32) -> Result<()> {
        let reported = self.migrations.reported.get();
        let failures = self.migrations.failures.borrow().len();
        let moved = self
            .translate_ahead(version)
            .and_then(|()| self.move_in_one_transaction(version, reported));
        if let Err(error) = &moved {
            self.abandon_move(error, failures);
        }
        moved
    }

    /// The move's last transaction.
    fn move_in_one_transaction(&mut self, version: u32, reported: u64) -> Result<()> {
        let chain = &self.chain;
        let schema = chain.schema(version);
        let ids = chain.version_ids(version);
        let previous = version.checked_sub(1).filter(|&v| v > 0);
        let tx = SqlTransaction::begin(&self.conn)?;
        let conn = &self.conn;
        conn.execute(
            "INSERT INTO cairn_schemas (version, schema, hash) VALUES (?1, ?2, ?3)",
            params![
                version,
                schema.resolved_json(true),
                chain.hash(version).to_vec()
            ],
        )?;
        write_id_tables(conn, chain, version)?;
        let set_aside = quarantine::run(self, version, self.version)?;
        let old_indexes = previous.map(|v| index_names(chain, v)).unwrap_or_default();
        let new_indexes = index_names(chain, version);
        for name in old_indexes.keys().filter(|n| !new_indexes.contains_key(*n)) {
            conn.execute_batch(&format!("DROP INDEX IF EXISTS {name}"))?;
        }
        let mut refresh = Vec::new();
        for (name, &id) in &ids.collections {
            let def = &schema.collections[name];
            let paths = &ids.fields[&id];
            let before = previous.and_then(|v| {
                let old_ids = chain.version_ids(v);
                (old_ids.collections.get(name) == Some(&id))
                    .then(|| (&chain.schema(v).collections[name], &old_ids.fields[&id]))
            });
            match before {
                None => {
                    let fields = paths.iter().map(|(path, &fid)| (fid, &def.fields[path]));
                    conn.execute_batch(&storage::create_record_table(id, fields))?;
                }
                Some((old_def, old_paths)) => {
                    let old_ids: BTreeSet<FieldId> = old_paths.values().copied().collect();
                    let by_id: BTreeMap<FieldId, &String> =
                        old_paths.iter().map(|(p, i)| (*i, p)).collect();
                    let mut needs_refresh = false;
                    for (path, &fid) in paths {
                        let field = &def.fields[path];
                        if old_ids.contains(&fid) {
                            needs_refresh |= old_def.fields[by_id[&fid]].default != field.default;
                        } else if let Some(declaration) = storage::column_declaration(fid, field) {
                            conn.execute_batch(&format!(
                                "ALTER TABLE {} ADD COLUMN {declaration}",
                                storage::table(id)
                            ))?;
                            needs_refresh |= field.default.is_some();
                        }
                    }
                    // A removed field's open conflicts end with it (section 8 of the storage
                    // spec): its records are computed again, which drops their rows.
                    let kept: BTreeSet<FieldId> = paths.values().copied().collect();
                    needs_refresh |= any_conflict_on(conn, id, old_ids.difference(&kept))?;
                    needs_refresh |= attachments_turned_on(conn, id, old_def, def)?;
                    if needs_refresh {
                        refresh.push(name.clone());
                    }
                }
            }
        }
        for (name, sql) in &new_indexes {
            if !old_indexes.contains_key(name) {
                conn.execute_batch(sql)?;
            }
        }
        set_meta(conn, "schemaVersion", version)?;
        let new_device = if set_aside.own {
            // Other devices may hold the write numbers this device gave back: it never uses
            // them again (`spec/storage.md` section 5.7, step 3).
            Some(self.new_device_row()?)
        } else {
            None
        };
        let old_version = self.version;
        self.version = version;
        let refreshed = self
            .refresh_after_move(old_version, &refresh, set_aside.touched)
            .and_then(|()| self.finish_move(reported));
        if let Err(e) = refreshed {
            self.version = old_version;
            return Err(e);
        }
        if let Err(e) = tx.commit() {
            self.version = old_version;
            return Err(e);
        }
        if let Some((device, dev)) = new_device {
            self.device = device;
            self.device_row = dev;
            self.held = 0;
        }
        self.log_move(version, set_aside.count);
        if set_aside.count > 0 {
            self.quarantine_reports.push(QuarantineReport {
                version,
                transactions: set_aside.count,
                own: set_aside.own,
            });
        }
        Ok(())
    }

    fn log_move(&self, version: u32, set_aside: usize) {
        self.log(LogLevel::Info, "schemaMoved", |_| {
            format!("moved to schema version {version}")
        });
        if set_aside > 0 {
            self.log(LogLevel::Warn, "quarantined", |_| {
                format!(
                    "set aside {set_aside} transactions made under another schema version {version}"
                )
            });
        }
    }

    /// Computes again, after a move from `old_version`, every record whose result can change
    /// (`spec/storage.md` section 10, steps 6 and 7): the records of `collections`, whose
    /// defaults changed or got a new field with one; records with writes made under a version
    /// newer than `old_version`; and the records quarantined transactions touched.
    fn refresh_after_move(
        &self,
        old_version: u32,
        collections: &[String],
        mut records: BTreeSet<(CollectionId, String)>,
    ) -> Result<()> {
        for name in collections {
            let view = self.view(name)?;
            derived::refresh_collection(self, &view)?;
        }
        let mut statement = self.conn.prepare(WRITES_NEWER_THAN)?;
        for record in statement.query_map([old_version], |r| Ok((r.get(0)?, r.get(1)?)))? {
            records.insert(record?);
        }
        // The records with writes to translate reuse the batches' rows, and run again the steps
        // that failed, to report them with what went wrong.
        let translate = self.records_to_translate(self.version)?;
        records.retain(|record| !translate.contains(record));
        derived::recompute(self, records)?;
        derived::recompute_with(self, translate, crate::migrate::Reuse::Succeeded)
    }

    /// The quarantines found by schema moves since the last call: one for each move that set
    /// transactions aside (`spec/storage.md` section 5.7).
    pub fn take_quarantine_reports(&mut self) -> Vec<QuarantineReport> {
        std::mem::take(&mut self.quarantine_reports)
    }
}

/// Rewrites `cairn_collections` and `cairn_fields` as they stand at `version`.
pub(super) fn write_id_tables(conn: &Connection, chain: &Chain, version: u32) -> Result<()> {
    // For each id: the version that added it, the last version up to `version` that has it,
    // and its name or path there.
    let mut collections: BTreeMap<CollectionId, (u32, u32, String)> = BTreeMap::new();
    let mut fields: BTreeMap<(CollectionId, FieldId), (u32, u32, String, &'static str)> =
        BTreeMap::new();
    for v in 1..=version {
        let ids = chain.version_ids(v);
        let schema = chain.schema(v);
        for (name, &id) in &ids.collections {
            let entry = collections.entry(id).or_insert((v, v, name.clone()));
            entry.1 = v;
            for (path, &fid) in &ids.fields[&id] {
                let ty = schema.collections[name].fields[path].ty.name();
                let entry = fields.entry((id, fid)).or_insert((v, v, path.clone(), ty));
                entry.1 = v;
                entry.2.clone_from(path);
            }
        }
    }
    let removed = |last: u32| (last < version).then_some(last + 1);
    conn.execute("DELETE FROM cairn_collections", [])?;
    conn.execute("DELETE FROM cairn_fields", [])?;
    for (id, (added, last, name)) in collections {
        conn.execute(
            "INSERT INTO cairn_collections (collection, name, added, removed) VALUES (?1, ?2, ?3, ?4)",
            params![id, name, added, removed(last)],
        )?;
    }
    for ((id, fid), (added, last, path, ty)) in fields {
        conn.execute(
            "INSERT INTO cairn_fields (collection, field, path, type, added, removed) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![id, fid, path, ty, added, removed(last)],
        )?;
    }
    Ok(())
}

/// The declared indexes of a version: name to `CREATE INDEX` statement.
pub(super) fn index_names(chain: &Chain, version: u32) -> BTreeMap<String, String> {
    let ids = chain.version_ids(version);
    let mut out = BTreeMap::new();
    for (name, def) in &chain.schema(version).collections {
        let id = ids.collections[name];
        for index in &def.indexes {
            let fields: Vec<FieldId> = index.iter().map(|p| ids.fields[&id][p]).collect();
            out.insert(
                storage::index_name(id, &fields),
                storage::create_index(id, &fields),
            );
        }
    }
    out
}

/// Whether the move turns collection `id`'s attachments on and some of its writes have
/// attachment changes. Changes kept while attachments were off merge once they are on
/// (`spec/storage.md` section 15.2), whatever version their writes were made under.
fn attachments_turned_on(
    conn: &Connection,
    id: CollectionId,
    before: &CollectionDef,
    after: &CollectionDef,
) -> Result<bool> {
    if before.attachments.is_some() || after.attachments.is_none() {
        return Ok(false);
    }
    Ok(conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM cairn_attachment_changes a
               JOIN cairn_writes w ON w.dev = a.dev AND w.number = a.number
               WHERE w.collection = ?1)",
        )?
        .query_row([id], |r| r.get(0))?)
}
