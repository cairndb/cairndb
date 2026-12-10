//! Merging between devices beyond the shared vectors: exchanging entries and every check on
//! receipt, quarantine on schema moves, history reads and restore, custom rules that fail or
//! are not registered, and bases that are defaults.

#![allow(clippy::too_many_lines, reason = "tests play whole scenarios")]

use std::collections::BTreeMap;
use std::sync::Arc;

use cairndb_core::{
    CustomInput, Database, Entry, ErrorKind, HistoryChange, HistoryKind, Location, Schema,
    TestPlatform, Value,
};
use serde_json::{Value as Json, json};

struct Device {
    db: Database,
    platform: Arc<TestPlatform>,
}

fn schema(json: &Json) -> Schema {
    Schema::from_json(json).unwrap_or_else(|e| panic!("schema refused: {e}"))
}

fn items(version: u32, extra: &Json) -> Schema {
    let mut collection = json!({ "primaryKey": "id", "fields": {
        "id": { "type": "string" },
        "name": { "type": "string" },
        "price": { "type": "number" }
    } });
    if let Json::Object(more) = extra {
        for (k, v) in more {
            if k == "fields" {
                for (f, d) in v.as_object().expect("fields") {
                    collection["fields"][f] = d.clone();
                }
            } else {
                collection[k] = v.clone();
            }
        }
    }
    schema(&json!({ "version": version, "collections": { "items": collection } }))
}

fn open(letter: u8, schemas: &[Schema]) -> Device {
    let platform = Arc::new(TestPlatform::new(1000, u64::from(letter)).with_device_byte(letter));
    let db = Database::open(
        Location::Memory,
        "test",
        schemas,
        Box::new(Arc::clone(&platform)),
    )
    .expect("opens");
    Device { db, platform }
}

fn record(json: &Json) -> BTreeMap<String, Value> {
    match Value::from_json(json) {
        Value::Object(map) => map,
        _ => panic!("a record is an object"),
    }
}

fn entries(from: &Device, to: &Device) -> Vec<Entry> {
    from.db
        .entries_since(&to.db.version_vector().expect("vector"))
        .expect("entries")
}

/// Sends `from` everything `to` lacks; nothing may be refused or held back.
fn send(from: &Device, to: &mut Device) {
    let report = to.db.apply(&entries(from, to)).expect("applies");
    assert!(
        report.refused.is_empty() && report.held_back == 0,
        "{report:?}"
    );
}

fn sync(a: &mut Device, b: &mut Device) {
    send(a, b);
    send(b, a);
}

fn name(db: &Database, key: &str) -> Option<Value> {
    db.get("items", key)
        .expect("reads")
        .and_then(|r| r.values.get("name").cloned())
}

/// Replaces the first occurrence of `from` in an entry's bytes.
fn patch(entry: &Entry, from: &[u8], to: &[u8]) -> Entry {
    let mut bytes = entry.as_bytes().to_vec();
    let at = bytes
        .windows(from.len())
        .position(|w| w == from)
        .expect("the bytes are in the entry");
    bytes.splice(at..at + from.len(), to.iter().copied());
    Entry::from_bytes(bytes)
}

#[test]
fn applying_is_idempotent_and_order_independent() {
    let s = items(1, &json!({}));
    let mut a = open(b'A', std::slice::from_ref(&s));
    let mut b = open(b'B', std::slice::from_ref(&s));
    a.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    a.db.update("items", "r1", &record(&json!({ "name": "Green tea" })))
        .expect("update");
    a.db.update("items", "r1", &record(&json!({ "price": 3 })))
        .expect("update");
    let mut list = entries(&a, &b);
    assert_eq!(list.len(), 3);
    // Only the last: held back, and nothing stored.
    let report = b.db.apply(&list[2..]).expect("applies");
    assert_eq!((report.applied, report.held_back), (0, 1));
    assert!(b.db.version_vector().expect("vector").is_empty());
    // All of them, last first: applied in a working order.
    list.reverse();
    let report = b.db.apply(&list).expect("applies");
    assert_eq!((report.applied, report.held_back), (3, 0));
    // Again: already held.
    let report = b.db.apply(&list).expect("applies");
    assert_eq!((report.applied, report.already_held), (0, 3));
    assert_eq!(name(&b.db, "r1"), Some(Value::from("Green tea")));
    b.db.check_derived_tables().expect("tables equal the log");
    // Entries pass on unchanged: B gives C the same bytes A gave B.
    let c = open(b'C', &[s]);
    let from_b: Vec<Vec<u8>> = entries(&b, &c).into_iter().map(Entry::into_bytes).collect();
    let from_a: Vec<Vec<u8>> = entries(&a, &c).into_iter().map(Entry::into_bytes).collect();
    assert_eq!(from_a, from_b);
}

