use std::collections::BTreeMap;
use std::sync::Arc;

use crate::encoding::cbor::Encoder;
use crate::merge::exchange::Entry;
use crate::merge::exchange::set_aside::write_map;
use crate::{Database, DeviceId, ErrorKind, Location, Schema, TestPlatform, Value};

fn schema(extra: &str) -> Schema {
    Schema::parse(&format!(
        r#"{{"version": 1, "collections": {{"notes": {{"primaryKey": "id", "history": "off",
            "fields": {{"id": {{"type": "string"}}, "text": {{"type": "string"}},
                "likes": {{"type": "counter"}}{extra}}}}}}}}}"#
    ))
    .unwrap()
}

fn open_with(device: u8, schema: Schema) -> Database {
    let platform = Arc::new(TestPlatform::new(1_000, u64::from(device)).with_device_byte(device));
    Database::open(Location::Memory, "test", &[schema], Box::new(platform)).unwrap()
}

fn open(device: u8) -> Database {
    open_with(device, schema(""))
}

fn text(value: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([("text".to_owned(), Value::from(value))])
}

fn note(id: &str) -> BTreeMap<String, Value> {
    let mut values = text(id);
    values.insert("id".to_owned(), Value::from(id));
    values
}

fn all(db: &Database) -> Vec<Entry> {
    db.entries_since(&BTreeMap::new()).unwrap()
}

fn export(db: &Database, frontier: &BTreeMap<DeviceId, u64>) -> Vec<u8> {
    let mut out = Vec::new();
    db.export_snapshot(frontier, &mut out).unwrap();
    out
}

fn load(db: &mut Database, content: &[u8]) -> crate::Result<super::SnapshotReport> {
    db.load_snapshot(
        &mut &content[..],
        &super::SnapshotLoad {
            ids: None,
            ..Default::default()
        },
    )
}

/// What a device shows of the records the tests write.
fn shown(db: &Database) -> Vec<String> {
    ["n1", "n2", "a", "b"]
        .iter()
        .map(|key| {
            format!(
                "{:?} {:?}",
                db.get("notes", key).unwrap(),
                db.conflicts("notes", key).unwrap()
            )
        })
        .collect()
}

fn is_empty(db: &Database) -> bool {
    let rows: i64 = db
        .conn
        .query_row("SELECT COUNT(*) FROM cairn_transactions", [], |r| r.get(0))
        .unwrap();
    rows == 0 && db.version_vector().unwrap().is_empty()
}

/// Two devices that wrote and synced, and their common frontier.
fn pair() -> (Database, Database, BTreeMap<DeviceId, u64>) {
    let mut a = open(b'A');
    let mut b = open(b'B');
    a.insert("notes", &note("n1")).unwrap();
    for value in ["one", "two", "three"] {
        a.update("notes", "n1", &text(value)).unwrap();
    }
    a.add("notes", "n1", "likes", &Value::Integer(2)).unwrap();
    b.insert("notes", &note("n2")).unwrap();
    b.update("notes", "n2", &text("b one")).unwrap();
    b.update("notes", "n2", &text("b two")).unwrap();
    b.apply(&all(&a)).unwrap();
    a.apply(&all(&b)).unwrap();
    let frontier = b.version_vector().unwrap();
    assert_eq!(a.version_vector().unwrap(), frontier);
    (a, b, frontier)
}

/// A snapshot made at a frontier, taken in by a new device that then takes the rest of the log, shows what a device that took the whole log shows.
#[test]
fn a_snapshot_and_the_rest_of_the_log_give_the_whole_log() {
    let (mut a, mut b, frontier) = pair();
    let content = export(&b, &frontier);
    let mut c = open(b'C');
    let report = load(&mut c, &content).unwrap();
    assert_eq!(report.transactions, 8);
    assert_eq!(c.version_vector().unwrap(), frontier);
    c.check_derived_tables().unwrap();
    assert_eq!(shown(&c), shown(&b));
    // The snapshot made again from the device that loaded it holds the same transactions.
    assert_eq!(split(&export(&c, &frontier)).1, split(&content).1);
    // Later writes, two of them at the same time on one field.
    a.update("notes", "n1", &text("from a")).unwrap();
    b.update("notes", "n1", &text("from b")).unwrap();
    a.insert("notes", &note("a")).unwrap();
    b.insert("notes", &note("b")).unwrap();
    for source in [&a, &b] {
        let report = c.apply(&source.entries_since(&frontier).unwrap()).unwrap();
        assert!(
            report.refused.is_empty() && report.held_back == 0,
            "{report:?}"
        );
    }
    a.apply(&b.entries_since(&frontier).unwrap()).unwrap();
    let mut d = open(b'D');
    d.apply(&all(&a)).unwrap();
    assert_eq!(c.version_vector().unwrap(), d.version_vector().unwrap());
    assert_eq!(shown(&c), shown(&d));
    assert!(c.conflicts("notes", "n1").unwrap().is_some());
    c.check_derived_tables().unwrap();
}

