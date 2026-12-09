//! Live queries beyond the shared vectors (`spec/query.md` section 11): subscribing and its
//! errors, unsubscribing, transactions and rollbacks, conflicts in results, schema changes that
//! end a live query, and warnings.

#![allow(clippy::too_many_lines, reason = "tests play whole scenarios")]

use std::collections::BTreeMap;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};

use cairndb_core::{
    Database, ErrorKind, LiveChange, LiveEvent, LiveResult, Location, Query, QueryOptions, Read,
    Schema, TestPlatform, Value,
};
use serde_json::{Value as Json, json};

struct Device {
    db: Database,
    platform: Arc<TestPlatform>,
}

fn items(version: u32, fields: &Json, indexes: &Json) -> Schema {
    let mut all = json!({
        "id": { "type": "string" },
        "name": { "type": "string" },
        "price": { "type": "number" }
    });
    for (k, v) in fields.as_object().expect("fields") {
        if v.is_null() {
            all.as_object_mut().expect("fields").remove(k);
        } else {
            all[k] = v.clone();
        }
    }
    Schema::from_json(&json!({ "version": version, "collections": { "items": {
        "primaryKey": "id", "fields": all, "indexes": indexes
    } } }))
    .unwrap_or_else(|e| panic!("schema refused: {e}"))
}

fn v1() -> Schema {
    items(1, &json!({}), &json!([]))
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

fn insert(device: &mut Device, id: &str, name: &str, price: f64) {
    device
        .db
        .insert(
            "items",
            &record(&json!({ "id": id, "name": name, "price": price })),
        )
        .expect("inserts");
}

fn query(json: &Json) -> Query {
    Query::from_json(json).expect("a valid query")
}

fn sync(a: &mut Device, b: &mut Device) {
    let to_b =
        a.db.entries_since(&b.db.version_vector().expect("vector"))
            .expect("entries");
    b.db.apply(&to_b).expect("applies");
    let to_a =
        b.db.entries_since(&a.db.version_vector().expect("vector"))
            .expect("entries");
    a.db.apply(&to_a).expect("applies");
}

/// The events received so far.
fn drain(events: &Receiver<LiveEvent>) -> Vec<LiveEvent> {
    events.try_iter().collect()
}

fn keys(event: &LiveEvent) -> Vec<String> {
    match event {
        LiveEvent::Update(update) => match &update.result {
            LiveResult::Records(records) => records.iter().map(|r| r.key.clone()).collect(),
            LiveResult::Count(_) => panic!("a count"),
        },
        LiveEvent::Ended(e) => panic!("ended: {e}"),
    }
}

#[test]
fn an_invalid_live_query_fails_when_subscribed() {
    let mut a = open(b'A', &[v1()]);
    let called = Arc::new(Mutex::new(0));
    let seen = Arc::clone(&called);
    let error =
        a.db.subscribe(
            "items",
            &query(&json!({ "where": { "colour": "red" } })),
            Read::Find,
            move |_| *seen.lock().expect("lock") += 1,
        )
        .expect_err("an unknown field");
    assert_eq!(error.kind(), ErrorKind::InvalidQuery);
    let error =
        a.db.subscribe_channel(
            "items",
            &query(&json!({ "sort": [{"name": "asc"}] })),
            Read::Count,
        )
        .expect_err("count takes no sort");
    assert_eq!(error.kind(), ErrorKind::InvalidQuery);
    a.db.set_query_options(QueryOptions {
        require_index: true,
        ..QueryOptions::default()
    });
    let error =
        a.db.subscribe_channel(
            "items",
            &query(&json!({ "where": { "name": "tea" } })),
            Read::Find,
        )
        .expect_err("no usable index");
    assert_eq!(error.kind(), ErrorKind::NoIndex);
    assert_eq!(*called.lock().expect("lock"), 0);
}

#[test]
fn callbacks_get_the_first_result_then_changes_until_unsubscribed() {
    let mut a = open(b'A', &[v1()]);
    insert(&mut a, "b", "Black tea", 3.0);
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&events);
    let live =
        a.db.subscribe(
            "items",
            &query(&json!({ "sort": [{ "price": "asc" }] })),
            Read::Find,
            move |event| sink.lock().expect("lock").push(event),
        )
        .expect("subscribes");
    assert_eq!(
        events.lock().expect("lock").len(),
        1,
        "the first result at once"
    );
    insert(&mut a, "a", "Assam", 1.0);
    {
        let events = events.lock().expect("lock");
        assert_eq!(events.len(), 2);
        assert_eq!(keys(&events[1]), ["a", "b"]);
        let LiveEvent::Update(update) = &events[1] else {
            panic!("an update")
        };
        assert!(matches!(
            update.changes.as_slice(),
            [LiveChange::Added { index: 0, record }] if record.key == "a"
        ));
    }
    assert!(a.db.unsubscribe(live));
    assert!(!a.db.unsubscribe(live));
    insert(&mut a, "c", "Ceylon", 0.5);
    assert_eq!(
        events.lock().expect("lock").len(),
        2,
        "nothing after unsubscribing"
    );
}

