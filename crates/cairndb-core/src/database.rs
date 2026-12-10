//! A database: opening and creating it, moving it to newer schema versions, and reading records
//! (`spec/storage.md` sections 4, 7 and 10).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, params};

use crate::chain::{Chain, CollectionId, FieldId};
use crate::derive;
use crate::error::{Error, ErrorKind, Result, err};
use crate::local::LocalDevice;
use crate::log::LogLevel;
use crate::merge::custom::{RuleFailure, RuleFunction};
use crate::merge::quarantine::{self, QuarantineReport};
use crate::platform::{DeviceId, Platform};
use crate::schema::{CollectionDef, Schema};
use crate::storage::{self, CREATE_TABLES};
use crate::typed::column_to_value;
use crate::value::{Record, Value};

/// Where a database is stored.
#[derive(Clone, Copy, Debug)]
pub enum Location<'a> {
    /// In memory, gone when the database is closed.
    Memory,
    /// In a file. On the web, a path in the platform's SQLite file system.
    File(&'a Path),
}

/// How many prepared statements a connection keeps for reuse: every statement of a write and
/// of the common reads, for a few collections.
const STATEMENT_CACHE: usize = 128;

/// One CairnDB database on one device.
///
/// It is opened with the app's full list of schema versions, oldest first, and moves itself to
/// the newest. All writes go through [`Database::write`] or its one-write shorthands.
pub struct Database {
    pub(crate) conn: Connection,
    pub(crate) platform: Box<dyn Platform>,
    pub(crate) chain: Chain,
    pub(crate) version: u32,
    pub(crate) device: DeviceId,
    pub(crate) dev: i64,
    pub(crate) held: u64,
    pub(crate) clock: (i64, i64),
    /// Custom rules the app registered, by name.
    pub(crate) rules: BTreeMap<String, Arc<RuleFunction>>,
    /// Custom rule failures not yet taken by the app.
    pub(crate) rule_failures: RefCell<Vec<RuleFailure>>,
    /// Quarantines not yet taken by the app.
    pub(crate) quarantine_reports: Vec<QuarantineReport>,
    pub(crate) query_options: crate::query::QueryOptions,
    /// The live queries subscribed (`spec/query.md` section 11).
    pub(crate) live: crate::live::Live,
    /// Migration functions, settings and reports (`spec/migrations.md`).
    pub(crate) migrations: crate::migrate::State,
    /// The database's name, as the app gave it when opening.
    pub(crate) name: String,
    /// The database file, or `None` in memory.
    pub(crate) path: Option<PathBuf>,
    /// The device id of local-only collections (`spec/storage.md` section 4.7).
    pub(crate) local: LocalDevice,
    /// How many local edits took the shortcut of `spec/storage.md` section 9.1, for tests.
    #[cfg(test)]
    pub(crate) local_edits: std::cell::Cell<u64>,
    /// How many times `apply` tried an entry, for tests.
    #[cfg(test)]
    pub(crate) apply_tries: std::cell::Cell<usize>,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database")
            .field("version", &self.version)
            .field("device", &self.device)
            .field("held", &self.held)
            .finish_non_exhaustive()
    }
}

/// Whether a collection has an open conflict on one of `fields`.
fn any_conflict_on<'f>(
    conn: &Connection,
    collection: CollectionId,
    fields: impl IntoIterator<Item = &'f FieldId>,
) -> Result<bool> {
    let mut statement = conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM cairn_conflicts WHERE collection = ?1 AND field = ?2)",
    )?;
    for field in fields {
        if statement.query_row(params![collection, field], |r| r.get::<_, bool>(0))? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A view of one collection in the schema version the device runs.
pub(crate) struct View<'a> {
    pub id: CollectionId,
    pub name: &'a str,
    pub def: &'a CollectionDef,
    pub ids: &'a BTreeMap<String, FieldId>,
}

