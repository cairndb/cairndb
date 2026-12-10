//! Property tests: random queries over random records, compared with a plain evaluator of
//! `spec/query.md` written here, record by record, with no SQL.
//!
//! The seed is fixed, so CI runs the same cases every time. Set `CAIRNDB_QUERY_SEED` to try
//! others.

#![allow(
    clippy::many_single_char_names,
    clippy::cast_possible_truncation,
    reason = "short names for compared pairs; test sizes are small"
)]

// The random source is shared with the property tests inside the crate.
#[path = "../src/test_random.rs"]
mod random;

use random::Random;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::Arc;

use cairndb_core::{
    Cursor, Database, Decimal, ErrorKind, Location, Query, Read, Record, Schema, TestPlatform,
    Value,
};
use serde_json::{Value as JsonValue, json};

const SCHEMA: &str = r#"{"version": 1, "collections": {"items": {
    "primaryKey": "id",
    "fields": {
        "id": {"type": "string"},
        "s": {"type": "string"},
        "n": {"type": "number"},
        "i": {"type": "integer"},
        "b": {"type": "boolean"},
        "d": {"type": "date"},
        "y": {"type": "bytes"},
        "c": {"type": "counter", "scale": 2},
        "tags": {"type": "array", "items": "string", "conflicts": "set"},
        "arr": {"type": "array", "items": "integer"},
        "o": {"type": "object", "fields": {"t": {"type": "string"}, "k": {"type": "integer"}}}
    },
    "indexes": [["s", "n"], ["i"], ["d"], ["c"], ["o.t", "i"], ["b"]]
}}}"#;

/// The fields a query can name, with their types.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ty {
    Key,
    Str,
    Num,
    Int,
    Bool,
    Date,
    Bytes,
    Counter,
    Set,
    Arr,
}

const FIELDS: [(&str, Ty); 12] = [
    ("id", Ty::Key),
    ("s", Ty::Str),
    ("n", Ty::Num),
    ("i", Ty::Int),
    ("b", Ty::Bool),
    ("d", Ty::Date),
    ("y", Ty::Bytes),
    ("c", Ty::Counter),
    ("tags", Ty::Set),
    ("arr", Ty::Arr),
    ("o.t", Ty::Str),
    ("o.k", Ty::Int),
];

const STRINGS: [&str; 18] = [
    "",
    "a",
    "A",
    "ab",
    "abc",
    "a%",
    "a_c",
    "%",
    "Zebra",
    "zebra",
    "\u{e9}",
    "e\u{301}",
    "\u{fb01}",
    "\u{1F600}",
    "\u{1F600}a",
    "\u{FFFF}",
    "b",
    "\u{10FFFF}",
];
const KEYS: [&str; 10] = [
    "k1",
    "k2",
    "k10",
    "K1",
    "\u{e9}",
    "\u{1F600}",
    "\u{fb01}",
    "a b",
    "k%",
    "z",
];
const NUMBERS: [f64; 8] = [-2.5, 0.0, 1.0, 1.5, 3.0, -1e300, 1e300, 0.1];
const INTEGERS: [i64; 8] = [-3, -1, 0, 1, 2, 3, i64::MAX, i64::MIN];
const DATES: [i64; 4] = [0, 1_700_000_000_000, 1_700_000_000_001, -5];
const BYTES: [&[u8]; 6] = [&[], &[0], &[0, 1], &[1], &[255], &[0, 0]];
const UNITS: [i64; 7] = [0, 1, -1, 1250, -1250, 100, 99_999];