#[test]
fn a_transaction_gives_one_update_and_a_rollback_none() {
    let mut a = open(b'A', &[v1()]);
    let (_, events) =
        a.db.subscribe_channel("items", &Query::default(), Read::Count)
            .expect("subscribes");
    assert_eq!(drain(&events).len(), 1);
    a.db.write(|tx| {
        for id in ["a", "b", "c"] {
            tx.insert("items", &record(&json!({ "id": id, "name": id })))?;
        }
        tx.delete("items", "b")
    })
    .expect("commits");
    let got = drain(&events);
    assert_eq!(got.len(), 1);
    assert!(matches!(
        &got[0],
        LiveEvent::Update(u) if u.result == LiveResult::Count(2) && u.changes.is_empty()
    ));
    let failed = a.db.write(|tx| {
        tx.insert("items", &record(&json!({ "id": "d", "name": "d" })))?;
        tx.insert("items", &record(&json!({ "id": "a", "name": "again" })))
    });
    assert_eq!(failed.expect_err("exists").kind(), ErrorKind::Exists);
    assert_eq!(
        drain(&events),
        [],
        "a rolled back transaction gives nothing"
    );
    // A transaction with no write gives nothing either.
    a.db.write(|_| Ok(())).expect("commits");
    assert_eq!(drain(&events), []);
}

#[test]
fn find_one_follows_the_first_record() {
    let mut a = open(b'A', &[v1()]);
    let (_, events) =
        a.db.subscribe_channel(
            "items",
            &query(&json!({ "sort": [{ "price": "desc" }] })),
            Read::FindOne,
        )
        .expect("subscribes");
    assert_eq!(keys(&drain(&events)[0]), Vec::<String>::new());
    insert(&mut a, "a", "Assam", 1.0);
    insert(&mut a, "b", "Black", 0.5);
    let got = drain(&events);
    assert_eq!(got.len(), 1, "the cheaper record does not change the first");
    assert_eq!(keys(&got[0]), ["a"]);
    a.db.delete("items", "a").expect("deletes");
    let got = drain(&events);
    assert_eq!(keys(&got[0]), ["b"]);
}

/// Records carry their conflicts, on every field even with `select`: a conflict that arrives or
/// is resolved on a field the query does not select still gives an update.
#[test]
fn conflicts_of_returned_records_are_part_of_the_result() {
    let mut a = open(b'A', &[v1()]);
    let mut b = open(b'B', &[v1()]);
    insert(&mut a, "tea", "Green tea", 2.0);
    insert(&mut a, "cup", "Cup", 5.0);
    sync(&mut a, &mut b);
    let (_, events) =
        a.db.subscribe_channel(
            "items",
            &query(&json!({ "where": { "name": "Green tea" }, "select": ["name"] })),
            Read::Find,
        )
        .expect("subscribes");
    drain(&events);
    a.platform.set_time(5000);
    b.platform.set_time(5000);
    a.db.update("items", "tea", &record(&json!({ "price": 3.0 })))
        .expect("updates");
    assert_eq!(drain(&events), [], "price is not selected");
    b.db.update("items", "tea", &record(&json!({ "price": 4.0 })))
        .expect("updates");
    b.db.update("items", "cup", &record(&json!({ "price": 6.0 })))
        .expect("updates");
    sync(&mut a, &mut b);
    let got = drain(&events);
    assert_eq!(got.len(), 1, "one update for the sync");
    let LiveEvent::Update(update) = &got[0] else {
        panic!("an update")
    };
    let LiveResult::Records(records) = &update.result else {
        panic!("records")
    };
    assert!(records[0].in_conflict && records[0].conflicts.is_some());
    assert!(matches!(
        update.changes.as_slice(),
        [LiveChange::Changed { index: 0, .. }]
    ));
    // Resolving by writing the field closes the conflict: the record changes again.
    a.db.update("items", "tea", &record(&json!({ "price": 3.5 })))
        .expect("updates");
    let got = drain(&events);
    assert_eq!(got.len(), 1);
    let LiveEvent::Update(update) = &got[0] else {
        panic!("an update")
    };
    assert_eq!(
        update.result,
        LiveResult::Records(
            a.db.find(
                "items",
                &query(&json!({ "where": { "name": "Green tea" }, "select": ["name"] }))
            )
            .expect("finds")
            .records
        )
    );
    // A record outside the result gives nothing for a field the query does not read.
    a.db.update("items", "cup", &record(&json!({ "price": 7.0 })))
        .expect("updates");
    assert_eq!(drain(&events), []);
}