/// A damaged log gives an error, not a content that no device can load, in local order or not:
/// one that lacks a transaction, and one with a transaction that ends before it starts.
#[test]
fn a_damaged_log_gives_no_snapshot() {
    for reversed in [false, true] {
        for damage in [
            "DELETE FROM cairn_transactions WHERE first = 2",
            "UPDATE cairn_transactions SET last = first - 1 WHERE first = 2",
        ] {
            let (a, _, frontier) = pair();
            if reversed {
                super::restart_tests::renumber(&a, |txn| 1_000 - txn);
            }
            a.conn.execute(damage, []).unwrap();
            let error = a.export_snapshot(&frontier, &mut Vec::new()).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Storage, "{reversed} {damage}");
        }
    }
}

/// The content cut at any byte, or with a byte more, is refused, and the database stays empty.
#[test]
fn a_content_cut_short_or_too_long_is_refused() {
    let (_, b, frontier) = pair();
    let content = export(&b, &frontier);
    let mut c = open(b'C');
    for len in 0..content.len() {
        let error = load(&mut c, &content[..len]).unwrap_err();
        assert_eq!(
            error.kind(),
            ErrorKind::InvalidEncoding,
            "at {len}: {error}"
        );
        assert!(is_empty(&c), "at {len}");
    }
    let mut longer = content.clone();
    longer.push(0);
    assert_eq!(
        load(&mut c, &longer).unwrap_err().kind(),
        ErrorKind::InvalidEncoding
    );
    assert!(is_empty(&c));
    load(&mut c, &content).unwrap();
    // Only into an empty database.
    let error = load(&mut c, &content).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue, "{error}");
}

/// The content's header item, and the items after it.
fn split(content: &[u8]) -> (&[u8], &[u8]) {
    let len = u32::from_be_bytes(content[..4].try_into().unwrap()) as usize;
    (&content[4..4 + len], &content[4 + len..])
}

/// A header with these parts, followed by `rest`.
fn with_header(
    frontier: &BTreeMap<DeviceId, u64>,
    hash: &[u8; 32],
    count: u64,
    rest: &[u8],
) -> Vec<u8> {
    with_version(1, frontier, hash, count, rest)
}

/// A header naming one schema version, `version` with `hash`, followed by `rest`.
fn with_version(
    version: u64,
    frontier: &BTreeMap<DeviceId, u64>,
    hash: &[u8; 32],
    count: u64,
    rest: &[u8],
) -> Vec<u8> {
    let mut e = Encoder::new();
    e.array(5);
    e.unsigned(1);
    write_map(&mut e, frontier);
    e.map(0);
    e.array(1);
    e.array(2);
    e.unsigned(version);
    e.bytes(hash);
    e.unsigned(count);
    let header = e.into_bytes();
    let mut out = u32::try_from(header.len()).unwrap().to_be_bytes().to_vec();
    out.extend(header);
    out.extend(rest);
    out
}

/// A frontier the transactions do not reach, or go beyond, is refused.
#[test]
fn a_wrong_frontier_is_refused() {
    let (_, b, frontier) = pair();
    let content = export(&b, &frontier);
    let (header, rest) = split(&content);
    let hash = b.chain.hash(1);
    // The header as made reads back the same.
    assert_eq!(with_header(&frontier, &hash, 8, rest), content);
    assert!(header.len() < 200);
    let a_id = DeviceId::from([b'A'; 16]);
    let a_id = *frontier
        .keys()
        .find(|id| **id != b.device_id())
        .unwrap_or(&a_id);
    let mut higher = frontier.clone();
    *higher.get_mut(&a_id).unwrap() += 1;
    let mut lower = frontier.clone();
    *lower.get_mut(&a_id).unwrap() -= 1;
    let mut c = open(b'C');
    for (what, wrong, kind) in [
        ("not reached", &higher, ErrorKind::InvalidValue),
        ("gone beyond", &lower, ErrorKind::InvalidValue),
    ] {
        let error = load(&mut c, &with_header(wrong, &hash, 8, rest)).unwrap_err();
        assert_eq!(error.kind(), kind, "{what}: {error}");
        assert!(is_empty(&c), "{what}");
    }
    // Fewer transactions than the content holds: bytes after the last one.
    let error = load(&mut c, &with_header(&frontier, &hash, 7, rest)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidEncoding, "{error}");
    assert!(is_empty(&c));
}

/// A schema version with another hash is refused, before any transaction is read.
#[test]
fn a_schema_mismatch_is_refused() {
    let (_, b, frontier) = pair();
    let content = export(&b, &frontier);
    let mut c = open_with(b'C', schema(r#", "more": {"type": "string"}"#));
    let error = load(&mut c, &content).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::SchemaMismatch, "{error}");
    assert!(is_empty(&c));
    // A header with another hash for the transactions' version.
    let (_, rest) = split(&content);
    let mut c = open(b'C');
    let bad = with_header(&frontier, &[7; 32], 8, rest);
    let error = load(&mut c, &bad).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::SchemaMismatch, "{error}");
    // A header that does not name the transactions' version, only a newer one.
    let bad = with_version(2, &frontier, &[7; 32], 8, rest);
    let error = load(&mut c, &bad).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidEncoding, "{error}");
    assert!(is_empty(&c));
}