#[test]
fn received_entries_are_checked() {
    let s = items(1, &json!({}));
    let mut a = open(b'A', std::slice::from_ref(&s));
    let mut b = open(b'B', std::slice::from_ref(&s));
    a.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    let entry = entries(&a, &b).remove(0);
    let refused = |db: &mut Database, e: Entry| {
        let report = db.apply(&[e]).expect("applies");
        assert_eq!(report.applied, 0);
        report.refused.first().map(|(_, e)| e.kind())
    };
    // Cut short, or not in deterministic form.
    let mut short = entry.as_bytes().to_vec();
    short.pop();
    assert_eq!(
        refused(&mut b.db, Entry::from_bytes(short)),
        Some(ErrorKind::InvalidEncoding)
    );
    // "Tea" as a text string of length 3 written with a longer length head.
    let long_head = patch(&entry, b"\x63Tea", b"\x78\x03Tea");
    assert_eq!(
        refused(&mut b.db, long_head),
        Some(ErrorKind::InvalidEncoding)
    );
    // A string holding U+0000.
    let nul = patch(&entry, b"\x63Tea", b"\x63T\x00a");
    assert_eq!(refused(&mut b.db, nul), Some(ErrorKind::InvalidValue));
    // A clock count out of range, a negative one, and a delete that carries changes: the
    // write is [wall 1000, count 0, kind 1 (insert), ...].
    let clock = b"\x19\x03\xe8\x00\x01";
    let huge = patch(
        &entry,
        clock,
        b"\x19\x03\xe8\x1b\x7f\xff\xff\xff\xff\xff\xff\xff\x01",
    );
    assert_eq!(refused(&mut b.db, huge), Some(ErrorKind::InvalidValue));
    let negative = patch(&entry, clock, b"\x19\x03\xe8\x20\x01");
    assert_eq!(refused(&mut b.db, negative), Some(ErrorKind::InvalidValue));
    let delete_with_changes = patch(&entry, clock, b"\x19\x03\xe8\x00\x03");
    assert_eq!(
        refused(&mut b.db, delete_with_changes),
        Some(ErrorKind::InvalidValue)
    );
    // A text value for a number field: "price" is unset (null) in the insert.
    let wrong_type = patch(&entry, b"\x68keepBoth\xf6", b"\x68keepBoth\x61x");
    assert_eq!(
        refused(&mut b.db, wrong_type),
        Some(ErrorKind::InvalidValue)
    );
    assert!(b.db.version_vector().expect("vector").is_empty());
    // Another schema under the same version number.
    let other = items(1, &json!({ "onDelete": "editWins" }));
    let mut c = open(b'C', &[other]);
    assert_eq!(
        refused(&mut c.db, entry.clone()),
        Some(ErrorKind::SchemaMismatch)
    );
    // The real entry goes in; a different transaction under the same write ids is refused,
    // and so is every later transaction of that device.
    assert_eq!(
        b.db.apply(std::slice::from_ref(&entry))
            .expect("applies")
            .applied,
        1
    );
    let other_value = patch(&entry, b"\x63Tea", b"\x63Tex");
    assert_eq!(
        refused(&mut b.db, other_value),
        Some(ErrorKind::WriteIdReused)
    );
    a.db.update("items", "r1", &record(&json!({ "name": "Oolong" })))
        .expect("update");
    let next = entries(&a, &b);
    assert_eq!(next.len(), 1);
    assert_eq!(
        refused(&mut b.db, next[0].clone()),
        Some(ErrorKind::WriteIdReused)
    );
    // A copy of the transaction held before the refusal is ignored, not refused.
    let again = b.db.apply(std::slice::from_ref(&entry)).expect("applies");
    assert_eq!((again.already_held, again.refused.len()), (1, 0));
    assert_eq!(name(&b.db, "r1"), Some(Value::from("Tea")));
    // A later transaction with a gap before it is refused too, not held back.
    for tea in ["Black tea", "White tea"] {
        a.db.update("items", "r1", &record(&json!({ "name": tea })))
            .expect("update");
    }
    let after_gap = entries(&a, &b).pop().expect("an entry");
    assert_eq!(
        refused(&mut b.db, after_gap),
        Some(ErrorKind::WriteIdReused)
    );
}

#[test]
fn a_reused_write_id_is_refused_even_when_it_saw_writes_this_device_lacks() {
    let s = items(1, &json!({}));
    let mut a = open(b'A', std::slice::from_ref(&s));
    // A copy of A, under the same id, that took in a write of C first.
    let mut copy = open(b'A', std::slice::from_ref(&s));
    let mut c = open(b'C', std::slice::from_ref(&s));
    let mut b = open(b'B', &[s]);
    a.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    send(&a, &mut b);
    a.db.update("items", "r1", &record(&json!({ "name": "Green tea" })))
        .expect("update");
    let later = entries(&a, &b).remove(0);
    c.db.insert("items", &record(&json!({ "id": "c1", "name": "Tea" })))
        .expect("insert");
    send(&c, &mut copy);
    copy.db
        .insert("items", &record(&json!({ "id": "x1", "name": "Tea" })))
        .expect("insert");
    // The copy's write 1 saw C's write, which B lacks; A's write 2 follows the write 1 B holds.
    let reused = copy
        .db
        .entries_since(&BTreeMap::from([(c.db.device_id(), 1)]))
        .expect("entries")
        .remove(0);
    let report = b.db.apply(&[reused, later]).expect("applies");
    assert_eq!((report.applied, report.held_back), (0, 0), "{report:?}");
    let kinds: Vec<ErrorKind> = report.refused.iter().map(|(_, e)| e.kind()).collect();
    assert_eq!(kinds, [ErrorKind::WriteIdReused, ErrorKind::WriteIdReused]);
}

#[test]
fn entries_woken_together_are_tried_in_write_number_order_whatever_the_lists_order() {
    let s = items(1, &json!({}));
    let mut a = open(b'A', std::slice::from_ref(&s));
    // A copy of A, under the same id, whose write 5 is not A's.
    let mut copy = open(b'A', std::slice::from_ref(&s));
    for (device, prefix) in [(&mut a, "a"), (&mut copy, "c")] {
        for n in 1..=3 {
            let id = format!("{prefix}{n}");
            device
                .db
                .insert("items", &record(&json!({ "id": id, "name": "Tea" })))
                .expect("insert");
        }
    }
    let mut b = open(b'B', &[s]);
    send(&a, &mut b);
    // A's writes 4 and 5 in one transaction (`both`), then its write 6 (`after`).
    a.db.write(|tx| {
        tx.insert("items", &record(&json!({ "id": "a4", "name": "Tea" })))?;
        tx.insert("items", &record(&json!({ "id": "a5", "name": "Tea" })))?;
        Ok(())
    })
    .expect("write");
    a.db.insert("items", &record(&json!({ "id": "a6", "name": "Tea" })))
        .expect("insert");
    let from_a = entries(&a, &b);
    let (both, after) = (from_a[0].clone(), from_a[1].clone());
    // The copy's write 5 (`reused`).
    for n in 4..=5 {
        let id = format!("c{n}");
        copy.db
            .insert("items", &record(&json!({ "id": id, "name": "Tea" })))
            .expect("insert");
    }
    let reused = copy
        .db
        .entries_since(&BTreeMap::from([(copy.db.device_id(), 4)]))
        .expect("entries")
        .remove(0);
    // Whatever the order, `both` goes in, and `reused`, then `after`, are refused.
    for list in [
        [after.clone(), reused.clone(), both.clone()],
        [reused.clone(), after.clone(), both.clone()],
    ] {
        let mut receiver = open(b'R', &[items(1, &json!({}))]);
        send(&b, &mut receiver);
        let report = receiver.db.apply(&list).expect("applies");
        assert_eq!((report.applied, report.held_back), (1, 0), "{report:?}");
        let kinds: Vec<ErrorKind> = report.refused.iter().map(|(_, e)| e.kind()).collect();
        assert_eq!(kinds, [ErrorKind::WriteIdReused, ErrorKind::WriteIdReused]);
    }
}

