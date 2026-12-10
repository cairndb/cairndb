//! One database, as JavaScript sees it: [`Db`].

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{BufReader, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::Receiver;

use cairndb::{
    CustomInput, Database, Entry, Error, ErrorKind, LiveChange, LiveEvent, LiveQuery, LiveResult,
    Location, LogEntry, LogLevel, Logger, MigrationFailure, MigrationProgress, Migrations,
    OpenOptions, Query, QueryOptions, Read, Schema, SlowQuery, TestPlatform, Value, WriteId,
};
use js_sys::{Array, Function, Object, Uint8Array};
use serde_json::Value as Json;
use wasm_bindgen::prelude::*;

use crate::convert::{
    MAX_SAFE_INTEGER, device_from_hex, device_hex, error_to_js, exact_value_from_js, get,
    json_to_js, object_from_js, record_to_js, records_to_js, set, value_from_js, value_to_js,
    versions_to_js,
};
use crate::platform::{TestHost, WebPlatform};

thread_local! {
    /// Custom rules by database and name. The core's rule functions must be `Send`, which a
    /// JavaScript function is not, so the core gets a closure that looks the function up here.
    static RULES: RefCell<BTreeMap<(u32, String), Function>> = const { RefCell::new(BTreeMap::new()) };
    /// Custom migration functions by database and name, looked up as custom rules are.
    static MIGRATIONS: RefCell<BTreeMap<(u32, String), Function>> = const { RefCell::new(BTreeMap::new()) };
    /// The function each database tells its log entries and migration progress at once, by
    /// database: they happen while the database opens, before any request returns.
    static NOTIFY: RefCell<BTreeMap<u32, Function>> = const { RefCell::new(BTreeMap::new()) };
    /// `slowQuery` warnings not yet taken, by database.
    static SLOW: RefCell<Vec<(u32, SlowQuery)>> = const { RefCell::new(Vec::new()) };
    /// The next database number in this wasm instance.
    static NEXT_ID: RefCell<u32> = const { RefCell::new(1) };
}

type JsResult<T> = Result<T, JsValue>;

fn js(error: &Error) -> JsValue {
    error_to_js(error)
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidValue, message)
}

fn invalid_query(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidQuery, message)
}

fn string(value: &JsValue, name: &str) -> Result<String, Error> {
    get(value, name)
        .as_string()
        .ok_or_else(|| invalid(format!("`{name}` must be a string")))
}

/// The platform a database was opened with.
enum Platforms {
    /// Apps: JavaScript's clock and random source, the record in a file or in memory.
    Web(Arc<WebPlatform>),
    /// Test runs (`cairndb/testing`): a clock the test sets and seeded device ids.
    Test(Arc<TestPlatform>),
}

/// Forgets what the thread-locals hold for database `id`.
fn forget(id: u32) {
    RULES.with(|rules| rules.borrow_mut().retain(|(db, _), _| *db != id));
    MIGRATIONS.with(|m| m.borrow_mut().retain(|(db, _), _| *db != id));
    NOTIFY.with(|n| n.borrow_mut().remove(&id));
    SLOW.with(|s| s.borrow_mut().retain(|(db, _)| *db != id));
}

/// Tells database `id`'s `notify` function `event`. A function that throws is ignored: a log or
/// progress listener cannot stop the database.
fn notify(id: u32, event: &JsValue) {
    let function = NOTIFY.with(|n| n.borrow().get(&id).cloned());
    if let Some(function) = function {
        let _ = function.call1(&JsValue::UNDEFINED, event);
    }
}

fn log_level(name: &str) -> Result<LogLevel, Error> {
    match name {
        "error" => Ok(LogLevel::Error),
        "warn" => Ok(LogLevel::Warn),
        "info" => Ok(LogLevel::Info),
        "debug" => Ok(LogLevel::Debug),
        other => Err(invalid(format!(
            "`{other}` is not a log level: error, warn, info or debug"
        ))),
    }
}

/// The logger of database `id`, from `log: { level, recordData }`, or none.
fn logger(id: u32, log: &JsValue) -> Result<Option<Logger>, Error> {
    if !log.is_object() {
        return Ok(None);
    }
    let level = match get(log, "level").as_string() {
        Some(name) => log_level(&name)?,
        None => LogLevel::Info,
    };
    let record_data = get(log, "recordData").as_bool().unwrap_or(false);
    let logger = Logger::new(level, move |entry: &LogEntry<'_>| {
        notify(id, &log_event(entry));
    });
    Ok(Some(logger.with_record_data(record_data)))
}

/// A log entry as JavaScript receives it.
fn log_event(entry: &LogEntry<'_>) -> JsValue {
    let object = Object::new();
    set(&object, "type", &JsValue::from_str("log"));
    set(&object, "level", &JsValue::from_str(entry.level.name()));
    set(&object, "database", &JsValue::from_str(entry.database));
    set(&object, "event", &JsValue::from_str(entry.event));
    set(&object, "message", &JsValue::from_str(entry.message));
    object.into()
}

/// A move's progress as JavaScript receives it.
fn progress_event(progress: &MigrationProgress) -> JsValue {
    let object = Object::new();
    set(&object, "type", &JsValue::from_str("migrationProgress"));
    set(
        &object,
        "version",
        &JsValue::from_f64(f64::from(progress.version)),
    );
    set(
        &object,
        "translated",
        &JsValue::from_f64(float(progress.translated)),
    );
    set(&object, "total", &JsValue::from_f64(float(progress.total)));
    object.into()
}

