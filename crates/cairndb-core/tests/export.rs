//! Export and import as JSON lines (`spec/data-model.md` section 12).

use std::collections::BTreeMap;
use std::io::Cursor as Bytes;
use std::sync::Arc;

use cairndb_core::{
    Database, ErrorKind, ExportOptions, Location, Query, Schema, TestPlatform, Value,
};
use serde_json::{Value as JsonValue, json};

mod support;

use support::record;

fn schemas() -> Vec<Schema> {
    let v1 = json!({ "version": 1, "collections": {
        "items": { "primaryKey": "id", "fields": {
            "id": { "type": "string" },
            "name": { "type": "string", "required": true },
            "price": { "type": "number" },
            "qty": { "type": "integer", "default": 1 },
            "seen": { "type": "date" },
            "ok": { "type": "boolean" },
            "data": { "type": "bytes" },
            "list": { "type": "array", "items": "integer" },
            "blobs": { "type": "array", "items": "bytes" },
            "tags": { "type": "array", "items": "string", "conflicts": "set" },
            "stock": { "type": "counter" },
            "money": { "type": "counter", "scale": 2 },
            "address": { "type": "object", "fields": {
                "city": { "type": "string" },
                "geo": { "type": "object", "fields": { "lat": { "type": "number" } } }
            } }
        } },
        "notes": { "primaryKey": "id", "fields": {
            "id": { "type": "string" }, "text": { "type": "string" }
        } },
        "drafts": { "primaryKey": "id", "local": true, "fields": {
            "id": { "type": "string" }, "text": { "type": "string" }
        } }
    } });
    vec![Schema::from_json(&v1).unwrap()]
}

fn open(seed: u64) -> Database {
    Database::open(
        Location::Memory,
        "shop",
        &schemas(),
        Box::new(Arc::new(TestPlatform::new(1_000, seed))),
    )
    .unwrap()
}