#[test]
fn a_reused_write_id_refuses_the_senders_later_entries_in_the_same_list() {
    let s = items(1, &json!({}));
    let mut a = open(b'A', std::slice::from_ref(&s));
    let mut b = open(b'B', &[s]);
    a.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    send(&a, &mut b);
    for tea in ["Green tea", "Black tea", "White tea"] {
        a.db.update("items", "r1", &record(&json!({ "name": tea })))
            .expect("update");
    }
    let lane = entries(&a, &b);
    let first =
        a.db.entries_since(&BTreeMap::new())
            .expect("entries")
            .remove(0);
    let reused = patch(&first, b"\x63Tea", b"\x63Tex");
    // The reuse and, after a gap, A's last transaction: both are refused.
    let report = b.db.apply(&[lane[2].clone(), reused]).expect("applies");
    assert_eq!(report.held_back, 0, "{report:?}");
    let kinds: Vec<ErrorKind> = report.refused.iter().map(|(_, e)| e.kind()).collect();
    assert_eq!(kinds, [ErrorKind::WriteIdReused, ErrorKind::WriteIdReused]);
}

#[test]
fn the_clock_moves_on_a_millisecond_when_its_count_is_used_up() {
    let s = items(1, &json!({}));
    let mut a = open(b'A', std::slice::from_ref(&s));
    let mut b = open(b'B', &[s]);
    a.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    // The largest count a received reading may have.
    let entry = entries(&a, &b).remove(0);
    let top = patch(
        &entry,
        b"\x19\x03\xe8\x00\x01",
        b"\x19\x03\xe8\x1a\xff\xff\xff\xff\x01",
    );
    let report = b.db.apply(&[top]).expect("applies");
    assert_eq!(report.applied, 1, "{report:?}");
    b.platform.set_time(500);
    b.db.update("items", "r1", &record(&json!({ "name": "Green tea" })))
        .expect("a later write still works");
    let history = b.db.history("items", "r1").expect("history");
    assert_eq!(history.last().expect("an entry").time, 1001);
    assert_eq!(name(&b.db, "r1"), Some(Value::from("Green tea")));
}

/// The CBOR of a clock reading (wall, count) in an entry, followed by the insert kind.
const WALL_1000_COUNT_0_INSERT: &[u8] = b"\x19\x03\xe8\x00\x01";
/// Wall 2^62, the ceiling, and the largest count, then the insert kind.
const CEILING_TOP_COUNT_INSERT: &[u8] =
    b"\x1b\x40\x00\x00\x00\x00\x00\x00\x00\x1a\xff\xff\xff\xff\x01";

#[test]
fn a_received_reading_beyond_the_ceiling_is_refused_unless_it_follows_one_held() {
    let s = items(1, &json!({}));
    let mut a = open(b'A', std::slice::from_ref(&s));
    let mut b = open(b'B', std::slice::from_ref(&s));
    let mut c = open(b'C', &[s]);
    a.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    let entry = entries(&a, &b).remove(0);
    // The largest reading there is: no device could follow it.
    let top = patch(
        &entry,
        WALL_1000_COUNT_0_INSERT,
        b"\x1b\x7f\xff\xff\xff\xff\xff\xff\xff\x1a\xff\xff\xff\xff\x01",
    );
    let report = b.db.apply(&[top]).expect("applies");
    assert_eq!(report.applied, 0);
    assert_eq!(report.refused[0].1.kind(), ErrorKind::InvalidValue);
    // The ceiling with the largest count is taken in, and B's next write follows it, one
    // millisecond past the ceiling.
    let ceiling = patch(&entry, WALL_1000_COUNT_0_INSERT, CEILING_TOP_COUNT_INSERT);
    let report = b.db.apply(std::slice::from_ref(&ceiling)).expect("applies");
    assert_eq!(report.applied, 1, "{report:?}");
    b.db.update("items", "r1", &record(&json!({ "name": "Green tea" })))
        .expect("a later write still works");
    let history = b.db.history("items", "r1").expect("history");
    assert_eq!(history.last().expect("an entry").time, (1 << 62) + 1);
    assert_eq!(name(&b.db, "r1"), Some(Value::from("Green tea")));
    // C takes in B's write beyond the ceiling once it holds the reading it follows; alone, it
    // is held back until then.
    let from_b = entries(&b, &c);
    assert_eq!(from_b.len(), 2);
    let report = c.db.apply(&from_b[1..]).expect("applies");
    assert_eq!((report.applied, report.held_back), (0, 1));
    let report = c.db.apply(&from_b).expect("applies");
    assert_eq!((report.applied, report.refused.len()), (2, 0), "{report:?}");
    assert_eq!(name(&c.db, "r1"), Some(Value::from("Green tea")));
}

/// A reading beyond the ceiling as CBOR: wall 2^62 + `above`, `count`, then the insert kind.
fn beyond_ceiling(above: u8, count: u8) -> Vec<u8> {
    let mut bytes = b"\x1b\x40\x00\x00\x00\x00\x00\x00".to_vec();
    bytes.extend([above, count, 0x01]);
    bytes
}