/// A failed translation as JavaScript receives it (`migrationFailed`).
fn failure_event(failure: &MigrationFailure) -> JsValue {
    let object = Object::new();
    set(&object, "type", &JsValue::from_str("migrationFailed"));
    set(
        &object,
        "version",
        &JsValue::from_f64(f64::from(failure.version)),
    );
    set(
        &object,
        "collection",
        &JsValue::from_str(&failure.collection),
    );
    set(&object, "key", &JsValue::from_str(&failure.key));
    set(&object, "step", &JsValue::from_f64(f64::from(failure.step)));
    let write = Object::new();
    set(
        &write,
        "device",
        &JsValue::from_str(&device_hex(&failure.write.device)),
    );
    set(
        &write,
        "number",
        &JsValue::from_f64(float(failure.write.number)),
    );
    set(&object, "write", &write);
    set(&object, "message", &JsValue::from_str(&failure.message));
    object.into()
}

/// Calls the custom migration function `name` of database `id` (`spec/migrations.md` section
/// 3.4): its input as an object keyed by field path, with exact types, and its result read
/// back exactly.
fn call_migration(id: u32, name: &str, input: &BTreeMap<String, Value>) -> Result<Value, String> {
    let function = MIGRATIONS.with(|m| m.borrow().get(&(id, name.to_owned())).cloned());
    let function = function.ok_or_else(|| format!("the function `{name}` is not registered"))?;
    let object = Object::new();
    // A field with no value is absent from the input (`spec/migrations.md` section 3.1).
    for (path, value) in input.iter().filter(|(_, v)| !matches!(v, Value::Null)) {
        set(&object, path, &value_to_js(value));
    }
    let output = function
        .call1(&JsValue::UNDEFINED, &object)
        .map_err(|e| thrown(&e))?;
    exact_value_from_js(&output).map_err(|e| e.message().to_owned())
}

/// The message of something JavaScript threw.
fn thrown(error: &JsValue) -> String {
    error.dyn_ref::<js_sys::Error>().map_or_else(
        || {
            error
                .as_string()
                .unwrap_or_else(|| "the function threw".to_owned())
        },
        |e| String::from(e.message()),
    )
}

/// The options of opening: the custom migration functions (`migrations`, an object of
/// functions by name), `functionsBuild`, `development`, and progress through `notify`.
fn open_options(id: u32, config: &JsValue) -> Result<OpenOptions, Error> {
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
    Ok(OpenOptions {
        migrations,
        functions_build: get(config, "functionsBuild")
            .as_string()
            .unwrap_or_default(),
        development: get(config, "development").as_bool().unwrap_or(false),
        on_progress: Some(Box::new(move |progress: &MigrationProgress| {
            notify(id, &progress_event(progress));
        })),
        ..OpenOptions::default()
    })
}

/// Reads a list of schema versions, oldest first, from JSON.
fn schemas_from_json(text: &str) -> Result<Vec<Schema>, Error> {
    let json: Json = serde_json::from_str(text)
        .map_err(|e| Error::new(ErrorKind::InvalidSchema, format!("not JSON: {e}")))?;
    json.as_array()
        .ok_or_else(|| Error::new(ErrorKind::InvalidSchema, "a list of schema versions"))?
        .iter()
        .map(Schema::from_json)
        .collect()
}

/// Reads a query from JSON, continuing after the opaque `cursor` if one is given.
fn query_from_json(text: &str, cursor: Option<&str>) -> Result<Query, Error> {
    let mut json: Json =
        serde_json::from_str(text).map_err(|e| invalid_query(format!("not JSON: {e}")))?;
    if let Some(cursor) = cursor {
        let after: Json = serde_json::from_str(cursor)
            .map_err(|_| invalid_query("after: not a cursor this package gave"))?;
        match json.as_object_mut() {
            Some(object) => {
                object.insert("after".to_owned(), after);
            }
            None => return Err(invalid_query("a query is an object")),
        }
    }
    Query::from_json(&json)
}

fn read_from(name: &str) -> Result<Read, Error> {
    match name {
        "find" => Ok(Read::Find),
        "findOne" => Ok(Read::FindOne),
        "count" => Ok(Read::Count),
        other => Err(invalid(format!("`{other}` is not a read"))),
    }
}

/// One live query: its subscription in the core, and the channel its events come through.
struct Subscription {
    live: LiveQuery,
    events: Receiver<LiveEvent>,
}

/// One open database, for the JavaScript package.
#[wasm_bindgen]
pub struct Db {
    inner: Option<Database>,
    id: u32,
    platform: Platforms,
    subscriptions: BTreeMap<u32, Subscription>,
    next_subscription: u32,
}

#[allow(
    clippy::cast_precision_loss,
    reason = "counts and write numbers stay far below 2^53"
)]
fn float(n: u64) -> f64 {
    n as f64
}

fn usize_float(n: usize) -> f64 {
    float(u64::try_from(n).unwrap_or(u64::MAX))
}

/// A whole, non-negative JavaScript number as `u64`.
fn whole(value: &JsValue, what: &str) -> Result<u64, Error> {
    let n = value
        .as_f64()
        .ok_or_else(|| invalid(format!("{what} must be a number")))?;
    if n.fract() != 0.0 || !(0.0..=MAX_SAFE_INTEGER).contains(&n) {
        return Err(invalid(format!("{what} must be a whole number from 0")));
    }
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "checked to be whole and within 0..2^53"
    )]
    Ok(n as u64)
}

/// The input a custom rule's function receives.
fn rule_input(input: &CustomInput<'_>) -> JsValue {
    let object = Object::new();
    set(&object, "collection", &JsValue::from_str(input.collection));
    set(&object, "field", &JsValue::from_str(input.field));
    set(&object, "base", &value_to_js(input.base));
    set(&object, "versions", &versions_to_js(input.versions));
    object.into()
}

