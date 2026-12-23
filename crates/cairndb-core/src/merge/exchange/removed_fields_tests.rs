//! Received changes to fields and collections a later schema version removed: checked as at the
//! versions that have them, so every device refuses the same (`spec/storage.md` section 5.5).

use sha2::{Digest, Sha256};

use super::Entry;
use super::snapshot::{SnapshotLoad, SnapshotReport};
use crate::encoding::cbor::Encoder;
use crate::storage::{kind, op};
use crate::{Database, DeviceId, ErrorKind, Location, Schema, TestPlatform, Value};
use std::collections::BTreeMap;

/// Version 1 has `text`, `likes` and `tags`, and the collection `drafts`, kept on the device.
/// Version 2 has `title` in place of `text`, set by a step that reads it, and `extra`, and none
/// of the others. Version 3 removes `extra`.
fn schemas() -> [Schema; 3] {
    let version = |version: u32, fields: &str, more: &str| {
        Schema::parse(&format!(
            r#"{{"version": {version}, "collections": {{"notes": {{"primaryKey": "id",
                "fields": {{"id": {{"type": "string"}}, {fields}}}{more}}}}}}}"#
        ))
        .unwrap()
    };
    let title = r#""title": {"type": "string"}"#;
    [
        version(
            1,
            r#""text": {"type": "string"}, "likes": {"type": "counter"},
                "tags": {"type": "array", "items": "string", "conflicts": "set"}"#,
            r#"}, "drafts": {"primaryKey": "id", "local": true,
                "fields": {"id": {"type": "string"}}"#,
        ),
        version(
            2,
            &format!(r#"{title}, "extra": {{"type": "string"}}"#),
            r#", "migrate": [{"from": ["text"], "set": {"title": {"copy": "text"}}}]"#,
        ),
        version(3, title, ""),
    ]
}

fn open(versions: usize) -> Database {
    let platform = Box::new(TestPlatform::new(1_000, 9).with_device_byte(b'Z'));
    Database::open(Location::Memory, "test", &schemas()[..versions], platform).unwrap()
}

/// A change: the field, by its path in the version it is made under, its operation, rule and
/// value.
type Change = (&'static str, i64, Option<&'static str>, fn(&mut Encoder));

const TEXT: Change = ("text", op::SET, Some("keepBoth"), |e| e.text("good"));

/// The first transaction of a device, one write to record `k` of `collection`, under version
/// `schema`: an insert, or an update that saw device 1's write.
fn entry(device: u8, schema: u32, collection: &str, changes: &[Change]) -> Entry {
    numbered((device, 1), schema, collection, changes)
}

fn numbered(
    (device, number): (u8, i64),
    schema: u32,
    collection: &str,
    changes: &[Change],
) -> Entry {
    let chain = crate::schema::chain::Chain::build(&schemas()).unwrap();
    let ids = chain.version_ids(schema);
    let collection = ids.collections[collection];
    let mut e = Encoder::new();
    e.array(6);
    e.bytes(&[device; 16]);
    e.integer(number);
    e.map(usize::from(device > 1));
    if device > 1 {
        e.bytes(&[1; 16]);
        e.integer(1);
    }
    e.integer(i64::from(schema));
    e.bytes(&chain.hash(schema));
    e.array(1);
    e.array(7);
    e.integer(i64::from(device) * 10 + number);
    e.integer(0);
    e.integer(if device > 1 || number > 1 {
        kind::UPDATE
    } else {
        kind::INSERT
    });
    e.integer(collection);
    e.text("k");
    e.integer(1);
    let mut changes: Vec<_> = (changes.iter())
        .map(|change| (ids.fields[&collection][change.0], change))
        .collect();
    changes.sort_unstable_by_key(|(field, _)| *field);
    e.array(changes.len());
    for (field, (_, change_op, rule, value)) in changes {
        e.array(4);
        e.integer(field);
        e.integer(*change_op);
        match rule {
            Some(rule) => e.text(rule),
            None => e.null(),
        }
        value(&mut e);
    }
    Entry::from_bytes(e.into_bytes())
}

