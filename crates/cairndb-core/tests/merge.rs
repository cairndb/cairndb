//! Merging between devices beyond the shared vectors: exchanging entries and every check on
//! receipt, quarantine on schema moves, history reads and restore, custom rules that fail or
//! are not registered, and bases that are defaults.

#![allow(clippy::too_many_lines, reason = "tests play whole scenarios")]

use std::collections::BTreeMap;
use std::sync::Arc;

use cairndb_core::{
    CustomInput, Database, Entry, ErrorKind, HistoryChange, HistoryKind, Location, Schema,
    TestPlatform, Value,
};
use serde_json::{Value as Json, json};

struct Device {
    db: Database,
    platform: Arc<TestPlatform>,
}

fn schema(json: &Json) -> Schema {
    Schema::from_json(json).unwrap_or_else(|e| panic!("schema refused: {e}"))
}

fn items(version: u32, extra: &Json) -> Schema {
    let mut collection = json!({ "primaryKey": "id", "fields": {
        "id": { "type": "string" },
        "name": { "type": "string" },
        "price": { "type": "number" }
    } });
    if let Json::Object(more) = extra {
        for (k, v) in more {
            if k == "fields" {
                for (f, d) in v.as_object().expect("fields") {
                    collection["fields"][f] = d.clone();
                }
            } else {
                collection[k] = v.clone();
            }
        }
    }
    schema(&json!({ "version": version, "collections": { "items": collection } }))
}

fn open(letter: u8, schemas: &[Schema]) -> Device {
    let platform = Arc::new(TestPlatform::new(1000, u64::from(letter)).with_device_byte(letter));
    let db = Database::open(
        Location::Memory,
        "test",
        schemas,
        Box::new(Arc::clone(&platform)),
    )
    .expect("opens");
    Device { db, platform }
}

fn record(json: &Json) -> BTreeMap<String, Value> {
    match Value::from_json(json) {
        Value::Object(map) => map,
        _ => panic!("a record is an object"),
    }
}

fn entries(from: &Device, to: &Device) -> Vec<Entry> {
    from.db
        .entries_since(&to.db.version_vector().expect("vector"))
        .expect("entries")
}

/// Sends `from` everything `to` lacks; nothing may be refused or held back.
fn send(from: &Device, to: &mut Device) {
    let report = to.db.apply(&entries(from, to)).expect("applies");
    assert!(
        report.refused.is_empty() && report.held_back == 0,
        "{report:?}"
    );
}

fn sync(a: &mut Device, b: &mut Device) {
    send(a, b);
    send(b, a);
}

fn name(db: &Database, key: &str) -> Option<Value> {
    db.get("items", key)
        .expect("reads")
        .and_then(|r| r.values.get("name").cloned())
}

/// Replaces the first occurrence of `from` in an entry's bytes.
fn patch(entry: &Entry, from: &[u8], to: &[u8]) -> Entry {
    let mut bytes = entry.as_bytes().to_vec();
    let at = bytes
        .windows(from.len())
        .position(|w| w == from)
        .expect("the bytes are in the entry");
    bytes.splice(at..at + from.len(), to.iter().copied());
    Entry::from_bytes(bytes)
}

#[test]
fn applying_is_idempotent_and_order_independent() {
    let s = items(1, &json!({}));
    let mut a = open(b'A', std::slice::from_ref(&s));
    let mut b = open(b'B', std::slice::from_ref(&s));
    a.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    a.db.update("items", "r1", &record(&json!({ "name": "Green tea" })))
        .expect("update");
    a.db.update("items", "r1", &record(&json!({ "price": 3 })))
        .expect("update");
    let mut list = entries(&a, &b);
    assert_eq!(list.len(), 3);
    // Only the last: held back, and nothing stored.
    let report = b.db.apply(&list[2..]).expect("applies");
    assert_eq!((report.applied, report.held_back), (0, 1));
    assert!(b.db.version_vector().expect("vector").is_empty());
    // All of them, last first: applied in a working order.
    list.reverse();
    let report = b.db.apply(&list).expect("applies");
    assert_eq!((report.applied, report.held_back), (3, 0));
    // Again: already held.
    let report = b.db.apply(&list).expect("applies");
    assert_eq!((report.applied, report.already_held), (0, 3));
    assert_eq!(name(&b.db, "r1"), Some(Value::from("Green tea")));
    b.db.check_derived_tables().expect("tables equal the log");
    // Entries pass on unchanged: B gives C the same bytes A gave B.
    let c = open(b'C', &[s]);
    let from_b: Vec<Vec<u8>> = entries(&b, &c).into_iter().map(Entry::into_bytes).collect();
    let from_a: Vec<Vec<u8>> = entries(&a, &c).into_iter().map(Entry::into_bytes).collect();
    assert_eq!(from_a, from_b);
}