impl View<'_> {
    /// The fields that have a column, with their ids.
    pub fn value_fields(
        &self,
    ) -> impl Iterator<Item = (&String, FieldId, &crate::schema::FieldDef)> {
        self.def
            .fields
            .iter()
            .filter(|(_, f)| f.has_value())
            .map(|(path, f)| (path, self.ids[path], f))
    }
}

/// An SQLite transaction that rolls back unless committed.
pub(crate) struct SqlTransaction<'c> {
    conn: &'c Connection,
    done: bool,
}

impl<'c> SqlTransaction<'c> {
    pub fn begin(conn: &'c Connection) -> Result<Self> {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(Self { conn, done: false })
    }

    pub fn commit(mut self) -> Result<()> {
        self.conn.execute_batch("COMMIT")?;
        self.done = true;
        Ok(())
    }
}

impl Drop for SqlTransaction<'_> {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

/// Opens a SQLite connection to `location` with the settings every database uses.
fn connect(location: Location<'_>) -> Result<Connection> {
    let conn = match location {
        Location::Memory => Connection::open_in_memory()?,
        Location::File(path) => Connection::open(path)?,
    };
    // A database file open in another connection is refused at once, not waited for
    // (`spec/data-model.md` section 2).
    conn.busy_timeout(std::time::Duration::ZERO)?;
    // Exclusive locking first, before any read: WAL on the web needs it.
    conn.query_row("PRAGMA locking_mode = EXCLUSIVE", [], |_| Ok(()))?;
    // SQLite's temporary tables (for `IN (SELECT ...)`, sorting and the like) are small
    // here; in memory they cost a few microseconds, in a file tens.
    conn.execute_batch("PRAGMA temp_store = MEMORY")?;
    // A write uses more statements than rusqlite's default cache of 16 holds; with it,
    // statements would be prepared again on every write.
    conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE);
    Ok(conn)
}

/// What a SQLite file holds, for opening and deleting.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FileKind {
    /// A CairnDB database: it has `cairn_meta`.
    CairnDb,
    /// Another app's database: tables, or an application id or user version, but no
    /// `cairn_meta`.
    Foreign,
    /// Nothing yet: a new file, which may become a CairnDB database.
    Empty,
}

