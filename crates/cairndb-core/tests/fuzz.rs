//! Fuzz tests of the inputs the core reads from outside: entries received from another device
//! (and through them the CBOR reader), schemas, queries and the lines of an import. Each case
//! takes valid inputs and changes them at random, byte by byte or value by value, and checks
//! that the core answers with an error of the right kind or a result, never a panic, and that
//! the database stays whole (its record tables equal what its change log gives).
//!
//! Each target reads its settings from `CAIRNDB_FUZZ_<TARGET>_CASES` (how many cases) and
//! `CAIRNDB_FUZZ_<TARGET>_SEED` (the seed the cases start from), with `<TARGET>` one of
//! `ENTRIES`, `SCHEMA`, `QUERY` and `IMPORT`. A failing case prints its seed;
//! `CAIRNDB_FUZZ_<TARGET>_CASE=<seed>` runs that case alone. The defaults are a short run for
//! every test run; the crate README says how to run a long one.

// The random source is shared with the property tests inside the crate.
#[path = "../src/test_random.rs"]
mod random;
mod support;

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};

use cairndb_core::{Database, Entry, ErrorKind, Location, Query, Schema, TestPlatform, Value};
use random::Random;
use serde_json::{Value as JsonValue, json};
use support::every_type::{full_fields, items_schema};

/// Runs `case` for each seed of a target's cases, and names the seed of a case that panics.
fn run_cases(target: &str, default_cases: u64, case: impl Fn(u64)) {
    let name = format!("FUZZ_{target}");
    if let Some(seed) = random::optional_setting(&name, "CASE") {
        case(seed);
        return;
    }
    let cases = random::setting(&name, "CASES", default_cases);
    let start = random::setting(&name, "SEED", 0x00c0_ffee);
    for i in 0..cases {
        let seed = start.wrapping_add(i);
        assert!(
            catch_unwind(AssertUnwindSafe(|| case(seed))).is_ok(),
            "case {seed} failed; run it alone with CAIRNDB_{name}_CASE={seed}"
        );
    }
}

// --- Changing bytes -------------------------------------------------------------------------

/// Bytes that CBOR heads and lengths often turn on.
const INTERESTING_BYTES: [u8; 16] = [
    0x00, 0x01, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1f, 0x40, 0x7f, 0x80, 0x9f, 0xbf, 0xf9, 0xff,
];

/// Changes `bytes` in one to three places: a bit, a byte, an inserted or removed byte, a cut,
/// or a piece copied from `other`.
fn mutate_bytes(bytes: &mut Vec<u8>, other: &[u8], random: &mut Random) {
    for _ in 0..=random.below(3) {
        if bytes.is_empty() {
            bytes.push(*random.pick(&INTERESTING_BYTES));
            continue;
        }
        let at = random.below(bytes.len());
        match random.below(7) {
            0 => bytes[at] ^= 1 << random.below(8),
            1 => bytes[at] = *random.pick(&INTERESTING_BYTES),
            2 => bytes.insert(at, *random.pick(&INTERESTING_BYTES)),
            3 => {
                bytes.remove(at);
            }
            4 => bytes.truncate(at),
            5 => bytes[at] = u8::try_from(random.below(256)).expect("a byte"),
            _ if !other.is_empty() => {
                let from = random.below(other.len());
                let len = random.below((other.len() - from).min(16)) + 1;
                let piece = other[from..from + len].to_vec();
                let end = (at + len).min(bytes.len());
                bytes.splice(at..end, piece);
            }
            _ => bytes[at] = bytes[at].wrapping_add(1),
        }
    }
}

// --- Changing JSON --------------------------------------------------------------------------

/// Words the core's JSON forms use, so that changed JSON often reaches past the first check.
const WORDS: [&str; 48] = [
    "version",
    "collections",
    "primaryKey",
    "fields",
    "type",
    "items",
    "required",
    "default",
    "conflicts",
    "indexes",
    "local",
    "onDelete",
    "history",
    "scale",
    "string",
    "integer",
    "number",
    "date",
    "boolean",
    "bytes",
    "array",
    "object",
    "counter",
    "set",
    "lastWins",
    "keepBoth",
    "where",
    "sort",
    "limit",
    "skip",
    "after",
    "hasConflicts",
    "$eq",
    "$ne",
    "$gt",
    "$gte",
    "$lt",
    "$in",
    "$nin",
    "$has",
    "$and",
    "$or",
    "$not",
    "$exists",
    "$startsWith",
    "$contains",
    "name",
    "address.city",
];