#[test]
fn received_entries_are_checked() {
    let s = items(1, &json!({}));
    let mut a = open(b'A', std::slice::from_ref(&s));
    let mut b = open(b'B', std::slice::from_ref(&s));
    a.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    let entry = entries(&a, &b).remove(0);
    let refused = |db: &mut Database, e: Entry| {
        let report = db.apply(&[e]).expect("applies");
        assert_eq!(report.applied, 0);
        report.refused.first().map(|(_, e)| e.kind())
    };
    // Cut short, or not in deterministic form.
    let mut short = entry.as_bytes().to_vec();
    short.pop();
    assert_eq!(
        refused(&mut b.db, Entry::from_bytes(short)),
        Some(ErrorKind::InvalidEncoding)
    );
    // "Tea" as a text string of length 3 written with a longer length head.
    let long_head = patch(&entry, b"\x63Tea", b"\x78\x03Tea");
    assert_eq!(
        refused(&mut b.db, long_head),
        Some(ErrorKind::InvalidEncoding)
    );
    // A string holding U+0000.
    let nul = patch(&entry, b"\x63Tea", b"\x63T\x00a");
    assert_eq!(refused(&mut b.db, nul), Some(ErrorKind::InvalidValue));
    // A clock count out of range, a negative one, and a delete that carries changes: the
    // write is [wall 1000, count 0, kind 1 (insert), ...].
    let clock = b"\x19\x03\xe8\x00\x01";
    let huge = patch(
        &entry,
        clock,
        b"\x19\x03\xe8\x1b\x7f\xff\xff\xff\xff\xff\xff\xff\x01",
    );
    assert_eq!(refused(&mut b.db, huge), Some(ErrorKind::InvalidValue));
    let negative = patch(&entry, clock, b"\x19\x03\xe8\x20\x01");
    assert_eq!(refused(&mut b.db, negative), Some(ErrorKind::InvalidValue));
    let delete_with_changes = patch(&entry, clock, b"\x19\x03\xe8\x00\x03");
    assert_eq!(
        refused(&mut b.db, delete_with_changes),
        Some(ErrorKind::InvalidValue)
    );
    // A text value for a number field: "price" is unset (null) in the insert.
    let wrong_type = patch(&entry, b"\x68keepBoth\xf6", b"\x68keepBoth\x61x");
    assert_eq!(
        refused(&mut b.db, wrong_type),
        Some(ErrorKind::InvalidValue)
    );
    assert!(b.db.version_vector().expect("vector").is_empty());
    // Another schema under the same version number.
    let other = items(1, &json!({ "onDelete": "editWins" }));
    let mut c = open(b'C', &[other]);
    assert_eq!(
        refused(&mut c.db, entry.clone()),
        Some(ErrorKind::SchemaMismatch)
    );
    // The real entry goes in; a different transaction under the same write ids is refused,
    // and so is every later transaction of that device.
    assert_eq!(
        b.db.apply(std::slice::from_ref(&entry))
            .expect("applies")
            .applied,
        1
    );
    let other_value = patch(&entry, b"\x63Tea", b"\x63Tex");
    assert_eq!(
        refused(&mut b.db, other_value),
        Some(ErrorKind::WriteIdReused)
    );
    a.db.update("items", "r1", &record(&json!({ "name": "Oolong" })))
        .expect("update");
    let next = entries(&a, &b);
    assert_eq!(next.len(), 1);
    assert_eq!(
        refused(&mut b.db, next[0].clone()),
        Some(ErrorKind::WriteIdReused)
    );
    // A copy of the transaction held before the refusal is ignored, not refused.
    let again = b.db.apply(std::slice::from_ref(&entry)).expect("applies");
    assert_eq!((again.already_held, again.refused.len()), (1, 0));
    assert_eq!(name(&b.db, "r1"), Some(Value::from("Tea")));
}

