//! Reads and writes as JavaScript makes them: a transaction's list of writes, `get`, `find`,
//! `findOne`, `count`, `explain`, conflicts, history, and the exchange of change log entries.

use std::collections::BTreeMap;
use std::sync::Arc;

use cairndb::{Database, Entry, Error, ErrorKind, Query, Read, Value, WriteId};
use js_sys::{Array, Object, Uint8Array};
use serde_json::Value as JsonValue;
use wasm_bindgen::prelude::*;

use crate::convert::{
    device_from_hex, device_hex, error_to_js, get, json_to_js, object_from_js, record_to_js,
    records_to_js, set, value_from_js,
};
use crate::convert::{float, string, usize_float, whole};
use crate::database::{DatabasePlatform, WasmDatabase};
use crate::errors::{JsResult, invalid, invalid_query, js};

/// Reads a query from JSON, continuing after the opaque `cursor` if one is given.
pub(crate) fn query_from_json(text: &str, cursor: Option<&str>) -> Result<Query, Error> {
    let mut json: JsonValue =
        serde_json::from_str(text).map_err(|e| invalid_query(format!("not JSON: {e}")))?;
    if let Some(cursor) = cursor {
        let after: JsonValue = serde_json::from_str(cursor)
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

pub(crate) fn read_from(name: &str) -> Result<Read, Error> {
    match name {
        "find" => Ok(Read::Find),
        "findOne" => Ok(Read::FindOne),
        "count" => Ok(Read::Count),
        other => Err(invalid(format!("`{other}` is not a read"))),
    }
}

/// A key as a write's result.
pub(crate) fn key_json(key: String) -> JsonValue {
    JsonValue::String(key)
}

/// One item's result of a bulk write: `{ key }`, or `{ error: { code, message } }`.
pub(crate) fn item_json(result: Result<String, Error>) -> JsonValue {
    match result {
        Ok(key) => serde_json::json!({ "key": key }),
        Err(error) => serde_json::json!({
            "error": { "code": error.name(), "message": error.message() }
        }),
    }
}

/// The records of a bulk insert or upsert: `records`, a list of plain objects.
pub(crate) fn records_of(op: &JsValue) -> Result<Vec<BTreeMap<String, Value>>, Error> {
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
pub(crate) fn keys_of(op: &JsValue) -> Result<Vec<String>, Error> {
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
pub(crate) fn run_op(tx: &mut cairndb::Transaction<'_>, op: &JsValue) -> Result<JsonValue, Error> {
    let kind = string(op, "op")?;
    let collection = string(op, "collection")?;
    let key = || string(op, "key");
    let field = || string(op, "field");
    let value = |name: &str| value_from_js(&get(op, name));
    let none = |()| JsonValue::Null;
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
            Ok(JsonValue::Array(
                results.into_iter().map(item_json).collect(),
            ))
        }
        "bulkUpsert" => {
            let results = tx.bulk_upsert(&collection, &records_of(op)?)?;
            Ok(JsonValue::Array(
                results.into_iter().map(item_json).collect(),
            ))
        }
        "bulkDelete" => {
            let keys = keys_of(op)?;
            let results = tx.bulk_delete(&collection, &keys)?;
            Ok(JsonValue::Array(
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

pub(crate) fn pair_item(pair: &JsValue, index: u32) -> JsValue {
    if Array::is_array(pair) {
        Array::from(pair).get(index)
    } else {
        JsValue::UNDEFINED
    }
}

impl WasmDatabase {
    /// Runs `ops` in one transaction; the result of each is as [`run_op`] gives it.
    pub(crate) fn run_write(
        &mut self,
        ops: &JsValue,
        request: Option<&str>,
    ) -> Result<Vec<JsonValue>, Error> {
        if !Array::is_array(ops) {
            return Err(invalid("a transaction is a list of writes"));
        }
        let ops: Vec<JsValue> = Array::from(ops).iter().collect();
        if let (Some(request), DatabasePlatform::Web(platform)) = (request, &self.platform)
            && let Some(done) = platform.forwarded(request)?
        {
            {
                let db = self.db()?;
                // Held under the device id it was stored with, even if the database has taken
                // a new one since. The platform recorded the number its record held then: the
                // write number plus any batch numbers claimed, as the core counts them.
                let recorded = db.recorded_number(&done.device)?;
                if done.number <= recorded {
                    // Stored before the tab that held the database closed: send the result.
                    return serde_json::from_str(&done.result).map_err(|e| {
                        Error::new(ErrorKind::Storage, format!("a stored result: {e}"))
                    });
                }
            }
        }
        let platform = match &self.platform {
            DatabasePlatform::Web(p) => Some(Arc::clone(p)),
            DatabasePlatform::Test(_) => None,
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
        if let DatabasePlatform::Web(platform) = &self.platform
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

#[wasm_bindgen(js_class = Db)]
impl WasmDatabase {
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
    /// As [`WasmDatabase::find`].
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
    /// As [`WasmDatabase::find`].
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
    /// As [`WasmDatabase::find`].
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

    /// The change log entries another device lacks, given its version vector (`[[device, held], …]`).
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
}
