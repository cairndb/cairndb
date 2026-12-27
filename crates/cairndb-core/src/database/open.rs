//! Opening a database: its options, the connection, creating a new database, and the checks
//! made before it is used (`spec/storage.md` section 4).

use std::cell::RefCell;

use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};

use super::layer::{self, FileLayer};
use super::local_id::LocalDevice;
use super::meta::{meta_i64, set_meta, to_u64};
use super::path::check_path;
use super::path::open_file;
use super::probe::{Checked, check_file_is_cairndb, check_is_cairndb, journal_of_another};
use super::settings::{
    Checkpoint, DEFAULT_CACHE_SIZE, DEFAULT_PAGE_SIZE, Durability, FileSettings, set_new_page_size,
};
use super::{Database, Location, SqlTransaction};
use crate::error::{Error, ErrorKind, Result, err};
use crate::log::LogLevel;
use crate::merge::custom::Rules;
use crate::migrate::{Migrations, ProgressHandler};
use crate::platform::{DeviceId, Platform};
use crate::schema::Schema;
use crate::schema::chain::Chain;
use crate::storage::{self, CREATE_TABLES};
use crate::write::KeyGenerator;

/// How many prepared statements a connection keeps for reuse by default: every statement of a
/// write and of the common reads, for a few collections. A write uses more statements than
/// rusqlite's own default of 16 holds; with that, statements would be prepared again on every
/// write.
const DEFAULT_STATEMENT_CACHE: usize = 128;

/// Settings for opening a database ([`Database::open_with`]). Build them with
/// [`OpenOptions::default`] and the `with_*` methods.
#[non_exhaustive]
pub struct OpenOptions {
    /// The custom migration functions of every schema version the app lists.
    pub migrations: Migrations,
    /// The **functions build**: a string the app changes whenever it changes its custom
    /// migration functions or merge rules. When it differs from the last opening, the
    /// translations that failed are tried again (`spec/migrations.md` section 4.4).
    pub functions_build: String,
    /// Development mode: a migration function that fails while the database moves to a new
    /// version makes the move fail with `migrationFailed`, and the database stays on the
    /// version it had. Off by default; never on in release builds.
    pub development: bool,
    /// Told the progress of each move to a version with migration steps
    /// (`spec/migrations.md` section 5.2).
    pub on_progress: Option<Box<ProgressHandler>>,
    /// About how many writes one batch translates, each batch in its own SQLite transaction,
    /// before the move's last transaction. 1000 by default; 0 is refused when the database
    /// opens (`invalidValue`).
    pub batch_writes: usize,
    /// The custom merge rules, in place before the database computes anything while it opens
    /// (a migration step that reads a field merged by one sees its result, not `keepBoth`).
    /// None by default. When the functions build differs from the last opening's, the records
    /// these rules merge are computed again; change the build whenever the rules change.
    pub rules: Rules,
    /// A layer the database's files go through: the facade's encryption at rest. None by
    /// default. A database in memory takes none.
    pub file_layer: Option<Box<dyn FileLayer>>,
    /// How many prepared SQL statements the connection keeps for reuse: 128 by default. More
    /// helps an app that writes to many collections in turn; fewer saves memory. 0 keeps none,
    /// so every statement is prepared again each time it runs.
    pub statement_cache: usize,
    /// How durable a commit is: [`Durability::Full`] by default.
    pub durability: Durability,
    /// When the write-ahead log is copied back into the database file: SQLite's defaults.
    pub checkpoint: Checkpoint,
    /// The size of SQLite's page cache in KiB: 2000 (SQLite's default) by default. More helps
    /// reads over large collections; less saves memory. 0 keeps the fewest pages SQLite needs.
    pub cache_size: u32,
    /// The page size of a new database file, plain or encrypted: a power of two from 512 to
    /// 65,536 (1,024 or more when encrypted), 4096 by default. An existing file keeps the page
    /// size it was made with, whatever this says.
    pub page_size: u32,
    /// The function giving the key of a record inserted without one. None by default: such a
    /// record gets a new `UUIDv7` (`spec/data-model.md` section 5).
    pub key_generator: Option<Box<KeyGenerator>>,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            migrations: Migrations::new(),
            functions_build: String::new(),
            development: false,
            on_progress: None,
            batch_writes: 1000,
            rules: Rules::new(),
            file_layer: None,
            statement_cache: DEFAULT_STATEMENT_CACHE,
            durability: Durability::Full,
            checkpoint: Checkpoint::DEFAULT,
            cache_size: DEFAULT_CACHE_SIZE,
            page_size: DEFAULT_PAGE_SIZE,
            key_generator: None,
        }
    }
}