/// A random JSON value, small or odd: big and odd numbers, long and odd text, nested values.
fn random_json(random: &mut Random, depth: u32) -> JsonValue {
    match random.below(if depth > 2 { 9 } else { 11 }) {
        0 => JsonValue::Null,
        1 => json!(random.chance(50)),
        2 => json!(*random.pick(&[
            0_i64,
            1,
            -1,
            2,
            64,
            i64::MAX,
            i64::MIN,
            9_007_199_254_740_993,
            1_000_000_000_000_000
        ])),
        3 => serde_json::from_str(random.pick(&[
            "1.5",
            "-0.0",
            "1e308",
            "1e-320",
            "18446744073709551616",
            "-9223372036854775809",
            "0.1",
            "12.345678901234567890123",
        ]))
        .expect("a JSON number"),
        4 | 5 => json!(*random.pick(&WORDS)),
        6 => json!(*random.pick(&[
            "",
            "a",
            "é",
            "\u{0}",
            "a.b",
            "..",
            "$",
            "x".repeat(300).as_str()
        ])),
        7 => json!(random.pick(&["AAM=", "/wA=", "not base64", "12.50", "-3", "1e3"])),
        8 => json!(u64::MAX),
        9 => JsonValue::Array(
            (0..random.below(4))
                .map(|_| random_json(random, depth + 1))
                .collect(),
        ),
        _ => JsonValue::Object(
            (0..random.below(4))
                .map(|_| {
                    (
                        (*random.pick(&WORDS)).to_owned(),
                        random_json(random, depth + 1),
                    )
                })
                .collect(),
        ),
    }
}

/// Changes one value somewhere in `json`: replaces it, removes it, or adds a key or an item.
fn mutate_json(json: &mut JsonValue, random: &mut Random) {
    // Walk down to a random value: each level stops here with some chance.
    let stop = random.chance(25);
    match json {
        JsonValue::Object(map) if !map.is_empty() && !stop => {
            let keys: Vec<String> = map.keys().cloned().collect();
            let key = random.pick(&keys).clone();
            match random.below(8) {
                0 => {
                    map.remove(&key);
                }
                1 => {
                    let value = random_json(random, 1);
                    map.insert((*random.pick(&WORDS)).to_owned(), value);
                }
                2 => {
                    let value = map.remove(&key).expect("present");
                    map.insert((*random.pick(&WORDS)).to_owned(), value);
                }
                _ => mutate_json(map.get_mut(&key).expect("present"), random),
            }
        }
        JsonValue::Array(items) if !items.is_empty() && !stop => {
            let at = random.below(items.len());
            match random.below(6) {
                0 => {
                    items.remove(at);
                }
                1 => items.insert(at, random_json(random, 1)),
                2 => {
                    let copy = items[at].clone();
                    items.push(copy);
                }
                _ => mutate_json(&mut items[at], random),
            }
        }
        _ => *json = random_json(random, 1),
    }
}

/// `json` changed in one to three places.
fn mutated(json: &JsonValue, random: &mut Random) -> JsonValue {
    let mut out = json.clone();
    for _ in 0..=random.below(3) {
        mutate_json(&mut out, random);
    }
    out
}

// --- Data to start from ---------------------------------------------------------------------

/// A record of the full `items` schema, with values that fit.
fn record(key: &str, random: &mut Random) -> BTreeMap<String, Value> {
    let mut json = json!({ "id": key, "name": format!("item {}", random.below(5)) });
    let fields = json.as_object_mut().expect("an object");
    let optional = [
        (
            "price",
            json!(f64::from(u8::try_from(random.below(100)).expect("small")) / 4.0),
        ),
        ("qty", json!(random.below(10))),
        (
            "seen",
            json!(1_700_000_000_000_u64 + random.below(1000) as u64),
        ),
        ("ok", json!(random.chance(50))),
        ("list", json!([random.below(3), random.below(3)])),
        ("tags", json!([*random.pick(&["a", "b", "c"])])),
        (
            "address",
            json!({ "city": *random.pick(&["Oslo", "Lima"]), "geo": { "lat": 1.5 } }),
        ),
    ];
    for (name, value) in optional {
        if random.chance(70) {
            fields.insert(name.to_owned(), value);
        }
    }
    let mut out = support::record(&json);
    if random.chance(70) {
        let data = random.pick(&[&[0_u8, 3][..], &[255, 0], &[]]).to_vec();
        out.insert("data".to_owned(), Value::Bytes(data));
    }
    out
}

