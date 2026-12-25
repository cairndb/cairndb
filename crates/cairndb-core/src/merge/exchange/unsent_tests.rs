//! The transactions a device never sent when it takes the id of new keys, and when it starts
//! again from a snapshot (`spec/storage.md` sections 5.9 and 15.1): each stays one
//! transaction, with its clock reading and what it saw, so an old edit never replaces a newer
//! one it did not see.
//!
//! The random test's cases and seed come from `CAIRNDB_UNSENT_CASES` (default 30),
//! `CAIRNDB_UNSENT_SEED` and `CAIRNDB_UNSENT_CASE`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use super::entry::decode;
use super::{Entry, SnapshotLoad};
use crate::attachment::{AttachmentKey, AttachmentManifest};
use crate::test_random::{Random, optional_setting, setting};
use crate::{
    Database, DeviceId, Location, Query, Read, Schema, SyncBatch, SyncChange, SyncMeta,
    TestPlatform, Value,
};

fn schema(rule: &str) -> Schema {
    Schema::parse(&format!(
        r#"{{"version": 1, "collections": {{
            "notes": {{"primaryKey": "id", "fields": {{
                "id": {{"type": "string"}},
                "text": {{"type": "string", "conflicts": "{rule}"}},
                "likes": {{"type": "counter"}},
                "tags": {{"type": "array", "items": "string", "conflicts": "set"}}}}}},
            "marks": {{"primaryKey": "id", "fields": {{"id": {{"type": "string"}}}}}}}}}}"#
    ))
    .unwrap()
}

pub(super) fn open(device: u8, rule: &str) -> (Database, Arc<TestPlatform>) {
    open_with(device, &[schema(rule)])
}

fn open_with(device: u8, schemas: &[Schema]) -> (Database, Arc<TestPlatform>) {
    let platform = Arc::new(TestPlatform::new(1_000, u64::from(device)).with_device_byte(device));
    let mut db = Database::open(
        Location::Memory,
        "test",
        schemas,
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    db.write_sync(&[SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16]))])
        .unwrap();
    (db, platform)
}

pub(super) fn id(key: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([("id".to_owned(), Value::from(key))])
}

pub(super) fn text(value: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([("text".to_owned(), Value::from(value))])
}

pub(super) fn sync(from: &Database, to: &mut Database) {
    let entries = from.entries_since(&to.version_vector().unwrap()).unwrap();
    let report = to.apply(&entries).unwrap();
    assert!(
        report.refused.is_empty() && report.held_back == 0,
        "{report:?}"
    );
}

/// The text shown, and the texts of the conflict's versions, earliest first.
fn shown(db: &Database) -> (Value, Vec<Value>) {
    let note = db.get("notes", "n").unwrap().unwrap();
    let conflicts = db.conflicts("notes", "n").unwrap().unwrap();
    let versions = conflicts.fields.get("text").map_or(Vec::new(), |conflict| {
        conflict.versions.iter().map(|v| v.value.clone()).collect()
    });
    (note.values["text"].clone(), versions)
}

pub(super) fn take(db: &mut Database, new: u8) {
    let from = db.sealed_own_ids().unwrap();
    db.write_sync(&[SyncChange::TakeDeviceId {
        id: [new; 16],
        from: &from,
        offset: 7,
    }])
    .unwrap();
    db.check_derived_tables().unwrap();
}

/// How A's unsent write comes to meet B's newer one.
#[derive(Clone, Copy, Debug)]
enum Way {
    /// They exchange, as any two devices.
    Exchange,
    /// A starts again from a snapshot of what B holds.
    Start,
    /// A's id got a cut-off, so its write was set aside, and A takes the id of new keys.
    Take,
}

/// One note; A writes offline at 2000 and B at 3000; then they meet in `way`. Gives both.
fn old_and_new(
    rule: &str,
    way: Way,
    old: impl FnOnce(&mut Database),
    new: impl FnOnce(&mut Database),
) -> [Database; 2] {
    let (mut a, clock_a) = open(b'A', rule);
    let (mut b, clock_b) = open(b'B', rule);
    b.insert("notes", &id("n")).unwrap();
    sync(&b, &mut a);
    clock_a.set_time(2_000);
    old(&mut a);
    clock_b.set_time(3_000);
    new(&mut b);
    clock_a.set_time(9_000);
    match way {
        Way::Exchange => sync(&b, &mut a),
        Way::Start => start_again(&mut a, &b),
        Way::Take => {
            let first = a.device_id();
            a.cutoff(first, Some(0)).unwrap();
            sync(&b, &mut a);
            take(&mut a, 0x0a);
        }
    }
    a.check_derived_tables().unwrap();
    sync(&a, &mut b);
    [a, b]
}

fn start_again(db: &mut Database, from: &Database) {
    let mut content = Vec::new();
    from.export_snapshot(&from.version_vector().unwrap(), &mut content)
        .unwrap();
    let load = SnapshotLoad {
        restart: true,
        ..SnapshotLoad::default()
    };
    db.load_snapshot(&mut content.as_slice(), &load).unwrap();
}

/// A phone offline since before a newer edit does not replace it: under `keepBoth` both are
/// versions and the newer shows, under `lastWins` the newer stands.
#[test]
fn an_old_edit_does_not_replace_a_newer_one() {
    for way in [Way::Exchange, Way::Start, Way::Take] {
        for (rule, versions) in [("keepBoth", vec!["old", "new"]), ("lastWins", vec![])] {
            let edit = |value: &'static str| {
                move |db: &mut Database| db.update("notes", "n", &text(value)).unwrap()
            };
            let versions: Vec<Value> = versions.into_iter().map(Value::from).collect();
            for db in &old_and_new(rule, way, edit("old"), edit("new")) {
                let expected = (Value::from("new"), versions.clone());
                assert_eq!(shown(db), expected, "{way:?}, {rule}");
            }
        }
    }
}

/// An old delete that did not see a newer edit is a delete conflict, and so is an old edit of
/// a record deleted since. Counter and set changes each count once.
#[test]
fn old_deletes_counts_and_set_changes_merge_as_made_apart() {
    for way in [Way::Exchange, Way::Start, Way::Take] {
        let edit = |db: &mut Database| db.update("notes", "n", &text("edit")).unwrap();
        let delete = |db: &mut Database| db.delete("notes", "n").unwrap();
        for db in &old_and_new("keepBoth", way, delete, edit) {
            let conflicts = db.conflicts("notes", "n").unwrap().unwrap();
            assert!(conflicts.delete.is_some(), "{way:?}");
        }
        for db in &old_and_new("keepBoth", way, edit, delete) {
            let conflicts = db.conflicts("notes", "n").unwrap().unwrap();
            assert!(conflicts.delete.is_some(), "{way:?}");
        }
        let count = |tag: &'static str| {
            move |db: &mut Database| {
                db.add("notes", "n", "likes", &Value::Integer(1)).unwrap();
                db.set_add("notes", "n", "tags", &Value::from(tag)).unwrap();
            }
        };
        for db in &old_and_new("keepBoth", way, count("a"), count("b")) {
            let note = db.get("notes", "n").unwrap().unwrap();
            assert_eq!(whole(&note.values["likes"]), 2, "{way:?}");
            let tags = Value::Array(vec![Value::from("a"), Value::from("b")]);
            assert_eq!(note.values["tags"], tags, "{way:?}");
        }
    }
}

