//! Import options and staged imports (`spec/data-model.md` section 12): what an import does
//! with records the database holds already, and an import whose input arrives in pieces.

use std::collections::BTreeMap;
use std::io::Cursor as Bytes;
use std::sync::Arc;

use cairndb_core::{
    DEFAULT_MAX_LINE_BYTES, Database, Decimal, ErrorKind, HistoryChange, HistoryKind,
    ImportOptions, ImportReport, Location, OnExisting, Schema, TestPlatform, Value,
};
use serde_json::json;

mod support;

use support::{kind, record, temp_file};

fn schemas() -> Vec<Schema> {
    let v1 = json!({ "version": 1, "collections": {
        "items": { "primaryKey": "id", "fields": {
            "id": { "type": "string" },
            "name": { "type": "string", "required": true },
            "price": { "type": "number" },
            "qty": { "type": "integer", "default": 1 },
            "tags": { "type": "array", "items": "string", "conflicts": "set" },
            "stock": { "type": "counter" },
            "money": { "type": "counter", "scale": 2 },
            "address": { "type": "object", "fields": { "city": { "type": "string" } } },
            "ok": { "type": "boolean" },
            "data": { "type": "bytes" },
            "list": { "type": "array", "items": "integer" },
            "when": { "type": "date" }
        } },
        "drafts": { "primaryKey": "id", "local": true, "fields": {
            "id": { "type": "string" },
            "text": { "type": "string" },
            "count": { "type": "counter" },
            "marks": { "type": "array", "items": "string", "conflicts": "set" }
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

const HEADER: &str =
    r#"{"cairndbExport":1,"collections":["items"],"database":"shop","schemaVersion":1}"#;

/// An export of `lines`, each a record line of `items`.
fn text(lines: &[&str]) -> String {
    let mut out = format!("{HEADER}\n");
    for line in lines {
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn import(
    db: &mut Database,
    on_existing: OnExisting,
    text: &str,
) -> cairndb_core::Result<ImportReport> {
    let options = ImportOptions::default().with_on_existing(on_existing);
    db.import_with(&options, &mut Bytes::new(text.as_bytes()))
}

fn report(records: u64, replaced: u64, skipped: u64) -> ImportReport {
    let mut report = ImportReport::default();
    report.records = records;
    report.replaced = replaced;
    report.skipped = skipped;
    report
}

fn values(db: &Database, key: &str) -> BTreeMap<String, Value> {
    db.get("items", key).unwrap().expect("the record").values
}

fn export(db: &Database) -> String {
    let mut out = Vec::new();
    db.export(None, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

/// `r1` with every kind of field set, then changed by an update, a counter addition and a set
/// change.
fn with_r1() -> Database {
    let mut db = open(1);
    db.insert(
        "items",
        &record(&json!({
            "id": "r1", "name": "Tea", "price": 2.5, "qty": 4, "tags": ["a", "b"],
            "stock": 10, "money": "1.50", "address": { "city": "Leeds" }
        })),
    )
    .unwrap();
    db.add("items", "r1", "stock", &Value::Integer(5)).unwrap();
    db.set_add("items", "r1", "tags", &Value::from("c"))
        .unwrap();
    db
}

const NEW_R1: &str = r#"{"collection":"items","key":"r1","values":{"money":"2.00","name":"Green tea","stock":"7","tags":["b","d"]}}"#;

#[test]
fn by_default_an_existing_key_fails_the_import_and_nothing_is_stored() {
    let mut db = with_r1();
    let before = export(&db);
    let input = text(&[
        r#"{"collection":"items","key":"r0","values":{"name":"New"}}"#,
        NEW_R1,
    ]);
    let error = import(&mut db, OnExisting::Fail, &input).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Exists);
    assert!(error.message().starts_with("line 3: "), "{error}");
    assert_eq!(export(&db), before);
}

#[test]
fn skip_leaves_an_existing_record_as_it_is() {
    let mut db = with_r1();
    let before = values(&db, "r1");
    let vector = db.version_vector().unwrap();
    let input = text(&[
        NEW_R1,
        r#"{"collection":"items","key":"r2","values":{"name":"Mug"}}"#,
        // A key given twice: the second line finds the record the first inserted.
        r#"{"collection":"items","key":"r2","values":{"name":"Cup"}}"#,
    ]);
    assert_eq!(
        import(&mut db, OnExisting::Skip, &input).unwrap(),
        report(1, 0, 2)
    );
    assert_eq!(values(&db, "r1"), before);
    assert_eq!(values(&db, "r2")["name"], Value::from("Mug"));
    // Only r2's insert was written.
    let new = db.entries_since(&vector).unwrap();
    assert_eq!(new.len(), 1);
}

#[test]
fn replace_makes_the_record_show_what_an_insert_of_the_line_gives() {
    let mut db = with_r1();
    assert_eq!(
        import(&mut db, OnExisting::Replace, &text(&[NEW_R1])).unwrap(),
        report(0, 1, 0)
    );
    // The same line imported into an empty database: the two records show the same values.
    let mut fresh = open(2);
    import(&mut fresh, OnExisting::Fail, &text(&[NEW_R1])).unwrap();
    assert_eq!(values(&db, "r1"), values(&fresh, "r1"));
    let shown = values(&db, "r1");
    assert_eq!(
        shown["qty"],
        Value::Integer(1),
        "a field left out gets its default"
    );
    assert!(
        !shown.contains_key("price"),
        "a field left out with no default is unset"
    );
    assert!(!shown.contains_key("address"));

    // By ordinary writes: the insert stays, and the replacement is updates.
    let history = db.history("items", "r1").unwrap();
    assert_eq!(history[0].kind, HistoryKind::Insert);
    assert!(history[3..].iter().all(|e| e.kind == HistoryKind::Update));
    // One update of the value fields, one addition per counter, one change per set value:
    // stock 15 → 7, money 1.50 → 2.00, tags {a, b, c} → {b, d}.
    assert_eq!(history.len(), 3 + 1 + 2 + 3);
    let update = &history[3];
    let fields: Vec<&str> = update.changes.keys().map(String::as_str).collect();
    assert_eq!(fields, ["address.city", "name", "price", "qty"]);
    // Then counters by path, then each set's additions before its removals, in set order.
    let rest: Vec<(String, &str, String)> = history[4..]
        .iter()
        .flat_map(|e| e.changes.iter())
        .map(|(path, change)| {
            let value = match change {
                HistoryChange::SetAdd(v) | HistoryChange::SetRemove(v) => format!("{v:?}"),
                _ => String::new(),
            };
            (path.clone(), change.op(), value)
        })
        .collect();
    let s = |v: &str| format!("{:?}", Value::from(v));
    assert_eq!(
        rest,
        [
            ("money".into(), "add", String::new()),
            ("stock".into(), "add", String::new()),
            ("tags".into(), "setAdd", s("d")),
            ("tags".into(), "setRemove", s("a")),
            ("tags".into(), "setRemove", s("c")),
        ]
    );
}

#[test]
fn replacing_a_record_that_already_shows_the_values_writes_nothing() {
    let mut db = open(1);
    import(&mut db, OnExisting::Fail, &text(&[NEW_R1])).unwrap();
    let vector = db.version_vector().unwrap();
    assert_eq!(
        import(&mut db, OnExisting::Replace, &text(&[NEW_R1])).unwrap(),
        report(0, 1, 0)
    );
    assert_eq!(db.version_vector().unwrap(), vector);
}

#[test]
fn a_replacement_syncs_as_edits_and_keeps_another_devices_additions() {
    let mut a = with_r1();
    let mut b = open(2);
    b.apply(&a.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    // While `a` imports, `b` adds to the counter and the set.
    b.add("items", "r1", "stock", &Value::Integer(100)).unwrap();
    b.set_add("items", "r1", "tags", &Value::from("e")).unwrap();
    import(&mut a, OnExisting::Replace, &text(&[NEW_R1])).unwrap();
    let from_a = a.entries_since(&b.version_vector().unwrap()).unwrap();
    let from_b = b.entries_since(&a.version_vector().unwrap()).unwrap();
    a.apply(&from_b).unwrap();
    b.apply(&from_a).unwrap();
    assert_eq!(values(&a, "r1"), values(&b, "r1"));
    let shown = values(&a, "r1");
    assert_eq!(shown["name"], Value::from("Green tea"));
    assert_eq!(
        shown["stock"],
        Value::Decimal(Decimal::new(107, 0).unwrap())
    );
    let tags = ["b", "d", "e"].map(Value::from).to_vec();
    assert_eq!(shown["tags"], Value::Array(tags));
}

#[test]
fn replace_closes_the_conflict_of_a_field_even_when_it_shows_the_lines_value() {
    let mut a = open(1);
    a.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .unwrap();
    let mut b = open(2);
    b.apply(&a.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    a.update("items", "r1", &record(&json!({ "name": "Green tea" })))
        .unwrap();
    b.update("items", "r1", &record(&json!({ "name": "Black tea" })))
        .unwrap();
    a.apply(&b.entries_since(&a.version_vector().unwrap()).unwrap())
        .unwrap();
    let conflicts = a.conflicts("items", "r1").unwrap().expect("in conflict");
    assert!(conflicts.fields.contains_key("name"));
    let shown = values(&a, "r1")["name"].clone();
    let Value::String(shown) = shown else {
        panic!()
    };
    let line = format!(r#"{{"collection":"items","key":"r1","values":{{"name":"{shown}"}}}}"#);
    import(&mut a, OnExisting::Replace, &text(&[&line])).unwrap();
    assert!(!a.get("items", "r1").unwrap().unwrap().in_conflict);
    assert_eq!(values(&a, "r1")["name"], Value::String(shown));
}

#[test]
fn a_replacement_that_fails_stores_nothing() {
    let mut db = with_r1();
    let before = export(&db);
    let input = text(&[
        NEW_R1,
        r#"{"collection":"items","key":"r2","values":{"price":1}}"#,
    ]);
    let error = import(&mut db, OnExisting::Replace, &input).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Required);
    assert!(error.message().starts_with("line 3: "), "{error}");
    assert_eq!(export(&db), before);
    // A replacement checks the line like an insert: a required field left out.
    let input = text(&[r#"{"collection":"items","key":"r1","values":{"price":1}}"#]);
    assert_eq!(
        kind(import(&mut db, OnExisting::Replace, &input)),
        ErrorKind::Required
    );
    assert_eq!(export(&db), before);
}

#[test]
fn a_staged_import_reads_its_pieces_as_one_import() {
    let mut db = with_r1();
    let input = text(&[
        NEW_R1,
        r#"{"collection":"items","key":"r2","values":{"name":"Mug é"}}"#,
    ]);
    let import = db
        .import_begin(&ImportOptions::default().with_on_existing(OnExisting::Replace))
        .unwrap();
    // Pieces split anywhere, inside a line and inside a character.
    for piece in input.as_bytes().chunks(7) {
        db.import_chunk(import, piece).unwrap();
    }
    db.import_chunk(import, b"").unwrap();
    assert_eq!(db.import_finish(import).unwrap(), report(1, 1, 0));
    assert_eq!(values(&db, "r2")["name"], Value::from("Mug é"));

    let mut direct = with_r1();
    let options = ImportOptions::default().with_on_existing(OnExisting::Replace);
    direct
        .import_with(&options, &mut Bytes::new(input.as_bytes()))
        .unwrap();
    assert_eq!(export(&db), export(&direct));

    // It has ended.
    assert_eq!(kind(db.import_finish(import)), ErrorKind::InvalidValue);
    assert_eq!(kind(db.import_chunk(import, b"x")), ErrorKind::InvalidValue);
}

#[test]
fn staged_imports_under_way_together_keep_their_own_text() {
    let mut db = open(1);
    let one = db.import_begin(&ImportOptions::default()).unwrap();
    let two = db.import_begin(&ImportOptions::default()).unwrap();
    assert_ne!(one, two);
    let first = text(&[r#"{"collection":"items","key":"a","values":{"name":"A"}}"#]);
    let second = text(&[r#"{"collection":"items","key":"b","values":{"name":"B"}}"#]);
    for (x, y) in first.as_bytes().chunks(5).zip(second.as_bytes().chunks(5)) {
        db.import_chunk(one, x).unwrap();
        db.import_chunk(two, y).unwrap();
    }
    db.import_abort(one).unwrap();
    assert_eq!(db.import_finish(two).unwrap(), report(1, 0, 0));
    assert!(db.get("items", "a").unwrap().is_none());
    assert!(db.get("items", "b").unwrap().is_some());
    assert_eq!(kind(db.import_abort(one)), ErrorKind::InvalidValue);
}

#[test]
fn a_staged_import_that_fails_stores_nothing_and_ends() {
    let mut db = open(1);
    let import = db.import_begin(&ImportOptions::default()).unwrap();
    db.import_chunk(import, text(&["{"]).as_bytes()).unwrap();
    let error = db.import_finish(import).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue);
    assert!(error.message().starts_with("line 2: not JSON"), "{error}");
    assert_eq!(kind(db.import_finish(import)), ErrorKind::InvalidValue);
    assert_eq!(export(&db).lines().count(), 1);
}

#[test]
fn text_left_by_a_database_closed_during_an_import_is_dropped() {
    let path = temp_file("import-left");
    let platform = Arc::new(TestPlatform::new(1_000, 1));
    let open_file = || {
        Database::open(
            Location::File(&path),
            "shop",
            &schemas(),
            Box::new(Arc::clone(&platform)),
        )
        .unwrap()
    };
    let mut db = open_file();
    let import = db.import_begin(&ImportOptions::default()).unwrap();
    db.import_chunk(
        import,
        text(&[r#"{"collection":"items","key":"left","values":{"name":"Left"}}"#]).as_bytes(),
    )
    .unwrap();
    // Not closed: as if the program ended.
    drop(db);
    let tables = || {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'cairn_import'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(tables(), 1);

    // Opened and left unclosed again: only the open can have dropped it.
    drop(open_file());
    assert_eq!(tables(), 0, "dropped when the database opens");

    let mut db = open_file();
    let import = db.import_begin(&ImportOptions::default()).unwrap();
    db.import_chunk(
        import,
        text(&[r#"{"collection":"items","key":"new","values":{"name":"New"}}"#]).as_bytes(),
    )
    .unwrap();
    assert_eq!(db.import_finish(import).unwrap(), report(1, 0, 0));
    assert!(db.get("items", "left").unwrap().is_none());
    assert!(db.get("items", "new").unwrap().is_some());
    db.close().unwrap();
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn a_line_too_long_or_with_too_many_values_is_refused_with_its_number() {
    let mut db = open(1);
    let long = format!(
        r#"{{"collection":"items","key":"r1","values":{{"name":"{}"}}}}"#,
        "x".repeat(DEFAULT_MAX_LINE_BYTES)
    );
    let error = import(&mut db, OnExisting::Fail, &text(&[&long])).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue);
    assert!(
        error.message().starts_with("line 2: longer than"),
        "{error}"
    );

    // One value for each 16 bytes of the limit: 262,144 at the default.
    let many = format!(
        r#"{{"collection":"items","key":"r1","values":{{"tags":[{}"a"]}}}}"#,
        "\"a\",".repeat(1 << 18)
    );
    let error = import(&mut db, OnExisting::Fail, &text(&[&many])).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue);
    assert!(
        error
            .message()
            .starts_with("line 2: more than 262144 values"),
        "{error}"
    );
    assert_eq!(export(&db).lines().count(), 1);
}

#[test]
fn the_app_chooses_the_longest_line() {
    let line = r#"{"collection":"items","key":"r1","values":{"name":"a name of some length"}}"#;
    let input = text(&[line]);
    let mut db = open(1);
    let small = ImportOptions::default().with_max_line_bytes(line.len() - 1);
    let error = db
        .import_with(&small, &mut Bytes::new(input.as_bytes()))
        .unwrap_err();
    assert!(error.message().starts_with("line 1: longer"), "{error}");
    // The limit also allows one value for each 16 bytes.
    let error = db
        .import_with(
            &ImportOptions::default().with_max_line_bytes(HEADER.len().max(line.len())),
            &mut Bytes::new(input.as_bytes()),
        )
        .unwrap_err();
    assert!(error.message().starts_with("line 1: more than"), "{error}");
    for out in [0, cairndb_core::MAX_LINE_LIMIT + 1] {
        let options = ImportOptions::default().with_max_line_bytes(out);
        let error = db
            .import_with(&options, &mut Bytes::new(input.as_bytes()))
            .unwrap_err();
        assert!(error.message().starts_with("`maxLineBytes`"), "{error}");
        assert_eq!(
            db.import_begin(&options).unwrap_err().kind(),
            ErrorKind::InvalidValue
        );
    }
    let fits = ImportOptions::default().with_max_line_bytes(1000);
    assert_eq!(
        db.import_with(&fits, &mut Bytes::new(input.as_bytes()))
            .unwrap(),
        report(1, 0, 0)
    );
}

#[test]
fn replacing_with_the_values_a_record_shows_writes_nothing_for_any_type() {
    let line = r#"{"collection":"items","key":"r1","values":{"address":{"city":"Leeds"},"data":"AAH/","list":[3,1,3],"money":"1.25","name":"Tea","ok":false,"price":0.1,"qty":7,"stock":"-4","tags":["b","a"],"when":1700000000000}}"#;
    let mut db = open(1);
    import(&mut db, OnExisting::Fail, &text(&[line])).unwrap();
    let history = db.history("items", "r1").unwrap().len();
    import(&mut db, OnExisting::Replace, &text(&[line])).unwrap();
    assert_eq!(db.history("items", "r1").unwrap().len(), history);
}

#[test]
fn replace_works_in_local_only_collections() {
    let mut db = open(1);
    let first =
        r#"{"collection":"drafts","key":"d1","values":{"count":"5","marks":["x"],"text":"one"}}"#;
    let second =
        r#"{"collection":"drafts","key":"d1","values":{"count":"2","marks":["y"],"text":"two"}}"#;
    let header = HEADER.replace(r#"["items"]"#, r#"["drafts"]"#);
    let input = |line: &str| format!("{header}\n{line}\n");
    import(&mut db, OnExisting::Fail, &input(first)).unwrap();
    import(&mut db, OnExisting::Replace, &input(second)).unwrap();
    let shown = db.get("drafts", "d1").unwrap().unwrap().values;
    assert_eq!(shown["text"], Value::from("two"));
    assert_eq!(shown["count"], Value::Decimal(Decimal::new(2, 0).unwrap()));
    assert_eq!(shown["marks"], Value::Array(vec![Value::from("y")]));
    // Nothing of it is sent.
    assert_eq!(db.entries_since(&BTreeMap::new()).unwrap(), Vec::new());
}

#[test]
fn replace_leaves_a_delete_conflict_open() {
    let mut a = open(1);
    a.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .unwrap();
    let mut b = open(2);
    b.apply(&a.entries_since(&BTreeMap::new()).unwrap())
        .unwrap();
    a.delete("items", "r1").unwrap();
    b.update("items", "r1", &record(&json!({ "name": "Black tea" })))
        .unwrap();
    a.apply(&b.entries_since(&a.version_vector().unwrap()).unwrap())
        .unwrap();
    assert!(
        a.conflicts("items", "r1")
            .unwrap()
            .unwrap()
            .delete
            .is_some()
    );
    let line = r#"{"collection":"items","key":"r1","values":{"name":"Green tea"}}"#;
    assert_eq!(
        import(&mut a, OnExisting::Replace, &text(&[line])).unwrap(),
        report(0, 1, 0)
    );
    assert_eq!(values(&a, "r1")["name"], Value::from("Green tea"));
    assert!(
        a.conflicts("items", "r1")
            .unwrap()
            .unwrap()
            .delete
            .is_some()
    );
}