/// Sizes declared far beyond what follows are refused without setting memory aside for them.
#[test]
fn huge_declared_sizes_are_refused() {
    let (_, b, frontier) = pair();
    let content = export(&b, &frontier);
    let (_, rest) = split(&content);
    let hash = b.chain.hash(1);
    let mut c = open(b'C');
    let mut huge_header = vec![0xff; 4];
    huge_header.extend(&content[4..]);
    let mut huge_item = with_header(&frontier, &hash, 8, &[]);
    huge_item.extend([0xff; 4]);
    huge_item.extend(&rest[4..]);
    for (what, bad) in [
        ("a header of 4 GiB", huge_header),
        ("a transaction of 4 GiB", huge_item),
        (
            "2^64 - 1 transactions",
            with_header(&frontier, &hash, u64::MAX, rest),
        ),
        (
            "a frontier at 2^64 - 1",
            with_header(
                &frontier.keys().map(|id| (*id, u64::MAX)).collect(),
                &hash,
                8,
                rest,
            ),
        ),
    ] {
        let error = load(&mut c, &bad).unwrap_err();
        assert!(
            matches!(
                error.kind(),
                ErrorKind::InvalidEncoding | ErrorKind::InvalidValue
            ),
            "{what}: {error}"
        );
        assert!(is_empty(&c), "{what}");
    }
}

/// A frontier this device cannot give is refused before anything is written.
#[test]
fn export_refuses_a_frontier_it_cannot_give() {
    let (a, b, frontier) = pair();
    let a_id = a.device_id();
    // Beyond what it holds.
    let beyond = BTreeMap::from([(a_id, frontier[&a_id] + 1)]);
    let mut out = Vec::new();
    let error = b.export_snapshot(&beyond, &mut out).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue, "{error}");
    assert_eq!(out, Vec::<u8>::new());
    // Inside a transaction of two writes.
    let mut d = open(b'D');
    d.write(|t| {
        t.insert("notes", &note("a"))?;
        t.insert("notes", &note("b"))?;
        Ok(())
    })
    .unwrap();
    let inside = BTreeMap::from([(d.device_id(), 1)]);
    let error = d.export_snapshot(&inside, &mut out).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue, "{error}");
    // A frontier that leaves out what a transaction within it saw.
    let mut e = open(b'E');
    e.apply(&all(&d)).unwrap();
    e.insert("notes", &note("n1")).unwrap();
    let only_e = BTreeMap::from([(e.device_id(), 1)]);
    let error = e.export_snapshot(&only_e, &mut out).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue, "{error}");
    assert_eq!(out, Vec::<u8>::new());
    // The local id is never in a frontier.
    let local = BTreeMap::from([(e.local.id, 1)]);
    let error = e.export_snapshot(&local, &mut out).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue, "{error}");
}

/// Form 1 holds every write: a header that names writes a later version removed from its log,
/// and a transaction given without its writes, are refused.
#[test]
fn a_content_that_lacks_writes_is_refused() {
    let id = DeviceId::from([b'Q'; 16]);
    let mut c = open(b'C');
    let hash = c.chain.hash(1);
    let at = BTreeMap::from([(id, 1)]);
    let mut e = Encoder::new();
    e.array(5);
    e.unsigned(1);
    write_map(&mut e, &at);
    write_map(&mut e, &at);
    e.array(0);
    e.unsigned(0);
    let header = e.into_bytes();
    let mut named = u32::try_from(header.len()).unwrap().to_be_bytes().to_vec();
    named.extend(header);
    let mut e = Encoder::new();
    e.array(7);
    e.bytes(&id);
    e.integer(1);
    e.integer(1);
    e.map(0);
    e.unsigned(1);
    e.bytes(&hash);
    e.bytes(&[0; 32]);
    let row = e.into_bytes();
    let mut item = u32::try_from(row.len()).unwrap().to_be_bytes().to_vec();
    item.extend(row);
    for bad in [named, with_header(&at, &hash, 1, &item)] {
        let error = load(&mut c, &bad).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidEncoding, "{error}");
        assert!(is_empty(&c));
    }
}

/// The content's frontier must name exactly the device ids of the header sync judged.
#[test]
fn the_frontier_must_name_the_ids_sync_gives() {
    let (a, b, frontier) = pair();
    let content = export(&a, &frontier);
    let mut c = open(b'C');
    let only_b = super::SnapshotLoad {
        ids: Some([b.device_id()].into()),
        ..Default::default()
    };
    let error = c
        .load_snapshot(&mut content.as_slice(), &only_b)
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue, "{error}");
    assert!(is_empty(&c));
    let both = super::SnapshotLoad {
        ids: Some(frontier.keys().copied().collect()),
        ..Default::default()
    };
    c.load_snapshot(&mut content.as_slice(), &both).unwrap();
}