/// A database in memory with the full `items` schema, whose device id comes from `seed`.
fn open_items(seed: u64) -> Database {
    Database::open(
        Location::Memory,
        "fuzz",
        &[items_schema(1, &full_fields())],
        Box::new(TestPlatform::new(1_000, seed)),
    )
    .expect("opens")
}

/// Random writes of every kind on `db`, in a few transactions.
fn random_writes(db: &mut Database, random: &mut Random, transactions: usize) {
    let keys = ["k1", "k2", "k3", "k4"];
    for _ in 0..transactions {
        let key = *random.pick(&keys);
        // Each write may fail (a record that exists, or none to change): that is fine here.
        let _ = match random.below(7) {
            0 | 1 => db.insert("items", &record(key, random)).map(|_| ()),
            2 => db.update(
                "items",
                key,
                &support::record(
                    &json!({ "price": random.below(9), "address": { "city": "Rome" } }),
                ),
            ),
            3 => db.delete("items", key),
            4 => db.add(
                "items",
                key,
                "stock",
                &Value::Integer(i64::try_from(random.below(9)).expect("small") - 4),
            ),
            5 => db.add("items", key, "money", &Value::from("1.25")),
            _ => db.set_add(
                "items",
                key,
                "tags",
                &Value::from(*random.pick(&["a", "d"])),
            ),
        };
    }
}

/// Two devices' writes, each having seen some of the other's: the entries a third device
/// would receive.
fn entries(random: &mut Random) -> Vec<Entry> {
    let mut a = open_items(random.next());
    let mut b = open_items(random.next());
    random_writes(&mut a, random, 4);
    support::shop::sync(&a, &mut b);
    random_writes(&mut b, random, 4);
    random_writes(&mut a, random, 2);
    let mut out = a.entries_since(&BTreeMap::new()).expect("lists");
    out.extend(
        b.entries_since(&a.version_vector().expect("reads"))
            .expect("lists"),
    );
    out
}

// --- Changing an entry's CBOR values --------------------------------------------------------

/// A CBOR data item, as far as the test needs: floats and other simple values are kept as the
/// bytes they were.
#[derive(Clone, Debug)]
enum Cbor {
    Unsigned(u64),
    Negative(u64),
    Bytes(Vec<u8>),
    Text(Vec<u8>),
    Array(Vec<Cbor>),
    Map(Vec<(Cbor, Cbor)>),
    Raw(Vec<u8>),
}

/// Reads one item from the start of `bytes`, or `None` if it is not one the test reads.
fn read_cbor(bytes: &mut &[u8]) -> Option<Cbor> {
    let (&first, rest) = bytes.split_first()?;
    let (major, info) = (first >> 5, first & 0x1f);
    let start = *bytes;
    *bytes = rest;
    let argument = match info {
        0..=23 => u64::from(info),
        24..=27 => {
            let len = 1 << (info - 24);
            if bytes.len() < len {
                return None;
            }
            let (head, rest) = bytes.split_at(len);
            *bytes = rest;
            head.iter().fold(0, |n, &b| (n << 8) | u64::from(b))
        }
        _ => return None,
    };
    let len = usize::try_from(argument).ok();
    Some(match major {
        0 => Cbor::Unsigned(argument),
        1 => Cbor::Negative(argument),
        2 | 3 => {
            let len = len.filter(|&l| l <= bytes.len())?;
            let (content, rest) = bytes.split_at(len);
            *bytes = rest;
            if major == 2 {
                Cbor::Bytes(content.to_vec())
            } else {
                Cbor::Text(content.to_vec())
            }
        }
        4 => Cbor::Array(
            (0..len.filter(|&l| l <= bytes.len())?)
                .map(|_| read_cbor(bytes))
                .collect::<Option<_>>()?,
        ),
        5 => Cbor::Map(
            (0..len.filter(|&l| l <= bytes.len())?)
                .map(|_| Some((read_cbor(bytes)?, read_cbor(bytes)?)))
                .collect::<Option<_>>()?,
        ),
        7 => Cbor::Raw(start[..start.len() - bytes.len()].to_vec()),
        _ => return None,
    })
}