/// Calls the custom rule `name` of database `id`.
fn call_rule(id: u32, name: &str, input: &CustomInput<'_>) -> Result<Value, String> {
    let function = RULES.with(|rules| rules.borrow().get(&(id, name.to_owned())).cloned());
    let function = function.ok_or_else(|| format!("the rule `{name}` is not registered"))?;
    let output = function
        .call1(&JsValue::UNDEFINED, &rule_input(input))
        .map_err(|e| {
            e.dyn_ref::<js_sys::Error>()
                .map_or_else(|| format!("{e:?}"), |e| String::from(e.message()))
        })?;
    value_from_js(&output).map_err(|e| e.message().to_owned())
}

/// A live update as JavaScript receives it.
fn live_event_to_js(subscription: u32, event: &LiveEvent) -> JsValue {
    let object = Object::new();
    set(
        &object,
        "subscription",
        &JsValue::from_f64(f64::from(subscription)),
    );
    match event {
        LiveEvent::Update(update) => {
            set(&object, "type", &JsValue::from_str("live"));
            match &update.result {
                LiveResult::Records(records) => {
                    set(&object, "records", &records_to_js(records));
                }
                LiveResult::Count(n) => set(&object, "count", &JsValue::from_f64(float(*n))),
            }
            let changes: Array = update.changes.iter().map(change_to_js).collect();
            set(&object, "changes", &changes);
        }
        LiveEvent::Ended(error) => {
            set(&object, "type", &JsValue::from_str("ended"));
            set(&object, "error", &error_to_js(error));
        }
    }
    object.into()
}

fn change_to_js(change: &LiveChange) -> JsValue {
    let object = Object::new();
    let index = |n: usize| JsValue::from_f64(usize_float(n));
    match change {
        LiveChange::Added { index: i, record } => {
            set(&object, "type", &JsValue::from_str("added"));
            set(&object, "index", &index(*i));
            set(&object, "record", &record_to_js(record));
        }
        LiveChange::Removed { index: i, key } => {
            set(&object, "type", &JsValue::from_str("removed"));
            set(&object, "index", &index(*i));
            set(&object, "key", &JsValue::from_str(key));
        }
        LiveChange::Moved { key, from, to } => {
            set(&object, "type", &JsValue::from_str("moved"));
            set(&object, "key", &JsValue::from_str(key));
            set(&object, "from", &index(*from));
            set(&object, "to", &index(*to));
        }
        LiveChange::Changed { index: i, record } => {
            set(&object, "type", &JsValue::from_str("changed"));
            set(&object, "index", &index(*i));
            set(&object, "record", &record_to_js(record));
        }
    }
    object.into()
}

impl Db {
    fn db(&self) -> Result<&Database, Error> {
        self.inner
            .as_ref()
            .ok_or_else(|| Error::new(ErrorKind::Storage, "the database is closed"))
    }

    fn db_mut(&mut self) -> Result<&mut Database, Error> {
        self.inner
            .as_mut()
            .ok_or_else(|| Error::new(ErrorKind::Storage, "the database is closed"))
    }

    /// Runs `ops` in one transaction; the result of each is as [`run_op`] gives it.
    fn run_write(&mut self, ops: &JsValue, request: Option<&str>) -> Result<Vec<Json>, Error> {
        if !Array::is_array(ops) {
            return Err(invalid("a transaction is a list of writes"));
        }
        let ops: Vec<JsValue> = Array::from(ops).iter().collect();
        if let (Some(request), Platforms::Web(platform)) = (request, &self.platform)
            && let Some(done) = platform.forwarded(request)?
        {
            {
                let db = self.db()?;
                // Held under the device id it was stored with, even if the database has taken
                // a new one since.
                let held = db.version_vector()?.get(&done.device).copied().unwrap_or(0);
                if done.number <= held {
                    // Stored before the tab that held the database closed: send the result.
                    return serde_json::from_str(&done.result).map_err(|e| {
                        Error::new(ErrorKind::Storage, format!("a stored result: {e}"))
                    });
                }
            }
        }
        let platform = match &self.platform {
            Platforms::Web(p) => Some(Arc::clone(p)),
            Platforms::Test(_) => None,
        };
        let request = request.map(str::to_owned);
        let db = self.db_mut()?;
        let outcome = crate::convert::with_shared_budget(|| {
            db.write(|tx| {
                let mut results = Vec::with_capacity(ops.len());
                for (i, op) in ops.iter().enumerate() {
                    let result = run_op(tx, op).map_err(|e| {
                        Error::new(e.kind(), format!("write {}: {}", i + 1, e.message()))
                    })?;
                    results.push(result);
                }
                if let (Some(platform), Some(request)) = (&platform, &request) {
                    let json = serde_json::to_string(&results)
                        .map_err(|e| Error::new(ErrorKind::Storage, e.to_string()))?;
                    platform.set_pending(request.clone(), json);
                }
                Ok(results)
            })
        });
        if let Platforms::Web(platform) = &self.platform
            && let Some((request, result)) = platform.take_pending()
            && outcome.is_ok()
        {
            // Committed without a write number (only local-only collections, or no write):
            // remembered now. Failing to remember it does not undo the write, so the write
            // still succeeds; a resend after a hand-over would then store it again.
            let device = self.db()?.device_id();
            let _ = platform.remember_committed(&device, request, result);
        }
        outcome
    }
}

/// A key as a write's result.
fn key_json(key: String) -> Json {
    Json::String(key)
}

/// One item's result of a bulk write: `{ key }`, or `{ error: { code, message } }`.
fn item_json(result: Result<String, Error>) -> Json {
    match result {
        Ok(key) => serde_json::json!({ "key": key }),
        Err(error) => serde_json::json!({
            "error": { "code": error.name(), "message": error.message() }
        }),
    }
}