/// What the database open on `conn` holds.
fn file_kind(conn: &Connection) -> rusqlite::Result<FileKind> {
    let (exists, objects, application, version): (i64, i64, i64, i64) = conn.query_row(
        "SELECT (SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'cairn_meta'),
                (SELECT count(*) FROM sqlite_master),
                (SELECT application_id FROM pragma_application_id),
                (SELECT user_version FROM pragma_user_version)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    Ok(if exists > 0 {
        FileKind::CairnDb
    } else if objects > 0 || application != 0 || version != 0 {
        FileKind::Foreign
    } else {
        FileKind::Empty
    })
}

/// The error of reading a file to see what it holds: `invalidValue` if it is not SQLite,
/// `databaseLocked` if another connection holds it.
fn kind_error(e: rusqlite::Error) -> Error {
    if e.sqlite_error_code() == Some(rusqlite::ErrorCode::NotADatabase) {
        return not_cairndb();
    }
    let e = Error::from(e);
    if e.kind() == ErrorKind::DatabaseLocked {
        Error::new(
            ErrorKind::DatabaseLocked,
            "the database is open in another connection",
        )
    } else {
        e
    }
}

/// Whether the database open on `conn` is a CairnDB database, or a new, empty file it may
/// become: refuses with `invalidValue` a file that is not SQLite, and another app's SQLite
/// database (`spec/data-model.md` section 2): adding CairnDB's tables to it would mix the
/// two, and deleting the database would then delete the other app's data too. Returns
/// whether `cairn_meta` is there.
pub(crate) fn check_is_cairndb(conn: &Connection) -> Result<bool> {
    match file_kind(conn).map_err(kind_error)? {
        FileKind::CairnDb => Ok(true),
        FileKind::Foreign => Err(not_cairndb()),
        FileKind::Empty => Ok(false),
    }
}

/// Checks the file at `path` as [`check_is_cairndb`] does, without changing it or adding a
/// file beside it, before a connection that may write opens it: closing that connection
/// would take another app's log into its file. A path with no file passes.
///
/// The file is read as immutable, which reads the main file only, takes no lock and makes
/// no file. CairnDB makes its tables before it turns WAL mode on, so its main file always
/// shows them. A main file that shows nothing while a WAL log with writes lies beside it
/// belongs to another app, whose tables are all in that log.
pub(crate) fn check_file_is_cairndb(path: &Path) -> Result<()> {
    match read_immutable(path)? {
        Probe::Missing | Probe::Kind(FileKind::CairnDb) => Ok(()),
        Probe::Kind(FileKind::Foreign) | Probe::NotSqlite => Err(not_cairndb()),
        Probe::Kind(FileKind::Empty) => {
            let mut log = path.as_os_str().to_owned();
            log.push("-wal");
            // A log with writes is no SQLite database; a missing or empty one holds nothing.
            match read_immutable(Path::new(&log))? {
                Probe::NotSqlite => Err(not_cairndb()),
                _ => Ok(()),
            }
        }
    }
}

/// What reading a file as immutable found.
enum Probe {
    /// No file.
    Missing,
    /// A file that is not a SQLite database.
    NotSqlite,
    /// A SQLite database.
    Kind(FileKind),
}

/// Reads the file at `path` as immutable: the file only, with no lock and no file made
/// beside it. A path that is not UTF-8 cannot be written as a URI, so it is read read-only
/// instead, which in WAL mode may make the shared-memory file beside it.
fn read_immutable(path: &Path) -> Result<Probe> {
    let opened = match immutable_uri(path) {
        Some(uri) => Connection::open_with_flags(
            &uri,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        ),
        None => open_read_only(path),
    };
    let conn = match opened {
        Ok(conn) => conn,
        Err(e) if cannot_open(&e) => return missing(path),
        Err(e) => return Err(open_error(e)),
    };
    let probe = match file_kind(&conn) {
        Ok(kind) => Probe::Kind(kind),
        Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::NotADatabase) => {
            Probe::NotSqlite
        }
        Err(e) if not_read(&e) => return Err(cannot_be_opened(&e)),
        Err(e) => return Err(kind_error(e)),
    };
    conn.close().map_err(|(_, e)| Error::from(e))?;
    Ok(probe)
}

/// Whether SQLite opened a file but could not read it, as with a folder on some systems,
/// which it reads at once or at the first query.
fn not_read(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(f, _)
            if f.extended_code == rusqlite::ffi::SQLITE_IOERR_READ
                || f.extended_code == rusqlite::ffi::SQLITE_IOERR_SHORT_READ
    )
}

/// The error for a failed open of a file being checked.
fn open_error(e: rusqlite::Error) -> Error {
    if not_read(&e) {
        cannot_be_opened(&e)
    } else {
        e.into()
    }
}

/// Whether SQLite could not open a file, as it says for one that does not exist.
fn cannot_open(e: &rusqlite::Error) -> bool {
    e.sqlite_error_code() == Some(rusqlite::ErrorCode::CannotOpen)
}

/// What to make of a file the immutable read could not open. It is missing only if a plain
/// open of the same path fails too; a file there that the URI did not reach (a path the URI
/// changed, or one a file system reads otherwise) cannot be checked, and is refused.
///
/// Opening without a query changes nothing: SQLite reads only the file's header, and takes
/// no lock and makes no file beside it until it is queried (though a file system may open it
/// for writing). A file that neither open reaches may also be one this device may not read and write:
/// deleting asks the platform whether anything is there (`delete_database.rs`).
fn missing(path: &Path) -> Result<Probe> {
    match open_read_only(path) {
        Ok(conn) => {
            drop(conn);
            Err(Error::new(
                ErrorKind::InvalidValue,
                "the file could not be checked to be a CairnDB database, and was left as it \
                 is; give a path without unusual characters",
            ))
        }
        Err(e) if cannot_open(&e) => Ok(Probe::Missing),
        Err(e) => Err(open_error(e)),
    }
}

fn open_read_only(path: &Path) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
}