fn write_head(out: &mut Vec<u8>, major: u8, n: u64) {
    let major = major << 5;
    match n {
        0..=23 => out.push(major | u8::try_from(n).expect("small")),
        24..=0xff => out.extend([major | 0x18, u8::try_from(n).expect("small")]),
        0x100..=0xffff => {
            out.push(major | 0x19);
            out.extend(u16::try_from(n).expect("small").to_be_bytes());
        }
        0x1_0000..=0xffff_ffff => {
            out.push(major | 0x1a);
            out.extend(u32::try_from(n).expect("small").to_be_bytes());
        }
        _ => {
            out.push(major | 0x1b);
            out.extend(n.to_be_bytes());
        }
    }
}

/// Writes `item` in the deterministic encoding: shortest heads, map keys in order of their
/// bytes.
fn write_cbor(out: &mut Vec<u8>, item: &Cbor) {
    match item {
        Cbor::Unsigned(n) => write_head(out, 0, *n),
        Cbor::Negative(n) => write_head(out, 1, *n),
        Cbor::Bytes(b) => {
            write_head(out, 2, b.len() as u64);
            out.extend(b);
        }
        Cbor::Text(t) => {
            write_head(out, 3, t.len() as u64);
            out.extend(t);
        }
        Cbor::Array(items) => {
            write_head(out, 4, items.len() as u64);
            for item in items {
                write_cbor(out, item);
            }
        }
        Cbor::Map(pairs) => {
            let mut encoded: Vec<(Vec<u8>, Vec<u8>)> = pairs
                .iter()
                .map(|(k, v)| {
                    let (mut key, mut value) = (Vec::new(), Vec::new());
                    write_cbor(&mut key, k);
                    write_cbor(&mut value, v);
                    (key, value)
                })
                .collect();
            encoded.sort();
            write_head(out, 5, encoded.len() as u64);
            for (key, value) in encoded {
                out.extend(key);
                out.extend(value);
            }
        }
        Cbor::Raw(bytes) => out.extend(bytes),
    }
}

/// A CBOR value that checks often turn on.
fn random_cbor(random: &mut Random, devices: &[Vec<u8>]) -> Cbor {
    match random.below(14) {
        0 => Cbor::Unsigned(*random.pick(&[
            0,
            1,
            2,
            3,
            4,
            5,
            6,
            7,
            u64::from(u32::MAX),
            1 << 32,
            1 << 62,
            (1 << 62) + 1,
            i64::MAX as u64,
            1 << 63,
            u64::MAX,
        ])),
        1 => Cbor::Negative(*random.pick(&[0, 1, i64::MAX as u64 - 1, i64::MAX as u64, u64::MAX])),
        2 => Cbor::Bytes(random.pick(devices).clone()),
        3 => Cbor::Bytes(vec![0; *random.pick(&[0, 15, 16, 17, 32])]),
        4 => Cbor::Text(
            random
                .pick(&[
                    &b""[..],
                    b"k1",
                    b"k2",
                    b"lastWins",
                    b"keepBoth",
                    b"custom:x",
                    b"\0",
                    b"\xff",
                ])
                .to_vec(),
        ),
        5 => Cbor::Array(Vec::new()),
        6 => Cbor::Map(Vec::new()),
        7 => Cbor::Raw(vec![0xf6]),
        8 => Cbor::Raw(vec![*random.pick(&[0xf4, 0xf5, 0xf7])]),
        9 => Cbor::Raw(
            random
                .pick(&[
                    &[0xf9, 0x7e, 0x00][..],
                    &[0xf9, 0x3c, 0x00],
                    &[0xfb, 0x3f, 0xf8, 0, 0, 0, 0, 0, 0],
                    &[0xfa, 0x3f, 0xc0, 0, 0],
                    &[0xf9, 0x80, 0x00],
                ])
                .to_vec(),
        ),
        10 => Cbor::Unsigned(random.next() % 1000),
        11 => Cbor::Array(vec![Cbor::Unsigned(1), Cbor::Unsigned(2)]),
        12 => Cbor::Map(vec![(
            Cbor::Bytes(random.pick(devices).clone()),
            Cbor::Unsigned(random.next() % 20),
        )]),
        _ => Cbor::Text(vec![b'x'; 300]),
    }
}