/// A sent its newer edit, and then the older one, set aside before it was sent, goes with new
/// keys: the newer still stands.
#[test]
fn a_persons_older_unsent_edit_does_not_replace_their_newer_sent_one() {
    for rule in ["keepBoth", "lastWins"] {
        let (mut b, _) = open(b'B', rule);
        b.insert("notes", &id("n")).unwrap();
        let (mut a, clock) = open(b'A', rule);
        sync(&b, &mut a);
        clock.set_time(2_000);
        a.update("notes", "n", &text("older")).unwrap();
        let first = a.device_id();
        a.cutoff(first, Some(0)).unwrap();
        clock.set_time(5_000);
        a.update("notes", "n", &text("newer")).unwrap();
        let last = a.version_vector().unwrap()[&a.device_id()];
        let sealed = batch(a.device_id(), 1, 1, last);
        a.write_sync(&[SyncChange::Batch(&sealed)]).unwrap();
        sync(&a, &mut b);
        clock.set_time(9_000);
        take(&mut a, 0x0a);
        sync(&a, &mut b);
        for db in [&a, &b] {
            assert_eq!(shown(db).0, Value::from("newer"), "{rule}");
        }
    }
}

/// Edits set aside under two earlier ids go in the order they were made, not in that of the
/// ids, and each keeps its clock reading.
#[test]
fn unsent_edits_of_several_ids_keep_their_order() {
    let (mut a, clock) = open(b'A', "keepBoth");
    let (mut b, _) = open(b'B', "keepBoth");
    b.insert("notes", &id("n")).unwrap();
    sync(&b, &mut a);
    // Three ids, each cut off once it wrote, the last write in the log.
    for (n, new) in [(2, 0xf0), (3, 0x10), (4, 0x70)] {
        clock.set_time(n * 1_000);
        a.update("notes", "n", &text(&format!("edit {n}"))).unwrap();
        if n < 4 {
            let own = a.device_id();
            a.cutoff(own, Some(0)).unwrap();
            a.take_device_id([new; 16]).unwrap();
        }
    }
    clock.set_time(9_000);
    take(&mut a, 0x0a);
    let entries = a.entries_since(&b.version_vector().unwrap()).unwrap();
    let walls: Vec<i64> = entries
        .iter()
        .map(|entry| decode(entry.as_bytes()).unwrap().writes[0].wall)
        .collect();
    assert_eq!(walls, [2_000, 3_000, 4_000]);
    sync(&a, &mut b);
    for db in [&a, &b] {
        assert_eq!(shown(db), (Value::from("edit 4"), vec![]));
    }
}

/// A change made while an earlier one was set aside had not seen what that one saw. Once both
/// move under one id, it follows it, so it names what that one saw too.
#[test]
fn a_moved_change_saw_what_those_before_it_saw() {
    let (mut a, _) = open(b'A', "keepBoth");
    let (mut b, _) = open(b'B', "keepBoth");
    b.insert("notes", &id("n")).unwrap();
    let other = b.device_id();
    sync(&b, &mut a);
    a.update("notes", "n", &text("saw B's")).unwrap();
    a.cutoff(other, Some(0)).unwrap();
    a.insert("marks", &id("did not")).unwrap();
    a.cutoff(other, None).unwrap();
    take(&mut a, 0x0a);
    let entries = a.entries_since(&BTreeMap::from([(other, 1)])).unwrap();
    let saw: Vec<_> = entries
        .iter()
        .map(|entry| decode(&entry.bytes).unwrap())
        .map(|moved| (moved.device, moved.first, moved.saw.clone()))
        .collect();
    let seen = vec![(other, 1)];
    assert_eq!(saw, [([0x0a; 16], 1, seen.clone()), ([0x0a; 16], 2, seen)]);
}

/// The same for a change that stays set aside: it follows a moved one, so it names what that one
/// saw by then.
#[test]
fn a_change_that_stays_set_aside_saw_what_those_it_follows_saw() {
    let (mut a, _) = open(b'A', "keepBoth");
    let (mut b, _) = open(b'B', "keepBoth");
    let (mut removed, _) = open(b'C', "keepBoth");
    b.insert("notes", &id("n")).unwrap();
    removed.insert("marks", &id("removed")).unwrap();
    let (other, gone) = (b.device_id(), removed.device_id());
    sync(&b, &mut a);
    a.update("notes", "n", &text("saw B's")).unwrap();
    a.cutoff(other, Some(0)).unwrap();
    a.insert("marks", &id("did not")).unwrap();
    sync(&removed, &mut a);
    a.insert("marks", &id("saw the removed device's")).unwrap();
    a.cutoff(other, None).unwrap();
    a.cutoff(gone, Some(0)).unwrap();
    take(&mut a, 0x0a);
    let own = a.own_device_ids().unwrap();
    let mut statement = a.conn.prepare("SELECT body FROM cairn_quarantine").unwrap();
    let bodies = statement.query_map([], |r| r.get::<_, Vec<u8>>(0)).unwrap();
    let saw: Vec<_> = bodies
        .map(|body| decode(&body.unwrap()).unwrap())
        .filter(|aside| own.contains(&aside.device))
        .map(|aside| aside.saw.into_iter().collect::<BTreeMap<_, _>>())
        .collect();
    assert_eq!(
        saw,
        [BTreeMap::from([(other, 1), (gone, 1), ([0x0a; 16], 2)])]
    );
}

