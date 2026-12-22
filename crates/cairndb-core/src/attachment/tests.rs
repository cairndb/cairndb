//! Tests of attachments in the log: the schema setting, compaction, snapshots and quarantine
//! leaving attachment changes whole, and a property test of their merging.
//!
//! The merge property test plays random puts, removals, resolutions, edits and deletes on three
//! devices with random partial syncs, then syncs all of them: every device must show the same
//! attachments and conflicts, a fourth device that takes the whole log at once must too, and the
//! derived tables must always be what the log gives. The number of cases and the seed come from
//! `CAIRNDB_ATTACHMENT_MERGE_CASES` (default 200) and `CAIRNDB_ATTACHMENT_MERGE_SEED`.

use std::collections::BTreeMap;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use super::stream_length::stream_length;
use super::write::AttachmentChoice;
use super::{
    AttachmentKey, AttachmentManifest, MAX_ATTACHMENT_SIZE, check_id, length_allowed,
    media_type_fits,
};
use crate::encoding::cbor::{Encoder, Walker};
use crate::merge::exchange::{Entry, ToCompute};
use crate::test_random::{self as random, Random};
use crate::{Database, ErrorKind, Location, Schema, TestPlatform, Value};

fn schema(attachments: &str) -> Schema {
    Schema::parse(&format!(
        r#"{{"version": 1, "collections": {{"notes": {{"primaryKey": "id", "history": "off",
            "attachments": {attachments},
            "fields": {{"id": {{"type": "string"}}, "text": {{"type": "string"}}}}}}}}}}"#
    ))
    .unwrap()
}

fn open(device: u8, schemas: &[Schema]) -> (Database, Arc<TestPlatform>) {
    let platform = Arc::new(TestPlatform::new(1_000, u64::from(device)).with_device_byte(device));
    let db = Database::open(
        Location::Memory,
        "test",
        schemas,
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    (db, platform)
}

fn note(id: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([("id".to_owned(), Value::from(id))])
}

fn text(value: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([("text".to_owned(), Value::from(value))])
}

/// An attachment of `content`, with a key and address of its own (`n`).
fn manifest(content: &str, n: u64) -> AttachmentManifest {
    let mut key = [0u8; 32];
    key[..8].copy_from_slice(&n.to_be_bytes());
    let size = content.len() as u64;
    AttachmentManifest {
        media_type: "image/png".to_owned(),
        size,
        hash: Sha256::digest(content.as_bytes()).into(),
        key: AttachmentKey::copy_from(&key),
        address: key,
        length: stream_length(size, 4_096).unwrap(),
    }
}

fn all(db: &Database) -> Vec<Entry> {
    db.entries_since(&BTreeMap::new()).unwrap()
}

fn attachment_changes(db: &Database) -> i64 {
    db.conn
        .query_row("SELECT COUNT(*) FROM cairn_attachment_changes", [], |r| {
            r.get(0)
        })
        .unwrap()
}

#[test]
fn attachments_cannot_be_turned_off_once_on() {
    let on = schema("true");
    let off = Schema::parse(
        r#"{"version": 2, "collections": {"notes": {"primaryKey": "id", "history": "off",
            "fields": {"id": {"type": "string"}, "text": {"type": "string"}}}}}"#,
    )
    .unwrap();
    let platform = Box::new(TestPlatform::new(1_000, 1));
    let error = Database::open(Location::Memory, "test", &[on, off], platform).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::SchemaChangeNotAllowed, "{error}");
}

