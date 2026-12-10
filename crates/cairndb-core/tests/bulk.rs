//! Upserts and bulk writes (`spec/data-model.md` section 11).

#![allow(
    clippy::too_many_lines,
    reason = "scenario tests check many steps in a row"
)]

use std::collections::BTreeMap;

use cairndb_core::{ErrorKind, Value};
use serde_json::json;

mod support;

use support::shop::open_shop;
use support::{kind, record};

#[test]
fn upsert_inserts_then_changes_only_the_given_fields() {
    let (mut db, _) = open_shop();
    let key = db
        .upsert(
            "items",
            &record(&json!({ "id": "a", "name": "Tea", "price": 2.5, "stock": 3 })),
        )
        .unwrap();
    assert_eq!(key, "a");
    db.upsert("items", &record(&json!({ "id": "a", "price": 3.0 })))
        .unwrap();
    let values = db.get("items", "a").unwrap().unwrap().values;
    assert_eq!(values["name"], Value::from("Tea"));
    assert_eq!(values["price"], Value::Number(3.0));
    // A key alone changes nothing and makes no write.
    let before = db.version_vector().unwrap();
    db.upsert("items", &record(&json!({ "id": "a" }))).unwrap();
    assert_eq!(db.version_vector().unwrap(), before);
    // An existing record's counter changes only by additions.
    assert_eq!(
        kind(db.upsert("items", &record(&json!({ "id": "a", "stock": 5 })))),
        ErrorKind::InvalidValue
    );
    assert_eq!(
        kind(db.upsert("items", &record(&json!({ "name": "no key" })))),
        ErrorKind::InvalidValue
    );
    // A deleted record is inserted again.
    db.delete("items", "a").unwrap();
    db.upsert("items", &record(&json!({ "id": "a", "name": "Again" })))
        .unwrap();
    let values = db.get("items", "a").unwrap().unwrap().values;
    assert_eq!(values["name"], Value::from("Again"));
    assert!(!values.contains_key("price"));
    db.check_derived_tables().unwrap();
}

#[test]
fn bulk_writes_give_a_result_per_record_in_one_transaction() {
    let (mut db, _) = open_shop();
    db.insert("items", &record(&json!({ "id": "taken", "name": "Old" })))
        .unwrap();
    let before = db.entries_since(&BTreeMap::new()).unwrap().len();
    let results = db
        .bulk_insert(
            "items",
            &[
                record(&json!({ "id": "a", "name": "A" })),
                record(&json!({ "id": "taken", "name": "Twice" })),
                record(&json!({ "id": "b" })),
                record(&json!({ "id": "c", "name": "C", "price": "cheap" })),
                record(&json!({ "id": "d", "name": "D", "stock": 4 })),
                record(&json!({ "id": "a", "name": "A again" })),
            ],
        )
        .unwrap();
    let kinds: Vec<_> = results
        .iter()
        .map(|r| {
            r.as_ref()
                .map(String::as_str)
                .map_err(cairndb_core::Error::kind)
        })
        .collect();
    assert_eq!(
        kinds,
        [
            Ok("a"),
            Err(ErrorKind::Exists),
            Err(ErrorKind::Required),
            Err(ErrorKind::InvalidValue),
            Ok("d"),
            Err(ErrorKind::Exists),
        ]
    );
    // The two that passed are one transaction.
    assert_eq!(
        db.entries_since(&BTreeMap::new()).unwrap().len(),
        before + 1
    );
    assert_eq!(
        db.get("items", "taken").unwrap().unwrap().values["name"],
        Value::from("Old")
    );

    let results = db
        .bulk_upsert(
            "items",
            &[
                record(&json!({ "id": "a", "price": 1.5 })),
                record(&json!({ "id": "e", "name": "E" })),
                record(&json!({ "id": "f" })),
            ],
        )
        .unwrap();
    assert!(results[0].is_ok() && results[1].is_ok());
    assert_eq!(results[2].as_ref().unwrap_err().kind(), ErrorKind::Required);
    assert_eq!(
        db.get("items", "a").unwrap().unwrap().values["price"],
        Value::Number(1.5)
    );

    let results = db.bulk_delete("items", &["a", "nope", "e"]).unwrap();
    assert!(results[0].is_ok() && results[2].is_ok());
    assert_eq!(results[1].as_ref().unwrap_err().kind(), ErrorKind::NotFound);
    assert!(db.get("items", "a").unwrap().is_none());

    // Inside a larger transaction, a record's failure does not stop the others from committing.
    db.write(|tx| {
        tx.insert("items", &record(&json!({ "id": "g", "name": "G" })))?;
        let results = tx.bulk_insert("items", &[record(&json!({ "id": "g", "name": "G" }))])?;
        assert_eq!(results[0].as_ref().unwrap_err().kind(), ErrorKind::Exists);
        Ok(())
    })
    .unwrap();
    assert!(db.get("items", "g").unwrap().is_some());
    db.check_derived_tables().unwrap();
}