/// A removal of A's earlier keys leaves out a batch that A sealed. What A wrote after it, which saw
/// it, moves and shows on B. If a later cut-off takes the batch in after all, A shows it too.
#[test]
fn what_follows_a_batch_that_is_left_out_moves_without_it() {
    let (mut a, _) = open(b'A', "keepBoth");
    let (mut b, _) = open(b'B', "keepBoth");
    a.insert("notes", &id("n")).unwrap();
    let first = a.device_id();
    a.insert("marks", &id("sealed")).unwrap();
    let batches = [batch(first, 1, 1, 1), batch(first, 2, 2, 2)];
    for (sealed, number) in batches.iter().zip(1..) {
        let sealed = [SyncChange::Batch(sealed)];
        assert!(a.claim_batch(first, number, &sealed).unwrap());
    }
    let sealed = a.entries_since(&BTreeMap::new()).unwrap();
    b.apply(&sealed[..1]).unwrap();
    a.insert("marks", &id("after")).unwrap();
    a.cutoff(first, Some(1)).unwrap();
    assert!(a.has_unsent_under_earlier_id().unwrap());
    take(&mut a, 0x0a);
    assert!(!a.has_unsent_under_earlier_id().unwrap());
    let after = BTreeSet::from(["after".to_owned()]);
    assert_eq!(marks(&a), after);
    sync(&a, &mut b);
    assert_eq!(marks(&b), after);

    let all = BTreeSet::from(["after".to_owned(), "sealed".to_owned()]);
    a.cutoff(first, Some(2)).unwrap();
    assert_eq!(marks(&a), all, "it comes back");
    b.apply(&sealed[1..]).unwrap();
    assert_eq!(marks(&b), all);
}

/// Another copy of the file moved an earlier id first: what was set aside under it is that
/// copy's, so this one's take leaves it byte for byte, and moves only its own.
#[test]
fn what_is_left_to_another_copy_stays_as_it_is() {
    let (mut a, _) = open(b'A', "keepBoth");
    a.insert("marks", &id("first")).unwrap();
    let first = a.device_id();
    a.cutoff(first, Some(0)).unwrap();
    a.insert("marks", &id("second")).unwrap();
    let quarantine = |db: &Database| -> Vec<(i64, i64, String, Vec<u8>)> {
        let mut statement = db
            .conn
            .prepare("SELECT dev, first, reason, body FROM cairn_quarantine")
            .unwrap();
        let rows = statement
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap();
        rows.collect::<rusqlite::Result<_>>().unwrap()
    };
    let before = quarantine(&a);
    assert_eq!(before.len(), 1);
    // The other copy's take.
    assert!(
        a.platform
            .compare_and_set_write_number(&first, 1, 1 << 41)
            .unwrap()
    );
    take(&mut a, 0x0a);
    assert_eq!(quarantine(&a), before);
    assert_eq!(a.left_device_ids().unwrap(), [first]);
    assert_eq!(
        a.version_vector().unwrap(),
        BTreeMap::from([([0x0a; 16], 1)])
    );
}

/// A take that fails, whatever step it reaches, leaves the log, the quarantine and the records
/// outside the file as they were; made again, it moves everything.
#[test]
fn a_take_that_fails_part_way_changes_nothing() {
    for step in [
        "INSERT ON main.cairn_devices",
        "DELETE ON main.cairn_quarantine",
        "UPDATE OF saw ON main.cairn_transactions",
        "INSERT ON main.cairn_meta WHEN NEW.name = 'syncKeys'",
    ] {
        let (mut a, clock) = open(b'A', "keepBoth");
        a.insert("notes", &id("n")).unwrap();
        a.update("notes", "n", &text("set aside")).unwrap();
        let first = a.device_id();
        a.cutoff(first, Some(0)).unwrap();
        a.insert("marks", &id("in the log")).unwrap();
        let record = a.platform.load_write_number(&first).unwrap();
        let state = |db: &Database| {
            (
                db.entries_since(&BTreeMap::new()).unwrap(),
                db.quarantine_counts().unwrap().0,
                db.device_id(),
                db.clock,
            )
        };
        let before = state(&a);
        a.conn
            .execute_batch(&format!(
                "CREATE TEMP TRIGGER fail AFTER {step}
                 BEGIN SELECT RAISE(ABORT, 'fails here'); END"
            ))
            .unwrap();
        let from = a.sealed_own_ids().unwrap();
        let error = a.write_sync(&[
            SyncChange::TakeDeviceId {
                id: [0x0a; 16],
                from: &from,
                offset: 7,
            },
            SyncChange::Meta(SyncMeta::Keys, Some(&[1; 32])),
        ]);
        let error = error.unwrap_err();
        assert!(error.message().contains("fails here"), "{step}: {error}");
        assert_eq!(state(&a), before, "{step}");
        assert_eq!(a.platform.load_write_number(&first).unwrap(), record);
        a.conn.execute_batch("DROP TRIGGER fail").unwrap();
        clock.set_time(9_000);
        take(&mut a, 0x0a);
        let vector = BTreeMap::from([([0x0a; 16], 3)]);
        assert_eq!(a.version_vector().unwrap(), vector, "{step}");
        assert_eq!(shown(&a).0, Value::from("set aside"));
    }
}

/// What a take brings back from the quarantine reaches the live queries.
#[test]
fn a_take_tells_live_queries_what_came_back() {
    let (mut a, _) = open(b'A', "keepBoth");
    a.insert("notes", &id("n")).unwrap();
    let first = a.device_id();
    a.cutoff(first, Some(0)).unwrap();
    let (_live, events) = a
        .subscribe_channel("notes", &Query::default(), Read::Find)
        .unwrap();
    assert_eq!(events.try_iter().count(), 1, "the first result");
    take(&mut a, 0x0a);
    assert_eq!(events.try_iter().count(), 1, "the note is back");
}

/// A counter's value.
fn whole(value: &Value) -> i64 {
    match value {
        Value::Decimal(count) => count.to_string().parse().unwrap(),
        other => panic!("{other:?}"),
    }
}

/// The row of batch `number` of `device`, with its writes from `first` to `last`.
fn batch(device: DeviceId, number: u64, first: u64, last: u64) -> SyncBatch {
    SyncBatch {
        device,
        number,
        first,
        last,
        previous: [0; 32],
        hash: [0; 32],
        quarantined: false,
    }
}

