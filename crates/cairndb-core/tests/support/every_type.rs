//! The `items` collection with a field of every type, on one device.

use std::collections::BTreeMap;
use std::sync::Arc;

use cairndb_core::{Database, Location, Schema, TestPlatform, Value};
use serde_json::{Value as JsonValue, json};

use super::schema;

pub fn items_schema(version: u32, fields: &JsonValue) -> Schema {
    schema(
        &json!({ "version": version, "collections": { "items": { "primaryKey": "id", "fields": fields } } }),
    )
}

pub fn full_fields() -> JsonValue {
    json!({
        "id": { "type": "string" },
        "name": { "type": "string", "required": true },
        "price": { "type": "number", "conflicts": "lastWins" },
        "qty": { "type": "integer", "default": 1 },
        "seen": { "type": "date" },
        "ok": { "type": "boolean" },
        "data": { "type": "bytes" },
        "list": { "type": "array", "items": "integer" },
        "tags": { "type": "array", "items": "string", "conflicts": "set" },
        "stock": { "type": "counter" },
        "money": { "type": "counter", "scale": 2 },
        "address": { "type": "object", "fields": {
            "city": { "type": "string" },
            "geo": { "type": "object", "fields": { "lat": { "type": "number" } } }
        } }
    })
}

pub fn open(schemas: &[Schema]) -> (Database, Arc<TestPlatform>) {
    let platform = Arc::new(TestPlatform::new(1_000, 1));
    let db = Database::open(
        Location::Memory,
        "test",
        schemas,
        Box::new(Arc::clone(&platform)),
    )
    .expect("opens");
    (db, platform)
}

pub fn open_full() -> (Database, Arc<TestPlatform>) {
    open(&[items_schema(1, &full_fields())])
}

pub fn values(db: &Database, key: &str) -> Option<BTreeMap<String, Value>> {
    db.get("items", key).expect("reads").map(|r| r.values)
}
