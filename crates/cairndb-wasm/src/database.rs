//! One database, as JavaScript sees it: [`Db`].

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::Receiver;

use cairndb::{
    CustomInput, Database, Entry, Error, ErrorKind, LiveChange, LiveEvent, LiveQuery, LiveResult,
    Location, Query, QueryOptions, Read, Schema, SlowQuery, TestPlatform, Value,
};
use js_sys::{Array, Function, Object, Uint8Array};
use serde_json::Value as Json;
use wasm_bindgen::prelude::*;

use crate::convert::{
    device_from_hex, device_hex, error_to_js, get, object_from_js, record_to_js, records_to_js,
    set, value_from_js, value_to_js, versions_to_js,
};
use crate::platform::WebPlatform;

thread_local! {
    /// Custom rules by database and name. The core's rule functions must be `Send`, which a
    /// JavaScript function is not, so the core gets a closure that looks the function up here.
    static RULES: RefCell<BTreeMap<(u32, String), Function>> = const { RefCell::new(BTreeMap::new()) };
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
    if n.fract() != 0.0 || !(0.0..=9_007_199_254_740_991.0).contains(&n) {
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

    /// Runs `ops` in one transaction; the result of each is its key for an insert, else null.
    fn run_write(
        &mut self,
        ops: &JsValue,
        request: Option<&str>,
    ) -> Result<Vec<Option<String>>, Error> {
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
        let outcome = db.write(|tx| {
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
        });
        if let Platforms::Web(platform) = &self.platform {
            platform.clear_pending();
        }
        outcome
    }
}

/// Runs one write of a transaction.
fn run_op(tx: &mut cairndb::Transaction<'_>, op: &JsValue) -> Result<Option<String>, Error> {
    let kind = string(op, "op")?;
    let collection = string(op, "collection")?;
    let key = || string(op, "key");
    let field = || string(op, "field");
    let value = |name: &str| value_from_js(&get(op, name));
    match kind.as_str() {
        "insert" => tx
            .insert(&collection, &object_from_js(&get(op, "values"))?)
            .map(Some),
        "update" => tx
            .update(&collection, &key()?, &object_from_js(&get(op, "values"))?)
            .map(|()| None),
        "delete" => tx.delete(&collection, &key()?).map(|()| None),
        "add" => tx
            .add(&collection, &key()?, &field()?, &value("amount")?)
            .map(|()| None),
        "setAdd" => tx
            .set_add(&collection, &key()?, &field()?, &value("value")?)
            .map(|()| None),
        "setRemove" => tx
            .set_remove(&collection, &key()?, &field()?, &value("value")?)
            .map(|()| None),
        "resolve" => tx
            .resolve(&collection, &key()?, &field()?, &value("value")?)
            .map(|()| None),
        "resolveDelete" => {
            let keep = get(op, "keep")
                .as_bool()
                .ok_or_else(|| invalid("`keep` must be true or false"))?;
            tx.resolve_delete(&collection, &key()?, keep).map(|()| None)
        }
        other => Err(invalid(format!("`{other}` is not a write"))),
    }
}

#[wasm_bindgen]
impl Db {
    /// Opens or creates a database.
    ///
    /// `config` is `{ name, schemas, path?, recordPath?, test? }`:
    ///
    /// - `name`: the database name;
    /// - `schemas`: the app's schema versions, oldest first, as JSON text;
    /// - `path`: the database file in the installed file system; without it, in memory;
    /// - `recordPath`: the write-number record's file; without it, the record is in memory;
    /// - `test`: `{ time, seed, deviceByte }` for test runs: a settable clock and a device id
    ///   starting with `deviceByte`, from a random source that is not secure.
    ///
    /// # Errors
    ///
    /// `{ code, message }` with the core's errors of opening (`invalidSchema`,
    /// `schemaChangeNotAllowed`, `schemaTooOld`, `formatTooNew`, `invalidValue`, `storage`).
    #[wasm_bindgen(constructor)]
    pub fn open(config: &JsValue) -> JsResult<Db> {
        Self::open_inner(config).map_err(|e| js(&e))
    }

    fn open_inner(config: &JsValue) -> Result<Db, Error> {
        let name = string(config, "name")?;
        let schemas = schemas_from_json(&string(config, "schemas")?)?;
        let path = get(config, "path").as_string();
        let record_path = get(config, "recordPath").as_string();
        let test = get(config, "test");
        let id = NEXT_ID.with(|n| {
            let id = *n.borrow();
            *n.borrow_mut() = id + 1;
            id
        });
        let (platform, boxed): (Platforms, Box<dyn cairndb::Platform>) = if test.is_object() {
            let time = whole(&get(&test, "time"), "test.time")?;
            let seed = whole(&get(&test, "seed"), "test.seed")?;
            let byte = u8::try_from(whole(&get(&test, "deviceByte"), "test.deviceByte")?)
                .map_err(|_| invalid("test.deviceByte must be 0 to 255"))?;
            let platform = Arc::new(
                TestPlatform::new(i64::try_from(time).unwrap_or(i64::MAX), seed)
                    .with_device_byte(byte),
            );
            (Platforms::Test(Arc::clone(&platform)), Box::new(platform))
        } else {
            let platform = Arc::new(match &record_path {
                Some(p) => WebPlatform::in_file(Path::new(p))?,
                None => WebPlatform::in_memory(),
            });
            (Platforms::Web(Arc::clone(&platform)), Box::new(platform))
        };
        let location = match &path {
            Some(p) => Location::File(Path::new(p)),
            None => Location::Memory,
        };
        let mut db = Database::open(location, &name, &schemas, boxed)?;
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
    /// `{ op, collection, key?, values?, field?, value?, amount?, keep? }`, with `op` one of
    /// `insert`, `update`, `delete`, `add`, `setAdd`, `setRemove`, `resolve`, `resolveDelete`.
    /// Returns, for each write, the key of an insert, else `null`.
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
        Ok(results
            .into_iter()
            .map(|r| r.map_or(JsValue::NULL, |k| JsValue::from_str(&k)))
            .collect())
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
    /// }`), custom rule failures (`ruleFailure`), quarantines (`quarantine`) and `slowQuery`
    /// warnings.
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
    /// `storage`.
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

    /// Closes the database. Later calls fail with `storage`.
    ///
    /// # Errors
    ///
    /// `storage` if SQLite cannot close it cleanly.
    pub fn close(&mut self) -> JsResult<()> {
        let id = self.id;
        RULES.with(|rules| rules.borrow_mut().retain(|(db, _), _| *db != id));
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