/// `path` as a SQLite URI that opens it immutable, or `None` if it is not UTF-8. The path is
/// kept as it is, every character but the plainest percent-encoded, so that SQLite gives the
/// file system the same path as a plain open would: `file:C:%5Cdata%5Ca.sqlite` on Windows,
/// `file:///home/a.sqlite` for an absolute path (an empty authority, so that a path starting
/// with `//` is not read as one).
fn immutable_uri(path: &Path) -> Option<String> {
    use std::fmt::Write as _;

    let text = path.to_str()?;
    let mut uri = String::from("file:");
    if text.starts_with('/') {
        uri.push_str("//");
    }
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/:".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri.push_str("?immutable=1");
    Some(uri)
}

/// The error for something at a database's path that SQLite cannot open or read: a file this
/// device may not read and write, or a folder. Opening and deleting leave it as it is.
pub(crate) fn cannot_be_opened(cause: &dyn std::fmt::Display) -> Error {
    Error::new(
        ErrorKind::Storage,
        format!(
            "a file of the database could not be opened ({cause}), and was left as it is; check \
             that it is a file this device may read and write"
        ),
    )
}

/// The error for a file that is not a CairnDB database, which opening and deleting leave as
/// they find it.
pub(crate) fn not_cairndb() -> Error {
    Error::new(
        ErrorKind::InvalidValue,
        "the file is not a CairnDB database, and was left as it is; give the path of a CairnDB \
         database, or of a file that does not exist yet",
    )
}

/// Checks a database name: 1 to 64 characters from `a-z`, `0-9`, `-` and `_`, starting with a
/// letter (`spec/data-model.md` section 2).
fn check_database_name(name: &str) -> Result<()> {
    let valid = (1..=64).contains(&name.len())
        && name.as_bytes()[0].is_ascii_lowercase()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if valid {
        Ok(())
    } else {
        err(
            ErrorKind::InvalidValue,
            "a database name is 1 to 64 characters from a-z, 0-9, - and _, starting with a letter",
        )
    }
}