fn random_value(rng: &mut Random, ty: Ty) -> Value {
    match ty {
        Ty::Key => Value::from(*rng.pick(&KEYS)),
        Ty::Str => Value::from(*rng.pick(&STRINGS)),
        Ty::Num => Value::Number(*rng.pick(&NUMBERS)),
        Ty::Int => Value::Integer(*rng.pick(&INTEGERS)),
        Ty::Bool => Value::Bool(rng.chance(50)),
        Ty::Date => Value::Integer(*rng.pick(&DATES)),
        Ty::Bytes => Value::Bytes(rng.pick(&BYTES).to_vec()),
        Ty::Counter => {
            Value::Decimal(Decimal::new(i128::from(*rng.pick(&UNITS)), 2).expect("scale 2"))
        }
        Ty::Set => Value::from(*rng.pick(&["x", "y", "", "\u{1F600}", "X"])),
        Ty::Arr => Value::Integer(*rng.pick(&[-1, 0, 1, 2, i64::MAX])),
    }
}

/// A value in the query form, through the cursor's own conversion.
fn query_json(value: &Value) -> JsonValue {
    Cursor {
        values: vec![value.clone()],
        key: String::new(),
    }
    .to_json()["values"][0]
        .clone()
}

/// Writes random records: inserts, updates that set or unset fields, counter additions, set
/// changes and deletes.
fn fill(db: &mut Database, platform: &TestPlatform, rng: &mut Random) {
    let mut time = 1000;
    for _ in 0..60 {
        time += 10;
        platform.set_time(time);
        let key = *rng.pick(&KEYS);
        let exists = db.get("items", key).expect("get").is_some();
        let action = rng.below(10);
        if !exists {
            let mut record = BTreeMap::from([("id".to_owned(), Value::from(key))]);
            for (path, ty) in FIELDS {
                if matches!(ty, Ty::Key | Ty::Counter | Ty::Set) || !rng.chance(75) {
                    continue;
                }
                let value = if ty == Ty::Arr {
                    Value::Array((0..rng.below(3)).map(|_| random_value(rng, ty)).collect())
                } else {
                    random_value(rng, ty)
                };
                record.insert(path.to_owned(), value);
            }
            db.insert("items", &record).expect("insert");
        } else if action == 0 {
            db.delete("items", key).expect("delete");
        } else if action < 3 {
            let amount = Value::Decimal(Decimal::new(i128::from(*rng.pick(&UNITS)), 2).unwrap());
            db.add("items", key, "c", &amount).expect("add");
        } else if action < 5 {
            let item = random_value(rng, Ty::Set);
            if rng.chance(70) {
                db.set_add("items", key, "tags", &item).expect("set add");
            } else {
                db.set_remove("items", key, "tags", &item)
                    .expect("set remove");
            }
        } else {
            let (path, ty) = *rng.pick(&FIELDS[1..]);
            if matches!(ty, Ty::Counter | Ty::Set) {
                continue;
            }
            let value = if rng.chance(25) {
                Value::Null
            } else if ty == Ty::Arr {
                Value::Array((0..rng.below(3)).map(|_| random_value(rng, ty)).collect())
            } else {
                random_value(rng, ty)
            };
            db.update("items", key, &BTreeMap::from([(path.to_owned(), value)]))
                .expect("update");
        }
    }
}

/// A database filled by random writes, its own and those of a second device writing at the
/// same time, so that records have conflicts and delete conflicts, which queries read too.
fn filled(schema: &Schema, round: u64, rng: &mut Random) -> Database {
    let device = |seed: u64, byte: u8| {
        let platform = Arc::new(TestPlatform::new(1000, seed).with_device_byte(byte));
        let db = Database::open(
            Location::Memory,
            "props",
            std::slice::from_ref(schema),
            Box::new(Arc::clone(&platform)),
        )
        .expect("open");
        (db, platform)
    };
    let (mut db, platform) = device(round + 1, 0x01);
    let (mut other, other_platform) = device(round + 101, 0xff);
    fill(&mut db, &platform, rng);
    send(&db, &mut other);
    fill(&mut db, &platform, rng);
    fill(&mut other, &other_platform, rng);
    send(&other, &mut db);
    db
}