/// A file an unsent change attached long ago meets a newer one: both are versions, the newer
/// shows.
#[test]
fn an_old_attachment_does_not_replace_a_newer_one() {
    let schemas = [Schema::parse(
        r#"{"version": 1, "collections": {"notes": {"primaryKey": "id", "attachments": true,
            "fields": {"id": {"type": "string"}}}}}"#,
    )
    .unwrap()];
    let manifest = |n: u8| AttachmentManifest {
        media_type: "image/png".to_owned(),
        size: 100,
        hash: [n; 32],
        key: AttachmentKey::copy_from(&[n; 32]),
        address: [n; 32],
        length: 0x1046,
    };
    let put = |db: &mut Database, n: u8| {
        db.write(|tx| tx.put_attachment("notes", "n", Some("photo"), &manifest(n)))
            .unwrap();
    };
    let (mut a, clock_a) = open_with(b'A', &schemas);
    let (mut b, clock_b) = open_with(b'B', &schemas);
    b.insert("notes", &id("n")).unwrap();
    sync(&b, &mut a);
    clock_a.set_time(2_000);
    put(&mut a, 1);
    clock_b.set_time(3_000);
    put(&mut b, 2);
    clock_a.set_time(9_000);
    a.cutoff(a.device_id(), Some(0)).unwrap();
    sync(&b, &mut a);
    take(&mut a, 0x0a);
    sync(&a, &mut b);
    for db in [&a, &b] {
        db.check_derived_tables().unwrap();
        let conflicts = db.attachment_conflicts("notes", "n").unwrap();
        let versions = conflicts["photo"].versions.iter();
        let hashes: Vec<_> = versions.map(|v| v.value.as_ref().unwrap().hash).collect();
        assert_eq!(hashes, [[1; 32], [2; 32]]);
        let shown = db.attachments("notes", "n").unwrap();
        assert_eq!(shown[0].hash, [2; 32], "the newer shows");
    }
}

/// The app moves to a schema with a migration step while an old change is set aside: once it
/// is back, it is translated as on a device that always had it, and still does not replace the
/// newer change.
#[test]
fn an_old_edit_from_before_a_schema_move_does_not_replace_a_newer_one() {
    let version = |n: u32, field: &str, step: &str| {
        Schema::parse(&format!(
            r#"{{"version": {n}, "collections": {{"notes": {{"primaryKey": "id",
                "fields": {{"id": {{"type": "string"}}, "{field}": {{"type": "string"}}}}{step}}}}}}}"#
        ))
        .unwrap()
    };
    let schemas = [
        version(1, "text", ""),
        version(
            2,
            "title",
            r#", "migrate": [{"from": ["text"], "set": {"title": {"copy": "text"}}}]"#,
        ),
    ];
    let title = |value: &str| BTreeMap::from([("title".to_owned(), Value::from(value))]);
    let meet = |set_aside: bool| {
        let (mut a, clock_a) = open_with(b'A', &schemas[..1]);
        let (mut b, clock_b) = open_with(b'B', &schemas);
        b.insert("notes", &id("n")).unwrap();
        sync(&b, &mut a);
        clock_a.set_time(2_000);
        a.update("notes", "n", &text("old")).unwrap();
        clock_b.set_time(3_000);
        b.update("notes", "n", &title("new")).unwrap();
        clock_a.set_time(9_000);
        if set_aside {
            a.cutoff(a.device_id(), Some(0)).unwrap();
        }
        a.migrate(&schemas).unwrap();
        if set_aside {
            take(&mut a, 0x0a);
        }
        sync(&b, &mut a);
        sync(&a, &mut b);
        [a, b].map(|db| {
            db.check_derived_tables().unwrap();
            let conflicts = db.conflicts("notes", "n").unwrap().unwrap();
            let versions = conflicts.fields["title"].versions.iter();
            let versions: Vec<_> = versions.map(|v| v.value.clone()).collect();
            let note = db.get("notes", "n").unwrap().unwrap();
            (note.values["title"].clone(), versions)
        })
    };
    let expected = (
        Value::from("new"),
        vec![Value::from("old"), Value::from("new")],
    );
    assert_eq!(meet(false), [expected.clone(), expected.clone()]);
    assert_eq!(meet(true), [expected.clone(), expected]);
}

/// Two old changes of one record, the second made and translated while the first was set aside.
/// Once both move under one id, the second saw the first, so its translation takes it in, as on
/// every other device.
#[test]
fn a_moved_change_is_translated_with_what_it_saw_by_then() {
    let version = |n: u32, fields: &[&str], step: &str| {
        let fields: Vec<_> = ["id"].iter().chain(fields).collect();
        let fields: Vec<_> = fields
            .iter()
            .map(|field| format!(r#""{field}": {{"type": "string"}}"#))
            .collect();
        Schema::parse(&format!(
            r#"{{"version": {n}, "collections": {{
                "notes": {{"primaryKey": "id", "fields": {{{}}}{step}}},
                "marks": {{"primaryKey": "id", "fields": {{"id": {{"type": "string"}}}}}}}}}}"#,
            fields.join(", ")
        ))
        .unwrap()
    };
    let schemas = [
        version(1, &["first", "last"], ""),
        version(
            2,
            &["name"],
            r#", "migrate": [{"from": ["first", "last"],
                "set": {"name": {"join": ["first", "last"], "by": " "}}}]"#,
        ),
    ];
    let set = |field: &str, value: &str| BTreeMap::from([(field.to_owned(), Value::from(value))]);
    let (mut a, _) = open_with(b'A', &schemas[..1]);
    let (mut b, _) = open_with(b'B', &schemas);
    let (mut removed, _) = open_with(b'C', &schemas[..1]);
    let mut note = id("n");
    note.extend(set("first", "Ada"));
    note.extend(set("last", "Lovelace"));
    a.insert("notes", &note).unwrap();
    sync(&a, &mut b);
    let sealed = [SyncChange::Batch(&batch(a.device_id(), 1, 1, 1))];
    assert!(a.claim_batch(a.device_id(), 1, &sealed).unwrap());

    removed.insert("marks", &id("removed")).unwrap();
    let gone = removed.device_id();
    sync(&removed, &mut a);
    sync(&removed, &mut b);
    a.update("notes", "n", &set("first", "Augusta")).unwrap();
    a.cutoff(gone, Some(0)).unwrap();
    assert_eq!(
        a.get("notes", "n").unwrap().unwrap().values["first"],
        Value::from("Ada"),
        "set aside with what it saw"
    );
    a.update("notes", "n", &set("last", "King")).unwrap();
    a.migrate(&schemas).unwrap();
    a.cutoff(gone, None).unwrap();
    take(&mut a, 0x0a);
    sync(&a, &mut b);
    for db in [&a, &b] {
        db.check_derived_tables().unwrap();
        let note = db.get("notes", "n").unwrap().unwrap();
        assert_eq!(note.values["name"], Value::from("Augusta King"));
    }
}