/// A change to each kind of field with a wrong value, and one with a wrong operation or rule.
const WRONG: [Change; 7] = [
    ("text", op::SET, Some("keepBoth"), |e| e.integer(7)),
    ("text", op::ADD, None, |e| e.integer(7)),
    ("text", op::SET, None, |e| e.text("no rule")),
    ("likes", op::ADD, None, |e| e.text("many")),
    ("likes", op::SET, Some("lastWins"), |e| e.integer(7)),
    ("tags", op::SET_ADD, None, |e| e.integer(7)),
    ("tags", op::SET, Some("keepBoth"), |e| {
        e.array(1);
        e.text("a");
    }),
];

fn title(db: &Database) -> Value {
    db.get("notes", "k").unwrap().unwrap().values["title"].clone()
}

/// Devices at every version refuse the same transactions, whatever each made of the fields,
/// and take the honest ones of the same call. The one at version 1 then moves without fault.
#[test]
fn every_version_refuses_a_wrong_change_to_a_removed_field() {
    let mut entries = vec![entry(1, 1, "notes", &[TEXT])];
    for (device, change) in (2..).zip(WRONG) {
        entries.push(entry(device, 1, "notes", &[change]));
    }
    entries.push(entry(
        20,
        1,
        "notes",
        &[("likes", op::ADD, None, |e| {
            e.integer(2);
        })],
    ));
    entries.push(entry(
        21,
        1,
        "notes",
        &[("tags", op::SET_ADD, None, |e| {
            e.text("a");
        })],
    ));
    entries.push(entry(
        22,
        1,
        "notes",
        &[("text", op::SET, Some("keepBoth"), |e| e.text("later"))],
    ));
    // A later one of a refused sender waits, as for any refused one.
    entries.push(numbered((2, 2), 1, "notes", &[TEXT]));
    let mut devices: Vec<Database> = (1..=3).map(open).collect();
    for (db, version) in devices.iter_mut().zip(1..) {
        let report = db.apply(&entries).unwrap();
        let refused: Vec<_> = (report.refused.iter())
            .map(|(at, error)| (*at, error.kind()))
            .collect();
        let expected: Vec<_> = (1..=WRONG.len())
            .map(|at| (at, ErrorKind::InvalidValue))
            .collect();
        assert_eq!(refused, expected, "version {version}");
        assert_eq!((report.applied, report.held_back), (4, 1));
        db.check_derived_tables().unwrap();
    }
    devices[0].migrate(&schemas()).unwrap();
    devices[1].migrate(&schemas()).unwrap();
    for db in &devices {
        assert_eq!(title(db), Value::from("later"));
        assert_eq!(db.quarantine_counts().unwrap().0, 0);
        db.check_derived_tables().unwrap();
    }
    assert_eq!(
        devices[0].version_vector().unwrap(),
        devices[2].version_vector().unwrap()
    );
}

/// A field only a version in the middle has: a device at the version before takes a wrong
/// change to it in, and sets it aside as it moves over that version; one past it refuses it.
#[test]
fn a_field_of_a_version_in_the_middle_is_checked_on_the_way() {
    let entries = [
        entry(1, 1, "notes", &[TEXT]),
        entry(
            2,
            2,
            "notes",
            &[("extra", op::SET, Some("keepBoth"), |e| {
                e.integer(7);
            })],
        ),
    ];
    let mut before = open(1);
    assert_eq!(before.apply(&entries).unwrap().applied, 2);
    before.migrate(&schemas()).unwrap();
    assert_eq!(before.quarantine_counts().unwrap().0, 1);
    let mut past = open(3);
    let report = past.apply(&entries).unwrap();
    assert_eq!(report.applied, 1);
    assert_eq!(report.refused[0].1.kind(), ErrorKind::InvalidValue);
    assert_eq!(
        before.version_vector().unwrap(),
        past.version_vector().unwrap()
    );
}

/// A write to a local-only collection is refused once a version removed the collection too.
#[test]
fn a_write_to_a_removed_local_only_collection_is_refused() {
    for versions in 1..=3 {
        let mut db = open(versions);
        let report = db.apply(&[entry(1, 1, "drafts", &[])]).unwrap();
        assert_eq!(report.refused[0].1.kind(), ErrorKind::InvalidValue);
    }
}

fn item(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend(u32::try_from(bytes.len()).unwrap().to_be_bytes());
    out.extend(bytes);
}

