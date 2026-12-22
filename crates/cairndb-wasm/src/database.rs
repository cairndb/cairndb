//! One database, as JavaScript sees it: [`WasmDatabase`] (the class `Db`), its opening, its
//! options and its closing.
//!
//! - [`crate::ops`]: reads and writes.
//! - [`crate::events`]: live queries and the events taken from them.
//! - [`crate::callbacks`]: the JavaScript functions the core calls.
//! - [`crate::stream`]: export and import in chunks.
//! - [`crate::errors`]: errors as JavaScript gets them.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::Receiver;

use cairndb::{
    Checkpoint, CustomInput, Database, Durability, Error, ErrorKind, LiveEvent, LiveQuery,
    Location, MigrationProgress, Migrations, OpenOptions, QueryOptions, Rules, Schema, SlowQuery,
    TestPlatform, Value,
};
use js_sys::{Function, Object};
use serde_json::Value as JsonValue;
use wasm_bindgen::prelude::*;

use crate::attachments::Handles;
use crate::callbacks::{
    CallLog, KEY_GENERATORS, MIGRATIONS, NOTIFY, RULES, call_key_generator, call_migration,
    call_rule, logger, notify, progress_event,
};
use crate::convert::string;
use crate::convert::whole;
use crate::convert::{device_hex, get};
use crate::errors::{JsResult, invalid, js};
use crate::events::SLOW;
use crate::platform::{TestHost, WebPlatform};

thread_local! {
    /// The next database number in this wasm instance.
    pub(crate) static NEXT_ID: RefCell<u32> = const { RefCell::new(1) };
}

/// A new number from [`NEXT_ID`], for a database or a call that logs.
pub(crate) fn next_id() -> u32 {
    NEXT_ID.with(|n| {
        let id = *n.borrow();
        *n.borrow_mut() = id + 1;
        id
    })
}

/// The platform a database was opened with.
pub(crate) enum DatabasePlatform {
    /// Apps: JavaScript's clock and random source, the record in a file or in memory.
    Web(Arc<WebPlatform>),
    /// Test runs (`cairndb/testing`): a clock the test sets and seeded device ids.
    Test(Arc<TestPlatform>),
}

/// Forgets what the thread-locals hold for database `id`.
pub(crate) fn forget(id: u32) {
    RULES.with(|rules| rules.borrow_mut().retain(|(db, _), _| *db != id));
    MIGRATIONS.with(|m| m.borrow_mut().retain(|(db, _), _| *db != id));
    KEY_GENERATORS.with(|k| k.borrow_mut().remove(&id));
    NOTIFY.with(|n| n.borrow_mut().remove(&id));
    SLOW.with(|s| s.borrow_mut().retain(|(db, _)| *db != id));
}

/// The options of opening: the custom migration functions and merge rules (`migrations` and
/// `rules`, objects of functions by name), `keyGenerator` (a function), `functionsBuild`,
/// `development`, `batchWrites`,
/// `statementCache`, the SQLite settings (`durability`, `checkpoint`, `cacheSize`,
/// `pageSize`), and progress through `notify`.
pub(crate) fn open_options(id: u32, config: &JsValue) -> Result<OpenOptions, Error> {
    let mut migrations = Migrations::new();
    let given = get(config, "migrations");
    if given.is_object() {
        for name in Object::keys(given.unchecked_ref::<Object>()).iter() {
            let name = name.as_string().unwrap_or_default();
            let function: Function = get(&given, &name)
                .dyn_into()
                .map_err(|_| invalid(format!("the migration `{name}` is not a function")))?;
            MIGRATIONS.with(|m| m.borrow_mut().insert((id, name.clone()), function));
            let key = name.clone();
            migrations = migrations.with(&name, move |input: &BTreeMap<String, Value>| {
                call_migration(id, &key, input)
            });
        }
    }
    let mut rules = Rules::new();
    let given = get(config, "rules");
    if given.is_object() {
        for name in Object::keys(given.unchecked_ref::<Object>()).iter() {
            let name = name.as_string().unwrap_or_default();
            let function: Function = get(&given, &name)
                .dyn_into()
                .map_err(|_| invalid(format!("the rule `{name}` is not a function")))?;
            RULES.with(|r| r.borrow_mut().insert((id, name.clone()), function));
            let key = name.clone();
            rules = rules.with(&name, move |input: &CustomInput<'_>| {
                call_rule(id, &key, input)
            });
        }
    }
    let mut options = OpenOptions::default()
        .with_migrations(migrations)
        .with_rules(rules)
        .with_functions_build(
            get(config, "functionsBuild")
                .as_string()
                .unwrap_or_default(),
        )
        .with_development(get(config, "development").as_bool().unwrap_or(false))
        .with_progress_handler(Box::new(move |progress: &MigrationProgress| {
            notify(id, &progress_event(progress));
        }));
    let given = get(config, "keyGenerator");
    if !given.is_undefined() && !given.is_null() {
        let function: Function = given
            .dyn_into()
            .map_err(|_| invalid("`keyGenerator` is not a function"))?;
        KEY_GENERATORS.with(|k| k.borrow_mut().insert(id, function));
        options = options.with_key_generator(move |collection| call_key_generator(id, collection));
    }
    // Left out, the core's own defaults stay.
    if let Some(writes) = whole_number(config, "batchWrites", 1)? {
        options = options.with_batch_writes(writes);
    }
    if let Some(statements) = whole_number(config, "statementCache", 0)? {
        options = options.with_statement_cache(statements);
    }
    let options = with_file_settings(options, config)?;
    with_encryption(options, config)
}

