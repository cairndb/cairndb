//! Schema versions on opening (`spec/data-model.md` section 9): the list is checked, and a
//! move to a new version moves the tables and keeps the data.

#![allow(
    clippy::too_many_lines,
    clippy::type_complexity,
    reason = "tests read whole log rows and check many cases in a row"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use cairndb_core::{Database, Decimal, ErrorKind, Location, Schema, TestPlatform, Value};
use serde_json::json;

mod support;

use support::every_type::{items_schema, values};
use support::{kind, record, schema, sql, temp_file};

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

fn table_names(db_path: &Path) -> Vec<String> {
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

/// A file that claims to hold schema version 0, or one below it, fails to open with `storage`:
/// versions start at 1.
#[test]
fn a_held_schema_version_below_1_is_storage() {
    let platform = Arc::new(TestPlatform::new(0, 1));
    let v1 = items_schema(1, &json!({ "id": { "type": "string" } }));
    for version in [0, -1] {
        let path = temp_file(&format!("version-{version}"));
        Database::open(
            Location::File(&path),
            "test",
            std::slice::from_ref(&v1),
            Box::new(Arc::clone(&platform)),
        )
        .unwrap()
        .close()
        .unwrap();
        sql(&path)
            .execute(
                "INSERT INTO cairn_schemas (version, schema, hash)
                 SELECT ?1, schema, hash FROM cairn_schemas WHERE version = 1",
                [version],
            )
            .unwrap();
        let result = Database::open(
            Location::File(&path),
            "test",
            std::slice::from_ref(&v1),
            Box::new(Arc::clone(&platform)),
        );
        assert_eq!(kind(result), ErrorKind::Storage, "version {version}");
    }
}

/// A file whose running schema version is not the newest it holds fails to open with
/// `storage`, rather than reading under a version it has no tables for.
#[test]
fn a_running_version_other_than_the_newest_held_is_storage() {
    let platform = Arc::new(TestPlatform::new(0, 1));
    let v1 = items_schema(1, &json!({ "id": { "type": "string" } }));
    for version in [0, 2, 9] {
        let path = temp_file(&format!("running-{version}"));
        Database::open(
            Location::File(&path),
            "test",
            std::slice::from_ref(&v1),
            Box::new(Arc::clone(&platform)),
        )
        .unwrap()
        .close()
        .unwrap();
        sql(&path)
            .execute(
                "UPDATE cairn_meta SET value = ?1 WHERE name = 'schemaVersion'",
                [version],
            )
            .unwrap();
        let result = Database::open(
            Location::File(&path),
            "test",
            std::slice::from_ref(&v1),
            Box::new(Arc::clone(&platform)),
        );
        assert_eq!(kind(result), ErrorKind::Storage, "version {version}");
    }
}