#[test]
fn devices_in_different_states_decide_the_same_on_a_reading_beyond_the_ceiling() {
    let s = items(1, &json!({}));
    let mut sender = open(b'D', std::slice::from_ref(&s));
    let mut writer = open(b'A', std::slice::from_ref(&s));
    let mut stranger = open(b'E', std::slice::from_ref(&s));
    let mut ahead = open(b'B', std::slice::from_ref(&s));
    let mut behind = open(b'C', &[s]);
    // D writes at the ceiling with the largest count. A and B take it in; C does not yet.
    sender
        .db
        .insert("items", &record(&json!({ "id": "d1", "name": "Tea" })))
        .expect("insert");
    let at_ceiling = patch(
        &entries(&sender, &ahead).remove(0),
        WALL_1000_COUNT_0_INSERT,
        CEILING_TOP_COUNT_INSERT,
    );
    for receiver in [&mut writer, &mut ahead] {
        let report = receiver
            .db
            .apply(std::slice::from_ref(&at_ceiling))
            .expect("applies");
        assert_eq!(report.applied, 1, "{report:?}");
    }
    // E saw nothing, so its write one past the ceiling follows nothing there: both refuse
    // it, though B's own clock is at the ceiling.
    stranger
        .db
        .insert("items", &record(&json!({ "id": "e1", "name": "Tea" })))
        .expect("insert");
    let unfollowed = patch(
        &entries(&stranger, &ahead).remove(0),
        WALL_1000_COUNT_0_INSERT,
        &beyond_ceiling(1, 0),
    );
    for receiver in [&mut ahead, &mut behind] {
        let report = receiver
            .db
            .apply(std::slice::from_ref(&unfollowed))
            .expect("applies");
        assert_eq!(report.applied, 0, "{report:?}");
        assert_eq!(report.refused[0].1.kind(), ErrorKind::InvalidValue);
    }
    // A, which saw D's write, writes twice in one transaction: its clock takes it one past
    // the ceiling, at (2^62 + 1, 0) and (2^62 + 1, 1).
    writer
        .db
        .write(|tx| {
            tx.insert("items", &record(&json!({ "id": "a1", "name": "Tea" })))?;
            tx.insert("items", &record(&json!({ "id": "a2", "name": "Tea" })))
        })
        .expect("writes");
    let entry = entries(&writer, &ahead).remove(0);
    assert_eq!(
        writer.db.history("items", "a1").expect("history")[0].time,
        (1 << 62) + 1
    );
    // The second write at 2^62 + 2 follows the first: both devices take it in, C once it
    // holds D's write. At 2^62 + 2 first, two past what it follows: both refuse it.
    let stepping = patch(&entry, &beyond_ceiling(1, 1), &beyond_ceiling(2, 0));
    let jumping = patch(&entry, &beyond_ceiling(1, 0), &beyond_ceiling(2, 0));
    for receiver in [&mut ahead, &mut behind] {
        let report = receiver
            .db
            .apply(&[at_ceiling.clone(), jumping.clone()])
            .expect("applies");
        assert_eq!(report.refused.len(), 1, "{report:?}");
        assert_eq!(report.refused[0].1.kind(), ErrorKind::InvalidValue);
        let report = receiver
            .db
            .apply(std::slice::from_ref(&stepping))
            .expect("applies");
        assert_eq!(report.applied, 1, "{report:?}");
    }
}

/// The second write of a device, as CBOR: wall 1000, count 1, then the insert kind.
const WALL_1000_COUNT_1_INSERT: &[u8] = b"\x19\x03\xe8\x01\x01";

#[test]
fn a_reading_beyond_the_ceiling_may_follow_the_senders_earlier_writes() {
    let s = items(1, &json!({}));
    let mut sender = open(b'A', std::slice::from_ref(&s));
    let mut receiver = open(b'B', &[s]);
    for id in ["a1", "a2"] {
        sender
            .db
            .insert("items", &record(&json!({ "id": id, "name": "Tea" })))
            .expect("insert");
    }
    let lane = entries(&sender, &receiver);
    // The first at the ceiling with the largest count, the second one past it: it follows
    // the first, though its `saw` names nothing.
    let first = patch(&lane[0], WALL_1000_COUNT_0_INSERT, CEILING_TOP_COUNT_INSERT);
    let second = patch(&lane[1], WALL_1000_COUNT_1_INSERT, &beyond_ceiling(1, 0));
    let report = receiver.db.apply(&[first, second]).expect("applies");
    assert_eq!(report.applied, 2, "{report:?}");
}

#[test]
fn a_reading_beyond_the_ceiling_follows_only_the_writes_its_saw_names() {
    let s = items(1, &json!({}));
    let mut named = open(b'D', std::slice::from_ref(&s));
    let mut writer = open(b'E', std::slice::from_ref(&s));
    let mut holds_more = open(b'B', std::slice::from_ref(&s));
    let mut holds_less = open(b'C', &[s]);
    // D writes twice, the second time at the ceiling. E saw only D's first write.
    named
        .db
        .insert("items", &record(&json!({ "id": "d1", "name": "Tea" })))
        .expect("insert");
    send(&named, &mut writer);
    named
        .db
        .insert("items", &record(&json!({ "id": "d2", "name": "Tea" })))
        .expect("insert");
    let lane = entries(&named, &holds_more);
    let at_ceiling = patch(&lane[1], WALL_1000_COUNT_1_INSERT, CEILING_TOP_COUNT_INSERT);
    let report = holds_more
        .db
        .apply(&[lane[0].clone(), at_ceiling])
        .expect("applies");
    assert_eq!(report.applied, 2, "{report:?}");
    holds_less
        .db
        .apply(std::slice::from_ref(&lane[0]))
        .expect("applies");
    // E's write one past the ceiling follows D's first write only: both devices refuse it,
    // though one of them holds D's write at the ceiling.
    writer
        .db
        .insert("items", &record(&json!({ "id": "e1", "name": "Tea" })))
        .expect("insert");
    let jumping = patch(
        &entries(&writer, &holds_less)
            .into_iter()
            .last()
            .expect("E's entry"),
        WALL_1000_COUNT_1_INSERT,
        &beyond_ceiling(1, 0),
    );
    for receiver in [&mut holds_more, &mut holds_less] {
        let report = receiver
            .db
            .apply(std::slice::from_ref(&jumping))
            .expect("applies");
        assert_eq!(report.applied, 0, "{report:?}");
        assert_eq!(report.refused[0].1.kind(), ErrorKind::InvalidValue);
    }
}

#[test]
fn a_write_at_the_ceiling_taken_in_counts_for_later_entries_of_the_same_list() {
    let s = items(1, &json!({}));
    let mut named = open(b'M', std::slice::from_ref(&s));
    let mut early = open(b'A', std::slice::from_ref(&s));
    let mut late = open(b'Z', std::slice::from_ref(&s));
    let mut receiver = open(b'R', &[s]);
    // M writes twice; the receiver holds the first. A saw only that one; Z saw both.
    named
        .db
        .insert("items", &record(&json!({ "id": "m1", "name": "Tea" })))
        .expect("insert");
    send(&named, &mut early);
    send(&named, &mut receiver);
    named
        .db
        .insert("items", &record(&json!({ "id": "m2", "name": "Tea" })))
        .expect("insert");
    send(&named, &mut late);
    for (device, id) in [(&mut early, "a1"), (&mut late, "z1")] {
        device
            .db
            .insert("items", &record(&json!({ "id": id, "name": "Tea" })))
            .expect("insert");
    }
    // A's write one past the ceiling, tried first (its id is the smallest), reads M's walls
    // before M's second write is in: it is refused.
    let from_early = patch(
        &entries(&early, &receiver).pop().expect("A's entry"),
        WALL_1000_COUNT_1_INSERT,
        &beyond_ceiling(1, 0),
    );
    // M's second write at the ceiling, then Z's write one past it, which follows it.
    let at_ceiling = patch(
        &entries(&named, &receiver).remove(0),
        WALL_1000_COUNT_1_INSERT,
        CEILING_TOP_COUNT_INSERT,
    );
    let from_late = patch(
        &entries(&late, &receiver).pop().expect("Z's entry"),
        b"\x19\x03\xe8\x02\x01",
        &beyond_ceiling(1, 0),
    );
    let report = receiver
        .db
        .apply(&[from_early, at_ceiling, from_late])
        .expect("applies");
    assert_eq!(report.applied, 2, "{report:?}");
    assert_eq!(report.refused.len(), 1, "{report:?}");
    assert_eq!(report.refused[0].0, 0);
}