impl OpenOptions {
    /// Sets the custom migration functions.
    #[must_use]
    pub fn with_migrations(mut self, migrations: Migrations) -> Self {
        self.migrations = migrations;
        self
    }

    /// Sets the functions build.
    #[must_use]
    pub fn with_functions_build(mut self, build: impl Into<String>) -> Self {
        self.functions_build = build.into();
        self
    }

    /// Sets development mode.
    #[must_use]
    pub fn with_development(mut self, on: bool) -> Self {
        self.development = on;
        self
    }

    /// Tells `handler` the progress of each move to a version with migration steps.
    #[must_use]
    pub fn with_progress_handler(mut self, handler: Box<ProgressHandler>) -> Self {
        self.on_progress = Some(handler);
        self
    }

    /// Sets the custom merge rules.
    #[must_use]
    pub fn with_rules(mut self, rules: Rules) -> Self {
        self.rules = rules;
        self
    }

    /// Opens the database file through `layer`: the facade's encryption at rest.
    #[must_use]
    pub fn with_file_layer(mut self, layer: Box<dyn FileLayer>) -> Self {
        self.file_layer = Some(layer);
        self
    }

    /// Sets about how many writes one batch of a move translates (at least 1).
    #[must_use]
    pub fn with_batch_writes(mut self, writes: usize) -> Self {
        self.batch_writes = writes;
        self
    }

    /// Sets how many prepared SQL statements the connection keeps for reuse.
    #[must_use]
    pub fn with_statement_cache(mut self, statements: usize) -> Self {
        self.statement_cache = statements;
        self
    }

    /// Sets how durable a commit is.
    #[must_use]
    pub fn with_durability(mut self, durability: Durability) -> Self {
        self.durability = durability;
        self
    }

    /// Sets when the write-ahead log is copied back into the database file.
    #[must_use]
    pub fn with_checkpoint(mut self, checkpoint: Checkpoint) -> Self {
        self.checkpoint = checkpoint;
        self
    }

    /// Sets the size of SQLite's page cache, in KiB.
    #[must_use]
    pub fn with_cache_size(mut self, kib: u32) -> Self {
        self.cache_size = kib;
        self
    }

    /// Sets the function giving the key of a record inserted without one, in place of a new
    /// `UUIDv7`. It gets the collection's name; the key it returns is checked as a key given
    /// (`invalidValue` if it is not a valid key, `exists` if a live record has it), and an
    /// `Err` fails the insert with `invalidValue`, its message included.
    #[must_use]
    pub fn with_key_generator(
        mut self,
        generate: impl Fn(&str) -> std::result::Result<String, String> + Send + Sync + 'static,
    ) -> Self {
        self.key_generator = Some(Box::new(generate));
        self
    }

    /// Sets the page size of a new database file. An existing file keeps its own.
    #[must_use]
    pub fn with_page_size(mut self, bytes: u32) -> Self {
        self.page_size = bytes;
        self
    }

    /// The options that become SQLite settings.
    fn file_settings(&self) -> FileSettings {
        FileSettings {
            durability: self.durability,
            checkpoint: self.checkpoint,
            cache_size: self.cache_size,
            page_size: self.page_size,
        }
    }
}