/// Gives `to` every write of `from` it lacks.
fn send(from: &Database, to: &mut Database) {
    let entries = from
        .entries_since(&to.version_vector().expect("vector"))
        .expect("entries");
    let report = to.apply(&entries).expect("apply");
    assert!(
        report.refused.is_empty() && report.held_back == 0,
        "{report:?}"
    );
}

// ---- Random queries ----

fn random_field_cond(rng: &mut Random) -> (String, JsonValue) {
    let (path, ty) = *rng.pick(&FIELDS);
    let value = |rng: &mut Random| query_json(&random_value(rng, ty));
    let op: JsonValue = match ty {
        Ty::Set | Ty::Arr => match rng.below(3) {
            0 => json!({ "$exists": rng.chance(50) }),
            _ => json!({ "$has": value(rng) }),
        },
        _ => {
            let text = matches!(ty, Ty::Key | Ty::Str);
            match rng.below(if text { 14 } else { 12 }) {
                0 => value(rng),
                1 => JsonValue::Null,
                2 => json!({ "$eq": value(rng) }),
                3 => json!({ "$ne": if rng.chance(20) { JsonValue::Null } else { value(rng) } }),
                4 => json!({ "$gt": value(rng) }),
                5 => json!({ "$gte": value(rng) }),
                6 => json!({ "$lt": value(rng) }),
                7 => json!({ "$lte": value(rng), "$gt": value(rng) }),
                8 | 9 => {
                    let mut list: Vec<JsonValue> = (0..=rng.below(3)).map(|_| value(rng)).collect();
                    if rng.chance(30) {
                        list.push(JsonValue::Null);
                    }
                    let name = if rng.below(2) == 0 { "$in" } else { "$nin" };
                    json!({ name: list })
                }
                10 | 11 => json!({ "$exists": rng.chance(50) }),
                12 => json!({ "$startsWith": value(rng) }),
                _ => json!({ "$contains": value(rng) }),
            }
        }
    };
    (path.to_owned(), op)
}

fn random_where(rng: &mut Random, depth: usize) -> JsonValue {
    let mut object = serde_json::Map::new();
    for _ in 0..rng.below(3) {
        let choice = if depth >= 3 { 0 } else { rng.below(6) };
        match choice {
            0..=2 => {
                let (path, cond) = random_field_cond(rng);
                object.insert(path, cond);
            }
            3 => {
                let list = (0..=rng.below(3))
                    .map(|_| random_where(rng, depth + 1))
                    .collect();
                object.insert("$and".into(), JsonValue::Array(list));
            }
            4 => {
                let list = (0..=rng.below(3))
                    .map(|_| random_where(rng, depth + 1))
                    .collect();
                object.insert("$or".into(), JsonValue::Array(list));
            }
            _ => {
                object.insert("$not".into(), random_where(rng, depth + 1));
            }
        }
    }
    JsonValue::Object(object)
}

