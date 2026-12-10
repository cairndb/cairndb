//! Queries: options, warnings, errors and paging that the vectors and the property tests do not
//! cover on their own.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use cairndb_core::{
    Database, ErrorKind, Location, Query, QueryOptions, Read, Schema, SlowQuery, TestPlatform,
    Value,
};

const V1: &str = r#"{"version": 1, "collections": {"notes": {
    "primaryKey": "id",
    "fields": {
        "id": {"type": "string"},
        "title": {"type": "string"},
        "rank": {"type": "integer"},
        "old": {"type": "string"},
        "data": {"type": "bytes"},
        "flags": {"type": "array", "items": "boolean"},
        "scores": {"type": "array", "items": "number"},
        "blobs": {"type": "array", "items": "bytes"}
    },
    "indexes": [["title"]]
}}}"#;

fn open() -> Database {
    let schema = Schema::parse(V1).unwrap();
    let mut db = Database::open(
        Location::Memory,
        "notes",
        &[schema],
        Box::new(TestPlatform::new(1000, 3)),
    )
    .unwrap();
    for (i, title) in ["a%b", "a_b", "aXb", "A", "100%", "ab"].iter().enumerate() {
        let i = i64::try_from(i).unwrap();
        let record = BTreeMap::from([
            ("id".to_owned(), Value::from(format!("n{i}"))),
            ("title".to_owned(), Value::from(*title)),
            ("rank".to_owned(), Value::Integer(i % 3)),
            (
                "data".to_owned(),
                Value::Bytes(vec![0, u8::try_from(i).unwrap()]),
            ),
            (
                "flags".to_owned(),
                Value::Array(vec![Value::Bool(i % 2 == 0)]),
            ),
            (
                "scores".to_owned(),
                Value::Array(vec![Value::Number(1.5), Value::Integer(i)]),
            ),
            (
                "blobs".to_owned(),
                Value::Array(vec![Value::Bytes(vec![255, 0])]),
            ),
        ]);
        db.insert("notes", &record).unwrap();
    }
    db
}

fn q(text: &str) -> Query {
    Query::parse(text).unwrap()
}

fn keys(db: &Database, query: &str) -> Vec<String> {
    db.find("notes", &q(query))
        .unwrap()
        .records
        .into_iter()
        .map(|r| r.key)
        .collect()
}