/// Adds the SQLite settings `config` gives to `options`: `durability` (`"full"` or
/// `"normal"`), `checkpoint` (`{ pages, sizeLimit }`), `cacheSize` (KiB) and `pageSize`. The
/// core checks their ranges.
fn with_file_settings(mut options: OpenOptions, config: &JsValue) -> Result<OpenOptions, Error> {
    let durability = get(config, "durability");
    if !durability.is_undefined() && !durability.is_null() {
        options = options.with_durability(match durability.as_string().as_deref() {
            Some("full") => Durability::Full,
            Some("normal") => Durability::Normal,
            _ => return Err(invalid("`durability` must be \"full\" or \"normal\"")),
        });
    }
    let checkpoint = get(config, "checkpoint");
    if !checkpoint.is_undefined() && !checkpoint.is_null() {
        if !checkpoint.is_object() {
            return Err(invalid("`checkpoint` must be an object"));
        }
        let pages = whole_u32(&checkpoint, "checkpoint.pages", "pages")?
            .unwrap_or(Checkpoint::DEFAULT.pages);
        let limit = get(&checkpoint, "sizeLimit");
        let size_limit = if limit.is_undefined() || limit.is_null() {
            None
        } else {
            Some(whole(&limit, "`checkpoint.sizeLimit`")?)
        };
        options = options.with_checkpoint(Checkpoint::new(pages, size_limit));
    }
    if let Some(kib) = whole_u32(config, "cacheSize", "cacheSize")? {
        options = options.with_cache_size(kib);
    }
    if let Some(bytes) = whole_u32(config, "pageSize", "pageSize")? {
        options = options.with_page_size(bytes);
    }
    Ok(options)
}

/// Reads the whole number `object` gives as `key`, if any, as a `u32`; else `invalidValue`
/// naming `name`.
fn whole_u32(object: &JsValue, name: &str, key: &str) -> Result<Option<u32>, Error> {
    let value = get(object, key);
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    let n = whole(&value, &format!("`{name}`"))?;
    u32::try_from(n)
        .map(Some)
        .map_err(|_| invalid(format!("`{name}` must be at most {}", u32::MAX)))
}

/// Reads the whole number `config` gives as `name`, if any: at least `least`, else
/// `invalidValue`. The package checks it first; this keeps the binding safe on its own.
fn whole_number(config: &JsValue, name: &str, least: u64) -> Result<Option<usize>, Error> {
    let value = get(config, name);
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    let n = whole(&value, &format!("`{name}`"))?;
    if n < least {
        return Err(invalid(format!("`{name}` must be at least {least}")));
    }
    Ok(Some(usize::try_from(n).unwrap_or(usize::MAX)))
}

/// Adds encryption at rest to `options` when `config` has `encryption`.
#[cfg(feature = "encryption")]
fn with_encryption(options: OpenOptions, config: &JsValue) -> Result<OpenOptions, Error> {
    crate::encryption::with_encryption(options, config)
}

/// Refuses `encryption` in a build without it.
#[cfg(not(feature = "encryption"))]
fn with_encryption(options: OpenOptions, config: &JsValue) -> Result<OpenOptions, Error> {
    let given = get(config, "encryption");
    if given.is_undefined() || given.is_null() {
        Ok(options)
    } else {
        Err(invalid(
            "this wasm build has no encryption at rest: import `encryption` from \
             `cairndb/encryption`, which loads the build that has it",
        ))
    }
}