#[test]
fn max_size_is_not_in_the_schema_hash_and_conflicts_inherit_last_wins() {
    let small = schema(r#"{"maxSize": 10}"#);
    let large = schema(r#"{"maxSize": 4294967296}"#);
    assert_eq!(small.resolved_json(false), large.resolved_json(false));
    assert_ne!(small.resolved_json(true), large.resolved_json(true));
    let inherited = Schema::parse(
        r#"{"version": 1, "conflicts": "lastWins", "collections": {"notes": {"primaryKey": "id",
            "attachments": true, "fields": {"id": {"type": "string"}}}}}"#,
    )
    .unwrap();
    assert!(
        inherited
            .resolved_json(false)
            .contains(r#""attachments":{"conflicts":"lastWins"}"#)
    );
    for wrong in [
        r#""yes""#,
        r#"{"maxSize": 0}"#,
        r#"{"conflicts": "set"}"#,
        r#"{"other": 1}"#,
    ] {
        let error = Schema::parse(&format!(
            r#"{{"version": 1, "collections": {{"notes": {{"primaryKey": "id",
                "attachments": {wrong}, "fields": {{"id": {{"type": "string"}}}}}}}}}}"#
        ))
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidSchema, "{wrong}: {error}");
    }
}

/// Compaction keeps every attachment change, also of a life that ended
/// (`spec/storage.md` section 15.2). It skips transactions with attachment changes as
/// candidates; today a write that changes no field is never replaced either, so this test also
/// passes without that skip.
#[test]
fn compaction_keeps_attachment_changes() {
    let schemas = [schema("true")];
    let (mut a, _) = open(b'A', &schemas);
    a.insert("notes", &note("n1")).unwrap();
    a.write(|tx| tx.put_attachment("notes", "n1", Some("photo"), &manifest("x", 1)))
        .unwrap();
    a.update("notes", "n1", &text("one")).unwrap();
    a.delete("notes", "n1").unwrap();
    a.insert("notes", &note("n1")).unwrap();
    a.update("notes", "n1", &text("two")).unwrap();
    let frontier = a.version_vector().unwrap();
    a.compact_to(&frontier).unwrap();
    assert_eq!(attachment_changes(&a), 1);
    assert_eq!(a.attachments("notes", "n1").unwrap(), []);
    a.check_derived_tables().unwrap();
}

/// A snapshot holds attachment changes in its transactions' encodings, and a device that
/// loads it shows the same attachments.
#[test]
fn a_snapshot_carries_attachment_changes() {
    let schemas = [schema("true")];
    let (mut a, _) = open(b'A', &schemas);
    a.insert("notes", &note("n1")).unwrap();
    a.write(|tx| tx.put_attachment("notes", "n1", Some("photo"), &manifest("x", 1)))
        .unwrap();
    let frontier = a.version_vector().unwrap();
    let mut content = Vec::new();
    a.export_snapshot(&frontier, &mut content).unwrap();
    let (mut b, _) = open(b'B', &schemas);
    b.load_snapshot(
        &mut &content[..],
        &crate::SnapshotLoad {
            compacted: false,
            ids: None,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        b.attachments("notes", "n1").unwrap(),
        a.attachments("notes", "n1").unwrap()
    );
    b.check_derived_tables().unwrap();
}

/// Writes that put attachments in a collection a device's schema does not turn on are kept,
/// and merged once it moves to a version that does: those made under the newer version, and
/// those made under the version the device already ran (a device on another schema chain could
/// send them, and check 3 needs no schema).
#[test]
fn attachments_merge_once_a_version_turns_them_on() {
    let off = Schema::parse(
        r#"{"version": 1, "collections": {"notes": {"primaryKey": "id", "history": "off",
            "fields": {"id": {"type": "string"}, "text": {"type": "string"}}}}}"#,
    )
    .unwrap();
    let mut on = schema("true");
    on.version = 2;
    let (mut a, _) = open(b'A', &[off.clone(), on.clone()]);
    a.insert("notes", &note("n1")).unwrap();
    a.write(|tx| tx.put_attachment("notes", "n1", Some("photo"), &manifest("x", 1)))
        .unwrap();
    let hash = a.chain.hash(1);
    for stamp in [None, Some(hash)] {
        let entries: Vec<Entry> = match stamp {
            None => all(&a),
            Some(hash) => all(&a).iter().map(|e| made_under_1(e, &hash)).collect(),
        };
        let (mut b, _) = open(b'B', std::slice::from_ref(&off));
        let report = b.apply(&entries).unwrap();
        assert_eq!(report.applied, 2, "{report:?}");
        assert_eq!(b.attachments("notes", "n1").unwrap(), []);
        b.check_derived_tables().unwrap();
        b.migrate(&[off.clone(), on.clone()]).unwrap();
        assert_eq!(b.attachments("notes", "n1").unwrap().len(), 1, "{stamp:?}");
        b.check_derived_tables().unwrap();
    }
}

