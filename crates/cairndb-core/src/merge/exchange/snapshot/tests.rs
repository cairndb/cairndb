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
            compacted: true,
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
    rows == 0 && db.version_vector().unwrap().is_empty() && db.compacted().unwrap().is_empty()
}

/// Two devices that wrote and synced, the second compacted at their common frontier.
fn compacted_pair() -> (Database, Database, BTreeMap<DeviceId, u64>) {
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
    assert!(b.compact_to(&frontier).unwrap().transactions > 0);
    (a, b, frontier)
}

/// A snapshot made at a frontier by a device that compacted, taken in by a new device that
/// then takes the rest of the log, shows what a device that took the whole log shows.
#[test]
fn a_snapshot_and_the_rest_of_the_log_give_the_whole_log() {
    let (mut a, mut b, frontier) = compacted_pair();
    let content = export(&b, &frontier);
    let mut c = open(b'C');
    let report = load(&mut c, &content).unwrap();
    assert_eq!(report.transactions, 8);
    assert!(report.compacted > 0, "{report:?}");
    assert_eq!(c.version_vector().unwrap(), frontier);
    assert_eq!(c.compacted().unwrap(), b.compacted().unwrap());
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

/// A snapshot of a device that did not compact holds every transaction whole.
#[test]
fn a_snapshot_without_compaction_holds_whole_transactions() {
    let (a, _, frontier) = compacted_pair();
    let mut c = open(b'C');
    let report = load(&mut c, &export(&a, &frontier)).unwrap();
    assert_eq!((report.transactions, report.compacted), (8, 0));
    assert_eq!(all(&c), all(&a));
    assert!(c.compacted().unwrap().is_empty());
}

/// A log that was compacted and is out of local order gives a snapshot that loads.
#[test]
fn a_compacted_log_out_of_order_gives_a_snapshot_others_can_load() {
    let (_, b, frontier) = compacted_pair();
    let compacted = load(&mut open(b'C'), &export(&b, &frontier)).unwrap();
    assert!(compacted.compacted > 0, "{compacted:?}");
    super::restart_tests::renumber(&b, |txn| 1_000 - txn);
    let mut c = open(b'C');
    assert_eq!(load(&mut c, &export(&b, &frontier)).unwrap(), compacted);
    assert_eq!(c.version_vector().unwrap(), frontier);
    assert_eq!(c.compacted().unwrap(), b.compacted().unwrap());
    c.check_derived_tables().unwrap();
    assert_eq!(shown(&c), shown(&b));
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
            let (a, _, frontier) = compacted_pair();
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
    let (_, b, frontier) = compacted_pair();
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
    compacted: &BTreeMap<DeviceId, u64>,
    hash: &[u8; 32],
    count: u64,
    rest: &[u8],
) -> Vec<u8> {
    with_version(1, frontier, compacted, hash, count, rest)
}

/// A header naming one schema version, `version` with `hash`, followed by `rest`.
fn with_version(
    version: u64,
    frontier: &BTreeMap<DeviceId, u64>,
    compacted: &BTreeMap<DeviceId, u64>,
    hash: &[u8; 32],
    count: u64,
    rest: &[u8],
) -> Vec<u8> {
    let mut e = Encoder::new();
    e.array(5);
    e.unsigned(1);
    write_map(&mut e, frontier);
    write_map(&mut e, compacted);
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
    let (_, b, frontier) = compacted_pair();
    let content = export(&b, &frontier);
    let (header, rest) = split(&content);
    let hash = b.chain.hash(1);
    let compacted = b.compacted().unwrap();
    // The header as made reads back the same.
    assert_eq!(with_header(&frontier, &compacted, &hash, 8, rest), content);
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
        let lowered: BTreeMap<DeviceId, u64> = compacted
            .iter()
            .map(|(id, n)| (*id, (*n).min(wrong.get(id).copied().unwrap_or(0))))
            .collect();
        let error = load(&mut c, &with_header(wrong, &lowered, &hash, 8, rest)).unwrap_err();
        assert_eq!(error.kind(), kind, "{what}: {error}");
        assert!(is_empty(&c), "{what}");
    }
    // Compacted beyond the frontier.
    let mut beyond = compacted.clone();
    *beyond.get_mut(&a_id).unwrap() += 1;
    let error = load(&mut c, &with_header(&frontier, &beyond, &hash, 8, rest)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidEncoding, "{error}");
    // Compacted transactions beyond what the header says was compacted.
    let none = BTreeMap::new();
    let error = load(&mut c, &with_header(&frontier, &none, &hash, 8, rest)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidEncoding, "{error}");
    // Fewer transactions than the content holds: bytes after the last one.
    let error = load(&mut c, &with_header(&frontier, &compacted, &hash, 7, rest)).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidEncoding, "{error}");
    assert!(is_empty(&c));
}