/// The records of a bulk insert or upsert: `records`, a list of plain objects.
fn records_of(op: &JsValue) -> Result<Vec<BTreeMap<String, Value>>, Error> {
    let records = get(op, "records");
    if !Array::is_array(&records) {
        return Err(invalid("`records` must be a list of records"));
    }
    Array::from(&records)
        .iter()
        .enumerate()
        .map(|(i, record)| {
            object_from_js(&record)
                .map_err(|e| invalid(format!("record {}: {}", i + 1, e.message())))
        })
        .collect()
}

/// The keys of a bulk delete: `keys`, a list of strings.
fn keys_of(op: &JsValue) -> Result<Vec<String>, Error> {
    let keys = get(op, "keys");
    if !Array::is_array(&keys) {
        return Err(invalid("`keys` must be a list of keys"));
    }
    Array::from(&keys)
        .iter()
        .map(|key| {
            key.as_string()
                .ok_or_else(|| invalid("a key must be a string"))
        })
        .collect()
}

/// Runs one write of a transaction. Its result is the key of an insert or upsert, a list of
/// item results for a bulk write, else `null`.
fn run_op(tx: &mut cairndb::Transaction<'_>, op: &JsValue) -> Result<Json, Error> {
    let kind = string(op, "op")?;
    let collection = string(op, "collection")?;
    let key = || string(op, "key");
    let field = || string(op, "field");
    let value = |name: &str| value_from_js(&get(op, name));
    let none = |()| Json::Null;
    match kind.as_str() {
        "insert" => tx
            .insert(&collection, &object_from_js(&get(op, "values"))?)
            .map(key_json),
        "upsert" => tx
            .upsert(&collection, &object_from_js(&get(op, "values"))?)
            .map(key_json),
        "update" => tx
            .update(&collection, &key()?, &object_from_js(&get(op, "values"))?)
            .map(none),
        "delete" => tx.delete(&collection, &key()?).map(none),
        "add" => tx
            .add(&collection, &key()?, &field()?, &value("amount")?)
            .map(none),
        "setAdd" => tx
            .set_add(&collection, &key()?, &field()?, &value("value")?)
            .map(none),
        "setRemove" => tx
            .set_remove(&collection, &key()?, &field()?, &value("value")?)
            .map(none),
        "resolve" => tx
            .resolve(&collection, &key()?, &field()?, &value("value")?)
            .map(none),
        "resolveDelete" => {
            let keep = get(op, "keep")
                .as_bool()
                .ok_or_else(|| invalid("`keep` must be true or false"))?;
            tx.resolve_delete(&collection, &key()?, keep).map(none)
        }
        "restore" => {
            let write = get(op, "write");
            let device = device_from_hex(&string(&write, "device")?)?;
            let number = whole(&get(&write, "number"), "a write's `number`")?;
            if number == 0 {
                return Err(invalid("a write's `number` must be a whole number from 1"));
            }
            let write = WriteId { device, number };
            tx.restore(&collection, &key()?, &field()?, write).map(none)
        }
        "bulkInsert" => {
            let results = tx.bulk_insert(&collection, &records_of(op)?)?;
            Ok(Json::Array(results.into_iter().map(item_json).collect()))
        }
        "bulkUpsert" => {
            let results = tx.bulk_upsert(&collection, &records_of(op)?)?;
            Ok(Json::Array(results.into_iter().map(item_json).collect()))
        }
        "bulkDelete" => {
            let keys = keys_of(op)?;
            let results = tx.bulk_delete(&collection, &keys)?;
            Ok(Json::Array(
                results
                    .into_iter()
                    .zip(keys)
                    .map(|(result, key)| item_json(result.map(|()| key)))
                    .collect(),
            ))
        }
        other => Err(invalid(format!("`{other}` is not a write"))),
    }
}

#[wasm_bindgen]
impl Db {
    /// Opens or creates a database.
    ///
    /// `config` is `{ name, schemas, path?, recordPath?, test?, migrations?, functionsBuild?,
    /// development?, log?, notify? }`:
    ///
    /// - `name`: the database name;
    /// - `schemas`: the app's schema versions, oldest first, as JSON text;
    /// - `path`: the database file in the installed file system; without it, in memory;
    /// - `recordPath`: the write-number record's file; without it, the record is in memory;
    /// - `test`: `{ time, seed, deviceByte }` for test runs: a settable clock and a device id
    ///   starting with `deviceByte`, from a random source that is not secure;
    /// - `migrations`: the custom migration functions by name, synchronous (`spec/migrations.md`
    ///   section 3.4). Their examples run while opening;
    /// - `functionsBuild`: the app's functions build (section 4.4);
    /// - `development`: development mode, in which a failed migration fails the move;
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
    pub fn open(config: &JsValue) -> JsResult<Db> {
        let id = NEXT_ID.with(|n| {
            let id = *n.borrow();
            *n.borrow_mut() = id + 1;
            id
        });
        Self::open_inner(id, config).map_err(|e| {
            forget(id);
            js(&e)
        })
    }