#[test]
fn the_clock_moves_on_a_millisecond_when_its_count_is_used_up() {
    let s = items(1, &json!({}));
    let mut a = open(b'A', std::slice::from_ref(&s));
    let mut b = open(b'B', &[s]);
    a.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    // The largest count a received reading may have.
    let entry = entries(&a, &b).remove(0);
    let top = patch(
        &entry,
        b"\x19\x03\xe8\x00\x01",
        b"\x19\x03\xe8\x1a\xff\xff\xff\xff\x01",
    );
    let report = b.db.apply(&[top]).expect("applies");
    assert_eq!(report.applied, 1, "{report:?}");
    b.platform.set_time(500);
    b.db.update("items", "r1", &record(&json!({ "name": "Green tea" })))
        .expect("a later write still works");
    let history = b.db.history("items", "r1").expect("history");
    assert_eq!(history.last().expect("an entry").time, 1001);
    assert_eq!(name(&b.db, "r1"), Some(Value::from("Green tea")));
}

#[test]
fn a_move_quarantines_transactions_made_under_another_schema_and_their_dependents() {
    let v1 = items(1, &json!({}));
    let v2a = items(2, &json!({ "fields": { "origin": { "type": "string" } } }));
    let v2b = items(2, &json!({ "fields": { "origin": { "type": "integer" } } }));
    let mut a = open(b'A', &[v1.clone(), v2a]);
    let mut b = open(b'B', std::slice::from_ref(&v1));
    a.db.insert(
        "items",
        &record(&json!({ "id": "r1", "name": "Tea", "origin": "Assam" })),
    )
    .expect("insert");
    // B, on version 1, holds no version 2 and takes it in.
    send(&a, &mut b);
    assert_eq!(name(&b.db, "r1"), Some(Value::from("Tea")));
    // B writes after seeing it: its own transaction depends on it.
    b.db.update("items", "r1", &record(&json!({ "price": 2 })))
        .expect("update");
    let old_id = b.db.device_id();
    b.db.migrate(&[v1, v2b]).expect("the move succeeds");
    let reports = b.db.take_quarantine_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!((reports[0].version, reports[0].transactions), (2, 2));
    assert!(reports[0].own);
    assert_ne!(b.db.device_id(), old_id, "a new device id");
    assert!(b.db.get("items", "r1").expect("reads").is_none());
    b.db.check_derived_tables().expect("tables equal the log");
    // Sent again, it is refused.
    let report = b.db.apply(&entries(&a, &b)).expect("applies");
    assert_eq!(report.refused[0].1.kind(), ErrorKind::SchemaMismatch);
}