fn meta(conn: &Connection, name: &str) -> Result<Option<SqlValue>> {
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

fn to_u64(n: i64) -> Result<u64> {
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

impl Database {
    /// Opens the database at `location`, creating it if it does not exist, and moves it to the
    /// newest of `schemas`: the app's every schema version, version 1 first, with no gap.
    ///
    /// The database name is stored when the database is created.
    ///
    /// # Errors
    ///
    /// - `invalidSchema` if `schemas` does not start at 1, has a gap, or breaks a rule;
    /// - `schemaChangeNotAllowed` if a version the database holds differs from the app's, or a
    ///   change between versions is not allowed;
    /// - `schemaTooOld` if the database holds a version newer than the newest in `schemas`;
    /// - `formatTooNew` if the database was written by a newer storage format;
    /// - `invalidValue` if `name` is not a valid database name, or the file exists and is not
    ///   a CairnDB database (another app's SQLite database is left as it is);
    /// - `databaseLocked` if the file is open in another connection, in this process or
    ///   another;
    /// - `storage` if SQLite or the platform fails.
    pub fn open(
        location: Location<'_>,
        name: &str,
        schemas: &[Schema],
        platform: Box<dyn Platform>,
    ) -> Result<Self> {
        Self::open_with(
            location,
            name,
            schemas,
            platform,
            crate::migrate::OpenOptions::default(),
        )
    }

    /// Opens the database as [`Database::open`] does, with the app's migration functions and
    /// settings (`spec/migrations.md`). Moving to a version with migration steps translates
    /// the writes made under older versions before this returns.
    ///
    /// # Errors
    ///
    /// As [`Database::open`], and:
    /// - `invalidSchema` if a migration step names a function `options` does not register;
    /// - `invalidValue` if a rule in `options` has a name that is not a valid rule name;
    /// - `migrationFailed` in development mode, if a migration function fails while the
    ///   database moves to a new version. It then stays on the version it had.
    pub fn open_with(
        location: Location<'_>,
        name: &str,
        schemas: &[Schema],
        platform: Box<dyn Platform>,
        mut options: crate::migrate::OpenOptions,
    ) -> Result<Self> {
        check_database_name(name)?;
        let rules = std::mem::take(&mut options.rules).functions;
        for name in rules.keys() {
            crate::merge::custom::check_rule_name(name)?;
        }
        let chain = Chain::build(schemas)?;
        if let Location::File(path) = location {
            check_file_is_cairndb(path)?;
        }
        let conn = connect(location)?;
        let exists = check_is_cairndb(&conn)?;
        if !exists {
            create(&conn, name, platform.as_ref())?;
        }
        crate::format::check_and_upgrade(&conn, platform.as_ref(), name)?;
        // WAL only once the format is known, so a newer file is refused untouched.
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
        check_held_versions(&conn, &chain)?;
        let dev = meta_i64(&conn, "device")?;
        let (device, held): (Vec<u8>, i64) = conn.query_row(
            "SELECT id, held FROM cairn_devices WHERE dev = ?1",
            [dev],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let device: DeviceId = device
            .try_into()
            .map_err(|_| Error::new(ErrorKind::Storage, "a device id that is not 16 bytes"))?;
        let local = LocalDevice::load(&conn)?;
        let mut db = Self {
            conn,
            platform,
            chain,
            version: 0,
            device,
            dev,
            held: to_u64(held)?,
            clock: (0, 0),
            rules,
            rule_failures: RefCell::new(Vec::new()),
            quarantine_reports: Vec::new(),
            query_options: crate::query::QueryOptions::default(),
            live: crate::live::Live::default(),
            migrations: crate::migrate::State::new(options),
            name: name.to_owned(),
            path: match location {
                Location::Memory => None,
                Location::File(path) => Some(path.to_owned()),
            },
            local,
            #[cfg(test)]
            local_edits: std::cell::Cell::new(0),
            #[cfg(test)]
            apply_tries: std::cell::Cell::new(0),
        };
        db.migrations.check(&db.chain)?;
        db.version = u32::try_from(meta_i64(&db.conn, "schemaVersion")?)
            .map_err(|_| Error::new(ErrorKind::Storage, "a schema version beyond 32 bits"))?;
        db.clock = (
            meta_i64(&db.conn, "clockWall")?,
            meta_i64(&db.conn, "clockCount")?,
        );
        db.check_copied()?;
        db.check_pending()?;
        for version in db.version + 1..=db.chain.newest() {
            db.move_to(version)?;
        }
        db.check_functions_build()?;
        db.log(LogLevel::Info, "opened", |_| {
            format!("opened at schema version {}", db.version)
        });
        Ok(db)
    }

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

    /// Closes the database.
    ///
    /// # Errors
    ///
    /// `storage` if SQLite cannot close it cleanly.
    pub fn close(self) -> Result<()> {
        self.conn.close().map_err(|(_, e)| e.into())
    }

    /// This device's id.
    #[must_use]
    pub fn device_id(&self) -> DeviceId {
        self.device
    }

    /// The schema version the database runs.
    #[must_use]
    pub fn schema_version(&self) -> u32 {
        self.version
    }

    /// The device's version vector: for each device whose writes it holds, the highest write
    /// number held.
    ///
    /// **Unstable**: for tests and experiments, until sync between devices is built in a
    /// later version. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` if SQLite fails.
    pub fn version_vector(&self) -> Result<BTreeMap<DeviceId, u64>> {
        let mut statement = self
            .conn
            .prepare("SELECT id, held FROM cairn_devices WHERE held > 0 AND local = 0")?;
        let rows =
            statement.query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)))?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (id, held) = row?;
            let id: DeviceId = id
                .try_into()
                .map_err(|_| Error::new(ErrorKind::Storage, "a device id that is not 16 bytes"))?;
            out.insert(id, to_u64(held)?);
        }
        Ok(out)
    }

    pub(crate) fn view(&self, collection: &str) -> Result<View<'_>> {
        let schema = self.chain.schema(self.version);
        let ids = self.chain.version_ids(self.version);
        match (
            schema.collections.get_key_value(collection),
            ids.collections.get(collection),
        ) {
            (Some((name, def)), Some(&id)) => Ok(View {
                id,
                name,
                def,
                ids: &ids.fields[&id],
            }),
            _ => err(
                ErrorKind::InvalidValue,
                format!("there is no collection `{collection}`"),
            ),
        }
    }

    /// Reads one record by its primary key, or `None` if there is no such record.
    ///
    /// # Errors
    ///
    /// `invalidValue` if there is no such collection; `storage` if SQLite fails.
    pub fn get(&self, collection: &str, key: &str) -> Result<Option<Record>> {
        let view = self.view(collection)?;
        let fields: Vec<_> = view.value_fields().collect();
        let mut sql = String::from("SELECT conflict");
        for (_, id, _) in &fields {
            sql.push_str(", ");
            sql.push_str(&storage::column(*id));
        }
        sql.push_str(" FROM ");
        sql.push_str(&storage::table(view.id));
        sql.push_str(" WHERE key = ?1");
        let row: Option<Vec<SqlValue>> = self
            .conn
            .query_row(&sql, [key], |r| {
                (0..=fields.len()).map(|i| r.get(i)).collect()
            })
            .optional()?;
        let Some(row) = row else { return Ok(None) };
        let mut values = BTreeMap::new();
        values.insert(view.def.primary_key.clone(), Value::String(key.to_owned()));
        for ((path, _, def), column) in fields.iter().zip(&row[1..]) {
            if let Some(value) = column_to_value(column, def) {
                place(&mut values, path, value);
            }
        }
        let in_conflict = matches!(row[0], SqlValue::Integer(1));
        Ok(Some(Record {
            key: key.to_owned(),
            values,
            in_conflict,
            conflicts: if in_conflict {
                Some(self.read_conflicts(&view, key)?)
            } else {
                None
            },
        }))
    }

    /// Computes every record again from the change log and compares the result with the
    /// record tables and counter totals the database holds. The two must always be equal
    /// (`spec/storage.md` section 1).
    ///
    /// **Unstable**: a check for tests, which reads every record. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` naming the first record that differs, or if SQLite fails.
    pub fn check_derived_tables(&self) -> Result<()> {
        let schema = self.chain.schema(self.version);
        for name in schema.collections.keys() {
            let view = self.view(name)?;
            derive::check_collection(self, &view)?;
        }
        Ok(())
    }

    /// Moves the database to the next schema version (`spec/storage.md` section 10): writes
    /// with migration steps to translate are translated in batches first, then one SQLite
    /// transaction makes the move.
    fn move_to(&mut self, version: u32) -> Result<()> {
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
            self.dev = dev;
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
            derive::refresh_collection(self, &view)?;
        }
        let mut statement = self.conn.prepare(
            "SELECT DISTINCT w.collection, w.key FROM cairn_writes w
             JOIN cairn_transactions t ON t.txn = w.txn WHERE t.schema > ?1",
        )?;
        for record in statement.query_map([old_version], |r| Ok((r.get(0)?, r.get(1)?)))? {
            records.insert(record?);
        }
        // The records with writes to translate reuse the batches' rows, and run again the steps
        // that failed, to report them with what went wrong.
        let translate = self.records_to_translate(self.version)?;
        records.retain(|record| !translate.contains(record));
        derive::recompute(self, records)?;
        derive::recompute_with(self, translate, crate::migrate::Reuse::Succeeded)
    }

    /// The quarantines found by schema moves since the last call: one for each move that set
    /// transactions aside (`spec/storage.md` section 5.7).
    pub fn take_quarantine_reports(&mut self) -> Vec<QuarantineReport> {
        std::mem::take(&mut self.quarantine_reports)
    }

    /// Adds a new device id for this device, with write number 0 recorded, inside the caller's
    /// SQLite transaction (`spec/storage.md` section 4.5). The caller switches to it once the
    /// transaction commits.
    pub(crate) fn new_device_row(&self) -> Result<(DeviceId, i64)> {
        let mut device: DeviceId = [0; 16];
        self.platform.fill_random(&mut device)?;
        self.conn.execute(
            "INSERT INTO cairn_devices (id, held) VALUES (?1, 0)",
            [device.to_vec()],
        )?;
        let dev = self.conn.last_insert_rowid();
        set_meta(&self.conn, "device", dev)?;
        self.platform.store_write_number(&device, 0)?;
        Ok((device, dev))
    }

    /// Takes a new device id if the database was copied or restored (`spec/storage.md`
    /// section 4.5).
    fn check_copied(&mut self) -> Result<()> {
        let recorded = self.platform.load_write_number(&self.device)?;
        if recorded.is_some_and(|n| n <= self.held) {
            return Ok(());
        }
        let tx = SqlTransaction::begin(&self.conn)?;
        let (device, dev) = self.new_device_row()?;
        tx.commit()?;
        self.device = device;
        self.dev = dev;
        self.held = 0;
        self.log(LogLevel::Warn, "copied", |_| {
            "the database was copied or restored: it took a new device id".to_owned()
        });
        Ok(())
    }
}