fn random_query(rng: &mut Random, records: &[Record]) -> JsonValue {
    let mut query = serde_json::Map::new();
    if rng.chance(85) {
        query.insert("where".into(), random_where(rng, 0));
    }
    if rng.chance(15) {
        query.insert("hasConflicts".into(), JsonValue::Bool(rng.chance(50)));
    }
    let sortable: Vec<(&str, Ty)> = FIELDS
        .iter()
        .copied()
        .filter(|(_, ty)| !matches!(ty, Ty::Set | Ty::Arr))
        .collect();
    let mut sort = Vec::new();
    if rng.chance(60) {
        let mut paths: Vec<(&str, Ty)> = Vec::new();
        for _ in 0..=rng.below(3) {
            let field = *rng.pick(&sortable);
            if !paths.iter().any(|(p, _)| *p == field.0) {
                paths.push(field);
            }
        }
        for (path, _) in &paths {
            let order = if rng.chance(50) { "asc" } else { "desc" };
            sort.push(match rng.below(3) {
                0 => json!({ *path: order }),
                1 => json!({ *path: { "order": order } }),
                _ => json!({ *path: { "order": order, "empty": if rng.chance(50) { "first" } else { "last" } } }),
            });
        }
        if rng.chance(40) {
            // A cursor: from a record, or made up.
            let key = if !records.is_empty() && rng.chance(70) {
                records[rng.below(records.len())].key.clone()
            } else {
                (*rng.pick(&KEYS)).to_owned()
            };
            let from = records.iter().find(|r| r.key == key);
            let values: Vec<JsonValue> = paths
                .iter()
                .map(|(path, ty)| {
                    let own = from.and_then(|r| field(r, path)).filter(|_| rng.chance(70));
                    match own {
                        Some(v) => query_json(&v),
                        None if rng.chance(30) => JsonValue::Null,
                        None => query_json(&random_value(rng, *ty)),
                    }
                })
                .collect();
            query.insert("after".into(), json!({ "values": values, "key": key }));
        }
        query.insert("sort".into(), JsonValue::Array(sort));
    }
    if rng.chance(30) {
        query.insert("limit".into(), JsonValue::from(rng.below(6)));
    }
    if rng.chance(20) {
        query.insert("skip".into(), JsonValue::from(rng.below(4)));
    }
    if rng.chance(15) {
        query.insert("select".into(), json!(["s", "o.t", "c"]));
    }
    JsonValue::Object(query)
}

// ---- The evaluator ----

/// A field's value in a record read with `get`, `None` if it has none.
fn field(record: &Record, path: &str) -> Option<Value> {
    let mut parts = path.split('.');
    let mut value = record.values.get(parts.next()?)?;
    for part in parts {
        match value {
            Value::Object(map) => value = map.get(part)?,
            _ => return None,
        }
    }
    Some(value.clone())
}

fn ty_of(path: &str) -> Ty {
    FIELDS.iter().find(|(p, _)| *p == path).expect("a field").1
}

/// A query value read back as the record's value type.
fn typed(json: &JsonValue, ty: Ty) -> Value {
    match ty {
        Ty::Key | Ty::Str | Ty::Set => Value::String(json.as_str().expect("a string").into()),
        Ty::Num => Value::Number(json.as_f64().expect("a number")),
        Ty::Int | Ty::Date | Ty::Arr => Value::Integer(json.as_i64().expect("an integer")),
        Ty::Bool => Value::Bool(json.as_bool().expect("a boolean")),
        Ty::Bytes => {
            let text = json.as_str().expect("base64");
            let all: Vec<Vec<u8>> = BYTES.iter().map(|b| b.to_vec()).collect();
            Value::Bytes(
                all.into_iter()
                    .find(|b| query_json(&Value::Bytes(b.clone())) == text)
                    .expect("one of the test byte values"),
            )
        }
        Ty::Counter => Value::Decimal(
            Decimal::parse(json.as_str().expect("a decimal"))
                .and_then(|d| Decimal::new(d.rescale(2)?, 2))
                .expect("scale 2"),
        ),
    }
}

/// Code point order for strings, numeric order otherwise (`spec/query.md` section 4).
fn compare(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::String(x), Value::String(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Value::Number(x), Value::Number(y)) => x.partial_cmp(y).expect("no NaN"),
        (Value::Integer(x), Value::Integer(y)) => x.cmp(y),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        (Value::Bytes(x), Value::Bytes(y)) => x.cmp(y),
        (Value::Decimal(x), Value::Decimal(y)) => x.units().cmp(&y.units()),
        _ => panic!("values of different types: {a:?} and {b:?}"),
    }
}

