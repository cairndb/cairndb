//! Records on one device: inserting, changing, deleting and reading them in transactions.

#![allow(
    clippy::too_many_lines,
    clippy::type_complexity,
    reason = "tests read whole log rows and check many cases in a row"
)]

use std::collections::BTreeMap;

use cairndb_core::{
    Database, Decimal, ErrorKind, Location, OpenOptions, Query, TestPlatform, Value,
};
use serde_json::{Value as JsonValue, json};

mod support;

use support::every_type::{full_fields, items_schema, open, open_full, values};
use support::shop::open_shop;
use support::{kind, record};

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
fn a_key_generator_gives_the_keys_of_records_inserted_without_one() {
    let counter = std::sync::atomic::AtomicU32::new(0);
    let options = OpenOptions::default().with_key_generator(move |collection| {
        let n = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match n {
            0 | 1 => Ok(format!("{collection}-{n}")),
            2 => Ok("items-0".to_owned()),
            3 => Ok(String::new()),
            _ => Err("no more keys".to_owned()),
        }
    });
    let mut db = Database::open_with(
        Location::Memory,
        "test",
        &[items_schema(1, &full_fields())],
        Box::new(TestPlatform::new(1_000, 1)),
        options,
    )
    .unwrap();
    let tea = record(&json!({ "name": "Tea" }));
    assert_eq!(db.insert("items", &tea).unwrap(), "items-0");
    assert_eq!(db.insert("items", &tea).unwrap(), "items-1");
    // A key given is used as it is; the generator is not called.
    let given = record(&json!({ "id": "mine", "name": "Tea" }));
    assert_eq!(db.insert("items", &given).unwrap(), "mine");
    // Its keys are checked as any key: one in use, one that is not a valid key.
    assert_eq!(kind(db.insert("items", &tea)), ErrorKind::Exists);
    assert_eq!(kind(db.insert("items", &tea)), ErrorKind::InvalidValue);
    // A generator that fails fails the insert, saying why.
    let e = db.insert("items", &tea).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidValue);
    assert!(e.message().contains("no more keys"), "{e}");
    assert_eq!(db.count("items", &Query::parse("{}").unwrap()).unwrap(), 3);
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
fn json_whole_numbers_beyond_64_bits_are_refused_not_rounded() {
    let (mut db, _) = open_shop();
    // 2^63 has an exact float: a number field takes it, a counter does not.
    let big: JsonValue =
        serde_json::from_str(r#"{"id": "a", "name": "A", "price": 9223372036854775808}"#).unwrap();
    db.insert("items", &record(&big)).unwrap();
    let mut too_big = record(&big);
    too_big.insert("id".into(), Value::from("a2"));
    let amount = too_big.remove("price").unwrap();
    too_big.insert("stock".into(), amount);
    assert_eq!(kind(db.insert("items", &too_big)), ErrorKind::InvalidValue);
    let query = Query::parse(r#"{"where": {"price": 18446744073709551615}}"#).unwrap();
    assert_eq!(kind(db.find("items", &query)), ErrorKind::InvalidQuery);
    let beyond: JsonValue =
        serde_json::from_str(r#"{"id": "c", "name": "C", "price": 18446744073709551617}"#).unwrap();
    assert_eq!(
        kind(db.insert("items", &record(&beyond))),
        ErrorKind::InvalidValue
    );
    // 2^64 has an exact float, so a number field takes it.
    let exact: JsonValue =
        serde_json::from_str(r#"{"id": "d", "name": "D", "price": 18446744073709551616}"#).unwrap();
    db.insert("items", &record(&exact)).unwrap();
    assert_eq!(
        db.get("items", "d").unwrap().unwrap().values["price"],
        Value::Number(18_446_744_073_709_551_616.0)
    );
    // A whole float is a counter value in queries, as in writes.
    db.insert(
        "items",
        &record(&json!({ "id": "b", "name": "B", "stock": 12.0 })),
    )
    .unwrap();
    let query = Query::parse(r#"{"where": {"stock": 12.0}}"#).unwrap();
    assert_eq!(db.find("items", &query).unwrap().records.len(), 1);
}

#[test]
fn the_statement_cache_size_does_not_change_results() {
    use std::sync::Arc;

    use cairndb_core::{Database, Location, OpenOptions, TestPlatform};

    for statements in [0, 1, 512] {
        let platform = Arc::new(TestPlatform::new(1_000, 1));
        let mut db = Database::open_with(
            Location::Memory,
            "test",
            &[support::shop::v1()],
            Box::new(Arc::clone(&platform)),
            OpenOptions::default().with_statement_cache(statements),
        )
        .unwrap();
        for n in 0..20 {
            db.insert(
                "items",
                &record(&json!({ "id": format!("r{n}"), "name": "Tea", "stock": n })),
            )
            .unwrap();
            db.update("items", &format!("r{n}"), &record(&json!({ "price": 2.5 })))
                .unwrap();
        }
        let query = Query::parse(r#"{ "where": { "price": 2.5 } }"#).unwrap();
        assert_eq!(db.count("items", &query).unwrap(), 20, "{statements}");
    }
}