#[test]
fn has_conflicts_counts_follow_every_field() {
    let mut a = open(b'A', &[v1()]);
    let mut b = open(b'B', &[v1()]);
    insert(&mut a, "tea", "Green tea", 2.0);
    sync(&mut a, &mut b);
    let (_, events) =
        a.db.subscribe_channel(
            "items",
            &query(&json!({ "hasConflicts": true })),
            Read::Count,
        )
        .expect("subscribes");
    drain(&events);
    a.db.update("items", "tea", &record(&json!({ "price": 3.0 })))
        .expect("updates");
    b.db.update("items", "tea", &record(&json!({ "price": 4.0 })))
        .expect("updates");
    sync(&mut a, &mut b);
    let got = drain(&events);
    assert!(matches!(&got[..], [LiveEvent::Update(u)] if u.result == LiveResult::Count(1)));
    a.db.update("items", "tea", &record(&json!({ "price": 5.0 })))
        .expect("updates");
    let got = drain(&events);
    assert!(matches!(&got[..], [LiveEvent::Update(u)] if u.result == LiveResult::Count(0)));
}

#[test]
fn a_schema_change_that_makes_a_live_query_invalid_ends_it() {
    let mut a = open(b'A', &[v1()]);
    insert(&mut a, "tea", "Green tea", 2.0);
    let (_, by_price) =
        a.db.subscribe_channel(
            "items",
            &query(&json!({ "where": { "price": { "$gt": 1 } } })),
            Read::Count,
        )
        .expect("subscribes");
    let (_, all) =
        a.db.subscribe_channel("items", &Query::default(), Read::Find)
            .expect("subscribes");
    drain(&by_price);
    drain(&all);
    // Version 2 removes `price` and adds `size` with a default.
    let v2 = items(
        2,
        &json!({ "price": null, "size": { "type": "string", "default": "small" } }),
        &json!([]),
    );
    a.db.migrate(&[v1(), v2]).expect("moves to version 2");
    let got = drain(&by_price);
    assert_eq!(got.len(), 1);
    assert!(matches!(&got[0], LiveEvent::Ended(e) if e.kind() == ErrorKind::InvalidQuery));
    let got = drain(&all);
    assert_eq!(got.len(), 1, "the record shows size and no price");
    let LiveEvent::Update(update) = &got[0] else {
        panic!("an update")
    };
    let LiveResult::Records(records) = &update.result else {
        panic!("records")
    };
    assert_eq!(records[0].values.get("size"), Some(&Value::from("small")));
    assert!(!records[0].values.contains_key("price"));
    // The ended subscription receives nothing more; the other goes on.
    a.db.insert("items", &record(&json!({ "id": "cup", "name": "Cup" })))
        .expect("inserts");
    assert_eq!(drain(&by_price), []);
    assert_eq!(keys(&drain(&all)[0]), ["cup", "tea"]);
}

#[test]
fn a_dropped_receiver_ends_the_subscription() {
    let mut a = open(b'A', &[v1()]);
    let (live, events) =
        a.db.subscribe_channel("items", &Query::default(), Read::Count)
            .expect("subscribes");
    drop(events);
    insert(&mut a, "tea", "Green tea", 2.0);
    assert!(!a.db.unsubscribe(live), "ended by the dropped receiver");
}

#[test]
fn slow_query_warnings_come_once_per_subscription() {
    let mut a = open(b'A', &[v1()]);
    let warnings = Arc::new(Mutex::new(0));
    let count = Arc::clone(&warnings);
    a.db.set_query_options(QueryOptions {
        development: true,
        on_slow_query: Some(Box::new(move |_| *count.lock().expect("lock") += 1)),
        ..QueryOptions::default()
    });
    let (_, events) =
        a.db.subscribe_channel(
            "items",
            &query(&json!({ "where": { "name": "tea" } })),
            Read::Find,
        )
        .expect("subscribes");
    insert(&mut a, "tea", "tea", 1.0);
    insert(&mut a, "cup", "cup", 1.0);
    assert_eq!(drain(&events).len(), 2);
    assert_eq!(*warnings.lock().expect("lock"), 1);
}