    fn open_inner(id: u32, config: &JsValue) -> Result<Db, Error> {
        let name = string(config, "name")?;
        let schemas = schemas_from_json(&string(config, "schemas")?)?;
        let path = get(config, "path").as_string();
        let record_path = get(config, "recordPath").as_string();
        let test = get(config, "test");
        if let Ok(function) = get(config, "notify").dyn_into::<Function>() {
            NOTIFY.with(|n| n.borrow_mut().insert(id, function));
        }
        let logger = logger(id, &get(config, "log"))?;
        let (platform, boxed): (Platforms, Box<dyn cairndb::Platform>) = if test.is_object() {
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
                Platforms::Test(Arc::clone(&platform)),
                Box::new(TestHost(platform)),
            )
        } else {
            let platform = Arc::new(match &record_path {
                Some(p) => WebPlatform::in_file(Path::new(p), logger)?,
                None => WebPlatform::in_memory(logger),
            });
            (Platforms::Web(Arc::clone(&platform)), Box::new(platform))
        };
        let location = match &path {
            Some(p) => Location::File(Path::new(p)),
            None => Location::Memory,
        };
        let options = open_options(id, config)?;
        let mut db = Database::open_with(location, &name, &schemas, boxed, options)?;
        db.set_query_options(slow_query_options(id, false, false));
        Ok(Db {
            inner: Some(db),
            id,
            platform,
            subscriptions: BTreeMap::new(),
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
    /// `storage` if the database is closed.
    #[wasm_bindgen(js_name = schemaVersion)]
    pub fn schema_version(&self) -> JsResult<u32> {
        self.db().map(Database::schema_version).map_err(|e| js(&e))
    }

    /// This device's id, as 32 hex digits.
    ///
    /// # Errors
    ///
    /// `storage` if the database is closed.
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
    /// `storage` if the database is closed.
    #[wasm_bindgen(js_name = setQueryOptions)]
    pub fn set_query_options(&mut self, require_index: bool, development: bool) -> JsResult<()> {
        let id = self.id;
        self.db_mut()
            .map(|db| db.set_query_options(slow_query_options(id, require_index, development)))
            .map_err(|e| js(&e))
    }

    /// Runs a list of writes in one transaction: all are stored, or none. Each write is
    /// `{ op, collection, key?, values?, field?, value?, amount?, keep?, records?, keys? }`, with
    /// `op` one of `insert`, `upsert`, `update`, `delete`, `add`, `setAdd`, `setRemove`,
    /// `resolve`, `resolveDelete`, `restore` (with `write: { device, number }`), `bulkInsert`,
    /// `bulkUpsert`, `bulkDelete`.
    /// Returns, for each write, the key of an insert or upsert, for a bulk write a list of
    /// `{ key }` or `{ error }` per item (`spec/data-model.md` section 11), else `null`.
    ///
    /// `request` names a write forwarded from another tab. If the database already stored it,
    /// its result is returned and nothing is written again.
    ///
    /// # Errors
    ///
    /// The first write's error, with its place in the list; nothing is stored.
    #[allow(
        clippy::needless_pass_by_value,
        reason = "wasm-bindgen passes optional strings from JavaScript by value"
    )]
    pub fn write(&mut self, ops: &JsValue, request: Option<String>) -> JsResult<Array> {
        let results = self
            .run_write(ops, request.as_deref())
            .map_err(|e| js(&e))?;
        Ok(results.iter().map(json_to_js).collect())
    }

    /// The record `key` of `collection`, or `undefined`.
    ///
    /// # Errors
    ///
    /// `invalidValue` for an unknown collection, `storage`.
    pub fn get(&self, collection: &str, key: &str) -> JsResult<JsValue> {
        let record = self
            .db()
            .and_then(|db| db.get(collection, key))
            .map_err(|e| js(&e))?;
        Ok(record.as_ref().map_or(JsValue::UNDEFINED, record_to_js))
    }