/// The entry `entry` as if made under schema version 1, whose chained hash is `hash`.
fn made_under_1(entry: &Entry, hash: &[u8; 32]) -> Entry {
    let bytes = entry.as_bytes();
    let mut walker = Walker::new(bytes);
    walker.head().unwrap();
    let mut head = Vec::new();
    for _ in 0..3 {
        head.extend_from_slice(walker.span().unwrap());
    }
    // The array head is one byte; then the device, `first` and `saw`, the schema and the hash.
    let skipped = walker.span().unwrap().len() + walker.span().unwrap().len();
    let rest = &bytes[1 + head.len() + skipped..];
    let mut e = Encoder::new();
    e.array(6);
    e.raw(&head);
    e.integer(1);
    e.bytes(hash);
    let mut out = e.into_bytes();
    out.extend_from_slice(rest);
    Entry::from_bytes(out)
}

/// A transaction that fails part way leaves no attachment change, and the attachment can be put
/// again.
#[test]
fn a_failed_transaction_leaves_no_attachment_change() {
    let schemas = [schema("true")];
    let (mut a, _) = open(b'A', &schemas);
    a.insert("notes", &note("n1")).unwrap();
    let put = manifest("x", 1);
    let error = a
        .write(|tx| {
            tx.put_attachment("notes", "n1", Some("photo"), &put)?;
            tx.update("notes", "missing", &text("no"))
        })
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);
    assert_eq!(attachment_changes(&a), 0);
    assert_eq!(a.attachments("notes", "n1").unwrap(), []);
    a.write(|tx| tx.put_attachment("notes", "n1", Some("photo"), &put))
        .unwrap();
    assert_eq!(a.attachments("notes", "n1").unwrap().len(), 1);
}

/// What a device shows of a record's attachments and their conflicts, by hash, and whether the
/// record is in conflict.
fn shown(db: &Database, key: &str) -> String {
    let Some(record) = db.get("notes", key).unwrap() else {
        return "none".to_owned();
    };
    format!(
        "{:?} {:?} {}",
        db.attachments("notes", key).unwrap(),
        db.attachment_conflicts("notes", key).unwrap(),
        record.in_conflict
    )
}

const KEYS: [&str; 2] = ["r1", "r2"];
const IDS: [&str; 2] = ["a", "b"];
const CONTENTS: [&str; 3] = ["x", "y", "z"];

/// One random write on `db`. Failures the write can meet (no record, no conflict) are fine.
fn random_write(db: &mut Database, rng: &mut Random, n: &mut u64) {
    let key = *rng.pick(&KEYS);
    let id = *rng.pick(&IDS);
    *n += 1;
    let put = manifest(rng.pick(&CONTENTS), *n);
    let result = match rng.below(8) {
        0 => {
            let attachments = if rng.chance(50) {
                BTreeMap::from([(id.to_owned(), put)])
            } else {
                BTreeMap::new()
            };
            db.write(|tx| tx.insert_with_attachments("notes", &note(key), &attachments))
                .map(|_| ())
        }
        1 | 2 => db
            .write(|tx| tx.put_attachment("notes", key, Some(id), &put))
            .map(|_| ()),
        3 => db.write(|tx| tx.remove_attachment("notes", key, id)),
        4 => {
            let conflicts = db.attachment_conflicts("notes", key).unwrap_or_default();
            let choice = match conflicts.get(id) {
                Some(c) if rng.chance(50) => AttachmentChoice::Version(rng.pick(&c.versions).write),
                _ if rng.chance(50) => AttachmentChoice::Put(&put),
                _ => AttachmentChoice::Remove,
            };
            db.write(|tx| tx.resolve_attachment("notes", key, id, choice))
        }
        5 => db.update("notes", key, &text(rng.pick(&CONTENTS))),
        6 => db.delete("notes", key),
        _ => db.resolve_delete("notes", key, rng.chance(50)),
    };
    if let Err(e) = result {
        assert!(
            matches!(
                e.kind(),
                ErrorKind::NotFound | ErrorKind::NoConflict | ErrorKind::Exists
            ),
            "{e}"
        );
    }
}

