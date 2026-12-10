//! Version 1 of a small shop: `items`, which syncs, and `settings`, which is local-only.

use std::sync::Arc;

use cairndb_core::{Database, Location, Schema, TestPlatform};
use serde_json::json;

use super::schema;

/// Version 1: `items` (synced) and `settings` (local-only).
pub fn v1() -> Schema {
    schema(&json!({ "version": 1, "collections": {
        "items": { "primaryKey": "id", "fields": {
            "id": { "type": "string" },
            "name": { "type": "string", "required": true },
            "price": { "type": "number" },
            "stock": { "type": "counter" },
            "tags": { "type": "array", "items": "string", "conflicts": "set" }
        } },
        "settings": { "primaryKey": "id", "local": true, "fields": {
            "id": { "type": "string" },
            "value": { "type": "string" },
            "opened": { "type": "counter" }
        } }
    } }))
}

pub fn open_with(platform: &Arc<TestPlatform>, location: Location<'_>) -> Database {
    Database::open(location, "test", &[v1()], Box::new(Arc::clone(platform))).expect("opens")
}

pub fn open_shop() -> (Database, Arc<TestPlatform>) {
    let platform = Arc::new(TestPlatform::new(1_000, 1));
    (open_with(&platform, Location::Memory), platform)
}

pub fn sync(from: &Database, to: &mut Database) {
    let entries = from.entries_since(&to.version_vector().unwrap()).unwrap();
    let report = to.apply(&entries).unwrap();
    assert!(report.refused.is_empty(), "{:?}", report.refused);
    assert_eq!(report.held_back, 0);
}