#[test]
fn text_conditions_have_no_wildcards_and_keep_case() {
    let db = open();
    assert_eq!(
        keys(&db, r#"{"where": {"title": {"$contains": "%"}}}"#),
        ["n0", "n4"]
    );
    assert_eq!(
        keys(&db, r#"{"where": {"title": {"$contains": "_"}}}"#),
        ["n1"]
    );
    assert_eq!(
        keys(&db, r#"{"where": {"title": {"$startsWith": "a"}}}"#),
        ["n0", "n1", "n2", "n5"]
    );
    assert_eq!(
        keys(&db, r#"{"where": {"title": {"$startsWith": "A"}}}"#),
        ["n3"]
    );
    assert_eq!(
        keys(
            &db,
            r#"{"where": {"$not": {"title": {"$startsWith": "a"}}}}"#
        ),
        ["n3", "n4"]
    );
}

#[test]
fn has_on_arrays_of_booleans_numbers_and_bytes() {
    let db = open();
    assert_eq!(
        keys(&db, r#"{"where": {"flags": {"$has": true}}}"#),
        ["n0", "n2", "n4"]
    );
    assert_eq!(keys(&db, r#"{"where": {"scores": {"$has": 2}}}"#), ["n2"]);
    assert_eq!(
        keys(&db, r#"{"where": {"scores": {"$has": 1.5}}}"#).len(),
        6
    );
    assert_eq!(
        keys(&db, r#"{"where": {"blobs": {"$has": "/wA="}}}"#).len(),
        6
    );
    assert_eq!(
        keys(&db, r#"{"where": {"data": {"$gte": "AAM="}}}"#),
        ["n3", "n4", "n5"]
    );
    let e = db
        .find(
            "notes",
            &q(r#"{"where": {"blobs": {"$has": "not base64"}}}"#),
        )
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidQuery);
}

#[test]
fn development_mode_warns_about_slow_queries() {
    let mut db = open();
    let seen: Arc<Mutex<Vec<SlowQuery>>> = Arc::default();
    let sink = Arc::clone(&seen);
    db.set_query_options(
        QueryOptions::default()
            .with_development(true)
            .with_slow_query_handler(Box::new(move |w| sink.lock().unwrap().push(w.clone()))),
    );
    db.find(
        "notes",
        &q(r#"{"where": {"rank": 1}, "sort": [{"title": "asc"}]}"#),
    )
    .unwrap();
    db.count("notes", &q(r#"{"where": {"title": "A"}}"#))
        .unwrap();
    db.find("notes", &q(r"{}")).unwrap();
    assert!(
        seen.lock().unwrap().is_empty(),
        "usable or unconditioned: no warning"
    );
    db.find(
        "notes",
        &q(r#"{"where": {"rank": {"$gt": 0}}, "sort": [{"old": "desc"}]}"#),
    )
    .unwrap();
    db.count("notes", &q(r#"{"where": {"$not": {"title": "A"}}}"#))
        .unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].collection, "notes");
    assert_eq!(seen[0].fields, ["rank", "old"]);
    assert_eq!(seen[0].suggested_index, ["rank", "old"]);
    assert_eq!(seen[1].suggested_index, ["title"]);
}

#[test]
fn require_index_fails_find_and_count_with_no_index() {
    let mut db = open();
    db.set_query_options(QueryOptions::default().with_require_index(true));
    for read in [
        r#"{"where": {"rank": 1}}"#,
        r#"{"sort": [{"rank": "asc"}]}"#,
        r#"{"where": {"title": {"$contains": "a"}}}"#,
    ] {
        let e = db.find("notes", &q(read)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NoIndex, "{read}");
        assert_eq!(e.name(), "noIndex");
    }
    let e = db
        .count("notes", &q(r#"{"where": {"rank": 1}}"#))
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NoIndex);
    assert_eq!(
        db.count("notes", &q(r#"{"hasConflicts": false}"#)).unwrap(),
        6
    );
    // An invalid query is invalidQuery, even with no usable index.
    let e = db
        .find("notes", &q(r#"{"where": {"rank": "x"}}"#))
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidQuery);
    // explain neither fails nor warns.
    let explained = db
        .explain("notes", &q(r#"{"where": {"rank": 1}}"#), Read::Find)
        .unwrap();
    assert!(explained.needs_index && !explained.index_usable);
}

#[test]
fn pages_follow_each_other_by_cursor() {
    let db = open();
    let base = q(r#"{"sort": [{"rank": "desc"}, {"title": "asc"}], "limit": 2}"#);
    let all = keys(&db, r#"{"sort": [{"rank": "desc"}, {"title": "asc"}]}"#);
    let mut seen = Vec::new();
    let mut query = base.clone();
    loop {
        let found = db.find("notes", &query).unwrap();
        if found.records.is_empty() {
            assert_eq!(found.cursor, None);
            break;
        }
        seen.extend(found.records.iter().map(|r| r.key.clone()));
        query = base.clone().with_after(&found.cursor.unwrap());
    }
    assert_eq!(seen, all);
}

#[test]
fn a_cursor_outlives_its_record() {
    let mut db = open();
    let found = db
        .find("notes", &q(r#"{"sort": [{"title": "asc"}], "limit": 3}"#))
        .unwrap();
    let cursor = found.cursor.unwrap();
    db.delete("notes", &cursor.key).unwrap();
    let rest = db
        .find(
            "notes",
            &q(r#"{"sort": [{"title": "asc"}]}"#).with_after(&cursor),
        )
        .unwrap();
    let all = keys(&db, r#"{"sort": [{"title": "asc"}]}"#);
    let rest: Vec<String> = rest.records.into_iter().map(|r| r.key).collect();
    assert_eq!(rest, all[2..]);
}

#[test]
fn queries_name_fields_of_the_current_schema_only() {
    let v1 = Schema::parse(V1).unwrap();
    let v2 = Schema::parse(
        &V1.replace(r#""version": 1"#, r#""version": 2"#)
            .replace(r#""old": {"type": "string"},"#, ""),
    )
    .unwrap();
    let mut db = Database::open(
        Location::Memory,
        "notes",
        std::slice::from_ref(&v1),
        Box::new(TestPlatform::new(1000, 3)),
    )
    .unwrap();
    assert!(db.find("notes", &q(r#"{"where": {"old": "x"}}"#)).is_ok());
    db.migrate(&[v1, v2]).unwrap();
    for read in [
        r#"{"where": {"old": "x"}}"#,
        r#"{"sort": [{"old": "asc"}]}"#,
        r#"{"select": ["old"]}"#,
    ] {
        let e = db.find("notes", &q(read)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidQuery, "{read}");
        assert!(e.message().contains("old"), "{}", e.message());
    }
}

#[test]
fn errors_say_which_part_is_wrong() {
    let db = open();
    let message = |text: &str| db.find("notes", &q(text)).unwrap_err().message().to_owned();
    assert!(
        message(r#"{"where": {"$or": [{"rank": 1}, {"rank": "x"}]}}"#)
            .starts_with("where.$or[1].rank.$eq:")
    );
    assert!(message(r#"{"sort": [{"title": "asc"}, {"flags": "asc"}]}"#).starts_with("sort[1]:"));
    assert!(
        message(r#"{"sort": [{"title": "asc"}], "after": {"values": [1], "key": "k"}}"#)
            .starts_with("after.values[0]:")
    );
    let e = db
        .count("notes", &q(r#"{"select": ["title"]}"#))
        .unwrap_err();
    assert!(e.message().starts_with("select:"), "{}", e.message());
    let e = db.find("none", &Query::default()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidValue);
    let e = Query::parse("{").unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidQuery);
}

#[test]
fn values_must_fit_their_field() {
    let db = open();
    for read in [
        r#"{"where": {"title": 1}}"#,
        r#"{"where": {"title": "a\u0000"}}"#,
        r#"{"where": {"rank": 1.5}}"#,
        r#"{"where": {"rank": {"$in": [1, "2"]}}}"#,
        r#"{"where": {"data": "not base64"}}"#,
        r#"{"where": {"data": {"$startsWith": "AA=="}}}"#,
        r#"{"where": {"flags": {"$has": 1}}}"#,
        r#"{"where": {"flags": true}}"#,
        r#"{"where": {"id": {"$has": "x"}}}"#,
    ] {
        let e = db.find("notes", &q(read)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidQuery, "{read}");
    }
    // A whole number is a valid number value, and 2.0 a valid integer.
    assert_eq!(keys(&db, r#"{"where": {"rank": 2.0}}"#), ["n2", "n5"]);
}

#[test]
fn find_one_and_skip() {
    let db = open();
    let one = db
        .find_one(
            "notes",
            &q(r#"{"sort": [{"title": "desc"}], "skip": 1, "limit": 0}"#),
        )
        .unwrap()
        .unwrap();
    assert_eq!(one.key, "n1");
    assert_eq!(keys(&db, r#"{"skip": 4}"#), ["n4", "n5"]);
    assert_eq!(keys(&db, r#"{"skip": 9}"#), Vec::<String>::new());
}

#[test]
fn long_conditions_stay_within_sqlite_limits() {
    let db = open();
    // 1,100 $or branches and 1,100 $and entries: SQLite allows an expression depth of 1,000.
    let branches: Vec<String> = (0..1100).map(|i| format!(r#"{{"rank": {i}}}"#)).collect();
    let text = format!(r#"{{"where": {{"$or": [{}]}}}}"#, branches.join(","));
    assert_eq!(keys(&db, &text).len(), 6);
    let entries: Vec<String> = (0..1100)
        .map(|i| format!(r#"{{"title": {{"$ne": "t{i}"}}}}"#))
        .collect();
    let text = format!(r#"{{"where": {{"$and": [{}]}}}}"#, entries.join(","));
    assert_eq!(keys(&db, &text).len(), 6);
    // 40 lists of 1,000 values: more than SQLite's 32,766 parameters, so the last values are
    // written as literals. Those must match exactly as parameters do.
    let list: Vec<String> = (100..1100).map(|i| i.to_string()).collect();
    let mut branches: Vec<String> = (0..40)
        .map(|_| format!(r#"{{"rank": {{"$in": [{}]}}}}"#, list.join(",")))
        .collect();
    branches.push(r#"{"title": {"$in": ["a%b", "it's"]}}"#.to_owned());
    branches.push(r#"{"data": "AAM="}"#.to_owned());
    branches.push(r#"{"scores": {"$has": 5}}"#.to_owned());
    branches.push(r#"{"title": {"$startsWith": "a_"}}"#.to_owned());
    let text = format!(r#"{{"where": {{"$or": [{}]}}}}"#, branches.join(","));
    assert_eq!(keys(&db, &text), ["n0", "n1", "n3", "n5"]);
    let explained = db.explain("notes", &q(&text), Read::Find).unwrap();
    assert!(
        explained.sql.contains("X'0003'"),
        "the last values are literals"
    );
}

#[test]
fn null_on_arrays_means_no_value() {
    let db = open();
    assert_eq!(
        keys(&db, r#"{"where": {"flags": null}}"#),
        Vec::<String>::new()
    );
    assert_eq!(
        keys(&db, r#"{"where": {"flags": {"$eq": null}}}"#),
        Vec::<String>::new()
    );
    assert_eq!(keys(&db, r#"{"where": {"flags": {"$ne": null}}}"#).len(), 6);
    assert_eq!(
        keys(&db, r#"{"where": {"id": null}}"#),
        Vec::<String>::new()
    );
    assert_eq!(keys(&db, r#"{"where": {"$not": {"id": null}}}"#).len(), 6);
}

#[test]
fn query_options_left_out_keep_their_values() {
    let mut db = open();
    let rank = q(r#"{"where": {"rank": 1}}"#);
    db.set_query_options(QueryOptions::default().with_require_index(true));
    db.set_query_options(QueryOptions::default().with_development(true));
    assert_eq!(
        db.find("notes", &rank).unwrap_err().kind(),
        ErrorKind::NoIndex
    );
    db.set_query_options(QueryOptions::default().with_require_index(false));
    assert!(db.find("notes", &rank).is_ok());
}