fn sync_pair(from: &Database, to: &mut Database) {
    let entries = from.entries_since(&to.version_vector().unwrap()).unwrap();
    let report = to.apply(&entries).unwrap();
    assert!(
        report.refused.is_empty() && report.held_back == 0,
        "{report:?}"
    );
}

#[test]
fn attachment_merge_converges() {
    let cases = random::setting("ATTACHMENT_MERGE", "CASES", 200);
    let seed = random::setting("ATTACHMENT_MERGE", "SEED", 0x00a7_7ac4);
    let schemas = [schema("true")];
    for case in 0..cases {
        let mut rng = Random(seed.wrapping_add(case));
        let mut devices: Vec<(Database, Arc<TestPlatform>)> =
            b"ABC".iter().map(|&d| open(d, &schemas)).collect();
        let mut n = 0;
        let mut time = 1_000;
        for _ in 0..rng.below(30) + 5 {
            if rng.chance(30) {
                let (from, to) = (rng.below(3), rng.below(3));
                if from != to {
                    let entries = devices[from]
                        .0
                        .entries_since(&devices[to].0.version_vector().unwrap())
                        .unwrap();
                    let report = devices[to].0.apply(&entries).unwrap();
                    assert!(report.refused.is_empty(), "case {case}: {report:?}");
                }
            } else {
                let d = rng.below(3);
                time += 10;
                devices[d].1.set_time(time);
                random_write(&mut devices[d].0, &mut rng, &mut n);
            }
            for (db, _) in &devices {
                db.check_derived_tables()
                    .unwrap_or_else(|e| panic!("case {case}: {e}"));
            }
        }
        for _ in 0..2 {
            for from in 0..3 {
                for to in 0..3 {
                    if from != to {
                        let entries = devices[from]
                            .0
                            .entries_since(&devices[to].0.version_vector().unwrap())
                            .unwrap();
                        let report = devices[to].0.apply(&entries).unwrap();
                        assert!(report.held_back == 0, "case {case}: {report:?}");
                    }
                }
            }
        }
        let (mut late, _) = open(b'D', &schemas);
        sync_pair(&devices[2].0, &mut late);
        late.check_derived_tables().unwrap();
        for key in KEYS {
            let expected = shown(&late, key);
            for (i, (db, _)) in devices.iter().enumerate() {
                assert_eq!(shown(db, key), expected, "case {case}: device {i}, `{key}`");
            }
        }
    }
}

#[test]
fn stream_lengths_match_the_encryption_vectors() {
    // attachment-001 (100 bytes) and attachment-002 (150,000 bytes), default minimum.
    assert_eq!(stream_length(100, 4_096), Some(0x1046));
    assert_eq!(stream_length(150_000, 4_096), Some(0x0002_5066));
    assert!(length_allowed(100, 0x1046));
    assert!(!length_allowed(100, 0x1047));
    // The largest content still has a length.
    assert!(stream_length(MAX_ATTACHMENT_SIZE, 1_048_576).is_some());
}

#[test]
fn media_types_and_ids_are_checked() {
    assert!(media_type_fits("image/png"));
    assert!(!media_type_fits("png"));
    assert!(!media_type_fits("a/"));
    assert!(!media_type_fits("image/pn\u{e9}"));
    assert!(check_id("photo").is_ok());
    assert!(check_id("").is_err());
    assert!(check_id(&"x".repeat(256)).is_err());
    assert!(check_id("a\0b").is_err());
}