/// Reads a list of schema versions, oldest first, from JSON.
pub(crate) fn schemas_from_json(text: &str) -> Result<Vec<Schema>, Error> {
    let json: JsonValue = serde_json::from_str(text)
        .map_err(|e| Error::new(ErrorKind::InvalidSchema, format!("not JSON: {e}")))?;
    json.as_array()
        .ok_or_else(|| Error::new(ErrorKind::InvalidSchema, "a list of schema versions"))?
        .iter()
        .map(Schema::from_json)
        .collect()
}

/// One live query: its subscription in the core, and the channel its events come through.
pub(crate) struct Subscription {
    pub(crate) live: LiveQuery,
    pub(crate) events: Receiver<LiveEvent>,
}

/// One open database, for the JavaScript package.
#[wasm_bindgen(js_name = Db)]
pub struct WasmDatabase {
    pub(crate) inner: Option<Database>,
    pub(crate) id: u32,
    pub(crate) platform: DatabasePlatform,
    /// Whether it gives and takes raw change log entries (`raw_entries.rs`): only a test
    /// database this open made, so no database an app made is read through them, even opened
    /// as a test database.
    pub(crate) raw_log: bool,
    pub(crate) subscriptions: BTreeMap<u32, Subscription>,
    /// The attachments being prepared, prepared and read.
    pub(crate) attachments: Handles,
    pub(crate) next_subscription: u32,
}

/// The error of a call on a database after it was closed or deleted (`databaseClosed`,
/// `spec/data-model.md` section 10).
pub(crate) fn closed() -> Error {
    Error::new(ErrorKind::DatabaseClosed, "the database is closed")
}

impl WasmDatabase {
    pub(crate) fn db(&self) -> Result<&Database, Error> {
        self.inner.as_ref().ok_or_else(closed)
    }

    pub(crate) fn db_mut(&mut self) -> Result<&mut Database, Error> {
        self.inner.as_mut().ok_or_else(closed)
    }
}

#[wasm_bindgen(js_class = Db)]
impl WasmDatabase {
    /// Opens or creates a database.
    ///
    /// `config` is `{ name, schemas, path?, recordPath?, test?, migrations?, rules?,
    /// keyGenerator?, functionsBuild?, development?, log?, notify? }`:
    ///
    /// - `name`: the database name;
    /// - `schemas`: the app's schema versions, oldest first, as JSON text;
    /// - `path`: the database file in the installed file system; without it, in memory;
    /// - `recordPath`: the write-number record's file; without it, the record is in memory;
    /// - `test`: `{ time, seed, deviceByte }` for test runs: a settable clock and a device id
    ///   starting with `deviceByte`, from a random source that is not secure;
    /// - `migrations`: the custom migration functions by name, synchronous (`spec/migrations.md`
    ///   section 3.4). Their examples run while opening;
    /// - `rules`: the custom merge rules by name, synchronous (`spec/merge-rules.md` section
    ///   5.6), in place before the database computes anything while it opens;
    /// - `keyGenerator`: a synchronous function given a collection's name, returning the key of
    ///   a record inserted there without one (`spec/data-model.md` section 5);
    /// - `functionsBuild`: the app's functions build (section 4.4);
    /// - `development`: development mode, in which a failed migration fails the move;
    /// - `encryption`: encryption at rest, in the encryption build (the `encryption` module);
    /// - `log`: `{ level, recordData }` to send log entries to `notify`;
    /// - `notify`: a function told, as they happen, `{ type: "log", level, database, event,
    ///   message }` and `{ type: "migrationProgress", version, translated, total }`.
    ///
    /// # Errors
    ///
    /// `{ code, message }` with the core's errors of opening (`invalidSchema`,
    /// `schemaChangeNotAllowed`, `schemaTooOld`, `formatTooNew`, `invalidValue`,
    /// `databaseLocked`, `migrationFailed`, `storage`).
    #[wasm_bindgen(constructor)]
    pub fn open(config: &JsValue) -> JsResult<WasmDatabase> {
        let id = next_id();
        Self::open_inner(id, config).map_err(|e| {
            forget(id);
            js(&e)
        })
    }