/// How many items `item` holds, itself included.
fn count_cbor(item: &Cbor) -> usize {
    1 + match item {
        Cbor::Array(items) => items.iter().map(count_cbor).sum(),
        Cbor::Map(pairs) => pairs
            .iter()
            .map(|(k, v)| count_cbor(k) + count_cbor(v))
            .sum(),
        _ => 0,
    }
}

/// The item at place `at` of `item`, counting in pre-order.
fn nth_cbor(item: &mut Cbor, at: usize) -> Result<&mut Cbor, usize> {
    if at == 0 {
        return Ok(item);
    }
    let mut at = at - 1;
    let children: Vec<&mut Cbor> = match item {
        Cbor::Array(items) => items.iter_mut().collect(),
        Cbor::Map(pairs) => pairs.iter_mut().flat_map(|(k, v)| [k, v]).collect(),
        _ => return Err(at),
    };
    for child in children {
        match nth_cbor(child, at) {
            Ok(found) => return Ok(found),
            Err(left) => at = left,
        }
    }
    Err(at)
}

/// Changes one item of `item`, chosen evenly among all its items: replaces it, or removes,
/// copies or moves one of its own items.
fn mutate_cbor(item: &mut Cbor, random: &mut Random, devices: &[Vec<u8>]) {
    let at = random.below(count_cbor(item));
    let Ok(target) = nth_cbor(item, at) else {
        return;
    };
    match target {
        Cbor::Array(items) if !items.is_empty() && random.chance(50) => {
            let at = random.below(items.len());
            match random.below(3) {
                0 => {
                    items.remove(at);
                }
                1 => {
                    let copy = items[at].clone();
                    items.insert(random.below(items.len() + 1), copy);
                }
                _ => {
                    let other = random.below(items.len());
                    items.swap(at, other);
                }
            }
        }
        Cbor::Map(pairs) if !pairs.is_empty() && random.chance(50) => {
            let at = random.below(pairs.len());
            if random.chance(50) {
                pairs.remove(at);
            } else {
                // A key twice.
                let copy = pairs[at].clone();
                pairs.push(copy);
            }
        }
        Cbor::Unsigned(n) if random.chance(40) => {
            *n = n.wrapping_add(*random.pick(&[1, u64::MAX, 2, 1 << 32]));
        }
        _ => *target = random_cbor(random, devices),
    }
}

/// `entry` with one to three of its values changed, in the deterministic encoding, or its bytes
/// changed if the test cannot read it.
fn mutated_entry(entry: &Entry, other: &[u8], devices: &[Vec<u8>], random: &mut Random) -> Entry {
    let mut bytes = entry.as_bytes();
    match read_cbor(&mut bytes) {
        Some(mut item) if random.chance(70) => {
            for _ in 0..=random.below(3) {
                mutate_cbor(&mut item, random, devices);
            }
            let mut out = Vec::new();
            write_cbor(&mut out, &item);
            Entry::from_bytes(out)
        }
        _ => {
            let mut bytes = entry.as_bytes().to_vec();
            mutate_bytes(&mut bytes, other, random);
            Entry::from_bytes(bytes)
        }
    }
}

// --- Targets --------------------------------------------------------------------------------

#[test]
fn received_entries_are_refused_or_taken_in_and_leave_the_database_whole() {
    run_cases("ENTRIES", 300, |seed| {
        let mut random = Random(seed);
        let good = entries(&mut random);
        if good.is_empty() {
            return;
        }
        let mut db = open_items(random.next());
        let mut devices: Vec<Vec<u8>> = good.iter().map(|e| e.as_bytes()[2..18].to_vec()).collect();
        devices.push(db.device_id().to_vec());
        let mut received = good.clone();
        for _ in 0..=random.below(2) {
            let at = random.below(received.len());
            let other = good[random.below(good.len())].as_bytes();
            received[at] = mutated_entry(&received[at], other, &devices, &mut random);
        }
        random.shuffle(&mut received);
        let report = db
            .apply(&received)
            .expect("received entries never fail the apply");
        for (_, error) in &report.refused {
            assert!(
                matches!(
                    error.kind(),
                    ErrorKind::InvalidEncoding
                        | ErrorKind::SchemaMismatch
                        | ErrorKind::InvalidValue
                        | ErrorKind::WriteIdReused
                ),
                "refused with {error}"
            );
        }
        db.check_derived_tables()
            .expect("whole after the changed entries");
        // The good entries after them: the database still takes them in and stays whole.
        let second = db.apply(&good).expect("applies");
        db.check_derived_tables()
            .expect("whole after the good entries");
        // When every changed entry was refused, nothing of them is stored: the log is the one
        // the good entries alone give, and none of those is refused.
        let changed: Vec<usize> = (0..received.len())
            .filter(|&i| !good.contains(&received[i]))
            .collect();
        if changed
            .iter()
            .all(|i| report.refused.iter().any(|(at, _)| at == i))
        {
            assert_eq!(second.refused, Vec::new(), "a good entry refused");
            let mut only_good = open_items(random.next());
            only_good.apply(&good).expect("applies");
            let log = |db: &Database| {
                let mut entries = db.entries_since(&BTreeMap::new()).expect("lists");
                entries.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
                entries
            };
            assert!(
                log(&db) == log(&only_good),
                "a refused entry left something in the log"
            );
        }
        random_writes(&mut db, &mut random, 3);
        db.check_derived_tables().expect("whole after local writes");
    });
}