#[test]
fn a_manifest_reads_back_from_its_cbor() {
    let manifest = AttachmentManifest {
        media_type: "image/png".into(),
        size: 100,
        hash: [1; 32],
        key: AttachmentKey::copy_from(&[2; 32]),
        address: [3; 32],
        length: 0x1046,
    };
    let bytes = manifest.to_cbor();
    let read = AttachmentManifest::from_cbor(&bytes).expect("reads back");
    assert_eq!(read.to_cbor(), bytes);
    assert_eq!(read.key.as_bytes(), &[2; 32]);
    assert!(!format!("{manifest:?}").contains("key"));
    assert!(!format!("{:?}", manifest.key).contains('2'));
    let wrong = AttachmentManifest {
        length: 0x1047,
        ..manifest
    };
    assert!(AttachmentManifest::from_cbor(&wrong.to_cbor()).is_none());
}

/// A cut-off moves a transaction with attachment changes to the quarantine whole, and lifting
/// it takes the transaction back with them.
#[test]
fn quarantine_moves_attachment_changes_out_and_back() {
    let schemas = [schema("true")];
    let (mut b, _) = open(b'B', &schemas);
    let put = BTreeMap::from([("photo".to_owned(), manifest("x", 1))]);
    b.write(|tx| tx.insert_with_attachments("notes", &note("n1"), &put))
        .unwrap();
    let (mut a, _) = open(b'A', &schemas);
    a.apply(&all(&b)).unwrap();
    assert_eq!(attachment_changes(&a), 1);
    a.cutoff(b.device_id(), Some(0)).unwrap();
    assert_eq!(attachment_changes(&a), 0);
    assert!(a.get("notes", "n1").unwrap().is_none());
    a.check_derived_tables().unwrap();
    a.cutoff(b.device_id(), None).unwrap();
    assert_eq!(attachment_changes(&a), 1);
    assert_eq!(a.attachments("notes", "n1").unwrap().len(), 1);
    a.check_derived_tables().unwrap();
}

/// A field edit of a record with attachments takes the edit shortcut, and keeps an open
/// attachment conflict in the record's `conflict` flag.
#[test]
fn a_field_edit_of_a_record_with_attachments_takes_the_shortcut() {
    let (mut a, _) = open(b'A', &[schema("true")]);
    let (mut b, _) = open(b'B', &[schema("true")]);
    a.insert("notes", &note("n1")).unwrap();
    a.write(|tx| tx.put_attachment("notes", "n1", Some("photo"), &manifest("x", 1)))
        .unwrap();
    b.apply(&all(&a)).unwrap();
    a.write(|tx| tx.put_attachment("notes", "n1", Some("photo"), &manifest("y", 2)))
        .unwrap();
    b.write(|tx| tx.put_attachment("notes", "n1", Some("photo"), &manifest("z", 3)))
        .unwrap();
    a.apply(&all(&b)).unwrap();
    assert_eq!(a.attachment_conflicts("notes", "n1").unwrap().len(), 1);

    let before = a.local_edits.get();
    a.update("notes", "n1", &text("one")).unwrap();
    assert_eq!(a.local_edits.get(), before + 1);
    let query = crate::Query::from_json(&serde_json::json!({"hasConflicts": true})).unwrap();
    assert_eq!(a.find("notes", &query).unwrap().records.len(), 1);
    a.check_derived_tables().unwrap();
}

/// A record with many attachments: each put merges in time near its number of attachments,
/// not their square. Run with `--ignored --nocapture` to see the times.
#[test]
#[ignore = "a measurement"]
fn many_attachments_on_one_record() {
    for n in [500u64, 1_000, 2_000, 4_000] {
        let (mut a, _) = open(b'A', &[schema("true")]);
        a.insert("notes", &note("n1")).unwrap();
        let start = std::time::Instant::now();
        for i in 0..n {
            a.write(|tx| {
                tx.put_attachment("notes", "n1", Some(&format!("a{i}")), &manifest("x", i))
            })
            .unwrap();
        }
        let puts = start.elapsed();
        let start = std::time::Instant::now();
        for i in 0..100 {
            a.update("notes", "n1", &text(&format!("t{i}"))).unwrap();
        }
        println!(
            "{n} attachments: {puts:?} for the puts, {:?} for 100 edits",
            start.elapsed()
        );
    }
}