fn op_holds(value: Option<&Value>, op: &str, arg: &JsonValue, ty: Ty) -> bool {
    let eq = |v: Option<&Value>, arg: &JsonValue| match (v, arg.is_null()) {
        (None, true) => true,
        (Some(_), true) | (None, false) => false,
        (Some(v), false) => compare(v, &typed(arg, ty)) == Ordering::Equal,
    };
    match op {
        "$eq" => eq(value, arg),
        "$ne" => !eq(value, arg),
        "$gt" | "$gte" | "$lt" | "$lte" => value.is_some_and(|v| {
            let o = compare(v, &typed(arg, ty));
            match op {
                "$gt" => o == Ordering::Greater,
                "$gte" => o != Ordering::Less,
                "$lt" => o == Ordering::Less,
                _ => o != Ordering::Greater,
            }
        }),
        "$in" => arg.as_array().expect("list").iter().any(|a| eq(value, a)),
        "$nin" => !arg.as_array().expect("list").iter().any(|a| eq(value, a)),
        "$exists" => value.is_some() == arg.as_bool().expect("bool"),
        "$startsWith" | "$contains" => match value {
            Some(Value::String(s)) => {
                let part = arg.as_str().expect("a string");
                if op == "$startsWith" {
                    s.starts_with(part)
                } else {
                    s.contains(part)
                }
            }
            _ => false,
        },
        "$has" => match value {
            Some(Value::Array(items)) => {
                let item = typed(arg, ty);
                items.iter().any(|i| compare(i, &item) == Ordering::Equal)
            }
            _ => false,
        },
        other => panic!("unknown operator {other}"),
    }
}

fn where_holds(record: &Record, filter: &JsonValue) -> bool {
    filter
        .as_object()
        .expect("a where object")
        .iter()
        .all(|(key, value)| match key.as_str() {
            "$and" => value
                .as_array()
                .unwrap()
                .iter()
                .all(|w| where_holds(record, w)),
            "$or" => value
                .as_array()
                .unwrap()
                .iter()
                .any(|w| where_holds(record, w)),
            "$not" => !where_holds(record, value),
            path => {
                let ty = ty_of(path);
                let own = if ty == Ty::Key {
                    Some(Value::String(record.key.clone()))
                } else {
                    field(record, path)
                };
                match value {
                    JsonValue::Object(ops) => ops
                        .iter()
                        .all(|(op, arg)| op_holds(own.as_ref(), op, arg, ty)),
                    plain => op_holds(own.as_ref(), "$eq", plain, ty),
                }
            }
        })
}