/// A valid schema with every feature the parser reads.
fn base_schema(version: u32) -> JsonValue {
    json!({ "version": version, "collections": {
        "items": {
            "primaryKey": "id",
            "onDelete": "editWins",
            "history": { "days": 30 },
            "indexes": [["name"], ["qty", "price"]],
            "fields": full_fields()
        },
        "notes": { "primaryKey": "id", "local": true, "fields": {
            "id": { "type": "string" },
            "text": { "type": "string" },
            "opened": { "type": "counter" }
        } }
    } })
}

#[test]
fn changed_schemas_are_refused_or_work() {
    run_cases("SCHEMA", 400, |seed| {
        let mut random = Random(seed);
        let v1 = base_schema(1);
        let changed = mutated(&v1, &mut random);
        // As a first version: refused, or a database opens with it and takes writes.
        if let Ok(schema) = Schema::from_json(&changed)
            && let Ok(mut db) = Database::open(
                Location::Memory,
                "fuzz",
                &[schema],
                Box::new(TestPlatform::new(1_000, seed)),
            )
        {
            let _ = db.insert("items", &record("k1", &mut random));
            let _ = db.find("items", &Query::parse("{}").expect("a query"));
            db.check_derived_tables().expect("whole");
        }
        // As version 2 after a version 1 with records: refused, or the database moves to it.
        let mut v2 = mutated(&v1, &mut random);
        let Some(fields) = v2.as_object_mut() else {
            return;
        };
        fields.insert("version".to_owned(), json!(2));
        let (Ok(first), Ok(second)) = (Schema::from_json(&v1), Schema::from_json(&v2)) else {
            return;
        };
        let platform = std::sync::Arc::new(TestPlatform::new(1_000, seed));
        let dir = support::temp_dir(&format!("fuzz-schema-{seed}"));
        let path = dir.join("db.sqlite");
        let mut db = Database::open(
            Location::File(&path),
            "fuzz",
            std::slice::from_ref(&first),
            Box::new(std::sync::Arc::clone(&platform)),
        )
        .expect("opens");
        random_writes(&mut db, &mut random, 6);
        db.close().expect("closes");
        let opened = Database::open(
            Location::File(&path),
            "fuzz",
            &[first, second],
            Box::new(std::sync::Arc::clone(&platform)),
        );
        match opened {
            Ok(mut db) => {
                db.check_derived_tables().expect("whole after the move");
                let _ = db.insert("items", &record("k9", &mut random));
                db.check_derived_tables().expect("whole after a write");
                db.close().expect("closes");
            }
            Err(error) => assert!(
                matches!(
                    error.kind(),
                    ErrorKind::InvalidSchema | ErrorKind::SchemaChangeNotAllowed
                ),
                "the move failed with {error}"
            ),
        }
        let _ = std::fs::remove_dir_all(dir);
    });
}

