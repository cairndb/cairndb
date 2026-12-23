//! Transactions that state a schema version whose collections and fields they do not keep to,
//! among honest ones: every device ends with the same writes and shows the same data, whatever
//! version it had when each arrived (`spec/storage.md` section 5.5).
//!
//! The number of random cases and the seed come from `CAIRNDB_STATED_CASES` and
//! `CAIRNDB_STATED_SEED`; `CAIRNDB_STATED_CASE=<seed>` runs the case with that seed alone.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::Entry;
use crate::encoding::cbor::Encoder;
use crate::merge::exchange::snapshot::SnapshotLoad;
use crate::schema::chain::Chain;
use crate::storage::{kind, op};
use crate::test_random::{Random, optional_setting, setting};
use crate::{Database, ErrorKind, Location, OpenOptions, Rules, Schema, TestPlatform, Value};

const KEYS: [&str; 2] = ["k1", "k2"];

/// Each version adds and removes a collection or fields, and versions 2 and 3 have steps that
/// read fields: version 2 removes `text`, which its step reads, and the collection `old`;
/// version 3 removes `likes` and `extra`, and adds the collection `fresh`. Version 2 turns the
/// attachments of `notes` on.
fn schemas() -> Vec<Schema> {
    let version = |version: u32, notes: &str, steps: &str, more: &str| {
        let attachments = if version > 1 {
            r#""attachments": true,"#
        } else {
            ""
        };
        Schema::parse(&format!(
            r#"{{"version": {version}, "collections": {{
                "drafts": {{"primaryKey": "id", "local": true,
                    "fields": {{"id": {{"type": "string"}}, "name": {{"type": "string"}}}}}},
                "notes": {{"primaryKey": "id", "history": "forever",{attachments}
                    "fields": {{"id": {{"type": "string"}}, {notes},
                        "tags": {{"type": "array", "items": "string", "conflicts": "set"}}}}
                    {steps}}}{more}}}}}"#
        ))
        .unwrap()
    };
    let named = |name: &str| {
        format!(
            r#", "{name}": {{"primaryKey": "id", "fields": {{"id": {{"type": "string"}},
                "name": {{"type": "string"}}, "size": {{"type": "integer", "default": 3}}}}}}"#
        )
    };
    let title = r#""title": {"type": "string", "conflicts": "custom:join"}"#;
    vec![
        version(
            1,
            r#""text": {"type": "string"}, "likes": {"type": "counter"}"#,
            "",
            &named("old"),
        ),
        version(
            2,
            &format!(r#"{title}, "likes": {{"type": "counter"}}, "extra": {{"type": "integer"}}"#),
            r#", "migrate": [{"from": ["text"], "set": {"title": {"copy": "text"}}}]"#,
            "",
        ),
        version(
            3,
            &format!(r#"{title}, "upper": {{"type": "string"}}"#),
            r#", "migrate": [{"from": ["title"], "set": {"upper": {"upper": "title"}}},
                {"from": ["title"], "deleteIf": {"title": "gone"}}]"#,
            &named("fresh"),
        ),
    ]
}

fn open(versions: usize, device: u8) -> Database {
    let platform = TestPlatform::new(1_000, u64::from(device)).with_device_byte(device);
    let rules = Rules::new().with("join", |input| {
        let texts: Vec<&str> = (input.versions.iter())
            .filter_map(|version| match &version.value {
                Value::String(text) => text.get(..1),
                _ => None,
            })
            .collect();
        Ok(Value::from(texts.join("")))
    });
    let options = OpenOptions::default().with_rules(rules);
    let schemas = &schemas()[..versions];
    Database::open_with(
        Location::Memory,
        "test",
        schemas,
        Box::new(platform),
        options,
    )
    .unwrap()
}