/// A backup of the file from before the take is put back: the change that moved is not moved
/// again, so it counts once on the other devices.
#[test]
fn a_restored_backup_does_not_move_a_change_again() {
    let dir = std::env::temp_dir().join(format!("cairndb-unsent-backup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (path, backup) = (dir.join("notes.db"), dir.join("backup.db"));
    let platform = Arc::new(TestPlatform::new(1_000, 1).with_device_byte(b'A'));
    let open_file = || {
        let platform = Box::new(Arc::clone(&platform));
        Database::open(
            Location::File(&path),
            "test",
            &[schema("keepBoth")],
            platform,
        )
        .unwrap()
    };
    let mut a = open_file();
    a.write_sync(&[SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16]))])
        .unwrap();
    a.insert("notes", &id("n")).unwrap();
    a.add("notes", "n", "likes", &Value::Integer(5)).unwrap();
    a.cutoff(a.device_id(), Some(0)).unwrap();
    a.close().unwrap();
    std::fs::copy(&path, &backup).unwrap();

    let (mut b, _) = open(b'B', "keepBoth");
    let mut a = open_file();
    take(&mut a, 0x0a);
    sync(&a, &mut b);
    a.close().unwrap();
    std::fs::copy(&backup, &path).unwrap();

    let mut restored = open_file();
    take(&mut restored, 0x0b);
    assert!(!restored.version_vector().unwrap().contains_key(&[0x0b; 16]));
    let missing = restored
        .entries_since(&b.version_vector().unwrap())
        .unwrap();
    b.apply(&missing).unwrap();
    let likes = &b.get("notes", "n").unwrap().unwrap().values["likes"];
    assert_eq!(whole(likes), 5, "it counts once");
    restored.close().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

// --- The random test ------------------------------------------------------------------------

/// What one app write did to the note it is about.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Text,
    Like,
    Tag,
}

/// One app write, with what it was made with: the model keeps it once, whatever becomes of it.
struct Made {
    note: &'static str,
    kind: Kind,
    person: usize,
    time: (i64, i64),
    /// The marks of the writes its device showed when it was made, but for those it cannot
    /// know that any device sends ([`World::known_marks`]).
    showed: BTreeSet<String>,
}

struct Device {
    db: Database,
    clock: Arc<TestPlatform>,
    batches: u64,
    /// The id it has keys for.
    keys: DeviceId,
    person: usize,
    /// By id, the last write that came from the relay or in a snapshot, or was sent.
    known: BTreeMap<DeviceId, u64>,
}

/// A device's file as it was once, with what goes with it.
struct Backup {
    path: PathBuf,
    of: usize,
    clock: Arc<TestPlatform>,
    batches: u64,
    keys: DeviceId,
    person: usize,
    known: BTreeMap<DeviceId, u64>,
}

/// What a run met, to know that the cases reach it.
#[derive(Default, Debug)]
struct Met {
    starts: usize,
    /// Own writes above the frontier of a start that did not see all of it.
    apart: usize,
    takes: usize,
    /// Writes that were set aside, never sent, and moved.
    moved_aside: usize,
    lifted: usize,
    restores: usize,
    copies: usize,
    /// Writes of a device whose file was put back or copied that follow one it made before
    /// under the id it left.
    after_leaving: usize,
}

struct World {
    random: Random,
    devices: Vec<Device>,
    /// Every transaction sent, in the order sent, with its id and last write.
    relay: Vec<(DeviceId, u64, Entry)>,
    /// The last write of each batch sent, by id.
    ends: BTreeMap<DeviceId, Vec<u64>>,
    cutoffs: BTreeMap<DeviceId, u64>,
    made: BTreeMap<String, Made>,
    time: i64,
    met: Met,
    dir: PathBuf,
    backup: Option<Backup>,
    files: usize,
    /// Writes not sent when the file that held them was put back, copied or replaced: they may
    /// stay unsent for good (`spec/storage.md` section 15.1).
    may_be_lost: BTreeSet<String>,
    /// Writes a device sent that were set aside when it took a new id: what it moved then does
    /// not follow them.
    stayed_aside: BTreeSet<String>,
}

const NOTES: [&str; 2] = ["n", "m"];
/// The device that only receives: it never starts again and never takes an id.
const OBSERVER: usize = 3;

/// The marks of a database: the app writes it shows.
fn marks(db: &Database) -> BTreeSet<String> {
    let found = db.find("marks", &Query::default()).unwrap();
    found
        .records
        .into_iter()
        .map(|record| match &record.values["id"] {
            Value::String(mark) => mark.clone(),
            other => panic!("{other:?}"),
        })
        .collect()
}

/// The mark a transaction carries.
fn mark_of(entry: &Entry) -> Option<String> {
    let received = decode(entry.as_bytes()).unwrap();
    let mark = received.writes.iter().find(|w| w.key.starts_with('w'))?;
    Some(mark.key.clone())
}

impl World {
    fn new(seed: u64) -> Self {
        let devices: Vec<Device> = (0..=OBSERVER)
            .map(|n| {
                let byte = b'A' + u8::try_from(n).unwrap();
                let (db, clock) = open(byte, "keepBoth");
                Device {
                    keys: db.device_id(),
                    db,
                    clock,
                    batches: 0,
                    person: n,
                    known: BTreeMap::new(),
                }
            })
            .collect();
        let name = format!("cairndb-unsent-{}-{seed}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut world = Self {
            random: Random(seed),
            devices,
            relay: Vec::new(),
            ends: BTreeMap::new(),
            cutoffs: BTreeMap::new(),
            made: BTreeMap::new(),
            time: 1_000,
            met: Met::default(),
            dir,
            backup: None,
            files: 0,
            may_be_lost: BTreeSet::new(),
            stayed_aside: BTreeSet::new(),
        };
        for note in NOTES {
            world.devices[0].db.insert("notes", &id(note)).unwrap();
        }
        world.send(0);
        for n in 1..=OBSERVER {
            world.receive(n);
        }
        world
    }

    fn write(&mut self, n: usize) {
        self.time += i64::try_from(self.random.below(100)).unwrap();
        let device = &mut self.devices[n];
        // Each device's clock is off by its own amount.
        device
            .clock
            .set_time(self.time + 30 * i64::try_from(n).unwrap());
        let mark = format!("w{:04}", self.made.len());
        let note = *self.random.pick(&NOTES);
        let kind = *self
            .random
            .pick(&[Kind::Text, Kind::Text, Kind::Like, Kind::Tag]);
        // A cut-off of the first writes can have taken the note away.
        let done = device.db.write(|tx| {
            tx.insert("marks", &id(&mark))?;
            match kind {
                Kind::Text => tx.update("notes", note, &text(&mark)),
                Kind::Like => tx.add("notes", note, "likes", &Value::Integer(1)),
                Kind::Tag => tx.set_add("notes", note, "tags", &Value::from(mark.as_str())),
            }
        });
        if done.is_err() {
            return;
        }
        let time = device.db.clock;
        let mut showed: BTreeSet<String> = marks(&self.devices[n].db);
        let (known, left) = self.known_marks(n);
        showed.retain(|other| *other != mark && known.contains(other));
        self.met.after_leaving += usize::from(left);
        let made = Made {
            note,
            kind,
            person: self.devices[n].person,
            time,
            showed,
        };
        self.made.insert(mark, made);
    }