impl std::fmt::Debug for OpenOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenOptions")
            .field("migrations", &self.migrations)
            .field("functions_build", &self.functions_build)
            .field("development", &self.development)
            .field("batch_writes", &self.batch_writes)
            .field("rules", &self.rules)
            .field("file_layer", &self.file_layer.is_some())
            .field("statement_cache", &self.statement_cache)
            .field("durability", &self.durability)
            .field("checkpoint", &self.checkpoint)
            .field("cache_size", &self.cache_size)
            .field("page_size", &self.page_size)
            .field("key_generator", &self.key_generator.is_some())
            .finish_non_exhaustive()
    }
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
    /// - `storage` if SQLite or the platform fails, or the file is damaged: for example, the
    ///   schema version it runs at is not the newest it holds, or it holds one below 1.
    pub fn open(
        location: Location<'_>,
        name: &str,
        schemas: &[Schema],
        platform: Box<dyn Platform>,
    ) -> Result<Self> {
        Self::open_with(location, name, schemas, platform, OpenOptions::default())
    }

    /// Checks a database name: 1 to 64 characters from `a-z`, `0-9`, `-` and `_`, starting with a
    /// letter (`spec/data-model.md` section 2). Opening checks it; a binding that uses the name
    /// for its own storage, such as a folder or a lock file, checks it first with this.
    ///
    /// # Errors
    ///
    /// `invalidValue` if `name` is not a database name.
    pub fn check_name(name: &str) -> Result<()> {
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
    ///   database moves to a new version. It then stays on the version it had;
    /// - `invalidValue` if `options` has a file layer and `location` is in memory, or its
    ///   `batch_writes` is 0, or its `page_size`, `checkpoint` or `cache_size` is out of range;
    /// - any error of the file layer.
    pub fn open_with(
        location: Location<'_>,
        name: &str,
        schemas: &[Schema],
        platform: Box<dyn Platform>,
        mut options: OpenOptions,
    ) -> Result<Self> {
        Self::check_name(name)?;
        let settings = options.file_settings();
        settings.check()?;
        let rules = std::mem::take(&mut options.rules).functions;
        for name in rules.keys() {
            crate::merge::custom::check_rule_name(name)?;
        }
        let chain = Chain::build(schemas)?;
        let mut layer = options.file_layer.take();
        let key_generator = options.key_generator.take();
        // Held for as long as the database is open (`spec/encryption.md` section 5.6). Bound
        // before the connection, so that an open that fails below closes the connection first.
        let connected = connect_with(
            location,
            platform.as_ref(),
            layer.as_deref_mut(),
            &settings,
            options.statement_cache,
        )?;
        let files_lock = connected.1;
        let conn = connected.0;
        let exists = check_is_cairndb(&conn)?;
        // Only once the file is CairnDB's: another app's file is left as it was.
        if let Location::File(path) = location {
            platform.protect_files(path)?;
        }
        // The file is CairnDB's, or becomes it: closing may copy its log into it again.
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)?;
        if !exists {
            create(&conn, name, platform.as_ref())?;
        }
        if let Some(layer) = &mut layer {
            layer.opened(platform.as_ref())?;
        }
        crate::storage::format::check_and_upgrade(&conn, platform.as_ref(), name)?;
        // WAL only once the format is known, so a newer file is refused untouched.
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
        settings.apply(&conn)?;
        check_held_versions(&conn, &chain)?;
        let (dev, device, held) = current_device(&conn)?;
        let local = LocalDevice::load(&conn)?;
        let mut db = Self {
            conn,
            platform,
            chain,
            version: 0,
            device,
            device_row: dev,
            held,
            clock: (0, 0),
            rules,
            rule_failures: RefCell::default(),
            quarantine_reports: Vec::new(),
            query_options: crate::query::ActiveQueryOptions::default(),
            live: crate::live::Live::default(),
            migrations: crate::migrate::State::new(options),
            name: name.to_owned(),
            path: match location {
                Location::Memory => None,
                Location::File(path) => Some(path.to_owned()),
            },
            local,
            durability: settings.durability,
            key_generator,
            staged_imports: crate::import::StagedImports::default(),
            #[cfg(feature = "sync")]
            take_unsettled: false,
            #[cfg(feature = "raw-entries")]
            created: !exists,
            #[cfg(feature = "attachments")]
            tampered: std::cell::RefCell::default(),
            #[cfg(feature = "attachments")]
            transfers: std::cell::RefCell::default(),
            #[cfg(test)]
            local_edits: std::cell::Cell::new(0),
            #[cfg(test)]
            received_edits: std::cell::Cell::new(0),
            #[cfg(test)]
            received_computes: std::cell::Cell::new(0),
            #[cfg(test)]
            translating: std::cell::Cell::default(),
            #[cfg(test)]
            apply_tries: std::cell::Cell::new(0),
            to_compute: crate::merge::exchange::ToCompute::default(),
            layer,
            files_lock,
        };
        db.migrations.check(&db.chain)?;
        db.version = running_version(&db.conn)?;
        db.clock = held_clock(&db.conn)?;
        db.check_copied()?;
        db.check_pending()?;
        db.clean_up_leftovers();
        for version in db.version + 1..=db.chain.newest() {
            db.move_to(version)?;
        }
        db.check_functions_build()?;
        let entries = db.layer.as_mut().map(|l| l.take_log()).unwrap_or_default();
        for (event, message) in entries {
            db.log(LogLevel::Warn, event, |_| message);
        }
        db.log(LogLevel::Info, "opened", |_| {
            format!("opened at schema version {}", db.version)
        });
        Ok(db)
    }

    /// Drops what an earlier open left that belongs to nothing. Best effort: it only takes
    /// space, so it must not stop an open (on a full disk, say).
    fn clean_up_leftovers(&self) {
        // Text of no import: the next staged import drops it.
        if let Err(error) = crate::import::drop_staged_text(&self.conn) {
            self.log(LogLevel::Warn, "importCleanup", |_| {
                format!("staged import text left in the file was not dropped: {error}")
            });
        }
        // Content prepared that no committed write named (`spec/storage.md` section 15.2).
        if let Err(error) = self.content_clean_up() {
            self.log(LogLevel::Warn, "attachmentCleanup", |_| {
                format!("prepared attachment content left in the file was not removed: {error}")
            });
        }
    }

    /// Closes the database.
    ///
    /// # Errors
    ///
    /// `storage` if SQLite cannot close it cleanly.
    pub fn close(self) -> Result<()> {
        // Imports under way end with the database, and text left by a drop that failed goes
        // too: it would only take space.
        if let Err(error) = crate::import::drop_staged_text(&self.conn) {
            self.log(LogLevel::Warn, "importCleanup", |_| {
                format!("staged import text was not dropped: {error}")
            });
        }
        self.conn.close().map_err(|(_, e)| e.into())
    }
}