/// `(path, descending, empty first)` per sort entry.
fn sort_entries(query: &JsonValue) -> Vec<(String, bool, bool)> {
    query
        .get("sort")
        .and_then(JsonValue::as_array)
        .map(|list| {
            list.iter()
                .map(|entry| {
                    let (path, how) = entry.as_object().unwrap().iter().next().unwrap();
                    let (order, empty) = match how {
                        JsonValue::String(o) => (o.as_str(), None),
                        long => (long["order"].as_str().unwrap(), long.get("empty")),
                    };
                    let descending = order == "desc";
                    let empty_first = empty.map_or(!descending, |e| e == "first");
                    (path.clone(), descending, empty_first)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Compares two positions: sort values (None for no value) and keys.
fn compare_positions(
    entries: &[(String, bool, bool)],
    a: (&[Option<Value>], &str),
    b: (&[Option<Value>], &str),
) -> Ordering {
    for ((_, descending, empty_first), (x, y)) in entries.iter().zip(a.0.iter().zip(b.0)) {
        let o = match (x, y) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => {
                if *empty_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (Some(_), None) => {
                if *empty_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (Some(x), Some(y)) => {
                let o = compare(x, y);
                if *descending { o.reverse() } else { o }
            }
        };
        if o != Ordering::Equal {
            return o;
        }
    }
    a.1.as_bytes().cmp(b.1.as_bytes())
}

fn position(record: &Record, entries: &[(String, bool, bool)]) -> Vec<Option<Value>> {
    entries
        .iter()
        .map(|(path, _, _)| {
            if ty_of(path) == Ty::Key {
                Some(Value::String(record.key.clone()))
            } else {
                field(record, path)
            }
        })
        .collect()
}

/// The keys `find` must return, and the number `count` must return for the same conditions.
fn evaluate(records: &[Record], query: &JsonValue) -> (Vec<String>, usize) {
    let empty = json!({});
    let filter = query.get("where").unwrap_or(&empty);
    let conflicts = query.get("hasConflicts").and_then(JsonValue::as_bool);
    let mut matching: Vec<&Record> = records
        .iter()
        .filter(|r| where_holds(r, filter) && conflicts.is_none_or(|c| c == r.in_conflict))
        .collect();
    let count = matching.len();
    let entries = sort_entries(query);
    matching.sort_by(|a, b| {
        compare_positions(
            &entries,
            (&position(a, &entries), &a.key),
            (&position(b, &entries), &b.key),
        )
    });
    if let Some(after) = query.get("after") {
        let values: Vec<Option<Value>> = after["values"]
            .as_array()
            .unwrap()
            .iter()
            .zip(&entries)
            .map(|(v, (path, _, _))| (!v.is_null()).then(|| typed(v, ty_of(path))))
            .collect();
        let key = after["key"].as_str().unwrap();
        matching.retain(|r| {
            compare_positions(&entries, (&position(r, &entries), &r.key), (&values, key))
                == Ordering::Greater
        });
    }
    let skip = query.get("skip").and_then(JsonValue::as_u64).unwrap_or(0) as usize;
    let limit = query
        .get("limit")
        .and_then(JsonValue::as_u64)
        .map_or(usize::MAX, |l| l as usize);
    let keys = matching
        .iter()
        .skip(skip)
        .take(limit)
        .map(|r| r.key.clone())
        .collect();
    (keys, count)
}

/// A record with only the paths `select` keeps, as the spec describes.
fn selected(record: &Record, select: &[&str]) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    for (name, value) in &record.values {
        if name == "id" || select.contains(&name.as_str()) {
            out.insert(name.clone(), value.clone());
        } else if let Value::Object(inner) = value {
            let kept: BTreeMap<String, Value> = inner
                .iter()
                .filter(|(k, _)| select.contains(&format!("{name}.{k}").as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if !kept.is_empty() {
                out.insert(name.clone(), Value::Object(kept));
            }
        }
    }
    out
}

#[test]
fn random_queries_agree_with_the_evaluator() {
    let seed = random::setting("QUERY", "SEED", 20_261_209_u64);
    let mut rng = Random(seed);
    let schema = Schema::parse(SCHEMA).expect("the test schema");
    let (mut queries, mut nonempty, mut usable, mut in_conflict) = (0, 0, 0, 0);
    for round in 0..8 {
        let db = filled(&schema, round, &mut rng);
        // The evaluator reads records with `get`, so the two read paths check each other.
        let records: Vec<Record> = KEYS
            .iter()
            .filter_map(|key| db.get("items", key).expect("get"))
            .collect();
        in_conflict += records.iter().filter(|r| r.in_conflict).count();
        let all = db.find("items", &Query::default()).expect("find all");
        let mut sorted = records.clone();
        sorted.sort_by(|a, b| a.key.as_bytes().cmp(b.key.as_bytes()));
        assert_eq!(
            all.records, sorted,
            "find with no conditions reads what get reads"
        );
        for _ in 0..250 {
            let json = random_query(&mut rng, &records);
            let query = Query::from_json(&json).unwrap_or_else(|e| panic!("{json}: {e}"));
            let (expected, expected_count) = evaluate(&records, &json);
            let found = db
                .find("items", &query)
                .unwrap_or_else(|e| panic!("seed {seed}: {json}: {e}"));
            let keys: Vec<String> = found.records.iter().map(|r| r.key.clone()).collect();
            assert_eq!(keys, expected, "seed {seed}, round {round}: {json}");
            queries += 1;
            nonempty += usize::from(!keys.is_empty());
            // Each returned record is the record as `get` reads it, or its selected fields.
            for record in &found.records {
                let full = records.iter().find(|r| r.key == record.key).unwrap();
                match json.get("select") {
                    None => assert_eq!(record, full),
                    Some(_) => assert_eq!(record.values, selected(full, &["s", "o.t", "c"])),
                }
            }
            // The cursor is the last record's position; the page after it continues the list.
            if let Some(cursor) = &found.cursor {
                assert_eq!(&cursor.key, keys.last().unwrap());
                let mut rest_json = json.clone();
                let rest = rest_json.as_object_mut().unwrap();
                rest.remove("skip");
                rest.remove("limit");
                rest.insert("after".into(), cursor.to_json());
                let (rest_expected, _) = evaluate(&records, &rest_json);
                let rest_found = db
                    .find("items", &Query::from_json(&rest_json).unwrap())
                    .unwrap_or_else(|e| panic!("{rest_json}: {e}"));
                let rest_keys: Vec<String> =
                    rest_found.records.iter().map(|r| r.key.clone()).collect();
                assert_eq!(rest_keys, rest_expected, "after the cursor: {rest_json}");
            }
            // findOne is the first of find with limit 1.
            let one = db.find_one("items", &query).expect("findOne");
            let mut first_json = json.clone();
            first_json["limit"] = JsonValue::from(1);
            let (first, _) = evaluate(&records, &first_json);
            assert_eq!(
                one.map(|r| r.key),
                first.into_iter().next(),
                "findOne: {json}"
            );
            // count, with the parts count takes.
            let mut count_json = serde_json::Map::new();
            for part in ["where", "hasConflicts"] {
                if let Some(v) = json.get(part) {
                    count_json.insert(part.into(), v.clone());
                }
            }
            let count_query = Query::from_json(&JsonValue::Object(count_json)).unwrap();
            assert_eq!(
                db.count("items", &count_query).expect("count"),
                expected_count as u64,
                "count: {json}"
            );
            let explained = db.explain("items", &query, Read::Find).expect("explain");
            usable += usize::from(explained.index_usable);
        }
    }
    println!(
        "{queries} random queries, {nonempty} with results, {usable} with a usable index; {in_conflict} records in conflict"
    );
    assert!(nonempty > queries / 4, "too few queries match anything");
    assert!(in_conflict > 0, "no record was in conflict");
}

#[test]
fn every_operator_on_every_type_is_checked() {
    let schema = Schema::parse(SCHEMA).unwrap();
    let db = Database::open(
        Location::Memory,
        "props",
        &[schema],
        Box::new(TestPlatform::new(1000, 1)),
    )
    .unwrap();
    let mut rng = Random(7);
    for (path, ty) in FIELDS {
        let value = query_json(&random_value(&mut rng, ty));
        for op in [
            "$eq",
            "$ne",
            "$gt",
            "$gte",
            "$lt",
            "$lte",
            "$in",
            "$nin",
            "$exists",
            "$startsWith",
            "$contains",
            "$has",
        ] {
            let arg = match op {
                "$in" | "$nin" => json!([value]),
                "$exists" => json!(true),
                "$startsWith" | "$contains" => json!("a"),
                _ => value.clone(),
            };
            let query = Query::from_json(&json!({ "where": { path: { op: arg } } })).unwrap();
            let text = matches!(ty, Ty::Key | Ty::Str);
            let array = matches!(ty, Ty::Set | Ty::Arr);
            let allowed = match op {
                "$exists" => true,
                "$has" => array,
                "$startsWith" | "$contains" => text,
                _ => !array,
            };
            let result = db.find("items", &query);
            match (allowed, result) {
                (true, Ok(_)) => {}
                (false, Err(e)) => assert_eq!(e.kind(), ErrorKind::InvalidQuery, "{path} {op}"),
                (true, Err(e)) => panic!("{path} {op}: {e}"),
                (false, Ok(_)) => panic!("{path} {op} should fail"),
            }
        }
    }
}