    /// Runs a `find`: `{ records, cursor }`, the cursor an opaque string or `undefined`.
    ///
    /// # Errors
    ///
    /// `invalidQuery`, `noIndex`, `invalidValue` for an unknown collection, `storage`.
    #[allow(
        clippy::needless_pass_by_value,
        reason = "wasm-bindgen passes optional strings from JavaScript by value"
    )]
    pub fn find(&self, collection: &str, query: &str, after: Option<String>) -> JsResult<Object> {
        let found = query_from_json(query, after.as_deref())
            .and_then(|q| self.db()?.find(collection, &q))
            .map_err(|e| js(&e))?;
        let object = Object::new();
        set(&object, "records", &records_to_js(&found.records));
        let cursor = found.cursor.map_or(JsValue::UNDEFINED, |c| {
            JsValue::from_str(&c.to_json().to_string())
        });
        set(&object, "cursor", &cursor);
        Ok(object)
    }

    /// Runs a `findOne`: the record, or `undefined`.
    ///
    /// # Errors
    ///
    /// As [`Db::find`].
    #[wasm_bindgen(js_name = findOne)]
    #[allow(
        clippy::needless_pass_by_value,
        reason = "wasm-bindgen passes optional strings from JavaScript by value"
    )]
    pub fn find_one(
        &self,
        collection: &str,
        query: &str,
        after: Option<String>,
    ) -> JsResult<JsValue> {
        let record = query_from_json(query, after.as_deref())
            .and_then(|q| self.db()?.find_one(collection, &q))
            .map_err(|e| js(&e))?;
        Ok(record.as_ref().map_or(JsValue::UNDEFINED, record_to_js))
    }

    /// Runs a `count`.
    ///
    /// # Errors
    ///
    /// As [`Db::find`].
    pub fn count(&self, collection: &str, query: &str) -> JsResult<f64> {
        query_from_json(query, None)
            .and_then(|q| self.db()?.count(collection, &q))
            .map(float)
            .map_err(|e| js(&e))
    }

    /// How a query runs: `{ needsIndex, indexUsable, sql, plan }`.
    ///
    /// # Errors
    ///
    /// As [`Db::find`].
    pub fn explain(&self, collection: &str, query: &str, read: &str) -> JsResult<Object> {
        let explained = query_from_json(query, None)
            .and_then(|q| self.db()?.explain(collection, &q, read_from(read)?))
            .map_err(|e| js(&e))?;
        let object = Object::new();
        set(
            &object,
            "needsIndex",
            &JsValue::from_bool(explained.needs_index),
        );
        set(
            &object,
            "indexUsable",
            &JsValue::from_bool(explained.index_usable),
        );
        set(&object, "sql", &JsValue::from_str(&explained.sql));
        let plan: Array = explained
            .plan
            .iter()
            .map(|l| JsValue::from_str(l))
            .collect();
        set(&object, "plan", &plan);
        Ok(object)
    }

    /// Subscribes to a live `read` (`find`, `findOne` or `count`) and returns its number. Its
    /// first result is among the next [`Db::take_events`].
    ///
    /// # Errors
    ///
    /// As [`Db::find`]: an invalid query is refused here.
    pub fn subscribe(&mut self, collection: &str, query: &str, read: &str) -> JsResult<u32> {
        let (live, events) = query_from_json(query, None)
            .and_then(|q| {
                let read = read_from(read)?;
                self.db_mut()?.subscribe_channel(collection, &q, read)
            })
            .map_err(|e| js(&e))?;
        let number = self.next_subscription;
        self.next_subscription += 1;
        self.subscriptions
            .insert(number, Subscription { live, events });
        Ok(number)
    }

    /// Ends a live query. Returns whether it was running.
    pub fn unsubscribe(&mut self, subscription: u32) -> bool {
        let Some(s) = self.subscriptions.remove(&subscription) else {
            return false;
        };
        self.inner.as_mut().is_some_and(|db| db.unsubscribe(s.live))
    }

    /// The events since the last call, in order: live updates (`{ type: "live", subscription,
    /// records | count, changes }`), ended live queries (`{ type: "ended", subscription, error
    /// }`), custom rule failures (`ruleFailure`), quarantines (`quarantine`), failed migration
    /// translations (`migrationFailed`) and `slowQuery` warnings.
    #[wasm_bindgen(js_name = takeEvents)]
    pub fn take_events(&mut self) -> Array {
        let events = Array::new();
        let mut ended = Vec::new();
        for (&number, subscription) in &self.subscriptions {
            while let Ok(event) = subscription.events.try_recv() {
                if matches!(event, LiveEvent::Ended(_)) {
                    ended.push(number);
                }
                events.push(&live_event_to_js(number, &event));
            }
        }
        for number in ended {
            self.subscriptions.remove(&number);
        }
        if let Some(db) = self.inner.as_mut() {
            for failure in db.take_rule_failures() {
                let object = Object::new();
                set(&object, "type", &JsValue::from_str("ruleFailure"));
                set(
                    &object,
                    "collection",
                    &JsValue::from_str(&failure.collection),
                );
                set(&object, "key", &JsValue::from_str(&failure.key));
                set(&object, "field", &JsValue::from_str(&failure.field));
                set(&object, "rule", &JsValue::from_str(&failure.rule));
                set(&object, "message", &JsValue::from_str(&failure.message));
                events.push(&object);
            }
            for report in db.take_quarantine_reports() {
                let object = Object::new();
                set(&object, "type", &JsValue::from_str("quarantine"));
                set(
                    &object,
                    "version",
                    &JsValue::from_f64(f64::from(report.version)),
                );
                set(
                    &object,
                    "transactions",
                    &JsValue::from_f64(usize_float(report.transactions)),
                );
                set(&object, "own", &JsValue::from_bool(report.own));
                events.push(&object);
            }
            for failure in db.take_migration_failures() {
                events.push(&failure_event(&failure));
            }
        }
        let id = self.id;
        let slow: Vec<SlowQuery> = SLOW.with(|s| {
            let mut all = s.borrow_mut();
            let (mine, others): (Vec<_>, Vec<_>) = all.drain(..).partition(|(db, _)| *db == id);
            *all = others;
            mine.into_iter().map(|(_, q)| q).collect()
        });
        for warning in slow {
            let object = Object::new();
            set(&object, "type", &JsValue::from_str("slowQuery"));
            set(
                &object,
                "collection",
                &JsValue::from_str(&warning.collection),
            );
            let fields: Array = warning
                .fields
                .iter()
                .map(|f| JsValue::from_str(f))
                .collect();
            set(&object, "fields", &fields);
            let index: Array = warning
                .suggested_index
                .iter()
                .map(|f| JsValue::from_str(f))
                .collect();
            set(&object, "suggestedIndex", &index);
            set(&object, "message", &JsValue::from_str(&warning.to_string()));
            events.push(&object);
        }
        events
    }

    /// The open conflicts of record `key`: `{ fields, delete? }`, or `undefined` if there is no
    /// such record.
    ///
    /// # Errors
    ///
    /// `invalidValue` for an unknown collection, `storage`.
    pub fn conflicts(&self, collection: &str, key: &str) -> JsResult<JsValue> {
        let conflicts = self
            .db()
            .and_then(|db| db.conflicts(collection, key))
            .map_err(|e| js(&e))?;
        Ok(conflicts
            .as_ref()
            .map_or(JsValue::UNDEFINED, crate::convert::conflicts_to_js))
    }

    /// The history of record `key`, oldest first.
    ///
    /// # Errors
    ///
    /// `invalidValue` for an unknown collection, `storage`.
    pub fn history(&self, collection: &str, key: &str) -> JsResult<Array> {
        self.db()
            .and_then(|db| db.history(collection, key))
            .map(|h| crate::convert::history_to_js(&h))
            .map_err(|e| js(&e))
    }

    /// Registers the custom rule `name`: a synchronous function that gets `{ collection, field,
    /// base, versions }` and returns the merged value, or throws to fail.
    ///
    /// # Errors
    ///
    /// `invalidValue` if `name` is not a valid rule name, `storage`.
    #[wasm_bindgen(js_name = registerRule)]
    pub fn register_rule(&mut self, name: &str, function: Function) -> JsResult<()> {
        let id = self.id;
        RULES.with(|rules| rules.borrow_mut().insert((id, name.to_owned()), function));
        let rule = name.to_owned();
        self.db_mut()
            .and_then(|db| {
                db.register_rule(name, move |input: &CustomInput<'_>| {
                    call_rule(id, &rule, input)
                })
            })
            .map_err(|e| js(&e))
    }

    /// The version vector: `[[device, held], …]`, device ids as hex.
    ///
    /// # Errors
    ///
    /// `storage`.
    #[wasm_bindgen(js_name = versionVector)]
    pub fn version_vector(&self) -> JsResult<Array> {
        let vector = self
            .db()
            .and_then(Database::version_vector)
            .map_err(|e| js(&e))?;
        Ok(vector
            .iter()
            .map(|(device, held)| {
                let pair = Array::new();
                pair.push(&JsValue::from_str(&device_hex(device)));
                pair.push(&JsValue::from_f64(float(*held)));
                JsValue::from(pair)
            })
            .collect())
    }

    /// The log entries another device lacks, given its version vector (`[[device, held], …]`).
    ///
    /// # Errors
    ///
    /// `invalidValue` for a malformed vector, `storage`.
    #[wasm_bindgen(js_name = entriesSince)]
    pub fn entries_since(&self, vector: &JsValue) -> JsResult<Array> {
        let parsed = (|| {
            let mut map = BTreeMap::new();
            if !Array::is_array(vector) {
                return Err(invalid("a version vector is a list of [device, number]"));
            }
            for pair in Array::from(vector).iter() {
                let device = device_from_hex(&pair_item(&pair, 0).as_string().unwrap_or_default())?;
                map.insert(device, whole(&pair_item(&pair, 1), "a write number")?);
            }
            Ok(map)
        })()
        .map_err(|e| js(&e))?;
        let entries = self
            .db()
            .and_then(|db| db.entries_since(&parsed))
            .map_err(|e| js(&e))?;
        Ok(entries
            .iter()
            .map(|e| JsValue::from(Uint8Array::from(e.as_bytes())))
            .collect())
    }

    /// Takes in entries from another device: `{ applied, alreadyHeld, heldBack, refused }`,
    /// `refused` listing `{ index, error }`.
    ///
    /// # Errors
    ///
    /// `storage` or `storageFull` if SQLite or the platform fails. The entries taken in before
    /// the failure may stay stored; sending the same entries again is safe.
    pub fn apply(&mut self, entries: &JsValue) -> JsResult<Object> {
        if !Array::is_array(entries) {
            return Err(js(&invalid("entries are a list of Uint8Array")));
        }
        let entries: Vec<Entry> = Array::from(entries)
            .iter()
            .map(|e| Entry::from_bytes(Uint8Array::new(&e).to_vec()))
            .collect();
        let report = self
            .db_mut()
            .and_then(|db| db.apply(&entries))
            .map_err(|e| js(&e))?;
        let object = Object::new();
        set(
            &object,
            "applied",
            &JsValue::from_f64(usize_float(report.applied)),
        );
        set(
            &object,
            "alreadyHeld",
            &JsValue::from_f64(usize_float(report.already_held)),
        );
        set(
            &object,
            "heldBack",
            &JsValue::from_f64(usize_float(report.held_back)),
        );
        let refused: Array = report
            .refused
            .iter()
            .map(|(index, error)| {
                let item = Object::new();
                set(&item, "index", &JsValue::from_f64(usize_float(*index)));
                set(&item, "error", &error_to_js(error));
                JsValue::from(item)
            })
            .collect();
        set(&object, "refused", &refused);
        Ok(object)
    }

    /// Sets the clock of a test database (`test` given at open). Does nothing otherwise.
    #[wasm_bindgen(js_name = setTestTime)]
    pub fn set_test_time(&self, time: f64) {
        if let Platforms::Test(platform) = &self.platform {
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

    /// Writes the records of `collections` (a list of names), or of every collection when it is
    /// `undefined`, as JSON lines (`spec/data-model.md` section 12). The text goes to `sink` in
    /// chunks of UTF-8 bytes (`Uint8Array`) as it is written. Returns how many records it wrote.
    ///
    /// # Errors
    ///
    /// `invalidValue` for an unknown collection, `storage` if SQLite fails or `sink` throws.
    pub fn export(&self, collections: &JsValue, sink: &Function) -> JsResult<f64> {
        let names: Option<Vec<String>> = if collections.is_undefined() || collections.is_null() {
            None
        } else if Array::is_array(collections) {
            Some(
                Array::from(collections)
                    .iter()
                    .map(|n| {
                        n.as_string()
                            .ok_or_else(|| js(&invalid("a collection name must be a string")))
                    })
                    .collect::<JsResult<_>>()?,
            )
        } else {
            return Err(js(&invalid("`collections` must be a list of names")));
        };
        let names: Option<Vec<&str>> = names
            .as_ref()
            .map(|n| n.iter().map(String::as_str).collect());
        let mut out = Sink {
            function: sink,
            buffer: Vec::with_capacity(CHUNK),
        };
        let count = self
            .db()
            .and_then(|db| db.export(names.as_deref(), &mut out))
            .map_err(|e| js(&e))?;
        out.flush().map_err(|e| {
            js(&Error::new(
                ErrorKind::Storage,
                format!("cannot write the export: {e}"),
            ))
        })?;
        Ok(float(count))
    }

    /// Reads an export (`spec/data-model.md` section 12) from `chunks`, a list of `Uint8Array`
    /// holding its UTF-8 text in order, into the database, as one transaction. Returns how many
    /// records it inserted.
    ///
    /// # Errors
    ///
    /// The first failing line's error, naming the line: `invalidValue`, `exists`, `required`,
    /// `formatTooNew`, `storage`. Nothing is stored.
    pub fn import(&mut self, chunks: &JsValue) -> JsResult<f64> {
        if !Array::is_array(chunks)
            || !Array::from(chunks).every(&mut |c, _, _| c.is_instance_of::<Uint8Array>())
        {
            return Err(js(&invalid("an import reads a list of Uint8Array")));
        }
        let mut input = BufReader::new(Chunks {
            list: Array::from(chunks),
            next: 0,
            current: Vec::new(),
            at: 0,
        });
        self.db_mut()
            .and_then(|db| db.import(&mut input))
            .map(|report| float(report.records))
            .map_err(|e| js(&e))
    }

    /// Closes the database and deletes it: its file, SQLite's files beside it and its
    /// write-number record (`spec/data-model.md` section 2). A database in memory is closed.
    /// Later calls fail with `storage`.
    ///
    /// # Errors
    ///
    /// `storage` if a file cannot be removed.
    #[wasm_bindgen(js_name = deleteDatabase)]
    pub fn delete_database(&mut self) -> JsResult<()> {
        self.subscriptions.clear();
        // Forgotten after deleting, so the core's `deleted` log entry still reaches `notify`.
        let result = match self.inner.take() {
            Some(db) => db.delete_database().map_err(|e| js(&e)),
            None => Err(js(&Error::new(
                ErrorKind::Storage,
                "the database is closed",
            ))),
        };
        forget(self.id);
        result
    }

    /// Closes the database. Later calls fail with `storage`.
    ///
    /// # Errors
    ///
    /// `storage` if SQLite cannot close it cleanly.
    pub fn close(&mut self) -> JsResult<()> {
        forget(self.id);
        self.subscriptions.clear();
        match self.inner.take() {
            Some(db) => db.close().map_err(|e| js(&e)),
            None => Ok(()),
        }
    }
}

fn pair_item(pair: &JsValue, index: u32) -> JsValue {
    if Array::is_array(pair) {
        Array::from(pair).get(index)
    } else {
        JsValue::UNDEFINED
    }
}

/// Query options whose `slowQuery` warnings wait for [`Db::take_events`].
fn slow_query_options(id: u32, require_index: bool, development: bool) -> QueryOptions {
    QueryOptions {
        require_index,
        development,
        on_slow_query: Some(Box::new(move |warning: &SlowQuery| {
            SLOW.with(|s| s.borrow_mut().push((id, warning.clone())));
        })),
    }
}

/// How many bytes of an export go to JavaScript at a time.
const CHUNK: usize = 64 * 1024;

/// Export text on its way to a JavaScript function, in chunks of about [`CHUNK`] bytes.
struct Sink<'a> {
    function: &'a Function,
    buffer: Vec<u8>,
}