/// One write as a test makes it: its kind, collection id and key, and its changes by field id,
/// each an op, a rule and a value in CBOR.
struct Write {
    kind: i64,
    collection: i64,
    key: &'static str,
    changes: BTreeMap<i64, (i64, Option<&'static str>, Vec<u8>)>,
    /// Whether it puts the attachment `a`, with content of its own, or removes it.
    attachment: Option<bool>,
}

/// A transaction of a device made by hand, that states version `schema` with `hash`.
fn entry(
    device: u8,
    number: i64,
    saw: &BTreeMap<u8, i64>,
    (schema, hash): (u32, [u8; 32]),
    wall: i64,
    writes: &[Write],
) -> Entry {
    let mut e = Encoder::new();
    e.array(6);
    e.bytes(&[device; 16]);
    e.integer(number);
    e.map(saw.len());
    for (id, number) in saw {
        e.bytes(&[*id; 16]);
        e.integer(*number);
    }
    e.integer(i64::from(schema));
    e.bytes(&hash);
    e.array(writes.len());
    for write in writes {
        e.array(7 + usize::from(write.attachment.is_some()));
        e.integer(wall);
        e.integer(0);
        e.integer(write.kind);
        e.integer(write.collection);
        e.text(write.key);
        e.integer(1);
        e.array(write.changes.len());
        for (field, (change_op, rule, value)) in &write.changes {
            e.array(4);
            e.integer(*field);
            e.integer(*change_op);
            match rule {
                Some(rule) => e.text(rule),
                None => e.null(),
            }
            e.raw(value);
        }
        if let Some(put) = write.attachment {
            e.array(1);
            e.array(3);
            e.text("a");
            e.text("keepBoth");
            if put {
                e.array(6);
                e.text("image/png");
                e.integer(100);
                for _ in 0..3 {
                    e.bytes(&[device; 32]);
                }
                e.integer(0x1046);
            } else {
                e.null();
            }
        }
    }
    Entry::from_bytes(e.into_bytes())
}

fn cbor(write: impl FnOnce(&mut Encoder)) -> Vec<u8> {
    let mut e = Encoder::new();
    write(&mut e);
    e.into_bytes()
}

/// Everything a device at version 3 shows, and what it holds.
fn everything(db: &Database) -> String {
    db.check_derived_tables().unwrap();
    let mut out = format!("{:?}\n", db.version_vector().unwrap());
    for collection in ["notes", "fresh", "drafts"] {
        for key in KEYS {
            writeln!(
                out,
                "{collection} {key}: {:?}\n  {:?}\n  {:?}",
                db.get(collection, key).unwrap(),
                db.conflicts(collection, key).unwrap(),
                db.history(collection, key).unwrap()
            )
            .unwrap();
            if collection == "notes" && db.get(collection, key).unwrap().is_some() {
                writeln!(
                    out,
                    "  {:?}\n  {:?}",
                    db.attachments(collection, key).unwrap(),
                    db.attachment_conflicts(collection, key).unwrap()
                )
                .unwrap();
            }
        }
    }
    out
}

/// One write of the version a transaction states, with a chance of `wrong` in 100 at each
/// place of an id, an op or a value of something else.
fn random_write(rng: &mut Random, chain: &Chain, stated: u32, wrong: u64) -> Write {
    let ids = chain.version_ids(stated.min(3));
    let collections: Vec<i64> = ids.collections.values().copied().collect();
    let collection = if rng.chance(wrong) {
        1 + i64::try_from(rng.below(6)).unwrap()
    } else {
        // `drafts` is local-only: an honest device never sends a write to it.
        *rng.pick(&collections[1..])
    };
    let write_kind = *rng.pick(&[
        kind::INSERT,
        kind::INSERT,
        kind::UPDATE,
        kind::UPDATE,
        kind::UPDATE,
        kind::DELETE,
        kind::KEEP,
    ]);
    let mut changes = BTreeMap::new();
    let fields: Vec<i64> = (ids.fields.get(&collection)).map_or_else(
        || (1..=4).collect(),
        |fields| {
            (fields.iter())
                .filter(|(path, _)| *path != "id")
                .map(|(_, &id)| id)
                .collect()
        },
    );
    let edits = matches!(write_kind, kind::INSERT | kind::UPDATE);
    for _ in 0..if edits { 1 + rng.below(2) } else { 0 } {
        let field = if rng.chance(wrong) {
            1 + i64::try_from(rng.below(9)).unwrap()
        } else {
            *rng.pick(&fields)
        };
        let ty = (chain.collections.get(&collection))
            .and_then(|info| info.fields.get(&field))
            .map_or("string", |info| info.ty);
        let ty = if rng.chance(wrong) {
            *rng.pick(&["string", "counter", "array", "integer"])
        } else {
            ty
        };
        let text = *rng.pick(&["a", "b", "c", "gone"]);
        let number = i64::try_from(rng.below(5)).unwrap();
        let change = match ty {
            "counter" => (op::ADD, None, cbor(|e| e.integer(number))),
            "array" if write_kind == kind::INSERT => (
                op::SET,
                None,
                cbor(|e| {
                    e.array(1);
                    e.text(text);
                }),
            ),
            "array" => (
                *rng.pick(&[op::SET_ADD, op::SET_REMOVE]),
                None,
                cbor(|e| e.text(text)),
            ),
            "integer" => (op::SET, Some("keepBoth"), cbor(|e| e.integer(number))),
            _ => (
                op::SET,
                Some(*rng.pick(&["keepBoth", "lastWins", "custom:join"])),
                cbor(|e| e.text(text)),
            ),
        };
        changes.insert(field, change);
    }
    Write {
        kind: write_kind,
        collection,
        key: rng.pick(&KEYS),
        changes,
        // Versions 2 and 3 turn them on, for `notes`; a write under version 1 has none, or
        // one to any collection, only if its device is hostile.
        attachment: (edits && rng.chance(if stated == 1 { wrong } else { 10 }))
            .then(|| rng.chance(70)),
    }
}

/// Transactions of devices 1 to 12, each after those it saw.
fn random_log(rng: &mut Random, chain: &Chain) -> Vec<Entry> {
    let mut held: BTreeMap<u8, i64> = BTreeMap::new();
    let mut log = Vec::new();
    for place in 0..10 + rng.below(25) {
        let device = 1 + u8::try_from(rng.below(12)).unwrap();
        // Few others, so that not every one waits for one that is refused.
        let saw: BTreeMap<u8, i64> = (held.iter())
            .filter(|(id, _)| **id != device)
            .filter(|_| rng.chance(25))
            .map(|(id, number)| (*id, *number))
            .collect();
        // Version 4 is one no device has.
        let stated = *rng.pick(&[1, 1, 1, 2, 2, 2, 3, 3, 3, 4]);
        let hash = if stated == 4 || rng.chance(3) {
            [7; 32]
        } else {
            chain.hash(stated)
        };
        let wrong = *rng.pick(&[0, 20]);
        let writes: Vec<Write> = (0..=rng.below(2))
            .map(|_| random_write(rng, chain, stated, wrong))
            .collect();
        let number = held.get(&device).copied().unwrap_or(0) + 1;
        held.insert(device, number + i64::try_from(writes.len()).unwrap() - 1);
        let wall = i64::try_from(place + rng.below(10)).unwrap();
        log.push(entry(device, number, &saw, (stated, hash), wall, &writes));
    }
    log
}

/// A write of the app on `db`, which may be one that cannot be made; the entry of its
/// transaction, for the others.
fn own_write(rng: &mut Random, db: &mut Database) -> Option<Entry> {
    let before = db.version_vector().unwrap();
    let name = if db.schema_version() == 1 {
        "text"
    } else {
        "title"
    };
    let key = *rng.pick(&KEYS);
    let change: BTreeMap<String, Value> = [(name.to_owned(), Value::from("own"))].into();
    if db.update("notes", key, &change).is_err() {
        let mut record = change;
        record.insert("id".to_owned(), Value::from(key));
        db.insert("notes", &record).ok()?;
    }
    db.entries_since(&before).unwrap().pop()
}

fn run_case(seed: u64) {
    let mut rng = Random(seed);
    let all = schemas();
    let chain = Chain::build(&all).unwrap();
    let mut pool = random_log(&mut rng, &chain);
    let mut versions = [1, 2, 3, 1 + rng.below(3)];
    let mut devices: Vec<Database> = (versions.iter().zip(b'P'..))
        .map(|(&versions, device)| open(versions, device))
        .collect();
    for _ in 0..12 {
        let at = rng.below(devices.len());
        let db = &mut devices[at];
        if versions[at] < 3 && rng.chance(20) {
            versions[at] += 1 + rng.below(3 - versions[at]);
            db.migrate(&all[..versions[at]])
                .unwrap_or_else(|e| panic!("case {seed}: a move: {e}"));
        } else if rng.chance(15) {
            pool.extend(own_write(&mut rng, db));
        } else {
            let mut part: Vec<Entry> = (pool.iter()).filter(|_| rng.chance(50)).cloned().collect();
            rng.shuffle(&mut part);
            db.apply(&part)
                .unwrap_or_else(|e| panic!("case {seed}: a call: {e}"));
        }
    }
    for db in &mut devices {
        db.migrate(&all)
            .unwrap_or_else(|e| panic!("case {seed}: the last move: {e}"));
        db.apply(&pool)
            .unwrap_or_else(|e| panic!("case {seed}: the last call: {e}"));
    }
    let expected = everything(&devices[2]);
    for (at, db) in devices.iter().enumerate() {
        assert_eq!(everything(db), expected, "case {seed}: device {at}");
    }
    // A device of any version that joins from a snapshot of the one that moved.
    let mut content = Vec::new();
    let frontier = devices[0].version_vector().unwrap();
    devices[0].export_snapshot(&frontier, &mut content).unwrap();
    let mut joined = open(1 + rng.below(3), b'J');
    joined
        .load_snapshot(&mut content.as_slice(), &SnapshotLoad::default())
        .unwrap_or_else(|e| panic!("case {seed}: a snapshot: {e}"));
    joined.migrate(&all).unwrap();
    assert_eq!(everything(&joined), expected, "case {seed}: joined");
}

/// Devices that start at versions 1, 2 and 3, move and write at random times, and take in the
/// same transactions, honest and hostile, in random parts and orders.
#[test]
fn devices_at_any_version_end_with_the_same_data() {
    if let Some(seed) = optional_setting("STATED", "CASE") {
        run_case(seed);
        return;
    }
    let seed = setting("STATED", "SEED", 1);
    for case in 0..setting("STATED", "CASES", 300) {
        run_case(seed + case);
    }
}

fn insert(collection: i64, field: i64) -> Write {
    let text = cbor(|e| e.text("a"));
    Write {
        kind: kind::INSERT,
        collection,
        key: "k1",
        changes: [(field, (op::SET, Some("keepBoth"), text))].into(),
        attachment: None,
    }
}

/// A transaction that states version 1 and writes to a collection only version 3 has is refused
/// by every device, and so is one that states version 3 and writes to one only version 1 has;
/// a device at version 1 finds the second only as it moves.
#[test]
fn a_write_to_a_collection_of_another_version_is_refused() {
    let chain = Chain::build(&schemas()).unwrap();
    let id = |version: u32, name: &str, field: &str| {
        let ids = chain.version_ids(version);
        let collection = ids.collections[name];
        (collection, ids.fields[&collection][field])
    };
    let none = BTreeMap::new();
    let (fresh, name) = id(3, "fresh", "name");
    let early = entry(1, 1, &none, (1, chain.hash(1)), 1, &[insert(fresh, name)]);
    let (old, name) = id(1, "old", "name");
    let late = entry(2, 1, &none, (3, chain.hash(3)), 1, &[insert(old, name)]);
    let (notes, text) = id(1, "notes", "text");
    let removed = entry(3, 1, &none, (3, chain.hash(3)), 1, &[insert(notes, text)]);
    let entries = [early, late, removed];
    for versions in 1..=3 {
        let mut db = open(versions, b'P');
        let report = db.apply(&entries).unwrap();
        for (_, error) in &report.refused {
            assert_eq!(error.kind(), ErrorKind::InvalidValue);
        }
        let refused: Vec<usize> = report.refused.iter().map(|(at, _)| *at).collect();
        let expected: &[usize] = if versions == 1 { &[0] } else { &[0, 1, 2] };
        assert_eq!(refused, expected, "version {versions}");
        db.migrate(&schemas()).unwrap();
        assert_eq!(db.version_vector().unwrap(), BTreeMap::new());
        assert_eq!(everything(&db), everything(&open(3, b'P')));
    }
}

/// A log from before the check can hold a transaction that states a version before the one that
/// has its collection or field: the move that adds it sets the transaction aside.
#[test]
fn a_move_sets_aside_what_an_unchecked_log_holds() {
    let chain = Chain::build(&schemas()).unwrap();
    let fresh = chain.version_ids(3).collections["fresh"];
    let notes = chain.version_ids(3).collections["notes"];
    let writes = [
        (
            3,
            insert(fresh, chain.version_ids(3).fields[&fresh]["name"]),
        ),
        (
            2,
            insert(notes, chain.version_ids(2).fields[&notes]["extra"]),
        ),
    ];
    for (stated, mut write) in writes {
        for (_, _, value) in write.changes.values_mut().filter(|_| stated == 2) {
            *value = cbor(|e| e.integer(1));
        }
        let mut db = open(1, b'P');
        let hash = chain.hash(stated);
        let made = entry(1, 1, &BTreeMap::new(), (stated, hash), 1, &[write]);
        assert_eq!(db.apply(&[made]).unwrap().applied, 1);
        db.conn
            .execute(
                "UPDATE cairn_transactions SET schema = 1, hash = ?1",
                [chain.hash(1).to_vec()],
            )
            .unwrap();
        db.migrate(&schemas()).unwrap();
        assert_eq!(db.version_vector().unwrap(), BTreeMap::new());
        assert_eq!(everything(&db), everything(&open(3, b'P')));
    }
}
