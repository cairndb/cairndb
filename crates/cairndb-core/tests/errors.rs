//! Errors of writes and opening, with their spec names (`spec/data-model.md` section 10).

#![allow(
    clippy::too_many_lines,
    clippy::type_complexity,
    reason = "tests read whole log rows and check many cases in a row"
)]

use cairndb_core::{Database, Decimal, ErrorKind, Location, Schema, TestPlatform, Value};
use serde_json::{Value as JsonValue, json};

mod support;

use support::every_type::{items_schema, open_full, values};
use support::{kind, record};

#[test]
fn errors_have_the_spec_names() {
    let (mut db, _) = open_full();
    db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .unwrap();
    let insert = |db: &mut Database, json: JsonValue| db.insert("items", &record(&json));
    let update = |db: &mut Database, json: JsonValue| db.update("items", "r1", &record(&json));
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

#[test]
fn a_nested_primary_key_is_invalid() {
    let json = json!({ "version": 1, "collections": { "items": { "primaryKey": "a.b", "fields": {
        "a": { "type": "object", "fields": { "b": { "type": "string" } } } } } } });
    assert_eq!(
        Schema::from_json(&json).unwrap_err().kind(),
        ErrorKind::InvalidSchema
    );
}