impl Sink<'_> {
    fn send(&mut self) -> std::io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let chunk = Uint8Array::from(self.buffer.as_slice());
        self.buffer.clear();
        self.function
            .call1(&JsValue::UNDEFINED, &chunk)
            .map(|_| ())
            .map_err(|e| std::io::Error::other(thrown(&e)))
    }
}

impl Write for Sink<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.buffer.extend_from_slice(bytes);
        if self.buffer.len() >= CHUNK {
            self.send()?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.send()
    }
}

/// Import text read from a list of `Uint8Array`, copied into wasm one chunk at a time.
struct Chunks {
    list: Array,
    next: u32,
    current: Vec<u8>,
    at: usize,
}

impl std::io::Read for Chunks {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        while self.at == self.current.len() {
            if self.next >= self.list.length() {
                return Ok(0);
            }
            self.current = Uint8Array::new(&self.list.get(self.next)).to_vec();
            self.next += 1;
            self.at = 0;
        }
        let n = out.len().min(self.current.len() - self.at);
        out[..n].copy_from_slice(&self.current[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// Deletes the database file at `path` without opening it, with its write-number record in the
/// file `recordPath` (or none). A path with nothing at it is nothing to delete; files SQLite
/// left beside it are removed.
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
pub fn delete_database_file(path: &str, record_path: Option<String>) -> JsResult<()> {
    let platform = match &record_path {
        Some(record) => WebPlatform::in_file(Path::new(record), None).map_err(|e| js(&e))?,
        None => WebPlatform::in_memory(None),
    };
    Database::delete_database_file(Path::new(path), &platform).map_err(|e| js(&e))
}

/// Every error name of the core, with its hint and docs anchor (`spec/data-model.md` section
/// 10): `[{ code, hint, docsAnchor }]`. The package keeps its own copy; its tests compare them.
#[wasm_bindgen(js_name = errorKinds)]
#[must_use]
pub fn error_kinds() -> Array {
    [
        ErrorKind::FormatTooNew,
        ErrorKind::SchemaTooOld,
        ErrorKind::InvalidSchema,
        ErrorKind::SchemaChangeNotAllowed,
        ErrorKind::InvalidValue,
        ErrorKind::Required,
        ErrorKind::Exists,
        ErrorKind::NotFound,
        ErrorKind::CounterOverflow,
        ErrorKind::NotSupported,
        ErrorKind::Storage,
        ErrorKind::NoConflict,
        ErrorKind::SchemaMismatch,
        ErrorKind::InvalidEncoding,
        ErrorKind::WriteIdReused,
        ErrorKind::InvalidQuery,
        ErrorKind::NoIndex,
        ErrorKind::MigrationFailed,
        ErrorKind::StorageFull,
        ErrorKind::DatabaseLocked,
    ]
    .iter()
    .map(|kind| {
        let object = Object::new();
        set(&object, "code", &JsValue::from_str(kind.name()));
        set(&object, "hint", &JsValue::from_str(kind.hint()));
        set(
            &object,
            "docsAnchor",
            &JsValue::from_str(&kind.docs_anchor()),
        );
        JsValue::from(object)
    })
    .collect()
}