/// Creates the tables of a new database, with a new device id.
fn create(conn: &Connection, name: &str, platform: &dyn Platform) -> Result<()> {
    let mut device: DeviceId = [0; 16];
    platform.fill_random(&mut device)?;
    let tx = SqlTransaction::begin(conn)?;
    conn.execute_batch(CREATE_TABLES)?;
    conn.execute(
        "INSERT INTO cairn_devices (dev, id, held) VALUES (1, ?1, 0)",
        [device.to_vec()],
    )?;
    set_meta(conn, "format", storage::FORMAT)?;
    set_meta(conn, "database", name)?;
    set_meta(conn, "device", 1)?;
    set_meta(conn, "clockWall", 0)?;
    set_meta(conn, "clockCount", 0)?;
    set_meta(conn, "schemaVersion", 0)?;
    crate::local::add_local_device(conn, platform)?;
    platform.store_write_number(&device, 0)?;
    tx.commit()
}

/// Checks the versions the database holds against the app's list (`spec/storage.md` section
/// 4.4, steps 2 and 3).
fn check_held_versions(conn: &Connection, chain: &Chain) -> Result<()> {
    let mut statement = conn.prepare("SELECT version, hash FROM cairn_schemas ORDER BY version")?;
    let held = statement
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // Step 2 before step 3: a database newer than the app is `schemaTooOld`, whatever else.
    if let Some((newest, _)) = held.last()
        && *newest > i64::from(chain.newest())
    {
        return err(
            ErrorKind::SchemaTooOld,
            format!(
                "the database holds schema version {newest}; the app's newest is {}",
                chain.newest()
            ),
        );
    }
    for (version, hash) in held {
        let version = u32::try_from(version)
            .map_err(|_| Error::new(ErrorKind::Storage, "a schema version beyond 32 bits"))?;
        if hash != chain.hash(version) {
            return err(
                ErrorKind::SchemaChangeNotAllowed,
                format!(
                    "schema version {version} differs from the one the database holds; a used version never changes"
                ),
            );
        }
    }
    Ok(())
}

/// Rewrites `cairn_collections` and `cairn_fields` as they stand at `version`.
fn write_id_tables(conn: &Connection, chain: &Chain, version: u32) -> Result<()> {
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
fn index_names(chain: &Chain, version: u32) -> BTreeMap<String, String> {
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

/// Puts `value` at a dotted `path` in a record's nested maps.
pub(crate) fn place(values: &mut BTreeMap<String, Value>, path: &str, value: Value) {
    match path.split_once('.') {
        None => {
            values.insert(path.to_owned(), value);
        }
        Some((head, rest)) => {
            let entry = values
                .entry(head.to_owned())
                .or_insert_with(|| Value::Object(BTreeMap::new()));
            if let Value::Object(inner) = entry {
                place(inner, rest, value);
            }
        }
    }
}