/// A content with these items, under version 1's hash, whose devices all end at write 1.
fn content(devices: &[u8], compacted: &[u8], items: &[Vec<u8>]) -> Vec<u8> {
    let mut e = Encoder::new();
    e.array(5);
    e.unsigned(1);
    for ids in [devices, compacted] {
        e.map(ids.len());
        for id in ids {
            e.bytes(&[*id; 16]);
            e.unsigned(1);
        }
    }
    e.array(1);
    e.array(2);
    e.unsigned(1);
    e.bytes(&open(1).chain.hash(1));
    e.unsigned(items.len() as u64);
    let mut out = Vec::new();
    item(&mut out, &e.into_bytes());
    for bytes in items {
        item(&mut out, bytes);
    }
    out
}

fn load(db: &mut Database, content: &[u8]) -> crate::Result<SnapshotReport> {
    let options = SnapshotLoad {
        compacted: true,
        ..Default::default()
    };
    db.load_snapshot(&mut &content[..], &options)
}

/// A snapshot with such a change is refused as its own fault, not as a failure of the
/// device's storage, and leaves nothing.
#[test]
fn a_snapshot_with_a_wrong_change_to_a_removed_field_is_refused() {
    let honest = entry(1, 1, "notes", &[TEXT]).as_bytes().to_vec();
    for versions in 1..=3 {
        let mut db = open(versions);
        for change in WRONG {
            let wrong = entry(2, 1, "notes", &[change]).as_bytes().to_vec();
            let error = load(&mut db, &content(&[1, 2], &[], &[honest.clone(), wrong]));
            assert_eq!(error.unwrap_err().kind(), ErrorKind::InvalidValue);
            assert_eq!(db.version_vector().unwrap(), BTreeMap::new());
        }
        load(&mut db, &content(&[1], &[], std::slice::from_ref(&honest))).unwrap();
    }
}

/// A content that says a transaction was compacted, though it saw one with a change this
/// device cannot check yet: a move could not set it aside, its writes being gone. The content
/// is refused. A device that knows the field finds that change bad itself.
#[test]
fn a_compacted_transaction_that_saw_an_unchecked_one_is_refused() {
    let honest = entry(1, 1, "notes", &[TEXT]).as_bytes().to_vec();
    // Under version 1, a change to a field only version 2 has.
    let chain = open(3).chain;
    let mut unchecked = entry(
        2,
        2,
        "notes",
        &[("extra", op::SET, Some("keepBoth"), |e| {
            e.integer(7);
        })],
    )
    .as_bytes()
    .to_vec();
    let at = (unchecked.windows(32))
        .position(|part| part == chain.hash(2))
        .unwrap();
    unchecked[at..at + 32].copy_from_slice(&chain.hash(1));
    // The version comes just before the hash and its two-byte head.
    assert_eq!(unchecked[at - 3], 2);
    unchecked[at - 3] = 1;
    let compacted = |saw: &[u8]| {
        let mut e = Encoder::new();
        e.array(7);
        e.bytes(&[3; 16]);
        e.integer(1);
        e.integer(1);
        e.map(saw.len());
        for id in saw {
            e.bytes(&[*id; 16]);
            e.integer(1);
        }
        e.integer(1);
        e.bytes(&chain.hash(1));
        e.bytes(&Sha256::digest(b"gone"));
        e.into_bytes()
    };
    let with = |saw: &[u8]| {
        let items = [honest.clone(), unchecked.clone(), compacted(saw)];
        content(&[1, 2, 3], &[1, 2, 3], &items)
    };
    let mut db = open(1);
    let error = load(&mut db, &with(&[1, 2])).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::SchemaMismatch, "{error}");
    assert_eq!(db.version_vector().unwrap(), BTreeMap::new());
    let error = load(&mut open(3), &with(&[1, 2])).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue, "{error}");
    // One that did not see it is taken, and the move sets only the wrong one aside.
    load(&mut db, &with(&[1])).unwrap();
    db.migrate(&schemas()).unwrap();
    let held: Vec<DeviceId> = db.version_vector().unwrap().into_keys().collect();
    assert_eq!(held, [[1; 16], [3; 16]]);
    assert_eq!(title(&db), Value::from("good"));
}