fn export(db: &Database, collections: Option<&[&str]>) -> String {
    let mut out = Vec::new();
    db.export(collections, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn import(db: &mut Database, text: &str) -> cairndb_core::Result<u64> {
    db.import(&mut Bytes::new(text.as_bytes()))
        .map(|report| report.records)
}

/// A database with every type, nested objects, a conflict, a deleted record and local data.
fn filled() -> Database {
    let mut db = open(1);
    let mut first = record(&json!({
        "id": "r1", "name": "Tea \u{1F375} \"green\"", "price": 2.5, "seen": 1_700_000_000_000_i64,
        "ok": true, "list": [3, 1, 3], "tags": ["b", "a"], "stock": 12, "money": "10.5",
        "address": { "city": "Leeds", "geo": { "lat": 53.8 } }
    }));
    first.insert("data".into(), Value::Bytes(vec![0, 1, 255]));
    first.insert(
        "blobs".into(),
        Value::Array(vec![Value::Bytes(vec![9]), Value::Bytes(vec![])]),
    );
    db.insert("items", &first).unwrap();
    db.add("items", "r1", "money", &Value::from("-0.25"))
        .unwrap();
    db.insert(
        "items",
        &record(&json!({ "id": "r2", "name": "Mug", "price": -0.0 })),
    )
    .unwrap();
    db.insert("items", &record(&json!({ "id": "gone", "name": "Gone" })))
        .unwrap();
    db.delete("items", "gone").unwrap();
    // Large floats are written in their shortest form, which import must read as floats.
    db.insert(
        "items",
        &record(&json!({ "id": "r3", "name": "Big", "price": 1_152_921_504_606_846_976_u64 })),
    )
    .unwrap();
    db.insert(
        "items",
        &record(&json!({ "id": "r4", "name": "Bigger", "price": 1e19 })),
    )
    .unwrap();
    db.insert(
        "notes",
        &record(&json!({ "id": "n1", "text": "line\nbreak" })),
    )
    .unwrap();
    db.insert("drafts", &record(&json!({ "id": "d1", "text": "unsent" })))
        .unwrap();
    // A conflict on `price`: the export holds the value it shows.
    let mut other = open(2);
    other
        .apply(&db.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    other
        .update("items", "r2", &record(&json!({ "price": 4.0 })))
        .unwrap();
    db.update("items", "r2", &record(&json!({ "price": 5.0 })))
        .unwrap();
    db.apply(&other.entries_since(&db.version_vector().unwrap()).unwrap())
        .unwrap();
    assert!(db.get("items", "r2").unwrap().unwrap().in_conflict);
    db
}

#[test]
fn export_then_import_gives_an_equal_database() {
    let db = filled();
    let text = export(&db, None);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[0],
        r#"{"cairndbExport":1,"collections":["drafts","items","notes"],"database":"shop","schemaVersion":1}"#
    );
    assert_eq!(lines.len(), 7);
    assert!(
        lines[4].contains(r#""price":1152921504606847000"#),
        "{}",
        lines[4]
    );
    assert!(
        lines[5].contains(r#""price":10000000000000000000"#),
        "{}",
        lines[5]
    );
    assert_eq!(
        lines[2],
        concat!(
            r#"{"collection":"items","key":"r1","values":{"address":{"city":"Leeds","geo":{"lat":53.8}},"#,
            r#""blobs":["CQ==",""],"data":"AAH/","list":[3,1,3],"money":"10.25","name":"Tea 🍵 \"green\"","#,
            r#""ok":true,"price":2.5,"qty":1,"seen":1700000000000,"stock":"12","tags":["a","b"]}}"#
        )
    );
    let mut copy = open(3);
    assert_eq!(import(&mut copy, &text).unwrap(), 6);
    assert_eq!(export(&copy, None), text);
    for collection in ["items", "notes", "drafts"] {
        let all = Query::parse("{}").unwrap();
        let values = |db: &Database| -> Vec<_> {
            db.find(collection, &all)
                .unwrap()
                .records
                .into_iter()
                .map(|r| (r.key, r.values))
                .collect()
        };
        assert_eq!(values(&db), values(&copy), "{collection}");
    }
    copy.check_derived_tables().unwrap();
    // Imported records are ordinary writes; local-only ones stay local.
    assert_eq!(copy.entries_since(&BTreeMap::new()).unwrap().len(), 1);
}

#[test]
fn conflicts_are_exported_when_asked_and_ignored_by_an_import() {
    let mut db = filled();
    // A delete conflict on `r1` too: deleted here, updated on another device.
    let mut other = open(4);
    other
        .apply(&db.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    other
        .update("items", "r1", &record(&json!({ "name": "Black tea" })))
        .unwrap();
    db.delete("items", "r1").unwrap();
    db.apply(&other.entries_since(&db.version_vector().unwrap()).unwrap())
        .unwrap();
    let mut out = Vec::new();
    let options = ExportOptions::default()
        .with_collections(["items"])
        .with_conflicts(true);
    db.export_with(&options, &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    // Same header and format: only the lines of records in conflict change.
    assert!(text.starts_with(r#"{"cairndbExport":1,"collections":["items"]"#));
    let line = |key: &str| -> JsonValue {
        let found = text
            .lines()
            .skip(1)
            .find(|l| l.contains(&format!(r#""key":"{key}""#)));
        serde_json::from_str(found.unwrap()).unwrap()
    };
    // Values in their field's form, as `values` writes them (-0.0 as 0).
    assert!(
        text.contains(
            r#""conflicts":{"delete":false,"fields":{"price":{"base":0,"versions":[4,5]}}},"key":"r2""#
        ),
        "{text}"
    );
    assert_eq!(line("r1")["conflicts"]["delete"], json!(true));
    assert!(line("r3").get("conflicts").is_none());
    // Without the option, no line has them; an import reads either alike.
    let plain = export(&db, Some(&["items"]));
    assert!(!plain.contains("conflicts"));
    let mut copy = open(3);
    import(&mut copy, &text).unwrap();
    assert_eq!(export(&copy, Some(&["items"])), plain);
}

#[test]
fn chosen_collections_are_exported() {
    let db = filled();
    let text = export(&db, Some(&["notes", "notes"]));
    assert_eq!(text.lines().count(), 2);
    assert!(text.starts_with(r#"{"cairndbExport":1,"collections":["notes"]"#));
    let mut out = Vec::new();
    assert_eq!(
        db.export(Some(&["nope"]), &mut out).unwrap_err().kind(),
        ErrorKind::InvalidValue
    );
}

#[test]
fn import_checks_every_record_and_stores_all_or_nothing() {
    let db = filled();
    let text = export(&db, Some(&["notes"]));
    let mut copy = open(3);
    copy.insert(
        "notes",
        &record(&json!({ "id": "n0", "text": "here first" })),
    )
    .unwrap();
    let with_duplicate = format!(
        "{text}{}\n",
        r#"{"collection":"notes","key":"n0","values":{"text":"again"}}"#
    );
    let error = import(&mut copy, &with_duplicate).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Exists);
    assert!(error.message().starts_with("line 3: "), "{error}");
    assert!(copy.get("notes", "n1").unwrap().is_none());

    let header = r#"{"cairndbExport":1,"collections":["notes"]}"#;
    let cases = [
        ("", ErrorKind::InvalidValue),
        ("not json\n", ErrorKind::InvalidValue),
        ("{\"rows\": []}\n", ErrorKind::InvalidValue),
        (
            "{\"cairndbExport\":2,\"collections\":[]}\n",
            ErrorKind::FormatTooNew,
        ),
        (
            "{\"cairndbExport\":123456789012345678901234567890,\"collections\":[]}\n",
            ErrorKind::FormatTooNew,
        ),
        (
            "{\"cairndbExport\":1,\"collections\":[\"nope\"]}\n",
            ErrorKind::InvalidValue,
        ),
        (
            &format!(
                "{header}\n{}\n",
                r#"{"collection":"items","key":"x","values":{}}"#
            ),
            ErrorKind::InvalidValue,
        ),
        (
            &format!(
                "{header}\n{}\n",
                r#"{"collection":"notes","key":"x","values":{"title":"no such field"}}"#
            ),
            ErrorKind::InvalidValue,
        ),
        (
            &format!(
                "{header}\n{}\n",
                r#"{"collection":"notes","key":"x","values":{"text":7}}"#
            ),
            ErrorKind::InvalidValue,
        ),
        (
            &format!("{header}\n{}\n", r#"{"collection":"notes","values":{}}"#),
            ErrorKind::InvalidValue,
        ),
        (
            &format!(
                "{header}\n{}\n",
                r#"{"collection":"notes","key":"x","values":{"id":"y"}}"#
            ),
            ErrorKind::InvalidValue,
        ),
    ];
    for (text, expected) in cases {
        let mut fresh = open(4);
        assert_eq!(
            import(&mut fresh, text).unwrap_err().kind(),
            expected,
            "{text}"
        );
    }
    // Bytes that are not UTF-8: bad input, named by its line.
    let mut fresh = open(4);
    let mut bytes = format!("{header}\n").into_bytes();
    bytes.extend_from_slice(b"{\"collection\":\"notes\",\"key\":\"\xff\"}\n");
    let error = fresh.import(&mut Bytes::new(&bytes)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue);
    assert!(error.message().starts_with("line 2: "), "{error}");
    // Blank lines are skipped.
    let mut fresh = open(5);
    assert_eq!(import(&mut fresh, &format!("{header}\n\n")).unwrap(), 0);
}

#[test]
fn large_exports_round_trip() {
    let mut db = open(6);
    let records: Vec<_> = (0..3_000)
        .map(|i| record(&json!({ "id": format!("k{i:05}"), "text": "x".repeat(100) })))
        .collect();
    assert!(
        db.bulk_insert("notes", &records)
            .unwrap()
            .iter()
            .all(Result::is_ok)
    );
    let text = export(&db, Some(&["notes"]));
    assert_eq!(text.lines().count(), 3_001);
    let mut copy = open(7);
    assert_eq!(import(&mut copy, &text).unwrap(), 3_000);
    assert_eq!(export(&copy, Some(&["notes"])), text);
}

#[test]
fn the_header_gives_the_name_recorded_at_creation() {
    let path = std::env::temp_dir().join(format!(
        "cairndb-core-export-name-{}.db",
        std::process::id()
    ));
    let remove = || {
        for suffix in ["", "-wal", "-shm"] {
            let mut p = path.clone().into_os_string();
            p.push(suffix);
            let _ = std::fs::remove_file(p);
        }
    };
    remove();
    let platform = Arc::new(TestPlatform::new(1_000, 9));
    let open_as = |name: &str| {
        Database::open(
            Location::File(&path),
            name,
            &schemas(),
            Box::new(Arc::clone(&platform)),
        )
        .unwrap()
    };
    open_as("shop").close().unwrap();
    let db = open_as("other");
    let text = export(&db, Some(&["notes"]));
    let header: JsonValue = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(header["database"], "shop");
    drop(db);
    remove();
}

/// Notes of about 1 KiB each, written in transactions under the size limit, `count` in all.
fn many_notes(db: &mut Database, count: usize) {
    let text = "x".repeat(1_000);
    for batch in 0..count / 1_000 {
        db.write(|tx| {
            for i in 0..1_000 {
                let id = format!("n{:06}", batch * 1_000 + i);
                tx.insert("notes", &record(&json!({ "id": id, "text": text })))?;
            }
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn an_export_larger_than_a_transaction_may_be_is_imported_again() {
    let mut source = open(1);
    many_notes(&mut source, 6_000);
    let text = export(&source, None);
    assert!(text.len() > 6 * 1024 * 1024, "{}", text.len());
    let mut copy = open(2);
    let device = copy.device_id();
    assert_eq!(import(&mut copy, &text).unwrap(), 6_000);
    assert_eq!(export(&copy, None), text);
    assert_eq!(
        copy.device_id(),
        device,
        "the write numbers were recorded in turn"
    );
    // Each of its transactions is one another device takes in.
    let entries = copy.entries_since(&BTreeMap::new()).unwrap();
    assert!(entries.len() > 1, "{} transactions", entries.len());
    let mut other = open(3);
    other.apply(&entries).unwrap();
    assert_eq!(export(&other, None), text);
    // Writes after it are numbered after its last.
    copy.insert("notes", &record(&json!({ "id": "after", "text": "" })))
        .unwrap();
    assert_eq!(copy.device_id(), device);
}

#[test]
fn a_large_import_that_fails_late_stores_nothing() {
    let mut source = open(1);
    many_notes(&mut source, 6_000);
    let mut text = export(&source, None);
    text.push_str(
        "{\"collection\":\"notes\",\"key\":\"bad\",\"values\":{\"id\":\"bad\",\"text\":1}}\n",
    );
    let mut copy = open(2);
    let device = copy.device_id();
    let vector = copy.version_vector().unwrap();
    let error = import(&mut copy, &text).expect_err("refused");
    assert_eq!(error.kind(), ErrorKind::InvalidValue, "{error}");
    assert!(error.to_string().contains("line 6002"), "{error}");
    assert_eq!(copy.version_vector().unwrap(), vector);
    assert_eq!(export(&copy, None).lines().count(), 1, "only the header");
    // The write numbers recorded for the transactions before the failure were given back.
    copy.insert("notes", &record(&json!({ "id": "after", "text": "" })))
        .unwrap();
    assert_eq!(copy.device_id(), device);
}

/// A database that holds one write of its own, and three of others that a cut-off set aside:
/// two of a removed device and one that depends on them.
fn with_set_aside() -> (Database, Vec<cairndb_core::DeviceId>) {
    let note = |id: &str| record(&json!({ "id": id, "text": id }));
    let mut removed = open(11);
    removed.insert("notes", &note("removed1")).unwrap();
    removed.insert("notes", &note("removed2")).unwrap();
    let mut dependent = open(12);
    dependent
        .apply(&removed.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    dependent.insert("notes", &note("dependent")).unwrap();
    let mut db = open(13);
    db.insert("notes", &note("kept")).unwrap();
    db.apply(&dependent.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    assert_eq!(
        db.cutoff(removed.device_id(), Some(0)).unwrap().quarantined,
        3
    );
    (db, vec![removed.device_id(), dependent.device_id()])
}

fn keys(text: &str) -> Vec<String> {
    text.lines()
        .skip(1)
        .map(|l| serde_json::from_str::<JsonValue>(l).unwrap())
        .map(|l| l["key"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn an_export_says_how_much_set_aside_work_it_leaves_out() {
    let (db, _) = with_set_aside();
    let mut out = Vec::new();
    let report = db.export(None, &mut out).unwrap();
    assert_eq!((report.records, report.set_aside), (1, 3));
    let text = String::from_utf8(out).unwrap();
    assert_eq!(keys(&text), ["kept"]);
    // The text says so too, and an import reads it as any other.
    let header: JsonValue = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(header["setAside"], json!(3));
    assert_eq!(import(&mut open(14), &text).unwrap(), 1);
    // A database with nothing set aside writes the header without it.
    assert!(!export(&filled(), None).contains("setAside"));
}

#[test]
fn an_export_has_the_set_aside_work_when_asked_and_leaves_the_database_as_it_was() {
    let (mut db, others) = with_set_aside();
    let before = export(&db, None);
    let vector = db.version_vector().unwrap();
    let mut out = Vec::new();
    let options = ExportOptions::default().with_set_aside(true);
    let report = db.export_with(&options, &mut out).unwrap();
    assert_eq!((report.records, report.set_aside), (4, 0));
    let text = String::from_utf8(out).unwrap();
    assert_eq!(keys(&text), ["dependent", "kept", "removed1", "removed2"]);
    assert!(!text.contains("setAside"));

    assert_eq!(export(&db, None), before);
    assert_eq!(db.version_vector().unwrap(), vector);
    db.check_derived_tables().unwrap();
    // The writes are still set aside, and the database still takes its own.
    db.insert("notes", &record(&json!({ "id": "later" })))
        .unwrap();
    assert_eq!(db.cutoff(others[0], None).unwrap().taken_back, 3);
    db.check_derived_tables().unwrap();
}

#[test]
fn an_export_with_set_aside_work_that_fails_leaves_the_database_as_it_was() {
    struct Full;
    impl std::io::Write for Full {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("full"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let (mut db, _) = with_set_aside();
    let before = export(&db, None);
    let options = ExportOptions::default().with_set_aside(true);
    let error = db.export_with(&options, &mut Full).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Storage);
    assert!(error.to_string().contains("full"), "{error}");
    assert_eq!(export(&db, None), before);
    db.check_derived_tables().unwrap();
}