    /// The marks `n` holds, without those under an id it left for another holder that did not
    /// come from the others: nobody may ever send them. And whether it holds others under such
    /// an id.
    fn known_marks(&self, n: usize) -> (BTreeSet<String>, bool) {
        let device = &self.devices[n];
        let left = device.db.left_device_ids().unwrap();
        let mut marks = BTreeSet::new();
        let mut any_left = false;
        for entry in device.db.entries_since(&BTreeMap::new()).unwrap() {
            let received = decode(entry.as_bytes()).unwrap();
            let is_left = left.contains(&received.device);
            let known = device.known.get(&received.device).copied().unwrap_or(0);
            if is_left && u64::try_from(received.last).unwrap() > known {
                continue;
            }
            any_left |= is_left;
            marks.extend(mark_of(&entry));
        }
        (marks, any_left)
    }

    /// The marks `n` holds in transactions that were not sent.
    fn not_sent(&self, n: usize) -> BTreeSet<String> {
        let sent: BTreeSet<&[u8]> = self.relay.iter().map(|(.., e)| e.as_bytes()).collect();
        let held = self.devices[n].db.entries_since(&BTreeMap::new()).unwrap();
        let held = held.iter().filter(|e| !sent.contains(e.as_bytes()));
        held.filter_map(mark_of).collect()
    }

    fn back_up(&mut self, n: usize) {
        self.files += 1;
        let path = self.dir.join(format!("{}.db", self.files));
        let device = &self.devices[n];
        let to = path.to_str().unwrap();
        device.db.conn.execute("VACUUM INTO ?1", [to]).unwrap();
        self.backup = Some(Backup {
            path,
            of: n,
            clock: Arc::clone(&device.clock),
            batches: device.batches,
            keys: device.keys,
            person: device.person,
            known: device.known.clone(),
        });
    }

    /// Device `n`'s file is replaced by the backup: its own put back, or a copy of another
    /// device's, on the same machine, which goes on as well.
    fn put_back(&mut self, n: usize) {
        let Some(backup) = self.backup.take() else {
            return;
        };
        let platform = Box::new(Arc::clone(&backup.clock));
        let location = Location::File(&backup.path);
        let db = Database::open(location, "test", &[schema("keepBoth")], platform).unwrap();
        if backup.of == n {
            self.met.restores += 1;
        } else {
            self.met.copies += 1;
        }
        // What was set aside is not in the log: whatever was not sent may be lost.
        let sent: BTreeSet<String> = self.relay.iter().filter_map(|(.., e)| mark_of(e)).collect();
        let made = self.made.keys().filter(|mark| !sent.contains(*mark));
        self.may_be_lost.extend(made.cloned());
        self.devices[n] = Device {
            db,
            clock: backup.clock,
            batches: backup.batches,
            keys: backup.keys,
            person: backup.person,
            known: backup.known,
        };
    }

    /// Takes in the cut-offs, as a device does before anything else it does online; new keys
    /// follow when it holds writes no key of its own sends.
    fn take_rules(&mut self, n: usize) {
        let ids: BTreeSet<DeviceId> = self.devices[n].db.excluded_ids().unwrap();
        for id in ids.iter().filter(|id| !self.cutoffs.contains_key(*id)) {
            self.devices[n].db.cutoff(*id, None).unwrap();
        }
        for (id, &last) in &self.cutoffs {
            self.devices[n].db.cutoff(*id, Some(last)).unwrap();
        }
        // A cut-off of its own id leaves a device without keys for the id it writes under, and
        // a lifted one can bring back writes it never sent under an id with no keys any more.
        let db = &self.devices[n].db;
        let held = db.version_vector().unwrap();
        let unsent_elsewhere = db.sealed_own_ids().unwrap().iter().any(|(id, sealed)| {
            *id != db.device_id() && held.get(id).is_some_and(|held| held > sealed)
        });
        // Another holder of its id sent under it.
        let own = db.device_id();
        let known = self.devices[n].known.get(&own).copied().unwrap_or(0);
        let shared = self
            .relay
            .iter()
            .any(|(id, last, _)| *id == own && *last > known);
        if unsent_elsewhere || shared || own != self.devices[n].keys {
            self.new_keys(n);
        }
    }

    fn new_keys(&mut self, n: usize) {
        let mut id = [0; 16];
        for byte in &mut id {
            *byte = u8::try_from(self.random.below(256)).unwrap();
        }
        let db = &mut self.devices[n].db;
        let from = db.sealed_own_ids().unwrap();
        let aside = db.quarantine_counts().unwrap().0;
        db.write_sync(&[SyncChange::TakeDeviceId {
            id,
            from: &from,
            offset: 7,
        }])
        .unwrap();
        db.check_derived_tables().unwrap();
        let mut statement = db
            .conn
            .prepare(
                "SELECT q.body FROM cairn_quarantine q JOIN cairn_devices d ON d.dev = q.dev
                 WHERE d.own = 1",
            )
            .unwrap();
        let bodies = statement.query_map([], |r| r.get::<_, Vec<u8>>(0)).unwrap();
        let marks = bodies.filter_map(|body| mark_of(&Entry::from_bytes(body.unwrap())));
        self.stayed_aside.extend(marks);
        drop(statement);
        self.met.takes += 1;
        self.met.moved_aside += usize::try_from(aside - db.quarantine_counts().unwrap().0).unwrap();
        // The keys are used from now on, also with nothing to send.
        self.ends.insert(id, vec![0]);
        self.devices[n].batches = 0;
        self.devices[n].keys = id;
        // What it left to another holder may never be sent, so what it moved does not name it,
        // also where it was made while both had one id.
        let (known, _) = self.known_marks(n);
        let held = self.devices[n].db.entries_since(&BTreeMap::new()).unwrap();
        let left: BTreeSet<String> = held.iter().filter_map(mark_of).collect();
        let left: BTreeSet<&String> = left.difference(&known).collect();
        for entry in &held {
            if decode(entry.as_bytes()).unwrap().device == id
                && let Some(made) = mark_of(entry).and_then(|mark| self.made.get_mut(&mark))
            {
                made.showed.retain(|other| !left.contains(other));
            }
        }
    }