#[test]
fn a_custom_rule_registered_later_updates_live_queries() {
    let custom = items(
        1,
        &json!({ "price": { "type": "number", "conflicts": "custom:max" } }),
        &json!([]),
    );
    let mut a = open(b'A', std::slice::from_ref(&custom));
    let mut b = open(b'B', std::slice::from_ref(&custom));
    insert(&mut a, "tea", "Green tea", 2.0);
    sync(&mut a, &mut b);
    a.db.update("items", "tea", &record(&json!({ "price": 3.0 })))
        .expect("updates");
    b.db.update("items", "tea", &record(&json!({ "price": 4.0 })))
        .expect("updates");
    sync(&mut a, &mut b);
    let (_, events) =
        a.db.subscribe_channel(
            "items",
            &query(&json!({ "hasConflicts": true })),
            Read::Count,
        )
        .expect("subscribes");
    assert!(
        matches!(&drain(&events)[..], [LiveEvent::Update(u)] if u.result == LiveResult::Count(1)),
        "unregistered, the rule keeps both"
    );
    a.db.register_rule("max", |input| {
        let best = input
            .versions
            .iter()
            .filter_map(|v| match &v.value {
                Value::Number(n) => Some(*n),
                _ => None,
            })
            .fold(f64::MIN, f64::max);
        Ok(Value::Number(best))
    })
    .expect("registers");
    assert!(matches!(
        &drain(&events)[..],
        [LiveEvent::Update(u)] if u.result == LiveResult::Count(0)
    ));
}

/// A local update joins the open delete it did not see before. Under a newer `onDelete` it can
/// remove the record, so it can change a result even through a field the query does not read.
#[test]
fn a_local_update_that_removes_a_record_gives_an_update() {
    let schema = |version: u32, on_delete: &str| {
        Schema::from_json(&json!({ "version": version, "collections": { "items": {
            "primaryKey": "id", "onDelete": on_delete, "fields": {
                "id": { "type": "string" }, "name": { "type": "string" },
                "price": { "type": "number" }
            } } } }))
        .expect("the schema")
    };
    let v1 = schema(1, "editWins");
    let v2 = schema(2, "deleteWins");
    let mut a = open(b'A', std::slice::from_ref(&v1));
    let mut b = open(b'B', std::slice::from_ref(&v1));
    insert(&mut a, "r1", "Tea", 1.0);
    sync(&mut a, &mut b);
    a.db.delete("items", "r1").expect("deletes");
    b.db.update("items", "r1", &record(&json!({ "name": "Black tea" })))
        .expect("updates");
    sync(&mut a, &mut b);
    assert!(
        b.db.get("items", "r1").expect("reads").is_some(),
        "the edit wins"
    );
    b.db.migrate(&[v1, v2]).expect("moves to version 2");
    let (_, count) =
        b.db.subscribe_channel("items", &Query::default(), Read::Count)
            .expect("subscribes");
    let (_, named) =
        b.db.subscribe_channel(
            "items",
            &query(&json!({ "where": { "name": "Black tea" }, "select": ["name"] })),
            Read::Find,
        )
        .expect("subscribes");
    drain(&count);
    drain(&named);
    b.db.update("items", "r1", &record(&json!({ "price": 2.0 })))
        .expect("updates");
    assert_eq!(
        b.db.count("items", &Query::default()).expect("counts"),
        0,
        "under deleteWins the open delete wins"
    );
    let got = drain(&count);
    assert!(matches!(&got[..], [LiveEvent::Update(u)] if u.result == LiveResult::Count(0)));
    assert_eq!(keys(&drain(&named)[0]), Vec::<String>::new());
}

#[test]
fn a_panicking_callback_ends_only_its_own_subscription() {
    let mut a = open(b'A', &[v1()]);
    let panicking =
        a.db.subscribe("items", &Query::default(), Read::Count, |event| {
            if matches!(&event, LiveEvent::Update(u) if u.result == LiveResult::Count(1)) {
                panic!("a callback that fails");
            }
        })
        .expect("subscribes");
    let (_, events) =
        a.db.subscribe_channel("items", &Query::default(), Read::Count)
            .expect("subscribes");
    drain(&events);
    insert(&mut a, "tea", "Green tea", 2.0);
    assert!(!a.db.unsubscribe(panicking), "ended by its panic");
    insert(&mut a, "cup", "Cup", 1.0);
    let got = drain(&events);
    assert_eq!(got.len(), 2, "the other subscription goes on");
}

#[test]
fn turning_on_require_index_ends_a_live_query_with_no_usable_index() {
    let mut a = open(b'A', &[v1()]);
    let (_, events) =
        a.db.subscribe_channel(
            "items",
            &query(&json!({ "where": { "name": "tea" } })),
            Read::Count,
        )
        .expect("subscribes");
    drain(&events);
    a.db.set_query_options(QueryOptions {
        require_index: true,
        ..QueryOptions::default()
    });
    insert(&mut a, "tea", "tea", 1.0);
    assert!(matches!(
        &drain(&events)[..],
        [LiveEvent::Ended(e)] if e.kind() == ErrorKind::NoIndex
    ));
}
