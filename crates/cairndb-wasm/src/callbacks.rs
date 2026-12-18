//! The JavaScript functions the core calls: custom merge rules, migration functions, and the
//! function told log entries and migration progress. A thrown exception comes back as an
//! error value, never as a panic.

use std::cell::RefCell;
use std::collections::BTreeMap;

use cairndb::{
    CustomInput, Error, LogEntry, LogLevel, Logger, MigrationFailure, MigrationProgress, Value,
};
use js_sys::{Function, Object};
use wasm_bindgen::prelude::*;

use crate::convert::float;
use crate::convert::{
    device_hex, exact_value_from_js, get, set, value_from_js, value_to_js, versions_to_js,
};
use crate::errors::invalid;

thread_local! {
    /// Custom rules by database and name. The core's rule functions must be `Send`, which a
    /// JavaScript function is not, so the core gets a closure that looks the function up here.
    pub(crate) static RULES: RefCell<BTreeMap<(u32, String), Function>> = const { RefCell::new(BTreeMap::new()) };
    /// Custom migration functions by database and name, looked up as custom rules are.
    pub(crate) static MIGRATIONS: RefCell<BTreeMap<(u32, String), Function>> = const { RefCell::new(BTreeMap::new()) };
    /// Each database's `keyGenerator`, by database, looked up as custom rules are.
    pub(crate) static KEY_GENERATORS: RefCell<BTreeMap<u32, Function>> = const { RefCell::new(BTreeMap::new()) };
    /// The function each database tells its log entries and migration progress at once, by
    /// database: they happen while the database opens, before any request returns.
    pub(crate) static NOTIFY: RefCell<BTreeMap<u32, Function>> = const { RefCell::new(BTreeMap::new()) };
}

/// Tells database `id`'s `notify` function `event`. A function that throws is ignored: a log or
/// progress listener cannot stop the database.
pub(crate) fn notify(id: u32, event: &JsValue) {
    let function = NOTIFY.with(|n| n.borrow().get(&id).cloned());
    if let Some(function) = function {
        let _ = function.call1(&JsValue::UNDEFINED, event);
    }
}

pub(crate) fn log_level(name: &str) -> Result<LogLevel, Error> {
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
pub(crate) fn logger(id: u32, log: &JsValue) -> Result<Option<Logger>, Error> {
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

/// The log of a call that runs with no database open (deleting a closed database, the copies of
/// encryption at rest), from `log: { level, recordData, notify }`: the entries go to `notify` as
/// they happen. Its `notify` stays registered until it is dropped.
pub(crate) struct CallLog {
    id: u32,
}

impl CallLog {
    /// Registers `log`'s `notify`, and gives the logger to run the call's platform with (none if
    /// `log` is not an object).
    pub(crate) fn start(log: &JsValue) -> Result<(Self, Option<Logger>), Error> {
        let id = crate::database::next_id();
        let call = Self { id };
        if !log.is_object() {
            return Ok((call, None));
        }
        if let Ok(function) = get(log, "notify").dyn_into::<Function>() {
            NOTIFY.with(|n| n.borrow_mut().insert(id, function));
        }
        let logger = logger(id, log)?;
        Ok((call, logger))
    }
}

impl Drop for CallLog {
    fn drop(&mut self) {
        NOTIFY.with(|n| n.borrow_mut().remove(&self.id));
    }
}

/// A log entry as JavaScript receives it.
pub(crate) fn log_event(entry: &LogEntry<'_>) -> JsValue {
    let object = Object::new();
    set(&object, "type", &JsValue::from_str("log"));
    set(&object, "level", &JsValue::from_str(entry.level.name()));
    set(&object, "database", &JsValue::from_str(entry.database));
    set(&object, "event", &JsValue::from_str(entry.event));
    set(&object, "message", &JsValue::from_str(entry.message));
    object.into()
}

/// A move's progress as JavaScript receives it.
pub(crate) fn progress_event(progress: &MigrationProgress) -> JsValue {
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
pub(crate) fn failure_event(failure: &MigrationFailure) -> JsValue {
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
pub(crate) fn call_migration(
    id: u32,
    name: &str,
    input: &BTreeMap<String, Value>,
) -> Result<Value, String> {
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
pub(crate) fn thrown(error: &JsValue) -> String {
    error_message(error).unwrap_or_else(|| {
        error
            .as_string()
            .unwrap_or_else(|| "the function threw".to_owned())
    })
}

/// The message of a thrown `Error`. Read with `Reflect`, so that a `Proxy` that throws when
/// read gives no message instead of throwing through the core.
fn error_message(error: &JsValue) -> Option<String> {
    error.dyn_ref::<js_sys::Error>()?;
    Some(get(error, "message").as_string().unwrap_or_default())
}

/// Calls the `keyGenerator` of database `id` with the name of the collection a record without a
/// key is inserted into. It must return a string; the core checks it as any key.
pub(crate) fn call_key_generator(id: u32, collection: &str) -> Result<String, String> {
    let function = KEY_GENERATORS.with(|k| k.borrow().get(&id).cloned());
    let function = function.ok_or_else(|| "keyGenerator is not registered".to_owned())?;
    let key = function
        .call1(&JsValue::UNDEFINED, &JsValue::from_str(collection))
        .map_err(|e| thrown(&e))?;
    key.as_string()
        .ok_or_else(|| "it returned something that is not a string".to_owned())
}

/// The input a custom rule's function receives.
pub(crate) fn rule_input(input: &CustomInput<'_>) -> JsValue {
    let object = Object::new();
    set(&object, "collection", &JsValue::from_str(input.collection));
    set(&object, "field", &JsValue::from_str(input.field));
    set(&object, "base", &value_to_js(input.base));
    set(&object, "versions", &versions_to_js(input.versions));
    object.into()
}

/// Calls the custom rule `name` of database `id`.
pub(crate) fn call_rule(id: u32, name: &str, input: &CustomInput<'_>) -> Result<Value, String> {
    let function = RULES.with(|rules| rules.borrow().get(&(id, name.to_owned())).cloned());
    let function = function.ok_or_else(|| format!("the rule `{name}` is not registered"))?;
    let output = function
        .call1(&JsValue::UNDEFINED, &rule_input(input))
        .map_err(|e| thrown(&e))?;
    value_from_js(&output).map_err(|e| e.message().to_owned())
}