    fn send(&mut self, n: usize) {
        self.take_rules(n);
        let device = &mut self.devices[n];
        let own = device.db.device_id();
        let sealed = self.ends.get(&own).and_then(|ends| ends.last());
        let sealed = sealed.copied().unwrap_or(0);
        let mut since: BTreeMap<DeviceId, u64> = device.db.version_vector().unwrap();
        since.insert(own, sealed);
        let entries = device.db.entries_since(&since).unwrap();
        let Some(last) = entries.last() else {
            return;
        };
        let last = u64::try_from(decode(last.as_bytes()).unwrap().last).unwrap();
        device.batches += 1;
        let batch = batch(own, device.batches, sealed + 1, last);
        let batch = [SyncChange::Batch(&batch)];
        if !device.db.claim_batch(own, device.batches, &batch).unwrap() {
            // Another holder of the id moved on: new keys come next.
            return;
        }
        device.known.insert(own, last);
        self.ends.entry(own).or_default().push(last);
        for entry in entries {
            let last = u64::try_from(decode(entry.as_bytes()).unwrap().last).unwrap();
            self.relay.push((own, last, entry));
        }
    }

    fn receive(&mut self, n: usize) {
        self.take_rules(n);
        let entries: Vec<Entry> = self.relay.iter().map(|(.., e)| e.clone()).collect();
        let report = self.devices[n].db.apply(&entries).unwrap();
        assert!(report.refused.is_empty(), "{report:?}");
        let above: Vec<Entry> = self
            .relay
            .iter()
            .filter(|(id, last, _)| self.cutoffs.get(id).is_some_and(|cut| last > cut))
            .map(|(.., e)| e.clone())
            .collect();
        let device = &mut self.devices[n];
        device.db.quarantine_received(&above).unwrap();
        device.db.check_derived_tables().unwrap();
        for (id, ends) in &self.ends {
            let known = device.known.entry(*id).or_insert(0);
            let own = device.db.own_device_ids().unwrap().contains(id);
            for (number, &last) in (0..).zip(ends) {
                // Batches another holder of an own id sent are kept as any others'.
                if last > *known && own {
                    let batch = batch(*id, number, *known + 1, last);
                    device.db.write_sync(&[SyncChange::Batch(&batch)]).unwrap();
                }
                *known = last.max(*known);
            }
        }
    }

    /// `n` starts again from a snapshot of what `from` holds, all of it sent.
    fn start_again(&mut self, n: usize, from: usize) {
        self.receive(from);
        self.send(from);
        self.take_rules(n);
        // A frontier names only what was sent.
        if !self.not_sent(from).is_empty() {
            return;
        }
        let frontier = self.devices[from].db.version_vector().unwrap();
        let db = &self.devices[n].db;
        for entry in db.entries_since(&frontier).unwrap() {
            let received = decode(entry.as_bytes()).unwrap();
            let own = db.own_device_ids().unwrap().contains(&received.device);
            let saw: BTreeMap<DeviceId, i64> = received.saw.into_iter().collect();
            let all = frontier.iter().all(|(id, &at)| {
                *id == received.device
                    || saw.get(id).copied().unwrap_or(0) >= i64::try_from(at).unwrap()
            });
            self.met.apart += usize::from(own && !all);
        }
        let (a, b) = if from < n {
            let (low, high) = self.devices.split_at_mut(n);
            (&mut high[0], &low[from])
        } else {
            let (low, high) = self.devices.split_at_mut(from);
            (&mut low[n], &high[0])
        };
        start_again(&mut a.db, &b.db);
        for (id, at) in frontier {
            let known = a.known.entry(id).or_insert(0);
            *known = at.max(*known);
        }
        a.db.check_derived_tables().unwrap();
        self.met.starts += 1;
        self.take_rules(n);
    }

    fn change_cutoffs(&mut self) {
        let lifted: Vec<DeviceId> = self.cutoffs.keys().copied().collect();
        if !lifted.is_empty() && self.random.chance(50) {
            let id = *self.random.pick(&lifted);
            self.cutoffs.remove(&id);
            self.met.lifted += 1;
            return;
        }
        let first = self.relay[0].0;
        let ids: Vec<DeviceId> = self
            .ends
            .keys()
            .copied()
            .filter(|id| *id != first)
            .collect();
        if ids.is_empty() {
            return;
        }
        let id = *self.random.pick(&ids);
        let last = *self.random.pick(&self.ends[&id]);
        self.cutoffs.entry(id).or_insert(last);
    }

    fn step(&mut self) {
        let n = self.random.below(OBSERVER);
        match self.random.below(23) {
            0..=8 => self.write(n),
            9..=11 => self.send(n),
            12 | 13 => self.receive(n),
            14 => self.receive(OBSERVER),
            15 | 16 => {
                let from = (n + 1 + self.random.below(OBSERVER)) % (OBSERVER + 1);
                self.start_again(n, from);
            }
            17 => self.new_keys(n),
            18 | 19 if self.backup.is_none() => self.back_up(n),
            18 | 19 => {
                let of = self.backup.as_ref().unwrap().of;
                let n = if self.random.chance(70) { of } else { n };
                self.put_back(n);
            }
            _ => self.change_cutoffs(),
        }
    }

    /// Everyone goes online until nothing is new.
    fn settle(&mut self) {
        for _ in 0..4 {
            for n in 0..OBSERVER {
                self.send(n);
            }
            for n in 0..=OBSERVER {
                self.receive(n);
            }
        }
    }

    /// The writes each sent write follows: what its `saw` names and what its id wrote before.
    fn follows(&self) -> BTreeMap<String, BTreeSet<String>> {
        let read = |(id, _, entry): &(DeviceId, u64, Entry)| {
            let received = decode(entry.as_bytes()).unwrap();
            let saw: BTreeMap<DeviceId, i64> = received.saw.into_iter().collect();
            (*id, received.first, saw, mark_of(entry))
        };
        let sent: Vec<_> = self.relay.iter().map(read).collect();
        let mut follows = BTreeMap::new();
        for (id, first, saw, mark) in &sent {
            let Some(mark) = mark else { continue };
            let before = sent
                .iter()
                .filter(|(other, at, ..)| {
                    if other == id {
                        at < first
                    } else {
                        saw.get(other).is_some_and(|n| at <= n)
                    }
                })
                .filter_map(|(.., mark)| mark.clone());
            let before: BTreeSet<String> = before.collect();
            let twice = follows.insert(mark.clone(), before);
            assert!(twice.is_none(), "{mark} was sent twice");
        }
        follows
    }