/// Valid queries over the full `items` schema.
fn base_queries() -> Vec<JsonValue> {
    vec![
        json!({ "where": { "name": "item 1" }, "sort": [{ "price": "desc" }], "limit": 2 }),
        json!({ "where": { "$or": [{ "qty": { "$gte": 2 } }, { "ok": true }] }, "skip": 1 }),
        json!({ "where": { "tags": { "$has": "a" }, "address.city": { "$in": ["Oslo"] } } }),
        json!({ "where": { "$not": { "name": { "$startsWith": "item" } } }, "sort": [{ "seen": { "order": "asc", "empty": "last" } }] }),
        json!({ "where": { "data": { "$gte": "AAM=" }, "price": { "$exists": true } } }),
        json!({ "where": { "stock": { "$gt": 0 }, "money": { "$lte": "2.50" } }, "hasConflicts": false }),
        json!({ "where": { "list": { "$has": 1 }, "$and": [{ "qty": { "$ne": null } }] } }),
    ]
}

#[test]
fn changed_queries_are_refused_or_answered() {
    let mut db = open_items(1);
    let mut setup = Random(7);
    random_writes(&mut db, &mut setup, 30);
    let bases = base_queries();
    for base in &bases {
        let query = Query::from_json(base).unwrap_or_else(|e| panic!("{base}: {e}"));
        db.find("items", &query)
            .unwrap_or_else(|e| panic!("{base}: {e}"));
    }
    run_cases("QUERY", 2000, |seed| {
        let mut random = Random(seed);
        let json = mutated(random.pick(&bases), &mut random);
        let Ok(query) = Query::from_json(&json) else {
            return;
        };
        for result in [
            db.find("items", &query).map(|_| ()),
            db.count("items", &query).map(|_| ()),
            db.find_one("items", &query).map(|_| ()),
        ] {
            if let Err(error) = result {
                assert_ne!(
                    error.kind(),
                    ErrorKind::Storage,
                    "{json} failed in SQLite: {error}"
                );
            }
        }
    });
}

#[test]
fn changed_import_lines_are_refused_whole_or_taken_in_whole() {
    let mut source = open_items(1);
    let mut setup = Random(11);
    for i in 0..6 {
        source
            .insert("items", &record(&format!("k{i}"), &mut setup))
            .expect("inserts");
    }
    let mut export = Vec::new();
    source.export(None, &mut export).expect("exports");
    let lines: Vec<String> = String::from_utf8(export)
        .expect("text")
        .lines()
        .map(str::to_owned)
        .collect();
    run_cases("IMPORT", 400, |seed| {
        let mut random = Random(seed);
        let mut changed = lines.clone();
        let at = random.below(changed.len());
        let text = if random.chance(60) {
            let json: JsonValue = serde_json::from_str(&changed[at]).expect("a JSON line");
            mutated(&json, &mut random).to_string().into_bytes()
        } else {
            let mut bytes = changed[at].clone().into_bytes();
            let other = changed[random.below(changed.len())].clone().into_bytes();
            mutate_bytes(&mut bytes, &other, &mut random);
            bytes
        };
        let valid_text = String::from_utf8(text.clone()).is_ok();
        changed[at] = String::from_utf8_lossy(&text).into_owned();
        let mut input = changed.join("\n").into_bytes();
        if !valid_text {
            // The bytes as they were, so that the reader meets text that is not UTF-8.
            input = changed[..at].join("\n").into_bytes();
            if at > 0 {
                input.push(b'\n');
            }
            input.extend_from_slice(&text);
            for line in &changed[at + 1..] {
                input.push(b'\n');
                input.extend_from_slice(line.as_bytes());
            }
        }
        let mut db = open_items(2);
        let count = |db: &Database| db.count("items", &Query::parse("{}").expect("a query"));
        match db.import(&mut input.as_slice()) {
            Ok(report) => {
                // All or nothing: every record line is taken in, none dropped.
                let lines = changed
                    .iter()
                    .skip(1)
                    .filter(|l| !l.trim().is_empty())
                    .count();
                assert_eq!(report.records, lines as u64, "a line was dropped");
                assert_eq!(count(&db).expect("counts"), report.records);
            }
            Err(error) => {
                if valid_text {
                    assert_ne!(
                        error.kind(),
                        ErrorKind::Storage,
                        "import failed in storage: {error}"
                    );
                } else {
                    assert_eq!(
                        error.kind(),
                        ErrorKind::InvalidValue,
                        "text that is not UTF-8: {error}"
                    );
                }
                assert_eq!(
                    count(&db).expect("counts"),
                    0,
                    "a failed import keeps nothing"
                );
            }
        }
        db.check_derived_tables().expect("whole after the import");
    });
}