#[test]
fn a_clock_beyond_the_ceiling_counts_as_the_ceiling() {
    let s = items(1, &json!({}));
    let mut a = open(b'A', std::slice::from_ref(&s));
    let mut b = open(b'B', &[s]);
    a.platform.set_time(i64::MAX);
    a.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    a.db.update("items", "r1", &record(&json!({ "name": "Green tea" })))
        .expect("update");
    let history = a.db.history("items", "r1").expect("history");
    assert!(history.iter().all(|h| h.time == 1 << 62));
    // Other devices take its writes in.
    send(&a, &mut b);
    assert_eq!(name(&b.db, "r1"), Some(Value::from("Green tea")));
}

#[test]
fn a_move_quarantines_transactions_made_under_another_schema_and_their_dependents() {
    let v1 = items(1, &json!({}));
    let v2a = items(2, &json!({ "fields": { "origin": { "type": "string" } } }));
    let v2b = items(2, &json!({ "fields": { "origin": { "type": "integer" } } }));
    let mut a = open(b'A', &[v1.clone(), v2a]);
    let mut b = open(b'B', std::slice::from_ref(&v1));
    a.db.insert(
        "items",
        &record(&json!({ "id": "r1", "name": "Tea", "origin": "Assam" })),
    )
    .expect("insert");
    // B, on version 1, holds no version 2 and takes it in.
    send(&a, &mut b);
    assert_eq!(name(&b.db, "r1"), Some(Value::from("Tea")));
    // B writes after seeing it: its own transaction depends on it.
    b.db.update("items", "r1", &record(&json!({ "price": 2 })))
        .expect("update");
    let old_id = b.db.device_id();
    b.db.migrate(&[v1, v2b]).expect("the move succeeds");
    let reports = b.db.take_quarantine_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!((reports[0].version, reports[0].transactions), (2, 2));
    assert!(reports[0].own);
    assert_ne!(b.db.device_id(), old_id, "a new device id");
    assert!(b.db.get("items", "r1").expect("reads").is_none());
    b.db.check_derived_tables().expect("tables equal the log");
    // Sent again, it is refused.
    let report = b.db.apply(&entries(&a, &b)).expect("applies");
    assert_eq!(report.refused[0].1.kind(), ErrorKind::SchemaMismatch);
}

#[test]
fn history_follows_the_setting_and_restore_writes_an_old_value() {
    let s = items(
        1,
        &json!({ "history": { "changes": 2 },
        "fields": { "stock": { "type": "counter" } } }),
    );
    let mut a = open(b'A', &[s]);
    a.platform.set_time(1000);
    a.db.insert(
        "items",
        &record(&json!({ "id": "r1", "name": "Tea", "stock": 3 })),
    )
    .expect("insert");
    a.platform.set_time(2000);
    a.db.update("items", "r1", &record(&json!({ "name": "Green tea" })))
        .expect("update");
    a.platform.set_time(3000);
    a.db.add("items", "r1", "stock", &Value::Integer(-1))
        .expect("add");
    let history = a.db.history("items", "r1").expect("history");
    assert_eq!(history.len(), 2, "the two latest writes");
    assert_eq!(history[0].kind, HistoryKind::Update);
    assert_eq!(
        history[0].changes["name"],
        HistoryChange::Set(Value::from("Green tea"))
    );
    assert!(matches!(history[1].changes["stock"], HistoryChange::Add(_)));
    assert_eq!(history[1].time, 3000);
    // Restore the insert's name, though it is expired: a new, ordinary write.
    let v3 = items(
        2,
        &json!({ "history": "forever", "fields": { "stock": { "type": "counter" } } }),
    );
    let v1 = items(
        1,
        &json!({ "history": { "changes": 2 },
        "fields": { "stock": { "type": "counter" } } }),
    );
    a.db.migrate(&[v1, v3])
        .expect("history is allowed to change");
    let all = a.db.history("items", "r1").expect("history");
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].kind, HistoryKind::Insert);
    a.platform.set_time(4000);
    a.db.restore("items", "r1", "name", all[0].write)
        .expect("restore");
    assert_eq!(name(&a.db, "r1"), Some(Value::from("Tea")));
    assert_eq!(a.db.history("items", "r1").expect("history").len(), 4);
    assert_eq!(
        a.db.restore("items", "r1", "stock", all[0].write)
            .expect_err("counters cannot be restored")
            .kind(),
        ErrorKind::InvalidValue
    );
    // With history off, an open conflict's values stay readable.
    let off = items(1, &json!({ "history": "off" }));
    let mut b = open(b'B', std::slice::from_ref(&off));
    let mut c = open(b'C', &[off]);
    b.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    sync(&mut b, &mut c);
    b.db.update("items", "r1", &record(&json!({ "name": "Green tea" })))
        .expect("update");
    c.db.update("items", "r1", &record(&json!({ "name": "Black tea" })))
        .expect("update");
    sync(&mut b, &mut c);
    assert_eq!(b.db.history("items", "r1").expect("history"), Vec::new());
    let conflicts =
        b.db.conflicts("items", "r1")
            .expect("reads")
            .expect("exists");
    let field = &conflicts.fields["name"];
    assert_eq!(field.base, Value::from("Tea"));
    assert_eq!(field.versions.len(), 2);
    let record = b.db.get("items", "r1").expect("reads").expect("exists");
    assert_eq!(record.conflicts, Some(conflicts));
}

fn max(input: &CustomInput<'_>) -> Result<Value, String> {
    input
        .versions
        .iter()
        .filter_map(|v| match v.value {
            Value::Number(n) => Some(n),
            _ => None,
        })
        .reduce(f64::max)
        .map(Value::Number)
        .ok_or_else(|| "no numbers".to_owned())
}