    fn check(&self) {
        let follows = self.follows();
        for (mark, before) in &follows {
            let made = &self.made[mark];
            // It follows every write its device showed when it was made...
            let missing: Vec<_> = made
                .showed
                .difference(before)
                .filter(|other| !self.stayed_aside.contains(*other))
                .collect();
            assert!(missing.is_empty(), "{mark} no longer follows {missing:?}");
            // ...and no other person's write but through one of their own made before.
            for other in before.difference(&made.showed) {
                let through_own = self.made[other].person == made.person
                    || before.iter().any(|own| {
                        self.made[own].person == made.person
                            && self.made[own].time < made.time
                            && follows[own].contains(other)
                    });
                assert!(through_own, "{mark} follows {other}, which it never saw");
                assert!(self.made[other].time < made.time, "{mark} before {other}");
            }
        }
        for (.., entry) in &self.relay {
            let received = decode(entry.as_bytes()).unwrap();
            if let Some(mark) = mark_of(entry) {
                let last = received.writes.last().unwrap();
                assert_eq!((last.wall, last.count), self.made[&mark].time, "{mark}");
            }
        }
        // What the cut-offs leave: neither above one, nor after a write that is.
        let above: BTreeSet<String> = self
            .relay
            .iter()
            .filter(|(id, last, _)| self.cutoffs.get(id).is_some_and(|cut| last > cut))
            .filter_map(|(.., entry)| mark_of(entry))
            .collect();
        let expected: BTreeSet<String> = follows
            .iter()
            .filter(|(mark, before)| !above.contains(*mark) && before.is_disjoint(&above))
            .map(|(mark, _)| mark.clone())
            .collect();
        for (mark, made) in &self.made {
            // One never sent is still set aside with a write above a cut-off.
            assert!(
                follows.contains_key(mark)
                    || self.may_be_lost.contains(mark)
                    || !made.showed.is_empty() && !self.cutoffs.is_empty(),
                "{mark} was lost"
            );
        }
        let notes = |db: &Database| -> Vec<String> {
            let show = |note: &&str| {
                let conflicts = db.conflicts("notes", note).unwrap();
                format!("{:?} {conflicts:?}", db.get("notes", note).unwrap())
            };
            NOTES.iter().map(show).collect()
        };
        let observer = &self.devices[OBSERVER].db;
        for (n, device) in self.devices.iter().enumerate() {
            // A file put back shows writes of its own that no device sends.
            if !self.not_sent(n).is_empty() {
                assert_ne!(n, OBSERVER);
                continue;
            }
            assert_eq!(marks(&device.db), expected);
            assert_eq!(notes(&device.db), notes(observer));
        }
        for note in NOTES {
            self.check_note(note, &expected, &follows);
        }
    }

    /// The note shows each count and tag once, and every edit that no other followed.
    fn check_note(
        &self,
        note: &str,
        expected: &BTreeSet<String>,
        follows: &BTreeMap<String, BTreeSet<String>>,
    ) {
        let db = &self.devices[OBSERVER].db;
        let of = |kind: Kind| -> Vec<&String> {
            let wanted = |mark: &&String| {
                let made = &self.made[*mark];
                made.note == note && made.kind == kind
            };
            expected.iter().filter(wanted).collect()
        };
        let shown = db.get("notes", note).unwrap().unwrap();
        let likes = i64::try_from(of(Kind::Like).len()).unwrap();
        assert_eq!(whole(&shown.values["likes"]), likes);
        let tags: Vec<Value> = of(Kind::Tag)
            .iter()
            .map(|m| Value::from(m.as_str()))
            .collect();
        assert_eq!(shown.values["tags"], Value::Array(tags));
        let texts = of(Kind::Text);
        let mut open: Vec<&String> = texts
            .iter()
            .copied()
            .filter(|mark| !texts.iter().any(|other| follows[*other].contains(*mark)))
            .collect();
        // A copy's clock is the original's, so two writes can be as old: then by device id.
        let sender = |mark: &str| {
            let sent = |(id, _, entry): &(DeviceId, u64, Entry)| {
                (mark_of(entry).as_deref() == Some(mark)).then_some(*id)
            };
            self.relay.iter().find_map(sent)
        };
        open.sort_by_key(|mark| (self.made[*mark].time, sender(mark.as_str())));
        let conflicts = db.conflicts("notes", note).unwrap().unwrap();
        let versions: Vec<Value> = conflicts.fields.get("text").map_or(Vec::new(), |c| {
            c.versions.iter().map(|v| v.value.clone()).collect()
        });
        if open.len() > 1 {
            let open: Vec<Value> = open.iter().map(|m| Value::from(m.as_str())).collect();
            assert_eq!(versions, open);
        } else {
            assert_eq!(versions, []);
            let last = open
                .first()
                .map_or(Value::Null, |m| Value::from(m.as_str()));
            assert_eq!(*shown.values.get("text").unwrap_or(&Value::Null), last);
        }
    }
}

fn run(seed: u64) -> Met {
    let mut world = World::new(seed);
    for _ in 0..20 + world.random.below(60) {
        world.step();
    }
    world.settle();
    world.check();
    // With no cut-off left, every write anyone ever made is there.
    world.cutoffs.clear();
    world.settle();
    world.check();
    let shown = marks(&world.devices[OBSERVER].db);
    for mark in world.made.keys() {
        let there = shown.contains(mark) || world.may_be_lost.contains(mark);
        assert!(there, "{mark} is not there");
    }
    let dir = world.dir.clone();
    let met = std::mem::take(&mut world.met);
    drop(world);
    let _ = std::fs::remove_dir_all(dir);
    met
}

/// Three devices write at random, long apart, while cut-offs come and go, and take new ids and
/// start again from snapshots; now and then a file is put back from a backup or copied. A
/// fourth only receives. Whatever happened, each write is there once (but for those that were
/// not sent when a file was put back or copied), with its clock reading; it follows what its device showed when it was made, and else
/// only what the same person wrote before it and what that followed; and every device shows
/// what these rules give.
#[test]
fn each_write_stays_the_write_it_was() {
    if let Some(case) = optional_setting("UNSENT", "CASE") {
        println!("{:?}", run(case));
        return;
    }
    let mut seeds = Random(setting("UNSENT", "SEED", 0xff1e));
    let cases = setting("UNSENT", "CASES", 30);
    let mut met = Met::default();
    for _ in 0..cases {
        let seed = seeds.next();
        let one = std::panic::catch_unwind(|| run(seed))
            .unwrap_or_else(|_| panic!("case CAIRNDB_UNSENT_CASE={seed} failed"));
        met.starts += one.starts;
        met.apart += one.apart;
        met.takes += one.takes;
        met.moved_aside += one.moved_aside;
        met.lifted += one.lifted;
        met.restores += one.restores;
        met.copies += one.copies;
        met.after_leaving += one.after_leaving;
    }
    println!("{cases} cases: {met:?}");
    if cases >= 30 {
        assert!(
            met.apart > 60
                && met.moved_aside > 25
                && met.lifted > 15
                && met.restores > 5
                && met.after_leaving > 10,
            "the cases no longer reach what they test: {met:?}"
        );
    }
}