/// A schema version with another hash is refused, before any transaction is read.
#[test]
fn a_schema_mismatch_is_refused() {
    let (_, b, frontier) = compacted_pair();
    let content = export(&b, &frontier);
    let mut c = open_with(b'C', schema(r#", "more": {"type": "string"}"#));
    let error = load(&mut c, &content).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::SchemaMismatch, "{error}");
    assert!(is_empty(&c));
    // A header with another hash for the transactions' version.
    let (_, rest) = split(&content);
    let mut c = open(b'C');
    let bad = with_header(&frontier, &b.compacted().unwrap(), &[7; 32], 8, rest);
    let error = load(&mut c, &bad).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::SchemaMismatch, "{error}");
    // A header that does not name the transactions' version, only a newer one.
    let bad = with_version(2, &frontier, &b.compacted().unwrap(), &[7; 32], 8, rest);
    let error = load(&mut c, &bad).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidEncoding, "{error}");
    assert!(is_empty(&c));
}

/// Sizes declared far beyond what follows are refused without setting memory aside for them.
#[test]
fn huge_declared_sizes_are_refused() {
    let (_, b, frontier) = compacted_pair();
    let content = export(&b, &frontier);
    let (_, rest) = split(&content);
    let compacted = b.compacted().unwrap();
    let hash = b.chain.hash(1);
    let mut c = open(b'C');
    let mut huge_header = vec![0xff; 4];
    huge_header.extend(&content[4..]);
    let mut huge_item = with_header(&frontier, &compacted, &hash, 8, &[]);
    huge_item.extend([0xff; 4]);
    huge_item.extend(&rest[4..]);
    for (what, bad) in [
        ("a header of 4 GiB", huge_header),
        ("a transaction of 4 GiB", huge_item),
        (
            "2^64 - 1 transactions",
            with_header(&frontier, &compacted, &hash, u64::MAX, rest),
        ),
        (
            "a frontier at 2^64 - 1",
            with_header(
                &frontier.keys().map(|id| (*id, u64::MAX)).collect(),
                &BTreeMap::new(),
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
    let (a, b, frontier) = compacted_pair();
    let a_id = a.device_id();
    let mut cases = vec![(
        "beyond what it holds",
        BTreeMap::from([(a_id, frontier[&a_id] + 1)]),
    )];
    // Below what compaction removed.
    cases.push(("below what was compacted", BTreeMap::from([(a_id, 1)])));
    for (what, wrong) in cases {
        let mut out = Vec::new();
        let error = b.export_snapshot(&wrong, &mut out).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidValue, "{what}: {error}");
        assert_eq!(out, Vec::<u8>::new(), "{what}");
    }
    // Inside a transaction of two writes.
    let mut d = open(b'D');
    d.write(|t| {
        t.insert("notes", &note("a"))?;
        t.insert("notes", &note("b"))?;
        Ok(())
    })
    .unwrap();
    let mut out = Vec::new();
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

/// Transactions a cut-off pinned are never sent on, so no snapshot holds them.
#[test]
fn export_refuses_a_frontier_over_pinned_transactions() {
    let mut a = open(b'A');
    a.insert("notes", &note("n1")).unwrap();
    a.update("notes", "n1", &text("one")).unwrap();
    a.update("notes", "n1", &text("two")).unwrap();
    let mut b = open(b'B');
    b.apply(&all(&a)).unwrap();
    let frontier = a.version_vector().unwrap();
    assert_eq!(b.compact_to(&frontier).unwrap().writes, 1);
    export(&b, &frontier);
    assert!(b.cutoff(a.device_id(), Some(1)).unwrap().pinned > 0);
    let error = b.export_snapshot(&frontier, &mut Vec::new()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue, "{error}");
    assert!(error.message().contains("pinned"), "{error}");
}

/// While compaction is off, a content made by a device that compacted is refused whole; one
/// made by a device that did not is taken in.
#[test]
fn compaction_off_refuses_a_compacted_content() {
    let (a, b, frontier) = compacted_pair();
    let mut c = open(b'C');
    let off = super::SnapshotLoad::default();
    let error = c
        .load_snapshot(&mut export(&b, &frontier).as_slice(), &off)
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue, "{error}");
    assert!(is_empty(&c));
    // Rows only, under a header that names nothing compacted.
    let content = export(&b, &frontier);
    let (_, rest) = split(&content);
    let hash = b.chain.hash(1);
    let bare = with_header(&frontier, &BTreeMap::new(), &hash, 8, rest);
    let error = c.load_snapshot(&mut bare.as_slice(), &off).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue, "{error}");
    assert!(is_empty(&c));
    let report = c
        .load_snapshot(&mut export(&a, &frontier).as_slice(), &off)
        .unwrap();
    assert_eq!(report.compacted, 0);
}

/// The content's frontier must name exactly the device ids of the header sync judged.
#[test]
fn the_frontier_must_name_the_ids_sync_gives() {
    let (a, b, frontier) = compacted_pair();
    let content = export(&a, &frontier);
    let mut c = open(b'C');
    let only_b = super::SnapshotLoad {
        compacted: false,
        ids: Some([b.device_id()].into()),
        ..Default::default()
    };
    let error = c
        .load_snapshot(&mut content.as_slice(), &only_b)
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidValue, "{error}");
    assert!(is_empty(&c));
    let both = super::SnapshotLoad {
        compacted: false,
        ids: Some(frontier.keys().copied().collect()),
        ..Default::default()
    };
    c.load_snapshot(&mut content.as_slice(), &both).unwrap();
}