    pub(crate) fn open_inner(id: u32, config: &JsValue) -> Result<WasmDatabase, Error> {
        let name = string(config, "name")?;
        let schemas = schemas_from_json(&string(config, "schemas")?)?;
        let path = get(config, "path").as_string();
        let record_path = get(config, "recordPath").as_string();
        let test = get(config, "test");
        if let Ok(function) = get(config, "notify").dyn_into::<Function>() {
            NOTIFY.with(|n| n.borrow_mut().insert(id, function));
        }
        let logger = logger(id, &get(config, "log"))?;
        let (platform, boxed): (DatabasePlatform, Box<dyn cairndb::Platform>) = if test.is_object()
        {
            let time = whole(&get(&test, "time"), "test.time")?;
            let seed = whole(&get(&test, "seed"), "test.seed")?;
            let byte = u8::try_from(whole(&get(&test, "deviceByte"), "test.deviceByte")?)
                .map_err(|_| invalid("test.deviceByte must be 0 to 255"))?;
            let mut platform = TestPlatform::new(i64::try_from(time).unwrap_or(i64::MAX), seed)
                .with_device_byte(byte);
            if let Some(logger) = logger {
                platform = platform.with_logger(logger);
            }
            let platform = Arc::new(platform);
            (
                DatabasePlatform::Test(Arc::clone(&platform)),
                Box::new(TestHost(platform)),
            )
        } else {
            let platform = Arc::new(match &record_path {
                Some(p) => WebPlatform::in_file(Path::new(p), &name, logger)?,
                None => WebPlatform::in_memory(logger),
            });
            (
                DatabasePlatform::Web(Arc::clone(&platform)),
                Box::new(platform),
            )
        };
        let location = match &path {
            Some(p) => Location::File(Path::new(p)),
            None => Location::Memory,
        };
        let options = open_options(id, config)?;
        let mut db = Database::open_with(location, &name, &schemas, boxed, options)?;
        let raw_log = matches!(platform, DatabasePlatform::Test(_)) && db.created_on_open();
        db.set_query_options(slow_query_options(id, false, false));
        Ok(WasmDatabase {
            inner: Some(db),
            id,
            raw_log,
            platform,
            subscriptions: BTreeMap::new(),
            attachments: Handles::default(),
            next_subscription: 1,
        })
    }

    /// Moves the database to the newest of `schemas` (JSON text), the app's full list.
    ///
    /// # Errors
    ///
    /// As opening: `invalidSchema`, `schemaChangeNotAllowed`, `schemaTooOld`, `storage`.
    pub fn migrate(&mut self, schemas: &str) -> JsResult<()> {
        let schemas = schemas_from_json(schemas).map_err(|e| js(&e))?;
        self.db_mut()
            .and_then(|db| db.migrate(&schemas))
            .map_err(|e| js(&e))
    }

    /// The schema version the database runs.
    ///
    /// # Errors
    ///
    /// `databaseClosed` if the database is closed.
    #[wasm_bindgen(js_name = schemaVersion)]
    pub fn schema_version(&self) -> JsResult<u32> {
        self.db().map(Database::schema_version).map_err(|e| js(&e))
    }

    /// This device's id, as 32 hex digits.
    ///
    /// # Errors
    ///
    /// `databaseClosed` if the database is closed.
    #[wasm_bindgen(js_name = deviceId)]
    pub fn device_id(&self) -> JsResult<String> {
        self.db()
            .map(|db| device_hex(&db.device_id()))
            .map_err(|e| js(&e))
    }

    /// Sets the query options: `requireIndex`, and development mode, which reports
    /// `slowQuery` warnings as events.
    ///
    /// # Errors
    ///
    /// `databaseClosed` if the database is closed.
    #[wasm_bindgen(js_name = setQueryOptions)]
    pub fn set_query_options(&mut self, require_index: bool, development: bool) -> JsResult<()> {
        let id = self.id;
        self.db_mut()
            .map(|db| db.set_query_options(slow_query_options(id, require_index, development)))
            .map_err(|e| js(&e))
    }