/// A received field edit of a record with an open attachment conflict takes the shortcut of a
/// received edit, and keeps the conflict in the record's `conflict` flag.
#[test]
fn a_received_field_edit_of_a_record_in_attachment_conflict_takes_the_shortcut() {
    let (mut a, _) = open(b'A', &[schema("true")]);
    let (mut b, _) = open(b'B', &[schema("true")]);
    a.insert("notes", &note("n1")).unwrap();
    b.apply(&all(&a)).unwrap();
    a.write(|tx| tx.put_attachment("notes", "n1", Some("photo"), &manifest("y", 2)))
        .unwrap();
    b.write(|tx| tx.put_attachment("notes", "n1", Some("photo"), &manifest("z", 3)))
        .unwrap();
    b.apply(&all(&a)).unwrap();
    a.apply(&all(&b)).unwrap();
    assert_eq!(b.attachment_conflicts("notes", "n1").unwrap().len(), 1);

    a.update("notes", "n1", &text("one")).unwrap();
    let before = b.received_edits.get();
    b.apply(&all(&a)).unwrap();
    assert_eq!(b.received_edits.get(), before + 1);
    assert_eq!(b.attachment_conflicts("notes", "n1").unwrap().len(), 1);
    assert_eq!(
        b.get("notes", "n1").unwrap().unwrap().values.get("text"),
        Some(&Value::from("one"))
    );
    let query = crate::Query::from_json(&serde_json::json!({"hasConflicts": true})).unwrap();
    assert_eq!(b.find("notes", &query).unwrap().records.len(), 1);
    b.check_derived_tables().unwrap();
}

/// In one call: a put on a record that then is computed part way, because the list of records
/// to compute is full, so its address comes into use; an update that saw every write of the
/// record, by the shortcut; and the put's removal, which takes the address out of use. The
/// result is that of one call per entry.
#[test]
fn an_attachment_computed_part_way_and_then_removed_is_out_of_use() {
    let schema = [schema("true")];
    // Entries ready at the same time go in by device id: C's update before A's removal.
    let [mut a, mut b, mut c, mut one_each] = (*b"ZBCD").map(|device| open(device, &schema).0);
    a.insert("notes", &note("k")).unwrap();
    b.apply(&all(&a)).unwrap();
    b.update("notes", "k", &text("b")).unwrap();
    one_each.apply(&all(&b)).unwrap();

    let photo = manifest("x", 1);
    a.write(|tx| tx.put_attachment("notes", "k", Some("photo"), &photo))
        .unwrap();
    for i in 0..ToCompute::BOUND {
        a.insert("notes", &note(&format!("n{i:03}"))).unwrap();
    }
    c.apply(&all(&a)).unwrap();
    c.apply(&all(&b)).unwrap();
    c.update("notes", "k", &text("c")).unwrap();
    let mut entries = c.entries_since(&b.version_vector().unwrap()).unwrap();
    let held = a.version_vector().unwrap();
    a.write(|tx| tx.remove_attachment("notes", "k", "photo"))
        .unwrap();
    entries.extend(a.entries_since(&held).unwrap());

    let edits = b.received_edits.get();
    assert_eq!(b.apply(&entries).unwrap().applied, ToCompute::BOUND + 3);
    assert_eq!(b.received_edits.get(), edits + 1, "C's update");
    for entry in &entries {
        let report = one_each.apply(std::slice::from_ref(entry)).unwrap();
        assert_eq!(report.applied, 1);
    }
    for db in [&b, &one_each] {
        db.check_derived_tables().unwrap();
        let count = |sql: &str| -> i64 { db.conn.query_row(sql, [], |r| r.get(0)).unwrap() };
        let unused: Vec<u8> = db
            .conn
            .query_row("SELECT address FROM cairn_unused", [], |r| r.get(0))
            .unwrap();
        assert_eq!(unused, photo.address);
        assert_eq!(count("SELECT count(*) FROM cairn_unused"), 1);
        assert_eq!(count("SELECT count(*) FROM cairn_attachments"), 0);
    }
    assert_eq!(
        b.get("notes", "k").unwrap(),
        one_each.get("notes", "k").unwrap()
    );
}