/// A device that took a compacted content in counts as compacted what the header says: the
/// limit covers the writes that replaced the removed ones, so a later cut-off pins them on the
/// joiner as on the device that made the snapshot.
#[test]
fn a_joiner_pins_what_the_snapshots_device_pins() {
    let mut a = open(b'A');
    a.insert("notes", &note("n1")).unwrap();
    a.update("notes", "n1", &text("from A")).unwrap();
    let mut b = open(b'B');
    b.apply(&all(&a)).unwrap();
    b.update("notes", "n1", &text("from B")).unwrap();
    let mut maker = open(b'C');
    maker.apply(&all(&a)).unwrap();
    maker.apply(&all(&b)).unwrap();
    let mut whole = open(b'D');
    whole.apply(&all(&maker)).unwrap();
    let frontier = maker.version_vector().unwrap();
    assert!(maker.compact_to(&frontier).unwrap().transactions > 0);
    let mut joiner = open(b'N');
    load(&mut joiner, &export(&maker, &frontier)).unwrap();
    assert_eq!(joiner.compacted().unwrap(), maker.compacted().unwrap());
    let on_maker = maker.cutoff(b.device_id(), Some(0)).unwrap();
    let on_joiner = joiner.cutoff(b.device_id(), Some(0)).unwrap();
    assert_eq!(on_joiner, on_maker);
    assert!(on_joiner.pinned > 0, "{on_joiner:?}");
    assert_eq!(shown(&joiner), shown(&maker));
    // A device that never compacted moves it out.
    assert_eq!(whole.cutoff(b.device_id(), Some(0)).unwrap().pinned, 0);
}

/// A row claiming more writes than one transaction holds is refused, and so is one whose
/// first write number cannot follow anything held, without overflowing.
#[test]
fn a_row_cannot_claim_unbounded_writes() {
    let id = DeviceId::from([b'Q'; 16]);
    let db = open(b'C');
    let hash = db.chain.hash(1);
    let row = |first: i64, last: i64| {
        let mut e = Encoder::new();
        e.array(7);
        e.bytes(&id);
        e.integer(first);
        e.integer(last);
        e.map(0);
        e.unsigned(1);
        e.bytes(&hash);
        e.bytes(&[0; 32]);
        let bytes = e.into_bytes();
        let mut out = u32::try_from(bytes.len()).unwrap().to_be_bytes().to_vec();
        out.extend(bytes);
        out
    };
    let max = u64::try_from(i64::MAX).unwrap();
    let at = BTreeMap::from([(id, max)]);
    let mut c = db;
    for (what, first, last, kind) in [
        ("all write numbers", 1, i64::MAX, ErrorKind::InvalidEncoding),
        (
            "the last write number",
            i64::MAX,
            i64::MAX,
            ErrorKind::InvalidValue,
        ),
    ] {
        let content = with_header(&at, &at, &hash, 1, &row(first, last));
        let error = load(&mut c, &content).unwrap_err();
        assert_eq!(error.kind(), kind, "{what}: {error}");
        assert!(is_empty(&c), "{what}");
    }
}