#[test]
fn custom_rules_act_as_keep_both_until_registered_or_when_they_fail() {
    let s = items(
        1,
        &json!({ "fields": { "price": { "type": "number", "conflicts": "custom:max" } } }),
    );
    let mut a = open(b'A', std::slice::from_ref(&s));
    let mut b = open(b'B', &[s]);
    a.db.insert("items", &record(&json!({ "id": "r1", "price": 3 })))
        .expect("insert");
    sync(&mut a, &mut b);
    a.db.update("items", "r1", &record(&json!({ "price": 5 })))
        .expect("update");
    b.db.update("items", "r1", &record(&json!({ "price": 4 })))
        .expect("update");
    sync(&mut a, &mut b);
    // Not registered: a conflict, showing the later version.
    let price = |db: &Database| {
        db.get("items", "r1")
            .expect("reads")
            .expect("exists")
            .values["price"]
            .clone()
    };
    assert_eq!(price(&a.db), Value::Number(4.0));
    assert!(
        a.db.get("items", "r1")
            .expect("reads")
            .expect("exists")
            .in_conflict
    );
    // Registered: computed again, the function decides, no conflict.
    a.db.register_rule("max", max).expect("registers");
    assert_eq!(price(&a.db), Value::Number(5.0));
    assert!(
        !a.db
            .get("items", "r1")
            .expect("reads")
            .expect("exists")
            .in_conflict
    );
    a.db.check_derived_tables().expect("tables equal the log");
    // A function that fails: keepBoth, and the failure is reported.
    b.db.register_rule("max", |_: &CustomInput<'_>| Err("broken".to_owned()))
        .expect("registers");
    assert!(
        b.db.get("items", "r1")
            .expect("reads")
            .expect("exists")
            .in_conflict
    );
    let failures = b.db.take_rule_failures();
    assert_eq!(failures.len(), 1);
    assert_eq!(
        (failures[0].field.as_str(), failures[0].rule.as_str()),
        ("price", "custom:max")
    );
    // A value of the wrong type also fails.
    b.db.register_rule("max", |_: &CustomInput<'_>| Ok(Value::from("x")))
        .expect("registers");
    assert!(
        b.db.get("items", "r1")
            .expect("reads")
            .expect("exists")
            .in_conflict
    );
    assert_eq!(b.db.take_rule_failures().len(), 1);
}

#[test]
fn the_base_of_a_field_added_later_is_its_default_of_the_oldest_version() {
    let v1 = items(1, &json!({}));
    let v2 = items(
        2,
        &json!({ "fields": { "size": { "type": "string", "default": "small" } } }),
    );
    let v3 = items(
        3,
        &json!({ "fields": { "size": { "type": "string", "default": "large" } } }),
    );
    let mut a = open(b'A', std::slice::from_ref(&v1));
    let mut b = open(b'B', std::slice::from_ref(&v1));
    a.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    sync(&mut a, &mut b);
    a.db.migrate(&[v1.clone(), v2.clone()]).expect("moves");
    b.db.migrate(&[v1.clone(), v2.clone()]).expect("moves");
    assert_eq!(
        a.db.get("items", "r1")
            .expect("reads")
            .expect("exists")
            .values["size"],
        Value::from("small")
    );
    a.db.update("items", "r1", &record(&json!({ "size": "medium" })))
        .expect("update");
    b.db.update("items", "r1", &record(&json!({ "size": "tiny" })))
        .expect("update");
    sync(&mut a, &mut b);
    let base = |db: &Database| {
        db.conflicts("items", "r1")
            .expect("reads")
            .expect("exists")
            .fields["size"]
            .base
            .clone()
    };
    assert_eq!(base(&a.db), Value::from("small"));
    // A later default does not change the base of a conflict made before it.
    a.db.migrate(&[v1, v2, v3]).expect("moves");
    assert_eq!(base(&a.db), Value::from("small"));
    a.db.check_derived_tables().expect("tables equal the log");
}

#[test]
fn resolving_needs_an_open_conflict() {
    let s = items(
        1,
        &json!({ "fields": { "price": { "type": "number", "conflicts": "lastWins" } } }),
    );
    let mut a = open(b'A', std::slice::from_ref(&s));
    let mut b = open(b'B', &[s]);
    a.db.insert(
        "items",
        &record(&json!({ "id": "r1", "name": "Tea", "price": 1 })),
    )
    .expect("insert");
    sync(&mut a, &mut b);
    a.db.update("items", "r1", &record(&json!({ "name": "A", "price": 2 })))
        .expect("update");
    b.db.update("items", "r1", &record(&json!({ "name": "B", "price": 3 })))
        .expect("update");
    sync(&mut a, &mut b);
    let kind = |r: cairndb_core::Result<()>| r.expect_err("fails").kind();
    // lastWins never conflicts.
    assert_eq!(
        kind(a.db.resolve("items", "r1", "price", &Value::Integer(9))),
        ErrorKind::NoConflict
    );
    assert_eq!(
        kind(a.db.resolve_delete("items", "r1", true)),
        ErrorKind::NoConflict
    );
    assert_eq!(
        kind(a.db.resolve("items", "missing", "name", &Value::from("x"))),
        ErrorKind::NoConflict
    );
    // Resolving with null unsets the field and closes the conflict on both devices.
    a.db.resolve("items", "r1", "name", &Value::Null)
        .expect("resolves");
    sync(&mut a, &mut b);
    for db in [&a.db, &b.db] {
        let r = db.get("items", "r1").expect("reads").expect("exists");
        assert!(!r.in_conflict);
        assert!(!r.values.contains_key("name"));
        assert_eq!(
            db.history("items", "r1")
                .expect("history")
                .last()
                .expect("an entry")
                .kind,
            HistoryKind::Resolve
        );
    }
}

#[test]
fn the_delete_rule_is_chosen_from_the_competing_writes() {
    // A deletes under deleteWins (version 2); B edits under version 1 (keepBoth): keepBoth wins.
    let v1 = items(1, &json!({}));
    let v2 = items(2, &json!({ "onDelete": "deleteWins" }));
    let mut a = open(b'A', std::slice::from_ref(&v1));
    let mut b = open(b'B', std::slice::from_ref(&v1));
    a.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    sync(&mut a, &mut b);
    a.db.migrate(&[v1.clone(), v2.clone()]).expect("moves");
    a.db.delete("items", "r1").expect("delete");
    b.db.update("items", "r1", &record(&json!({ "name": "Black tea" })))
        .expect("update");
    sync(&mut a, &mut b);
    for db in [&a.db, &b.db] {
        let conflicts = db.conflicts("items", "r1").expect("reads").expect("kept");
        assert_eq!(
            conflicts.delete.expect("a delete conflict").deletes.len(),
            1
        );
    }
    // Once both are on version 2, a delete and an edit: the record stays deleted.
    b.db.migrate(&[v1, v2]).expect("moves");
    b.db.resolve_delete("items", "r1", true).expect("keeps");
    sync(&mut a, &mut b);
    a.db.delete("items", "r1").expect("delete");
    b.db.update("items", "r1", &record(&json!({ "name": "Assam" })))
        .expect("update");
    sync(&mut a, &mut b);
    assert!(a.db.get("items", "r1").expect("reads").is_none());
    assert!(b.db.get("items", "r1").expect("reads").is_none());
}

/// The schema hash in an entry: its only 32-byte string (CBOR head 0x58 0x20).
fn hash_at(bytes: &[u8]) -> usize {
    bytes
        .windows(2)
        .position(|w| w == [0x58, 0x20])
        .expect("an entry holds its schema hash")
        + 2
}

#[test]
fn a_move_quarantines_received_writes_to_a_collection_it_makes_local_only() {
    let v1 = items(1, &json!({}));
    let with_notes = |local: bool| {
        let mut json = serde_json::to_value(json!({ "version": 2, "collections": {
            "notes": { "primaryKey": "id", "local": local,
                       "fields": { "id": { "type": "string" }, "text": { "type": "string" } } }
        } }))
        .expect("json");
        json["collections"]["items"] = json!({ "primaryKey": "id", "fields": {
            "id": { "type": "string" }, "name": { "type": "string" }, "price": { "type": "number" }
        } });
        schema(&json)
    };
    // A faulty peer writes to `notes` under its own id, on a schema where `notes` syncs.
    let mut a = open(b'A', &[v1.clone(), with_notes(false)]);
    a.db.insert("notes", &record(&json!({ "id": "n1", "text": "private" })))
        .expect("insert");
    // C runs the real version 2, where `notes` is local-only; its entry gives that hash.
    let mut c = open(b'C', &[v1.clone(), with_notes(true)]);
    c.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    let real = c.db.entries_since(&BTreeMap::new()).expect("entries")[0]
        .clone()
        .into_bytes();
    let real_hash = &real[hash_at(&real)..hash_at(&real) + 32];
    let mut forged = a.db.entries_since(&BTreeMap::new()).expect("entries")[0]
        .clone()
        .into_bytes();
    let at = hash_at(&forged);
    forged[at..at + 32].copy_from_slice(real_hash);
    // B, on version 1, cannot check a collection it does not know yet, and takes it in.
    let mut b = open(b'B', std::slice::from_ref(&v1));
    let report = b.db.apply(&[Entry::from_bytes(forged)]).expect("applies");
    assert!(report.refused.is_empty(), "{report:?}");
    b.db.migrate(&[v1, with_notes(true)])
        .expect("the move succeeds");
    let reports = b.db.take_quarantine_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!((reports[0].version, reports[0].transactions), (2, 1));
    assert!(!reports[0].own);
    assert!(b.db.get("notes", "n1").expect("reads").is_none());
    b.db.check_derived_tables().expect("tables equal the log");
}

#[test]
fn a_transaction_that_saw_the_local_id_is_refused() {
    let mut with_settings =
        serde_json::to_value(json!({ "version": 1, "collections": {} })).expect("json");
    with_settings["collections"]["items"] = json!({ "primaryKey": "id", "fields": {
        "id": { "type": "string" }, "name": { "type": "string" }, "price": { "type": "number" }
    } });
    with_settings["collections"]["settings"] = json!({ "primaryKey": "id", "local": true,
        "fields": { "id": { "type": "string" }, "value": { "type": "string" } } });
    let s = schema(&with_settings);
    let mut a = open(b'A', std::slice::from_ref(&s));
    let mut b = open(b'B', &[s]);
    // B's local id, as history shows it.
    b.db.insert(
        "settings",
        &record(&json!({ "id": "theme", "value": "dark" })),
    )
    .expect("insert");
    let local = b.db.history("settings", "theme").expect("history")[0].device;
    // A takes in a write of B, then writes: its transaction saw B's id.
    b.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    send(&b, &mut a);
    a.db.update("items", "r1", &record(&json!({ "name": "Green tea" })))
        .expect("update");
    let entry = entries(&a, &b).remove(0);
    let mut bytes = entry.into_bytes();
    // [device, first, saw, ...]: `saw` is {B's id: 1} at byte 19, the id after its two heads.
    let b_id = b.db.device_id();
    assert_eq!(&bytes[21..37], b_id.as_slice());
    bytes[21..37].copy_from_slice(&local);
    // Write 1 of the local id, which B holds, and write 2, which it does not.
    assert_eq!(bytes[37], 0x01);
    for number in [0x01, 0x02] {
        bytes[37] = number;
        let report =
            b.db.apply(&[Entry::from_bytes(bytes.clone())])
                .expect("applies");
        assert_eq!(report.applied, 0);
        assert_eq!(report.refused[0].1.kind(), ErrorKind::InvalidEncoding);
    }
}

#[test]
fn a_transaction_under_the_own_id_that_this_device_did_not_make_is_refused() {
    let s = items(1, &json!({}));
    let mut b = open(b'B', &[s]);
    b.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    let mut bytes =
        b.db.entries_since(&BTreeMap::new())
            .expect("entries")
            .remove(0)
            .into_bytes();
    // `first` is byte 18.
    assert_eq!(bytes[18], 0x01);
    for first in [0x02, 0x03] {
        // Write 2, the next this device would make, and write 3, after a gap.
        bytes[18] = first;
        let report =
            b.db.apply(&[Entry::from_bytes(bytes.clone())])
                .expect("applies");
        assert_eq!(report.applied, 0);
        assert_eq!(report.refused[0].1.kind(), ErrorKind::WriteIdReused);
    }
}

#[test]
fn a_transaction_under_the_local_id_is_refused_even_after_a_gap() {
    let mut with_settings = json!({ "version": 1, "collections": {} });
    with_settings["collections"]["items"] = json!({ "primaryKey": "id", "fields": {
        "id": { "type": "string" }, "name": { "type": "string" }, "price": { "type": "number" }
    } });
    with_settings["collections"]["settings"] = json!({ "primaryKey": "id", "local": true,
        "fields": { "id": { "type": "string" }, "value": { "type": "string" } } });
    let mut b = open(b'B', &[schema(&with_settings)]);
    b.db.insert(
        "settings",
        &record(&json!({ "id": "theme", "value": "dark" })),
    )
    .expect("insert");
    let local = b.db.history("settings", "theme").expect("history")[0].device;
    b.db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .expect("insert");
    let mut bytes =
        b.db.entries_since(&BTreeMap::new())
            .expect("entries")
            .remove(0)
            .into_bytes();
    // [device, first, ...]: the device is bytes 2 to 17, `first` byte 18.
    assert_eq!(&bytes[2..18], b.db.device_id().as_slice());
    bytes[2..18].copy_from_slice(&local);
    bytes[18] = 0x03;
    let report = b.db.apply(&[Entry::from_bytes(bytes)]).expect("applies");
    assert_eq!((report.applied, report.held_back), (0, 0), "{report:?}");
    assert_eq!(report.refused[0].1.kind(), ErrorKind::WriteIdReused);
}

#[test]
fn a_move_quarantines_received_values_that_do_not_fit_a_field_it_did_not_know() {
    let v1 = items(1, &json!({}));
    let v2 = items(2, &json!({ "fields": { "size": { "type": "number" } } }));
    let mut a = open(b'A', &[v1.clone(), v2.clone()]);
    a.db.insert(
        "items",
        &record(&json!({ "id": "r1", "name": "Tea", "size": 7 })),
    )
    .expect("insert");
    let entry = a.db.entries_since(&BTreeMap::new()).expect("entries")[0].clone();
    // The size (7.0, a 16-bit float) as text: B on version 1 cannot check it yet, and takes
    // it in.
    let wrong = patch(&entry, b"\x68keepBoth\xf9\x47\x00", b"\x68keepBoth\x61x");
    let mut b = open(b'B', std::slice::from_ref(&v1));
    let report = b.db.apply(&[wrong]).expect("applies");
    assert_eq!(report.applied, 1, "{report:?}");
    b.db.migrate(&[v1, v2]).expect("the move succeeds");
    let reports = b.db.take_quarantine_reports();
    assert_eq!(reports.len(), 1);
    assert_eq!((reports[0].version, reports[0].transactions), (2, 1));
    assert!(b.db.get("items", "r1").expect("reads").is_none());
    b.db.check_derived_tables().expect("tables equal the log");
}

#[test]
fn rules_given_at_opening_are_in_place_when_it_returns() {
    let s = items(
        1,
        &json!({ "fields": { "price": { "type": "number", "conflicts": "custom:max" } } }),
    );
    let mut a = open(b'A', std::slice::from_ref(&s));
    let mut b = open(b'B', std::slice::from_ref(&s));
    a.db.insert("items", &record(&json!({ "id": "r1", "price": 3 })))
        .expect("insert");
    sync(&mut a, &mut b);
    a.db.update("items", "r1", &record(&json!({ "price": 5 })))
        .expect("update");
    b.db.update("items", "r1", &record(&json!({ "price": 4 })))
        .expect("update");
    sync(&mut a, &mut b);
    // A third device opens with the rule and takes everything in: the rule decides.
    let platform = Arc::new(TestPlatform::new(1000, 3).with_device_byte(b'C'));
    let mut c = Database::open_with(
        Location::Memory,
        "test",
        &[s],
        Box::new(Arc::clone(&platform)),
        cairndb_core::OpenOptions::default()
            .with_rules(cairndb_core::Rules::new().with("max", max)),
    )
    .expect("opens");
    let entries = a.db.entries_since(&BTreeMap::new()).expect("entries");
    c.apply(&entries).expect("applies");
    let record = c.get("items", "r1").expect("reads").expect("exists");
    assert_eq!(record.values["price"], Value::Number(5.0));
    assert!(!record.in_conflict);
    c.check_derived_tables().expect("tables equal the log");
    // A rule name that is not valid is refused at opening.
    let refused = Database::open_with(
        Location::Memory,
        "test",
        &[items(1, &json!({}))],
        Box::new(TestPlatform::new(1000, 4)),
        cairndb_core::OpenOptions::default()
            .with_rules(cairndb_core::Rules::new().with("not valid", max)),
    );
    assert_eq!(
        refused.map(|_| ()).unwrap_err().kind(),
        ErrorKind::InvalidValue
    );
}

#[test]
fn records_merged_by_given_rules_are_computed_again_only_with_a_new_build() {
    let s = items(
        1,
        &json!({ "fields": { "price": { "type": "number", "conflicts": "custom:max" } } }),
    );
    let mut a = open(b'A', std::slice::from_ref(&s));
    let mut b = open(b'B', std::slice::from_ref(&s));
    a.db.insert("items", &record(&json!({ "id": "r1", "price": 3 })))
        .expect("insert");
    sync(&mut a, &mut b);
    a.db.update("items", "r1", &record(&json!({ "price": 5 })))
        .expect("update");
    b.db.update("items", "r1", &record(&json!({ "price": 4 })))
        .expect("update");
    sync(&mut a, &mut b);
    let path = std::env::temp_dir().join(format!("cairndb-rules-build-{}.db", std::process::id()));
    let remove = || {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    };
    remove();
    let options = |build: &str, rules: bool| {
        let given = if rules {
            cairndb_core::Rules::new().with("max", max)
        } else {
            cairndb_core::Rules::new()
        };
        cairndb_core::OpenOptions::default()
            .with_functions_build(build)
            .with_rules(given)
    };
    let platform = Arc::new(TestPlatform::new(1000, 9).with_device_byte(b'C'));
    let open_file = |build: &str, rules: bool| {
        Database::open_with(
            Location::File(&path),
            "test",
            std::slice::from_ref(&s),
            Box::new(Arc::clone(&platform)),
            options(build, rules),
        )
        .expect("opens")
    };
    // The entries come in with no rule given: the field is kept as a conflict.
    let mut c = open_file("1", false);
    let entries = a.db.entries_since(&BTreeMap::new()).expect("entries");
    c.apply(&entries).expect("applies");
    let in_conflict = |db: &Database| {
        db.get("items", "r1")
            .expect("reads")
            .expect("exists")
            .in_conflict
    };
    assert!(in_conflict(&c));
    drop(c);
    // The same build with the rule: nothing is computed again at opening.
    let c = open_file("1", true);
    assert!(in_conflict(&c));
    drop(c);
    // A new build with the rule: the records it merges are computed again.
    let c = open_file("2", true);
    assert!(!in_conflict(&c));
    assert_eq!(
        c.get("items", "r1").expect("reads").expect("exists").values["price"],
        Value::Number(5.0)
    );
    c.check_derived_tables().expect("tables equal the log");
    drop(c);
    remove();
}
