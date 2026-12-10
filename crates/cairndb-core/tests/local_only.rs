//! Local-only collections (`spec/data-model.md` section 3.1): their records never leave the
//! device, and a collection cannot change between local-only and synced.

#![allow(
    clippy::too_many_lines,
    reason = "scenario tests check many steps in a row"
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use cairndb_core::{ErrorKind, Location, Platform, Query, Schema, TestPlatform, Value};
use serde_json::json;

mod support;

use support::shop::{open_with, sync, v1};
use support::{kind, record, schema};

#[test]
fn local_only_collections_never_leave_the_device() {
    let platform_a = Arc::new(TestPlatform::new(1_000, 1).with_device_byte(1));
    let platform_b = Arc::new(TestPlatform::new(1_000, 2).with_device_byte(2));
    let mut a = open_with(&platform_a, Location::Memory);
    let mut b = open_with(&platform_b, Location::Memory);
    let vector = a.version_vector().unwrap();
    let recorded = platform_a.load_write_number(&a.device_id()).unwrap();
    a.insert(
        "settings",
        &record(&json!({ "id": "theme", "value": "dark" })),
    )
    .unwrap();
    a.add("settings", "theme", "opened", &Value::Integer(2))
        .unwrap();
    // No entry to send, no change to the version vector or the write-number record.
    assert_eq!(a.entries_since(&BTreeMap::new()).unwrap().len(), 0);
    assert_eq!(a.version_vector().unwrap(), vector);
    assert_eq!(
        platform_a.load_write_number(&a.device_id()).unwrap(),
        recorded
    );
    // One transaction can write both kinds: both commit; only the shared write is sent.
    a.write(|tx| {
        tx.insert("items", &record(&json!({ "id": "x", "name": "X" })))?;
        tx.update("settings", "theme", &record(&json!({ "value": "light" })))?;
        Ok(())
    })
    .unwrap();
    assert_eq!(a.entries_since(&BTreeMap::new()).unwrap().len(), 1);
    sync(&a, &mut b);
    assert!(b.get("items", "x").unwrap().is_some());
    assert!(b.get("settings", "theme").unwrap().is_none());
    // A failed transaction stores neither part.
    let failed = a.write(|tx| {
        tx.update("settings", "theme", &record(&json!({ "value": "blue" })))?;
        tx.insert("items", &record(&json!({ "id": "x", "name": "again" })))?;
        Ok(())
    });
    assert_eq!(kind(failed), ErrorKind::Exists);
    let theme = a.get("settings", "theme").unwrap().unwrap();
    assert_eq!(theme.values["value"], Value::from("light"));
    assert_eq!(
        theme.values["opened"],
        Value::Decimal(cairndb_core::Decimal::new(2, 0).unwrap())
    );
    // A transaction under the local id, which a faulty peer could learn from history, is
    // refused: B's first entry with its device id replaced.
    let local_id = a.history("settings", "theme").unwrap()[0].device;
    b.insert("items", &record(&json!({ "id": "z", "name": "Z" })))
        .unwrap();
    let mut forged = b
        .entries_since(&BTreeMap::new())
        .unwrap()
        .into_iter()
        .map(cairndb_core::Entry::into_bytes)
        .find(|bytes| bytes.windows(16).any(|w| w == b.device_id()))
        .unwrap();
    let at = forged.windows(16).position(|w| w == b.device_id()).unwrap();
    forged[at..at + 16].copy_from_slice(&local_id);
    let report = a.apply(&[cairndb_core::Entry::from_bytes(forged)]).unwrap();
    assert_eq!(report.refused.len(), 1);
    assert_eq!(report.refused[0].1.kind(), ErrorKind::WriteIdReused);
    // History and queries work on local records too.
    assert_eq!(a.history("settings", "theme").unwrap().len(), 3);
    let found = a
        .find(
            "settings",
            &Query::parse(r#"{"where": {"value": "light"}}"#).unwrap(),
        )
        .unwrap();
    assert_eq!(found.records.len(), 1);
    // B's own writes still go to A, after A's local writes.
    b.insert("items", &record(&json!({ "id": "y", "name": "Y" })))
        .unwrap();
    sync(&b, &mut a);
    assert!(a.get("items", "y").unwrap().is_some());
    a.check_derived_tables().unwrap();
    b.check_derived_tables().unwrap();
}

#[test]
fn local_cannot_change_between_versions() {
    let platform = Arc::new(TestPlatform::new(1_000, 1));
    let mut db = open_with(&platform, Location::Memory);
    let mut v2 = serde_json::to_value(json!({ "version": 2, "collections": {
        "items": { "primaryKey": "id", "fields": {
            "id": { "type": "string" },
            "name": { "type": "string", "required": true },
            "price": { "type": "number" },
            "stock": { "type": "counter" },
            "tags": { "type": "array", "items": "string", "conflicts": "set" }
        } },
        "settings": { "primaryKey": "id", "fields": {
            "id": { "type": "string" },
            "value": { "type": "string" },
            "opened": { "type": "counter" }
        } }
    } }))
    .unwrap();
    assert_eq!(
        kind(db.migrate(&[v1(), schema(&v2)])),
        ErrorKind::SchemaChangeNotAllowed
    );
    v2["collections"]["settings"]["local"] = json!(true);
    db.migrate(&[v1(), schema(&v2)]).unwrap();
    v2["collections"]["settings"]["local"] = json!("yes");
    assert_eq!(kind(Schema::from_json(&v2)), ErrorKind::InvalidSchema);
}