#[test]
fn history_follows_the_setting_and_restore_writes_an_old_value() {
    let s = items(
        1,
        &json!({ "history": { "changes": 2 },
        "fields": { "stock": { "type": "counter" } } }),
    );
    let mut a = open(b'A', &[s]);
    a.platform.set_time(1000);
    a.db.insert(
        "items",
        &record(&json!({ "id": "r1", "name": "Tea", "stock": 3 })),
    )
    .expect("insert");
    a.platform.set_time(2000);
    a.db.update("items", "r1", &record(&json!({ "name": "Green tea" })))
        .expect("update");
    a.platform.set_time(3000);
    a.db.add("items", "r1", "stock", &Value::Integer(-1))
        .expect("add");
    let history = a.db.history("items", "r1").expect("history");
    assert_eq!(history.len(), 2, "the two latest writes");
    assert_eq!(history[0].kind, HistoryKind::Update);
    assert_eq!(
        history[0].changes["name"],
        HistoryChange::Set(Value::from("Green tea"))
    );
    assert!(matches!(history[1].changes["stock"], HistoryChange::Add(_)));
    assert_eq!(history[1].time, 3000);
    // Restore the insert's name, though it is expired: a new, ordinary write.
    let v3 = items(
        2,
        &json!({ "history": "forever", "fields": { "stock": { "type": "counter" } } }),
    );
    let v1 = items(
        1,
        &json!({ "history": { "changes": 2 },
        "fields": { "stock": { "type": "counter" } } }),
    );
    a.db.migrate(&[v1, v3])
        .expect("history is allowed to change");
    let all = a.db.history("items", "r1").expect("history");
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].kind, HistoryKind::Insert);
    a.platform.set_time(4000);
    a.db.restore("items", "r1", "name", all[0].write)
        .expect("restore");
    assert_eq!(name(&a.db, "r1"), Some(Value::from("Tea")));
    assert_eq!(a.db.history("items", "r1").expect("history").len(), 4);
    assert_eq!(
        a.db.restore("items", "r1", "stock", all[0].write)
            .expect_err("counters cannot be restored")
            .kind(),
        ErrorKind::InvalidValue
    );
    // With history off, an open conflict's values stay readable.
    let off = items(1, &json!({ "history": "off" }));
    let mut b = open(b'B', std::slice::from_ref(&off));
    let mut c = open(b'C', &[off]);
    b.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    sync(&mut b, &mut c);
    b.db.update("items", "r1", &record(&json!({ "name": "Green tea" })))
        .expect("update");
    c.db.update("items", "r1", &record(&json!({ "name": "Black tea" })))
        .expect("update");
    sync(&mut b, &mut c);
    assert_eq!(b.db.history("items", "r1").expect("history"), Vec::new());
    let conflicts =
        b.db.conflicts("items", "r1")
            .expect("reads")
            .expect("exists");
    let field = &conflicts.fields["name"];
    assert_eq!(field.base, Value::from("Tea"));
    assert_eq!(field.versions.len(), 2);
    let record = b.db.get("items", "r1").expect("reads").expect("exists");
    assert_eq!(record.conflicts, Some(conflicts));
}

fn max(input: &CustomInput<'_>) -> Result<Value, String> {
    input
        .versions
        .iter()
        .filter_map(|v| match v.value {
            Value::Number(n) => Some(n),
            _ => None,
        })
        .reduce(f64::max)
        .map(Value::Number)
        .ok_or_else(|| "no numbers".to_owned())
}