    /// Sets the clock of a test database (`test` given at open). Does nothing otherwise.
    #[wasm_bindgen(js_name = setTestTime)]
    pub fn set_test_time(&self, time: f64) {
        if let DatabasePlatform::Test(platform) = &self.platform {
            #[allow(
                clippy::cast_possible_truncation,
                reason = "test times are whole milliseconds"
            )]
            platform.set_time(time as i64);
        }
    }

    /// Checks that the record tables equal what the change log gives (for tests).
    ///
    /// # Errors
    ///
    /// `storage` naming the first difference.
    #[wasm_bindgen(js_name = checkDerivedTables)]
    pub fn check_derived_tables(&self) -> JsResult<()> {
        self.db()
            .and_then(Database::check_derived_tables)
            .map_err(|e| js(&e))
    }

    /// Translates again every record with a failed migration translation (`spec/migrations.md`
    /// section 4.4). Failures that remain are not reported again.
    ///
    /// # Errors
    ///
    /// `storage`.
    #[wasm_bindgen(js_name = retryMigrations)]
    pub fn retry_migrations(&mut self) -> JsResult<()> {
        self.db_mut()
            .and_then(Database::retry_migrations)
            .map_err(|e| js(&e))
    }

    /// Closes the database and deletes it: its file, SQLite's files beside it and its
    /// write-number record (`spec/data-model.md` section 2). A database in memory is closed.
    /// Later calls fail with `databaseClosed`.
    ///
    /// # Errors
    ///
    /// `storage` if a file cannot be removed.
    #[wasm_bindgen(js_name = deleteDatabase)]
    pub fn delete_database(&mut self) -> JsResult<()> {
        self.subscriptions.clear();
        self.attachments = Handles::default();
        // Forgotten after deleting, so the core's `deleted` log entry still reaches `notify`.
        let result = match self.inner.take() {
            Some(db) => db.delete_database().map_err(|e| js(&e)),
            None => Err(js(&closed())),
        };
        forget(self.id);
        result
    }

    /// Closes the database. Later calls fail with `databaseClosed`.
    ///
    /// # Errors
    ///
    /// `storage` if SQLite cannot close it cleanly.
    pub fn close(&mut self) -> JsResult<()> {
        forget(self.id);
        self.subscriptions.clear();
        self.attachments = Handles::default();
        match self.inner.take() {
            Some(db) => db.close().map_err(|e| js(&e)),
            None => Ok(()),
        }
    }
}

/// Query options whose `slowQuery` warnings wait for [`WasmDatabase::take_events`].
pub(crate) fn slow_query_options(id: u32, require_index: bool, development: bool) -> QueryOptions {
    QueryOptions::default()
        .with_require_index(require_index)
        .with_development(development)
        .with_slow_query_handler(Box::new(move |warning: &SlowQuery| {
            SLOW.with(|s| s.borrow_mut().push((id, warning.clone())));
        }))
}

/// Checks a database name (`spec/data-model.md` section 2), as opening does, so that the
/// package can check one before it makes storage named after it. It takes any value, so that a
/// name that is not a string fails the same way.
///
/// # Errors
///
/// `invalidValue` if `name` is not a database name.
#[wasm_bindgen(js_name = checkDatabaseName)]
pub fn check_database_name(name: &JsValue) -> JsResult<()> {
    let name = name
        .as_string()
        .ok_or_else(|| js(&invalid("a database name is a string")))?;
    Database::check_name(&name).map_err(|e| js(&e))
}

/// Checks a database path as Windows reads it, as the core does when it is built for Windows:
/// a `:` after the drive names a data stream inside another file. The Node connector calls it
/// on Windows, where this WebAssembly build cannot tell which system it runs on.
///
/// # Errors
///
/// `invalidValue` if the path has a `:` after its drive.
#[wasm_bindgen(js_name = checkWindowsPath)]
pub fn check_windows_path(path: &str) -> JsResult<()> {
    Database::check_windows_path(path).map_err(|e| js(&e))
}

/// Deletes the database file at `path` without opening it, with its write-number record in the
/// file `recordPath` (or none). A path with nothing at it is nothing to delete; files SQLite
/// left beside it are removed. Log entries go to `log` (`{ level, recordData, notify }`), if
/// given.
///
/// # Errors
///
/// `databaseLocked` if the database is open, `invalidValue` if the file is not a CairnDB
/// database, `storage` if something at the path cannot be opened (it is left as it is) or a
/// file cannot be removed.
#[wasm_bindgen(js_name = deleteDatabaseFile)]
#[allow(
    clippy::needless_pass_by_value,
    reason = "wasm-bindgen passes optional strings from JavaScript by value"
)]
pub fn delete_database_file(
    path: &str,
    record_path: Option<String>,
    log: &JsValue,
) -> JsResult<()> {
    let (_log, logger) = CallLog::start(log).map_err(|e| js(&e))?;
    let platform = match &record_path {
        // Only deleted: it writes no device key, so it logs nothing under a database name.
        Some(record) => WebPlatform::in_file(Path::new(record), "", logger).map_err(|e| js(&e))?,
        None => WebPlatform::in_memory(logger),
    };
    Database::delete_database_file(Path::new(path), &platform).map_err(|e| js(&e))
}