/// The lock of a database file, held while it is open, on a platform that has one.
type FilesLock = Option<Box<dyn std::any::Any + Send>>;

/// Opens the connection of [`Database::open_with`]: through `layer` if there is one, after
/// taking the database's lock, which it returns, and finishing or cleaning up a change of the
/// files under it.
fn connect_with(
    location: Location<'_>,
    platform: &dyn Platform,
    layer: Option<&mut (dyn FileLayer + 'static)>,
    settings: &FileSettings,
    statements: usize,
) -> Result<(Connection, FilesLock)> {
    let Location::File(path) = location else {
        if layer.is_some() {
            return err(
                ErrorKind::InvalidValue,
                "a database in memory has no files for a file layer to go through",
            );
        }
        return Ok((connect(location, statements, settings.page_size)?, None));
    };
    check_path(path)?;
    let files_lock = super::swap::lock_for_open(path, platform, layer.is_some())?;
    // Only under the lock; a platform with none keeps no encrypted database, so made no change.
    if files_lock.is_some() {
        super::swap::finish(path, platform)?;
    }
    // The new database file is made only once the layer or the check has accepted the open,
    // so an open refused before SQLite opens the file leaves nothing behind.
    let conn = if let Some(layer) = layer {
        // An encrypted file is not SQLite to anyone without its key: the layer checks it, page
        // by page.
        let layer_settings = layer.prepare(path, platform, settings.page_size)?;
        platform.make_private_file(path)?;
        layer::connect(path, &layer_settings, statements)?
    } else {
        if check_file_is_cairndb(path, platform)? == Checked::JournalOfAnother {
            return Err(journal_of_another());
        }
        platform.make_private_file(path)?;
        connect(location, statements, settings.page_size)?
    };
    super::missing_pages::check_log_belongs(&conn)?;
    Ok((conn, files_lock))
}

/// Opens a SQLite connection to `location` with the settings every database uses, keeping up to
/// `statements` prepared statements for reuse. A new file gets `page_size`.
pub(super) fn connect(
    location: Location<'_>,
    statements: usize,
    page_size: u32,
) -> Result<Connection> {
    let conn = match location {
        Location::Memory => Connection::open_in_memory()?,
        Location::File(path) => {
            let conn = open_file(
                path,
                OpenFlags::SQLITE_OPEN_READ_WRITE
                    | OpenFlags::SQLITE_OPEN_CREATE
                    | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            // Before the first read, until the file is known to be CairnDB's (`open_with`):
            // closing a connection that refuses another app's file must not copy that app's
            // log into it.
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
            conn
        }
    };
    set_exclusive(&conn)?;
    // SQLite's temporary tables (for `IN (SELECT ...)`, sorting and the like) are small
    // here; in memory they cost a few microseconds, in a file tens.
    conn.execute_batch("PRAGMA temp_store = MEMORY")?;
    set_new_page_size(&conn, page_size)?;
    conn.set_prepared_statement_cache_capacity(statements);
    Ok(conn)
}

/// The settings every connection to a database takes before its first read, whether it opens
/// the database or deletes it.
pub(super) fn set_exclusive(conn: &Connection) -> Result<()> {
    // A database file open in another connection is refused at once, not waited for
    // (`spec/data-model.md` section 2).
    conn.busy_timeout(std::time::Duration::ZERO)?;
    // Exclusive locking first, before any read: a database in WAL mode can be read on a file
    // system without shared memory (the web's) only in exclusive locking mode.
    conn.query_row("PRAGMA locking_mode = EXCLUSIVE", [], |_| Ok(()))?;
    Ok(())
}

/// Creates the tables of a new database, with a new device id.
pub(super) fn create(conn: &Connection, name: &str, platform: &dyn Platform) -> Result<()> {
    let mut device: DeviceId = [0; 16];
    platform.fill_random(&mut device)?;
    let tx = SqlTransaction::begin(conn)?;
    conn.execute_batch(CREATE_TABLES)?;
    conn.execute(
        "INSERT INTO cairn_devices (dev, id, held, own) VALUES (1, ?1, 0, 1)",
        [device.to_vec()],
    )?;
    set_meta(conn, "format", storage::FORMAT)?;
    set_meta(conn, "database", name)?;
    set_meta(conn, "device", 1)?;
    set_meta(conn, "clockWall", 0)?;
    set_meta(conn, "clockCount", 0)?;
    set_meta(conn, "schemaVersion", 0)?;
    crate::database::local_id::add_local_device(conn, platform)?;
    platform.store_write_number(&device, 0)?;
    tx.commit()
}

/// The clock reading and count the database holds.
fn held_clock(conn: &Connection) -> Result<(i64, i64)> {
    Ok((meta_i64(conn, "clockWall")?, meta_i64(conn, "clockCount")?))
}

/// The schema version the database runs at, checked against the versions it holds.
fn running_version(conn: &Connection) -> Result<u32> {
    let version = u32::try_from(meta_i64(conn, "schemaVersion")?)
        .map_err(|_| Error::new(ErrorKind::Storage, "a schema version beyond 32 bits"))?;
    // A move stores its version and its schema in one transaction: the version the database
    // runs at is the newest it holds, or 0 before the first.
    let newest_held: i64 = conn.query_row(
        "SELECT coalesce(max(version), 0) FROM cairn_schemas",
        [],
        |r| r.get(0),
    )?;
    if i64::from(version) != newest_held {
        return err(
            ErrorKind::Storage,
            format!(
                "the database runs at schema version {version}, but the newest it holds is {newest_held}"
            ),
        );
    }
    Ok(version)
}

/// Checks the versions the database holds against the app's list (`spec/storage.md` section
/// 4.4, steps 2 and 3).
pub(super) fn check_held_versions(conn: &Connection, chain: &Chain) -> Result<()> {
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
        // Versions start at 1: a smaller one names no version of the app's list.
        let version = u32::try_from(version)
            .ok()
            .filter(|v| *v >= 1)
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::Storage,
                    format!(
                        "the database holds schema version {version}, not one from 1 to 2^32 - 1"
                    ),
                )
            })?;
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

/// The device's current id, as its `dev` row, its 16 bytes and its write number.
fn current_device(conn: &Connection) -> Result<(i64, DeviceId, u64)> {
    let dev = meta_i64(conn, "device")?;
    let (device, held): (Vec<u8>, i64) = conn.query_row(
        "SELECT id, held FROM cairn_devices WHERE dev = ?1",
        [dev],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let device: DeviceId = device
        .try_into()
        .map_err(|_| Error::new(ErrorKind::Storage, "a device id that is not 16 bytes"))?;
    Ok((dev, device, to_u64(held)?))
}