#[test]
fn custom_rules_act_as_keep_both_until_registered_or_when_they_fail() {
    let s = items(
        1,
        &json!({ "fields": { "price": { "type": "number", "conflicts": "custom:max" } } }),
    );
    let mut a = open(b'A', std::slice::from_ref(&s));
    let mut b = open(b'B', &[s]);
    a.db.insert("items", &record(&json!({ "id": "r1", "price": 3 })))
        .expect("insert");
    sync(&mut a, &mut b);
    a.db.update("items", "r1", &record(&json!({ "price": 5 })))
        .expect("update");
    b.db.update("items", "r1", &record(&json!({ "price": 4 })))
        .expect("update");
    sync(&mut a, &mut b);
    // Not registered: a conflict, showing the later version.
    let price = |db: &Database| {
        db.get("items", "r1")
            .expect("reads")
            .expect("exists")
            .values["price"]
            .clone()
    };
    assert_eq!(price(&a.db), Value::Number(4.0));
    assert!(
        a.db.get("items", "r1")
            .expect("reads")
            .expect("exists")
            .in_conflict
    );
    // Registered: computed again, the function decides, no conflict.
    a.db.register_rule("max", max).expect("registers");
    assert_eq!(price(&a.db), Value::Number(5.0));
    assert!(
        !a.db
            .get("items", "r1")
            .expect("reads")
            .expect("exists")
            .in_conflict
    );
    a.db.check_derived_tables().expect("tables equal the log");
    // A function that fails: keepBoth, and the failure is reported.
    b.db.register_rule("max", |_: &CustomInput<'_>| Err("broken".to_owned()))
        .expect("registers");
    assert!(
        b.db.get("items", "r1")
            .expect("reads")
            .expect("exists")
            .in_conflict
    );
    let failures = b.db.take_rule_failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(
        (failures[0].field.as_str(), failures[0].rule.as_str()),
        ("price", "custom:max")
    );
    // A value of the wrong type also fails.
    b.db.register_rule("max", |_: &CustomInput<'_>| Ok(Value::from("x")))
        .expect("registers");
    assert!(
        b.db.get("items", "r1")
            .expect("reads")
            .expect("exists")
            .in_conflict
    );
    assert_eq!(b.db.take_rule_failures().len(), 1);
}

#[test]
fn the_base_of_a_field_added_later_is_its_default_of_the_oldest_version() {
    let v1 = items(1, &json!({}));
    let v2 = items(
        2,
        &json!({ "fields": { "size": { "type": "string", "default": "small" } } }),
    );
    let v3 = items(
        3,
        &json!({ "fields": { "size": { "type": "string", "default": "large" } } }),
    );
    let mut a = open(b'A', std::slice::from_ref(&v1));
    let mut b = open(b'B', std::slice::from_ref(&v1));
    a.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    sync(&mut a, &mut b);
    a.db.migrate(&[v1.clone(), v2.clone()]).expect("moves");
    b.db.migrate(&[v1.clone(), v2.clone()]).expect("moves");
    assert_eq!(
        a.db.get("items", "r1")
            .expect("reads")
            .expect("exists")
            .values["size"],
        Value::from("small")
    );
    a.db.update("items", "r1", &record(&json!({ "size": "medium" })))
        .expect("update");
    b.db.update("items", "r1", &record(&json!({ "size": "tiny" })))
        .expect("update");
    sync(&mut a, &mut b);
    let base = |db: &Database| {
        db.conflicts("items", "r1")
            .expect("reads")
            .expect("exists")
            .fields["size"]
            .base
            .clone()
    };
    assert_eq!(base(&a.db), Value::from("small"));
    // A later default does not change the base of a conflict made before it.
    a.db.migrate(&[v1, v2, v3]).expect("moves");
    assert_eq!(base(&a.db), Value::from("small"));
    a.db.check_derived_tables().expect("tables equal the log");
}

#[test]
fn resolving_needs_an_open_conflict() {
    let s = items(
        1,
        &json!({ "fields": { "price": { "type": "number", "conflicts": "lastWins" } } }),
    );
    let mut a = open(b'A', std::slice::from_ref(&s));
    let mut b = open(b'B', &[s]);
    a.db.insert(
        "items",
        &record(&json!({ "id": "r1", "name": "Tea", "price": 1 })),
    )
    .expect("insert");
    sync(&mut a, &mut b);
    a.db.update("items", "r1", &record(&json!({ "name": "A", "price": 2 })))
        .expect("update");
    b.db.update("items", "r1", &record(&json!({ "name": "B", "price": 3 })))
        .expect("update");
    sync(&mut a, &mut b);
    let kind = |r: cairndb_core::Result<()>| r.expect_err("fails").kind();
    // lastWins never conflicts.
    assert_eq!(
        kind(a.db.resolve("items", "r1", "price", &Value::Integer(9))),
        ErrorKind::NoConflict
    );
    assert_eq!(
        kind(a.db.resolve_delete("items", "r1", true)),
        ErrorKind::NoConflict
    );
    assert_eq!(
        kind(a.db.resolve("items", "missing", "name", &Value::from("x"))),
        ErrorKind::NoConflict
    );
    // Resolving with null unsets the field and closes the conflict on both devices.
    a.db.resolve("items", "r1", "name", &Value::Null)
        .expect("resolves");
    sync(&mut a, &mut b);
    for db in [&a.db, &b.db] {
        let r = db.get("items", "r1").expect("reads").expect("exists");
        assert!(!r.in_conflict);
        assert!(!r.values.contains_key("name"));
        assert_eq!(
            db.history("items", "r1")
                .expect("history")
                .last()
                .expect("an entry")
                .kind,
            HistoryKind::Resolve
        );
    }
}

#[test]
fn the_delete_rule_is_chosen_from_the_competing_writes() {
    // A deletes under deleteWins (version 2); B edits under version 1 (keepBoth): keepBoth wins.
    let v1 = items(1, &json!({}));
    let v2 = items(2, &json!({ "onDelete": "deleteWins" }));
    let mut a = open(b'A', std::slice::from_ref(&v1));
    let mut b = open(b'B', std::slice::from_ref(&v1));
    a.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    sync(&mut a, &mut b);
    a.db.migrate(&[v1.clone(), v2.clone()]).expect("moves");
    a.db.delete("items", "r1").expect("delete");
    b.db.update("items", "r1", &record(&json!({ "name": "Black tea" })))
        .expect("update");
    sync(&mut a, &mut b);
    for db in [&a.db, &b.db] {
        let conflicts = db.conflicts("items", "r1").expect("reads").expect("kept");
        assert_eq!(
            conflicts.delete.expect("a delete conflict").deletes.len(),
            1
        );
    }
    // Once both are on version 2, a delete and an edit: the record stays deleted.
    b.db.migrate(&[v1, v2]).expect("moves");
    b.db.resolve_delete("items", "r1", true).expect("keeps");
    sync(&mut a, &mut b);
    a.db.delete("items", "r1").expect("delete");
    b.db.update("items", "r1", &record(&json!({ "name": "Assam" })))
        .expect("update");
    sync(&mut a, &mut b);
    assert!(a.db.get("items", "r1").expect("reads").is_none());
    assert!(b.db.get("items", "r1").expect("reads").is_none());
}

/// The schema hash in an entry: its only 32-byte string (CBOR head 0x58 0x20).
fn hash_at(bytes: &[u8]) -> usize {
    bytes
        .windows(2)
        .position(|w| w == [0x58, 0x20])
        .expect("an entry holds its schema hash")
        + 2
}

#[test]
fn a_move_quarantines_received_writes_to_a_collection_it_makes_local_only() {
    let v1 = items(1, &json!({}));
    let with_notes = |local: bool| {
        let mut json = serde_json::to_value(json!({ "version": 2, "collections": {
            "notes": { "primaryKey": "id", "local": local,
                       "fields": { "id": { "type": "string" }, "text": { "type": "string" } } }
        } }))
        .expect("json");
        json["collections"]["items"] = json!({ "primaryKey": "id", "fields": {
            "id": { "type": "string" }, "name": { "type": "string" }, "price": { "type": "number" }
        } });
        schema(&json)
    };
    // A faulty peer writes to `notes` under its own id, on a schema where `notes` syncs.
    let mut a = open(b'A', &[v1.clone(), with_notes(false)]);
    a.db.insert("notes", &record(&json!({ "id": "n1", "text": "private" })))
        .expect("insert");
    // C runs the real version 2, where `notes` is local-only; its entry gives that hash.
    let mut c = open(b'C', &[v1.clone(), with_notes(true)]);
    c.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    let real = c.db.entries_since(&BTreeMap::new()).expect("entries")[0]
        .clone()
        .into_bytes();
    let real_hash = &real[hash_at(&real)..hash_at(&real) + 32];
    let mut forged = a.db.entries_since(&BTreeMap::new()).expect("entries")[0]
        .clone()
        .into_bytes();
    let at = hash_at(&forged);
    forged[at..at + 32].copy_from_slice(real_hash);
    // B, on version 1, cannot check a collection it does not know yet, and takes it in.
    let mut b = open(b'B', std::slice::from_ref(&v1));
    let report = b.db.apply(&[Entry::from_bytes(forged)]).expect("applies");
    assert!(report.refused.is_empty(), "{report:?}");
    b.db.migrate(&[v1, with_notes(true)])
        .expect("the move succeeds");
    let reports = b.db.take_quarantine_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!((reports[0].version, reports[0].transactions), (2, 1));
    assert!(!reports[0].own);
    assert!(b.db.get("notes", "n1").expect("reads").is_none());
    b.db.check_derived_tables().expect("tables equal the log");
}
