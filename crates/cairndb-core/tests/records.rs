//! Records on one device: inserting, changing, deleting and reading them in transactions, the
//! change log they leave, schema changes, and every error these can give.

#![allow(
    clippy::too_many_lines,
    clippy::type_complexity,
    reason = "tests read whole log rows and check many cases in a row"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use cairndb_core::{Database, Decimal, ErrorKind, Location, Platform, Schema, TestPlatform, Value};
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};

fn schema(json: &Json) -> Schema {
    Schema::from_json(json).unwrap_or_else(|e| panic!("schema refused: {e}"))
}

fn items_schema(version: u32, fields: &Json) -> Schema {
    schema(
        &json!({ "version": version, "collections": { "items": { "primaryKey": "id", "fields": fields } } }),
    )
}

fn full_fields() -> Json {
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

fn record(json: &Json) -> BTreeMap<String, Value> {
    match Value::from_json(json) {
        Value::Object(map) => map,
        _ => panic!("a record is an object"),
    }
}

fn open(schemas: &[Schema]) -> (Database, Arc<TestPlatform>) {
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

fn open_full() -> (Database, Arc<TestPlatform>) {
    open(&[items_schema(1, &full_fields())])
}

fn values(db: &Database, key: &str) -> Option<BTreeMap<String, Value>> {
    db.get("items", key).expect("reads").map(|r| r.values)
}

fn kind<T: std::fmt::Debug>(result: cairndb_core::Result<T>) -> ErrorKind {
    result.expect_err("should fail").kind()
}

fn temp_file(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cairndb-core-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir.join("db.sqlite")
}

fn sql(path: &PathBuf) -> rusqlite::Connection {
    rusqlite::Connection::open(path).expect("opens with SQLite")
}

#[test]
fn insert_and_read_every_type() {
    let (mut db, _) = open_full();
    let key = db
        .insert(
            "items",
            &record(&json!({
                "id": "r1", "name": "Tea", "price": 2.5, "seen": 1_700_000_000_000_i64, "ok": true,
                "list": [3, 1, 3], "tags": ["b", "a", "b"], "stock": 12, "money": "10.5",
                "address": { "city": "Leeds", "geo": { "lat": 53.8 } }
            })),
        )
        .unwrap();
    assert_eq!(key, "r1");
    let mut data = record(&json!({}));
    data.insert("data".into(), Value::Bytes(vec![0, 1, 255]));
    db.update("items", "r1", &data).unwrap();
    let got = values(&db, "r1").unwrap();
    let expected = BTreeMap::from([
        ("id".to_owned(), Value::from("r1")),
        ("name".to_owned(), Value::from("Tea")),
        ("price".to_owned(), Value::Number(2.5)),
        ("qty".to_owned(), Value::Integer(1)),
        ("seen".to_owned(), Value::Integer(1_700_000_000_000)),
        ("ok".to_owned(), Value::Bool(true)),
        ("data".to_owned(), Value::Bytes(vec![0, 1, 255])),
        (
            "list".to_owned(),
            Value::Array(vec![
                Value::Integer(3),
                Value::Integer(1),
                Value::Integer(3),
            ]),
        ),
        (
            "tags".to_owned(),
            Value::Array(vec![Value::from("a"), Value::from("b")]),
        ),
        (
            "stock".to_owned(),
            Value::Decimal(Decimal::new(12, 0).unwrap()),
        ),
        (
            "money".to_owned(),
            Value::Decimal(Decimal::new(1050, 2).unwrap()),
        ),
        (
            "address".to_owned(),
            Value::Object(BTreeMap::from([
                ("city".to_owned(), Value::from("Leeds")),
                (
                    "geo".to_owned(),
                    Value::Object(BTreeMap::from([("lat".to_owned(), Value::Number(53.8))])),
                ),
            ])),
        ),
    ]);
    assert_eq!(got, expected);
    db.check_derived_tables().unwrap();
}

#[test]
fn unset_fields_are_left_out_and_counters_and_sets_always_read() {
    let (mut db, _) = open_full();
    db.insert(
        "items",
        &record(&json!({ "id": "r1", "name": "Tea", "price": null })),
    )
    .unwrap();
    let got = values(&db, "r1").unwrap();
    assert_eq!(
        got.keys().collect::<Vec<_>>(),
        ["id", "money", "name", "qty", "stock", "tags"]
    );
    assert_eq!(got["tags"], Value::Array(vec![]));
    assert_eq!(
        got["money"].clone(),
        Value::Decimal(Decimal::new(0, 2).unwrap())
    );
    assert_eq!(
        got["money"].clone(),
        Value::Decimal(Decimal::parse("0.00").unwrap())
    );
}

#[test]
fn generated_keys_are_uuid_v7() {
    let (mut db, platform) = open_full();
    platform.set_time(0x0193_b0d2_8f4e);
    let key = db
        .insert("items", &record(&json!({ "name": "Tea" })))
        .unwrap();
    assert_eq!(key.len(), 36);
    assert!(key.starts_with("0193b0d2-8f4e-7"), "{key}");
    assert!(
        matches!(key.as_bytes()[19], b'8' | b'9' | b'a' | b'b'),
        "{key}"
    );
    assert!(
        key.bytes()
            .all(|b| b == b'-' || b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
    let other = db
        .insert("items", &record(&json!({ "name": "Tea" })))
        .unwrap();
    assert_ne!(key, other);
    assert_eq!(values(&db, &key).unwrap()["id"], Value::String(key.clone()));
}

#[test]
fn update_sets_unsets_and_reaches_nested_fields() {
    let (mut db, _) = open_full();
    db.insert(
        "items",
        &record(&json!({ "id": "r1", "name": "Tea", "price": 2.0,
        "address": { "city": "Leeds", "geo": { "lat": 1.5 } } })),
    )
    .unwrap();
    db.update(
        "items",
        "r1",
        &record(&json!({ "price": null, "address.city": "York", "qty": 7 })),
    )
    .unwrap();
    let got = values(&db, "r1").unwrap();
    assert!(!got.contains_key("price"));
    assert_eq!(got["qty"], Value::Integer(7));
    assert_eq!(
        got["address"],
        Value::Object(BTreeMap::from([
            ("city".to_owned(), Value::from("York")),
            (
                "geo".to_owned(),
                Value::Object(BTreeMap::from([("lat".to_owned(), Value::Number(1.5))]))
            ),
        ]))
    );
    // An object value sets the nested fields it lists; null unsets every field inside.
    db.update(
        "items",
        "r1",
        &record(&json!({ "address": { "geo": { "lat": 2 } } })),
    )
    .unwrap();
    assert_eq!(
        values(&db, "r1").unwrap()["address"],
        Value::Object(BTreeMap::from([
            ("city".to_owned(), Value::from("York")),
            (
                "geo".to_owned(),
                Value::Object(BTreeMap::from([("lat".to_owned(), Value::Number(2.0))]))
            ),
        ]))
    );
    db.update("items", "r1", &record(&json!({ "address": null })))
        .unwrap();
    assert!(!values(&db, "r1").unwrap().contains_key("address"));
    db.check_derived_tables().unwrap();
}

#[test]
fn counters_add_exactly_and_sets_add_and_remove() {
    let (mut db, _) = open_full();
    db.insert(
        "items",
        &record(&json!({ "id": "r1", "name": "Tea", "money": "1.05", "tags": ["x"] })),
    )
    .unwrap();
    db.add("items", "r1", "money", &Value::from("-0.10"))
        .unwrap();
    db.add("items", "r1", "money", &Value::Integer(2)).unwrap();
    db.add("items", "r1", "stock", &Value::Integer(-3)).unwrap();
    db.set_add("items", "r1", "tags", &Value::from("a"))
        .unwrap();
    db.set_add("items", "r1", "tags", &Value::from("a"))
        .unwrap();
    db.set_remove("items", "r1", "tags", &Value::from("x"))
        .unwrap();
    db.set_remove("items", "r1", "tags", &Value::from("not there"))
        .unwrap();
    let got = values(&db, "r1").unwrap();
    assert_eq!(
        got["money"],
        Value::Decimal(Decimal::parse("2.95").unwrap())
    );
    assert_eq!(got["stock"], Value::Decimal(Decimal::new(-3, 0).unwrap()));
    assert_eq!(got["tags"], Value::Array(vec![Value::from("a")]));
    db.check_derived_tables().unwrap();
}

#[test]
fn sets_of_integers_sort_by_value_and_strings_by_bytes() {
    let (mut db, _) = open(&[items_schema(
        1,
        &json!({ "id": { "type": "string" },
        "n": { "type": "array", "items": "integer", "conflicts": "set" },
        "s": { "type": "array", "items": "string", "conflicts": "set" } }),
    )]);
    db.insert(
        "items",
        &record(&json!({ "id": "r1", "n": [10, -2, 3], "s": ["é", "z", "Z", "a"] })),
    )
    .unwrap();
    let got = values(&db, "r1").unwrap();
    assert_eq!(
        got["n"],
        Value::Array(vec![
            Value::Integer(-2),
            Value::Integer(3),
            Value::Integer(10)
        ])
    );
    assert_eq!(
        got["s"],
        Value::Array(["Z", "a", "z", "é"].map(Value::from).to_vec())
    );
}

#[test]
fn delete_hides_the_record_and_a_new_insert_starts_a_new_life() {
    let (mut db, _) = open_full();
    db.insert(
        "items",
        &record(&json!({ "id": "r1", "name": "Tea", "stock": 5, "tags": ["a"], "price": 3 })),
    )
    .unwrap();
    db.add("items", "r1", "stock", &Value::Integer(2)).unwrap();
    db.delete("items", "r1").unwrap();
    assert_eq!(values(&db, "r1"), None);
    db.check_derived_tables().unwrap();
    db.insert(
        "items",
        &record(&json!({ "id": "r1", "name": "Coffee", "stock": 1 })),
    )
    .unwrap();
    let got = values(&db, "r1").unwrap();
    assert_eq!(got["stock"], Value::Decimal(Decimal::new(1, 0).unwrap()));
    assert_eq!(got["tags"], Value::Array(vec![]));
    assert!(!got.contains_key("price"));
    db.check_derived_tables().unwrap();
}

#[test]
fn a_failed_write_rolls_back_the_whole_transaction() {
    let (mut db, _) = open_full();
    db.insert("items", &record(&json!({ "id": "r0", "name": "Tea" })))
        .unwrap();
    let before = db.version_vector().unwrap();
    let result = db.write(|tx| {
        tx.insert("items", &record(&json!({ "id": "r1", "name": "A" })))?;
        tx.update("items", "r0", &record(&json!({ "name": "B" })))?;
        tx.add("items", "r0", "stock", &Value::Integer(4))?;
        tx.insert("items", &record(&json!({ "id": "r0", "name": "again" })))
    });
    assert_eq!(kind(result), ErrorKind::Exists);
    assert_eq!(values(&db, "r1"), None);
    let r0 = values(&db, "r0").unwrap();
    assert_eq!(r0["name"], Value::from("Tea"));
    assert_eq!(r0["stock"], Value::Decimal(Decimal::new(0, 0).unwrap()));
    assert_eq!(db.version_vector().unwrap(), before);
    db.check_derived_tables().unwrap();
    // A later transaction sees the earlier writes of its own transaction.
    db.write(|tx| {
        tx.insert("items", &record(&json!({ "id": "r2", "name": "A" })))?;
        tx.update("items", "r2", &record(&json!({ "name": "B" })))?;
        tx.delete("items", "r2")?;
        tx.insert("items", &record(&json!({ "id": "r2", "name": "C" })))?;
        Ok(())
    })
    .unwrap();
    assert_eq!(values(&db, "r2").unwrap()["name"], Value::from("C"));
    db.check_derived_tables().unwrap();
}

#[test]
fn errors_have_the_spec_names() {
    let (mut db, _) = open_full();
    db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .unwrap();
    let insert = |db: &mut Database, json: Json| db.insert("items", &record(&json));
    let update = |db: &mut Database, json: Json| db.update("items", "r1", &record(&json));
    let invalid = ErrorKind::InvalidValue;
    assert_eq!(
        kind(insert(&mut db, json!({ "id": "x", "name": 5 }))),
        invalid
    );
    assert_eq!(
        kind(insert(&mut db, json!({ "id": "x", "name": "a\u{0}b" }))),
        invalid
    );
    assert_eq!(
        kind(insert(
            &mut db,
            json!({ "id": "x", "name": "A", "colour": "red" })
        )),
        invalid
    );
    assert_eq!(
        kind(insert(
            &mut db,
            json!({ "id": "x", "name": "A", "qty": 1.5 })
        )),
        invalid
    );
    assert_eq!(
        kind(insert(
            &mut db,
            json!({ "id": "x", "name": "A", "qty": "1" })
        )),
        invalid
    );
    assert_eq!(
        kind(insert(
            &mut db,
            json!({ "id": "x", "name": "A", "list": [1, "2"] })
        )),
        invalid
    );
    assert_eq!(
        kind(insert(
            &mut db,
            json!({ "id": "x", "name": "A", "tags": [1] })
        )),
        invalid
    );
    assert_eq!(
        kind(insert(
            &mut db,
            json!({ "id": "x", "name": "A", "money": "1.234" })
        )),
        invalid
    );
    assert_eq!(
        kind(insert(
            &mut db,
            json!({ "id": "x", "name": "A", "stock": null })
        )),
        invalid
    );
    assert_eq!(
        kind(insert(
            &mut db,
            json!({ "id": "x", "name": "A", "address": "Leeds" })
        )),
        invalid
    );
    assert_eq!(
        kind(insert(&mut db, json!({ "id": "", "name": "A" }))),
        invalid
    );
    assert_eq!(
        kind(insert(
            &mut db,
            json!({ "id": "k".repeat(513), "name": "A" })
        )),
        invalid
    );
    assert_eq!(
        kind(insert(&mut db, json!({ "id": 5, "name": "A" }))),
        invalid
    );
    assert_eq!(
        kind(insert(
            &mut db,
            json!({ "id": "x", "name": "s".repeat((1 << 20) + 1) })
        )),
        invalid
    );
    assert!(insert(&mut db, json!({ "id": "k".repeat(512), "name": "A" })).is_ok());
    let mut nan = record(&json!({ "id": "x", "name": "A" }));
    nan.insert("price".into(), Value::Number(f64::NAN));
    assert_eq!(kind(db.insert("items", &nan)), invalid);
    let mut big = record(&json!({ "id": "x", "name": "A" }));
    big.insert("price".into(), Value::Integer((1 << 53) + 1));
    assert_eq!(kind(db.insert("items", &big)), invalid);
    assert_eq!(
        kind(db.insert("nothing", &record(&json!({ "id": "x" })))),
        invalid
    );
    assert_eq!(kind(update(&mut db, json!({ "stock": 1 }))), invalid);
    assert_eq!(kind(update(&mut db, json!({ "tags": ["a"] }))), invalid);
    assert_eq!(kind(update(&mut db, json!({ "id": "r2" }))), invalid);
    assert_eq!(kind(update(&mut db, json!({}))), invalid);
    assert_eq!(
        kind(update(
            &mut db,
            json!({ "address": { "city": "A" }, "address.city": "B" })
        )),
        invalid
    );
    assert_eq!(
        kind(db.add("items", "r1", "name", &Value::Integer(1))),
        invalid
    );
    assert_eq!(
        kind(db.add("items", "r1", "money", &Value::from("0.001"))),
        invalid
    );
    assert_eq!(
        kind(db.set_add("items", "r1", "list", &Value::Integer(1))),
        invalid
    );
    assert_eq!(
        kind(db.set_add("items", "r1", "tags", &Value::Integer(1))),
        invalid
    );

    assert_eq!(
        kind(insert(&mut db, json!({ "id": "x" }))),
        ErrorKind::Required
    );
    assert_eq!(
        kind(insert(&mut db, json!({ "id": "x", "name": null }))),
        ErrorKind::Required
    );
    assert_eq!(
        kind(update(&mut db, json!({ "name": null }))),
        ErrorKind::Required
    );

    assert_eq!(
        kind(insert(&mut db, json!({ "id": "r1", "name": "A" }))),
        ErrorKind::Exists
    );

    assert_eq!(
        kind(db.update("items", "nope", &record(&json!({ "name": "A" })))),
        ErrorKind::NotFound
    );
    assert_eq!(kind(db.delete("items", "nope")), ErrorKind::NotFound);
    assert_eq!(
        kind(db.add("items", "nope", "stock", &Value::Integer(1))),
        ErrorKind::NotFound
    );
    assert_eq!(
        kind(db.set_add("items", "nope", "tags", &Value::from("a"))),
        ErrorKind::NotFound
    );

    db.add("items", "r1", "stock", &Value::Integer(i64::MAX))
        .unwrap();
    assert_eq!(
        kind(db.add("items", "r1", "stock", &Value::Integer(1))),
        ErrorKind::CounterOverflow
    );
    db.add("items", "r1", "stock", &Value::Integer(i64::MIN))
        .unwrap();
    assert_eq!(
        values(&db, "r1").unwrap()["stock"],
        Value::Decimal(Decimal::new(-1, 0).unwrap())
    );
    assert_eq!(
        kind(insert(
            &mut db,
            json!({ "id": "y", "name": "A", "money": i64::MAX })
        )),
        ErrorKind::InvalidValue,
        "an amount that does not fit 64 bits in units of the scale is not a valid value"
    );
    db.check_derived_tables().unwrap();
}

#[test]
fn text_fields_are_refused_as_not_supported() {
    let json = json!({ "version": 1, "collections": { "notes": { "primaryKey": "id", "fields": {
        "id": { "type": "string" }, "body": { "type": "text" } } } } });
    let error = Schema::from_json(&json).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotSupported);
    assert_eq!(error.name(), "notSupported");
}

#[test]
fn database_names_are_checked() {
    let schemas = [items_schema(1, &json!({ "id": { "type": "string" } }))];
    for name in ["", "Shop", "1shop", "shop!", &"a".repeat(65)] {
        let result = Database::open(
            Location::Memory,
            name,
            &schemas,
            Box::new(TestPlatform::new(0, 1)),
        );
        assert_eq!(kind(result), ErrorKind::InvalidValue, "{name}");
    }
    assert!(
        Database::open(
            Location::Memory,
            "my-shop_2",
            &schemas,
            Box::new(TestPlatform::new(0, 1))
        )
        .is_ok()
    );
}

/// The change log of one transaction, checked byte by byte against `spec/storage.md`.
#[test]
fn the_log_holds_each_transaction_as_the_spec_lays_it_out() {
    let path = temp_file("log");
    let platform = Arc::new(TestPlatform::new(5_000, 1));
    let s = schema(
        &json!({ "version": 1, "collections": { "c": { "primaryKey": "id", "fields": {
        "id": { "type": "string" }, "n": { "type": "number" }, "k": { "type": "counter" } } } } }),
    );
    let mut db = Database::open(
        Location::File(&path),
        "test",
        &[s],
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    let device = db.device_id();
    db.write(|tx| {
        tx.insert("c", &record(&json!({ "id": "r1", "n": 1.5 })))?;
        tx.add("c", "r1", "k", &Value::Integer(-2))?;
        Ok(())
    })
    .unwrap();
    db.close().unwrap();

    let conn = sql(&path);
    let (first, last, saw, version, hash, digest): (i64, i64, Vec<u8>, i64, Vec<u8>, Vec<u8>) =
        conn.query_row(
            "SELECT first, last, saw, schema, hash, digest FROM cairn_transactions",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!((first, last, version), (1, 2, 1));
    assert_eq!(
        saw,
        [0xa0],
        "a device that holds no other device's writes saw nothing"
    );
    let canonical = r#"{"collections":{"c":{"fields":{"id":{"type":"string"},"k":{"required":false,"rule":"counter","scale":0,"type":"counter"},"n":{"required":false,"rule":"keepBoth","type":"number"}},"onDelete":"keepBoth","primaryKey":"id"}},"version":1}"#;
    assert_eq!(hash, Sha256::digest(canonical.as_bytes()).to_vec());
    let writes: Vec<(i64, i64, i64, i64, i64, String, i64)> = conn
        .prepare("SELECT number, wall, count, kind, collection, key, onDelete FROM cairn_writes ORDER BY number")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        writes,
        [
            (1, 5_000, 0, 1, 1, "r1".into(), 1),
            (2, 5_000, 1, 2, 1, "r1".into(), 1)
        ]
    );
    let changes: Vec<(i64, i64, i64, Option<i64>, Vec<u8>)> = conn
        .prepare("SELECT number, field, op, rule, value FROM cairn_changes ORDER BY number, field")
        .unwrap()
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    // Field ids: id 1, k 2, n 3. The insert has no change for a counter starting at 0.
    assert_eq!(
        changes,
        [
            (1, 3, 1, Some(1), vec![0xf9, 0x3e, 0x00]),
            (2, 2, 2, None, vec![0x21])
        ]
    );

    // The canonical encoding, built by hand: [device, first, saw, schema, hash, writes].
    let mut body = vec![0x86, 0x50];
    body.extend_from_slice(&device);
    body.extend_from_slice(&[0x01, 0xa0, 0x01, 0x58, 0x20]);
    body.extend_from_slice(&hash);
    body.push(0x82);
    // [wall, count, kind, collection, key, onDelete, changes]; 5000 is 0x19 0x13 0x88.
    body.extend_from_slice(&[
        0x87, 0x19, 0x13, 0x88, 0x00, 0x01, 0x01, 0x62, b'r', b'1', 0x01, 0x81,
    ]);
    body.extend_from_slice(&[0x84, 0x03, 0x01, 0x68]);
    body.extend_from_slice(b"keepBoth");
    body.extend_from_slice(&[0xf9, 0x3e, 0x00]);
    body.extend_from_slice(&[
        0x87, 0x19, 0x13, 0x88, 0x01, 0x02, 0x01, 0x62, b'r', b'1', 0x01, 0x81,
    ]);
    body.extend_from_slice(&[0x84, 0x02, 0x02, 0xf6, 0x21]);
    assert_eq!(digest, Sha256::digest(&body).to_vec());

    let held: i64 = conn
        .query_row(
            "SELECT held FROM cairn_devices WHERE id = ?1",
            [device.to_vec()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(held, 2);
    assert_eq!(platform.load_write_number(&device).unwrap(), Some(2));
    let total: Vec<u8> = conn
        .query_row("SELECT f2 FROM cairn_c1", [], |r| r.get(0))
        .unwrap();
    let mut expected = (-2i128).to_be_bytes();
    expected[0] ^= 0x80;
    assert_eq!(total, expected);
}

#[test]
fn the_clock_never_goes_back() {
    let path = temp_file("clock");
    let platform = Arc::new(TestPlatform::new(5_000, 1));
    let s = items_schema(1, &json!({ "id": { "type": "string" } }));
    let mut db = Database::open(
        Location::File(&path),
        "test",
        std::slice::from_ref(&s),
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    db.insert("items", &record(&json!({ "id": "a" }))).unwrap();
    platform.set_time(4_000);
    db.insert("items", &record(&json!({ "id": "b" }))).unwrap();
    db.close().unwrap();
    let mut db = Database::open(
        Location::File(&path),
        "test",
        &[s],
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    db.insert("items", &record(&json!({ "id": "c" }))).unwrap();
    platform.set_time(6_000);
    db.insert("items", &record(&json!({ "id": "d" }))).unwrap();
    db.close().unwrap();
    let readings: Vec<(i64, i64)> = sql(&path)
        .prepare("SELECT wall, count FROM cairn_writes ORDER BY number")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(readings, [(5_000, 0), (5_000, 1), (5_000, 2), (6_000, 0)]);
}

#[test]
fn a_file_database_reopens_with_its_data_and_device() {
    let path = temp_file("reopen");
    let platform = Arc::new(TestPlatform::new(1_000, 1));
    let schemas = [items_schema(1, &full_fields())];
    let mut db = Database::open(
        Location::File(&path),
        "test",
        &schemas,
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    let device = db.device_id();
    db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .unwrap();
    db.close().unwrap();
    let mut db = Database::open(
        Location::File(&path),
        "test",
        &schemas,
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    assert_eq!(db.device_id(), device);
    assert_eq!(values(&db, "r1").unwrap()["name"], Value::from("Tea"));
    db.insert("items", &record(&json!({ "id": "r2", "name": "Coffee" })))
        .unwrap();
    assert_eq!(db.version_vector().unwrap(), BTreeMap::from([(device, 2)]));
    db.close().unwrap();
    let journal: String = sql(&path)
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(journal, "wal");
}

#[test]
fn a_copied_database_takes_a_new_device_id() {
    let path = temp_file("copied");
    let platform = Arc::new(TestPlatform::new(1_000, 1));
    let schemas = [items_schema(
        1,
        &json!({ "id": { "type": "string" }, "n": { "type": "counter" } }),
    )];
    let mut db = Database::open(
        Location::File(&path),
        "test",
        &schemas,
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    let old = db.device_id();
    db.insert("items", &record(&json!({ "id": "r1", "n": 2 })))
        .unwrap();
    db.close().unwrap();
    // On the machine it was copied to there is no record of the device's write numbers.
    platform.forget_write_numbers();
    let mut db = Database::open(
        Location::File(&path),
        "test",
        &schemas,
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    let new = db.device_id();
    assert_ne!(new, old);
    db.add("items", "r1", "n", &Value::Integer(3)).unwrap();
    assert_eq!(
        db.version_vector().unwrap(),
        BTreeMap::from([(old, 1), (new, 1)])
    );
    assert_eq!(
        values(&db, "r1").unwrap()["n"],
        Value::Decimal(Decimal::new(5, 0).unwrap())
    );
    db.check_derived_tables().unwrap();
    db.close().unwrap();
    // A record ahead of the file (a crash between recording and committing) also counts.
    platform.store_write_number(&new, 9).unwrap();
    let db = Database::open(
        Location::File(&path),
        "test",
        &schemas,
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    assert_ne!(db.device_id(), new);
    db.close().unwrap();
    let txn_saw: Vec<u8> = sql(&path)
        .query_row(
            "SELECT saw FROM cairn_transactions
             WHERE first = 1 AND dev = (SELECT dev FROM cairn_devices WHERE id = ?1)",
            [new.to_vec()],
            |r| r.get(0),
        )
        .unwrap();
    let mut expected = vec![0xa1, 0x50];
    expected.extend_from_slice(&old);
    expected.push(0x01);
    assert_eq!(
        txn_saw, expected,
        "the new device's first transaction saw the old id's write"
    );
}

struct FailingPlatform(TestPlatform);

impl Platform for FailingPlatform {
    fn now(&self) -> i64 {
        self.0.now()
    }
    fn fill_random(&self, bytes: &mut [u8]) -> cairndb_core::Result<()> {
        self.0.fill_random(bytes)
    }
    fn load_write_number(
        &self,
        device: &cairndb_core::DeviceId,
    ) -> cairndb_core::Result<Option<u64>> {
        self.0.load_write_number(device)
    }
    fn store_write_number(
        &self,
        device: &cairndb_core::DeviceId,
        number: u64,
    ) -> cairndb_core::Result<()> {
        if number > 0 {
            return Err(cairndb_core::Error::new(
                ErrorKind::Storage,
                "the disk is full",
            ));
        }
        self.0.store_write_number(device, number)
    }
    fn compare_and_set_write_number(
        &self,
        device: &cairndb_core::DeviceId,
        expected: u64,
        number: u64,
    ) -> cairndb_core::Result<bool> {
        if number > 0 {
            return Err(cairndb_core::Error::new(
                ErrorKind::Storage,
                "the disk is full",
            ));
        }
        self.0
            .compare_and_set_write_number(device, expected, number)
    }
    fn remove_file(&self, path: &std::path::Path) -> cairndb_core::Result<()> {
        self.0.remove_file(path)
    }
    fn file_exists(&self, path: &std::path::Path) -> cairndb_core::Result<bool> {
        self.0.file_exists(path)
    }
}

#[test]
fn a_write_number_that_cannot_be_recorded_rolls_the_transaction_back() {
    let schemas = [items_schema(1, &json!({ "id": { "type": "string" } }))];
    let mut db = Database::open(
        Location::Memory,
        "test",
        &schemas,
        Box::new(FailingPlatform(TestPlatform::new(0, 1))),
    )
    .unwrap();
    assert_eq!(
        kind(db.insert("items", &record(&json!({ "id": "r1" })))),
        ErrorKind::Storage
    );
    assert_eq!(values(&db, "r1"), None);
    assert!(db.version_vector().unwrap().is_empty());
}

#[test]
fn opening_checks_the_list_of_schema_versions() {
    let path = temp_file("versions");
    let platform = Arc::new(TestPlatform::new(0, 1));
    let open_with = |schemas: &[Schema]| {
        Database::open(
            Location::File(&path),
            "test",
            schemas,
            Box::new(Arc::clone(&platform)),
        )
    };
    let v1 = items_schema(1, &json!({ "id": { "type": "string" } }));
    let v2 = items_schema(
        2,
        &json!({ "id": { "type": "string" }, "a": { "type": "string" } }),
    );
    assert_eq!(
        kind(open_with(std::slice::from_ref(&v2))),
        ErrorKind::InvalidSchema
    );
    open_with(&[v1.clone(), v2.clone()])
        .unwrap()
        .close()
        .unwrap();
    assert_eq!(
        kind(open_with(std::slice::from_ref(&v1))),
        ErrorKind::SchemaTooOld
    );
    let v1_changed = items_schema(
        1,
        &json!({ "id": { "type": "string" }, "b": { "type": "string" } }),
    );
    assert_eq!(
        kind(open_with(&[v1_changed, v2.clone()])),
        ErrorKind::SchemaChangeNotAllowed
    );
    let v2_changed = items_schema(
        2,
        &json!({ "id": { "type": "string" }, "a": { "type": "integer" } }),
    );
    assert_eq!(
        kind(open_with(&[v1.clone(), v2_changed])),
        ErrorKind::SchemaChangeNotAllowed
    );
    let v3_refused = items_schema(
        3,
        &json!({ "id": { "type": "string" }, "a": { "type": "integer" } }),
    );
    assert_eq!(
        kind(open_with(&[v1.clone(), v2.clone(), v3_refused])),
        ErrorKind::SchemaChangeNotAllowed
    );
    let db = open_with(&[v1, v2]).unwrap();
    assert_eq!(db.schema_version(), 2);
    db.close().unwrap();
    sql(&path)
        .execute("UPDATE cairn_meta SET value = 3 WHERE name = 'format'", [])
        .unwrap();
    let v1 = items_schema(1, &json!({ "id": { "type": "string" } }));
    let v2 = items_schema(
        2,
        &json!({ "id": { "type": "string" }, "a": { "type": "string" } }),
    );
    assert_eq!(kind(open_with(&[v1, v2])), ErrorKind::FormatTooNew);
}

fn table_names(db_path: &PathBuf) -> Vec<String> {
    sql(db_path)
        .prepare("SELECT name FROM sqlite_master WHERE name GLOB 'cairn_c[0-9]*' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn schema_changes_move_the_tables_and_keep_the_data() {
    let path = temp_file("moves");
    let platform = Arc::new(TestPlatform::new(1_000, 1));
    let v1 = schema(
        &json!({ "version": 1, "collections": { "items": { "primaryKey": "id",
        "indexes": [["name"]],
        "fields": {
            "id": { "type": "string" },
            "name": { "type": "string" },
            "old": { "type": "string" },
            "colour": { "type": "string", "default": "red" }
        } } } }),
    );
    let mut db = Database::open(
        Location::File(&path),
        "test",
        std::slice::from_ref(&v1),
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    db.insert(
        "items",
        &record(&json!({ "id": "r1", "name": "Tea", "old": "x" })),
    )
    .unwrap();
    db.insert(
        "items",
        &record(&json!({ "id": "r2", "name": "Coffee", "colour": "blue" })),
    )
    .unwrap();
    assert_eq!(values(&db, "r1").unwrap()["colour"], Value::from("red"));

    let v2 = schema(&json!({ "version": 2, "collections": {
        "items": { "primaryKey": "id", "indexes": [["title", "size"]], "fields": {
            "id": { "type": "string" },
            "title": { "type": "string", "renamedFrom": "name" },
            "colour": { "type": "string", "default": "green" },
            "size": { "type": "integer", "default": 3, "required": true },
            "n": { "type": "counter", "default": 5 },
            "tags": { "type": "array", "items": "string", "conflicts": "set" }
        } },
        "people": { "primaryKey": "id", "fields": { "id": { "type": "string" } } }
    } }));
    db.migrate(&[v1.clone(), v2.clone()]).unwrap();
    assert_eq!(db.schema_version(), 2);
    db.check_derived_tables().unwrap();
    let r1 = values(&db, "r1").unwrap();
    // Renamed: same value under the new name. Removed: not shown. Added with a default: shown.
    // Default changed: a record whose insert wrote the old default keeps it.
    assert_eq!(r1["title"], Value::from("Tea"));
    assert!(!r1.contains_key("old") && !r1.contains_key("name"));
    assert_eq!(r1["size"], Value::Integer(3));
    assert_eq!(r1["colour"], Value::from("red"));
    assert_eq!(r1["n"], Value::Decimal(Decimal::new(0, 0).unwrap()));
    assert_eq!(r1["tags"], Value::Array(vec![]));
    assert_eq!(values(&db, "r2").unwrap()["colour"], Value::from("blue"));
    assert_eq!(
        kind(db.update("items", "r1", &record(&json!({ "old": "y" })))),
        ErrorKind::InvalidValue
    );
    db.insert("items", &record(&json!({ "id": "r3", "title": "Milk" })))
        .unwrap();
    let r3 = values(&db, "r3").unwrap();
    assert_eq!(
        (r3["colour"].clone(), r3["n"].clone()),
        (
            Value::from("green"),
            Value::Decimal(Decimal::new(5, 0).unwrap())
        )
    );
    db.insert("people", &record(&json!({ "id": "p1" })))
        .unwrap();

    // Version 3 changes the default of `size`, which r1 and r2 never wrote.
    let v3 = schema(&json!({ "version": 3, "collections": {
        "items": { "primaryKey": "id", "fields": {
            "id": { "type": "string" },
            "title": { "type": "string" },
            "colour": { "type": "string", "default": "green" },
            "size": { "type": "integer", "default": 4 },
            "n": { "type": "counter" },
            "tags": { "type": "array", "items": "string", "conflicts": "set" }
        } }
    } }));
    db.close().unwrap();
    assert_eq!(
        table_names(&path),
        ["cairn_c1", "cairn_c1_i_3_6", "cairn_c2"],
        "v2 replaces the index on name (field 3) with one on title (still field 3) and size (6)"
    );
    let mut db = Database::open(
        Location::File(&path),
        "test",
        &[v1, v2, v3],
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    assert_eq!(values(&db, "r1").unwrap()["size"], Value::Integer(4));
    assert_eq!(
        values(&db, "r3").unwrap()["size"],
        Value::Integer(3),
        "r3's insert wrote the old default"
    );
    assert_eq!(
        kind(db.insert("people", &record(&json!({ "id": "p2" })))),
        ErrorKind::InvalidValue
    );
    db.check_derived_tables().unwrap();
    db.close().unwrap();
    assert_eq!(
        table_names(&path),
        ["cairn_c1", "cairn_c2"],
        "v3 drops the index and keeps the removed table"
    );
    let fields: Vec<(i64, String, i64, Option<i64>)> = sql(&path)
        .prepare("SELECT field, path, added, removed FROM cairn_fields WHERE collection = 1 ORDER BY field")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        fields,
        [
            (1, "colour".into(), 1, None),
            (2, "id".into(), 1, None),
            (3, "title".into(), 1, None),
            (4, "old".into(), 1, Some(2)),
            (5, "n".into(), 2, None),
            (6, "size".into(), 2, None),
            (7, "tags".into(), 2, None),
        ]
    );
    let collections: Vec<(i64, String, i64, Option<i64>)> = sql(&path)
        .prepare(
            "SELECT collection, name, added, removed FROM cairn_collections ORDER BY collection",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        collections,
        [
            (1, "items".into(), 1, None),
            (2, "people".into(), 2, Some(3))
        ]
    );
}

/// Random transactions over every type, some failing part way; after each the record tables
/// must equal what the log gives, and a failed transaction must change nothing.
#[test]
fn random_transactions_keep_the_tables_equal_to_the_log() {
    let (mut db, platform) = open_full();
    let mut state: u64 = 0x5eed;
    let mut next = |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };
    let keys = ["a", "b", "c", "d"];
    let mut committed = 0;
    for round in 0..400 {
        platform.set_time(1_000 + i64::try_from(next(50)).unwrap() * 10);
        let writes: Vec<(u64, &str, u64)> = (0..=next(3))
            .map(|_| (next(9), keys[usize::try_from(next(4)).unwrap()], next(1000)))
            .collect();
        let before: Vec<_> = keys.iter().map(|k| values(&db, k)).collect();
        let result = db.write(|tx| {
            for &(op, key, n) in &writes {
                let n = i64::try_from(n).unwrap();
                match op {
                    0 => tx
                        .insert(
                            "items",
                            &record(&json!({ "id": key, "name": format!("n{n}"), "stock": n,
                        "tags": [format!("t{}", n % 3)], "address": { "city": "x" } })),
                        )
                        .map(|_| ()),
                    1 => tx.update(
                        "items",
                        key,
                        &record(&json!({ "name": format!("u{n}"), "price": f64::from(i32::try_from(n).unwrap()) / 4.0 })),
                    ),
                    2 => tx.update(
                        "items",
                        key,
                        &record(&json!({ "qty": null, "address.geo.lat": n })),
                    ),
                    3 => tx.delete("items", key),
                    4 => tx.add("items", key, "stock", &Value::Integer(n - 500)),
                    5 => tx.add(
                        "items",
                        key,
                        "money",
                        &Value::from(format!("{}.{:02}", n / 100, n % 100)),
                    ),
                    6 => tx.set_add("items", key, "tags", &Value::from(format!("t{}", n % 5))),
                    7 => tx.set_remove("items", key, "tags", &Value::from(format!("t{}", n % 5))),
                    _ => tx.update(
                        "items",
                        key,
                        &record(&json!({ "list": [n, n % 7], "ok": n % 2 == 0 })),
                    ),
                }?;
            }
            Ok(())
        });
        let after: Vec<_> = keys.iter().map(|k| values(&db, k)).collect();
        match result {
            Ok(()) => committed += 1,
            Err(e) => {
                assert!(
                    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::Exists),
                    "round {round}: {e}"
                );
                assert_eq!(
                    before, after,
                    "round {round}: a failed transaction changed records"
                );
            }
        }
        db.check_derived_tables()
            .unwrap_or_else(|e| panic!("round {round}: {e}"));
    }
    assert!(committed > 100, "only {committed} transactions committed");
}

#[test]
fn a_transaction_with_a_failed_write_never_commits() {
    let (mut db, _) = open_full();
    db.insert(
        "items",
        &record(&json!({ "id": "r1", "name": "Tea", "stock": 3 })),
    )
    .unwrap();
    let result = db.write(|tx| {
        // The closure ignores the failed write and goes on: still nothing may be stored.
        let _ = tx.insert("items", &record(&json!({ "id": "r1", "name": "again" })));
        tx.insert("items", &record(&json!({ "id": "r2", "name": "Coffee" })))?;
        Ok(())
    });
    assert_eq!(kind(result), ErrorKind::Exists);
    assert_eq!(values(&db, "r2"), None);
    assert_eq!(
        values(&db, "r1").unwrap()["stock"],
        Value::Decimal(Decimal::new(3, 0).unwrap())
    );
    db.check_derived_tables().unwrap();
}

#[test]
fn a_nested_primary_key_is_invalid() {
    let json = json!({ "version": 1, "collections": { "items": { "primaryKey": "a.b", "fields": {
        "a": { "type": "object", "fields": { "b": { "type": "string" } } } } } } });
    assert_eq!(
        Schema::from_json(&json).unwrap_err().kind(),
        ErrorKind::InvalidSchema
    );
}

#[test]
fn unsetting_an_object_leaves_its_counters_and_sets() {
    let (mut db, _) = open(&[items_schema(
        1,
        &json!({ "id": { "type": "string" }, "o": { "type": "object", "fields": {
            "s": { "type": "string" }, "n": { "type": "counter" },
            "t": { "type": "array", "items": "string", "conflicts": "set" } } } }),
    )]);
    db.insert("items", &record(&json!({ "id": "r1", "o": null })))
        .unwrap();
    db.update("items", "r1", &record(&json!({ "o": { "s": "x" } })))
        .unwrap();
    db.add("items", "r1", "o.n", &Value::Integer(2)).unwrap();
    db.update("items", "r1", &record(&json!({ "o": null })))
        .unwrap();
    let o = values(&db, "r1").unwrap()["o"].clone();
    assert_eq!(
        o,
        Value::Object(BTreeMap::from([
            ("n".to_owned(), Value::Decimal(Decimal::new(2, 0).unwrap())),
            ("t".to_owned(), Value::Array(vec![])),
        ]))
    );
    db.check_derived_tables().unwrap();
}

/// Counter totals of a removed field stay as they were, whichever path touches the record.
#[test]
fn counter_rows_of_removed_fields_are_left_alone() {
    let counters = |path: &PathBuf| -> i64 {
        sql(path)
            .query_row("SELECT count(*) FROM cairn_counters", [], |r| r.get(0))
            .unwrap()
    };
    let v1 = items_schema(
        1,
        &json!({ "id": { "type": "string" }, "n": { "type": "counter" }, "s": { "type": "string" } }),
    );
    for with_new_default in [false, true] {
        let path = temp_file(&format!("removed-counter-{with_new_default}"));
        let platform = Arc::new(TestPlatform::new(1_000, 1));
        let mut db = Database::open(
            Location::File(&path),
            "test",
            std::slice::from_ref(&v1),
            Box::new(Arc::clone(&platform)),
        )
        .unwrap();
        db.insert("items", &record(&json!({ "id": "r1", "n": 5 })))
            .unwrap();
        let mut fields = json!({ "id": { "type": "string" }, "s": { "type": "string" } });
        if with_new_default {
            fields["t"] = json!({ "type": "string", "default": "x" });
        }
        db.migrate(&[v1.clone(), items_schema(2, &fields)]).unwrap();
        db.delete("items", "r1").unwrap();
        db.insert("items", &record(&json!({ "id": "r1" }))).unwrap();
        db.check_derived_tables().unwrap();
        db.close().unwrap();
        assert_eq!(counters(&path), 1, "with a new default: {with_new_default}");
    }
}

#[test]
fn a_newer_database_is_schema_too_old_before_any_hash_is_compared() {
    let path = temp_file("too-old-first");
    let platform = Arc::new(TestPlatform::new(0, 1));
    let v = |n: u32, extra: &str| {
        items_schema(
            n,
            &json!({ "id": { "type": "string" }, extra: { "type": "string" } }),
        )
    };
    Database::open(
        Location::File(&path),
        "test",
        &[v(1, "a"), v(2, "a"), v(3, "a")],
        Box::new(Arc::clone(&platform)),
    )
    .unwrap()
    .close()
    .unwrap();
    let result = Database::open(
        Location::File(&path),
        "test",
        &[v(1, "b"), v(2, "b")],
        Box::new(Arc::clone(&platform)),
    );
    assert_eq!(kind(result), ErrorKind::SchemaTooOld);
}

#[test]
fn null_in_an_insert_is_the_same_as_leaving_the_field_out() {
    let (mut db, _) = open(&[items_schema(
        1,
        &json!({
            "id": { "type": "string" },
            "qty": { "type": "integer", "default": 1 },
            "size": { "type": "integer", "default": 3, "required": true }
        }),
    )]);
    db.insert(
        "items",
        &record(&json!({ "id": "a", "qty": null, "size": null })),
    )
    .expect("a required field with a default takes it");
    db.insert("items", &record(&json!({ "id": "b" })))
        .expect("inserts");
    assert_eq!(
        values(&db, "a"),
        values(&db, "b").map(|mut v| {
            v.insert("id".to_owned(), Value::from("a"));
            v
        })
    );
    assert_eq!(values(&db, "a").expect("exists")["qty"], Value::Integer(1));
}

#[test]
fn a_transaction_larger_than_other_devices_take_in_is_refused_when_written() {
    let (mut db, platform) = open_full();
    let device = db.device_id();
    // Five names of 1 MiB each: every value fits its field, the transaction does not fit.
    let big = "x".repeat(1 << 20);
    let error = db
        .write(|tx| {
            for n in 0..5 {
                tx.insert(
                    "items",
                    &record(&json!({ "id": format!("r{n}"), "name": big })),
                )?;
            }
            Ok(())
        })
        .expect_err("too large");
    assert_eq!(error.kind(), ErrorKind::InvalidValue);
    assert!(values(&db, "r0").is_none());
    // Nothing of it was recorded: the next write keeps the device id and its numbers.
    db.insert("items", &record(&json!({ "id": "small", "name": "Tea" })))
        .expect("inserts");
    assert_eq!(db.device_id(), device);
    assert_eq!(platform.load_write_number(&device).expect("reads"), Some(1));
    // Three of them fit.
    db.write(|tx| {
        for n in 0..3 {
            tx.insert(
                "items",
                &record(&json!({ "id": format!("r{n}"), "name": big })),
            )?;
        }
        Ok(())
    })
    .expect("fits");
}
