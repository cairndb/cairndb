//! Devices at different schema versions, one of which sends a wrong value for a field the
//! newer version removed.

use sha2::{Digest, Sha256};

use super::*;

/// The schema versions of an app whose second version renamed `name` by a migration step.
fn renamed() -> Vec<Schema> {
    let second = Schema::from_json(&json!({
        "version": 2,
        "collections": { "items": {
            "primaryKey": "id",
            "attachments": true,
            "fields": {
                "id": { "type": "string" },
                "title": { "type": "string" }
            },
            "migrate": [{ "from": ["name"], "set": { "title": { "copy": "name" } } }]
        } }
    }))
    .unwrap();
    vec![schema(), second]
}

fn values(key: &str, name: &str) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("id".to_owned(), Value::from(key)),
        ("name".to_owned(), Value::from(name)),
    ])
}

/// C, at version 1, sends a number as the text of `name`. A and B, at version 2, whose step
/// reads that field, refuse it and go on: what each of them writes still reaches the other,
/// also after both open their files again.
#[test]
fn a_wrong_value_of_a_removed_field_does_not_stop_sync() {
    let mut world = World::new(options());
    let (a, b, c) = (world.add('A'), world.add('B'), world.add('C'));
    world.create(a);
    world.pair(a, b, CodeKind::Scanned, false);
    world.pair(a, c, CodeKind::Scanned, false);
    world.write(a, 3);
    let now = world.now;
    world.devices[c]
        .db()
        .insert("items", &values("c", "ok"))
        .unwrap();
    host!(world, c, |h, db| h.local_writes(db, now)).unwrap();
    world.settle();
    for at in [a, b] {
        world.devices[at].schemas = renamed();
        world.restart(at);
    }
    world.settle();

    // C's next write, changed in its file before its host seals it.
    let db = world.devices[c].db();
    let before = db.version_vector().unwrap();
    let change = BTreeMap::from([("name".to_owned(), Value::from("zz"))]);
    db.update("items", "c", &change).unwrap();
    let mut entry = db.entries_since(&before).unwrap()[0].as_bytes().to_vec();
    let (text, number) = ([0x62, b'z', b'z'], [0x19, 0x12, 0x34]);
    let place = entry.windows(3).position(|part| part == text).unwrap();
    entry[place..place + 3].copy_from_slice(&number);
    world.reopen(c, |dir| {
        let conn = rusqlite::Connection::open(dir.join("db.cairn")).unwrap();
        let changed = conn
            .execute(
                "UPDATE cairn_changes SET value = ?1 WHERE value = ?2",
                [number, text],
            )
            .unwrap();
        assert_eq!(changed, 1);
        conn.execute(
            "UPDATE cairn_transactions SET digest = ?1
             WHERE txn = (SELECT max(txn) FROM cairn_transactions)",
            [Sha256::digest(&entry).to_vec()],
        )
        .unwrap();
    });
    host!(world, c, |h, db| h.start(db, now)).unwrap();

    let write = |world: &mut World, at: usize, key: &str| {
        let record = BTreeMap::from([
            ("id".to_owned(), Value::from(key)),
            ("title".to_owned(), Value::from(key)),
        ]);
        world.devices[at].db().insert("items", &record).unwrap();
        let now = world.now;
        host!(world, at, |h, db| h.local_writes(db, now)).unwrap();
    };
    write(&mut world, a, "from a");
    write(&mut world, b, "from b");
    for _ in 0..30 {
        world.turn();
        world.second();
    }
    let sealed = world.devices[c].db().version_vector().unwrap();
    let c_id = world.devices[c].db().device_id();
    for round in ["first", "second"] {
        assert_same_records(&world, &[a, b]);
        for at in [a, b] {
            let db = world.devices[at].db();
            for key in ["from a", "from b"] {
                assert!(db.get("items", key).unwrap().is_some(), "{round}: {key}");
            }
            let held = db.get("items", "c").unwrap().unwrap();
            assert_eq!(held.values["title"], Value::from("ok"), "{round}");
            assert_eq!(db.version_vector().unwrap()[&c_id], sealed[&c_id] - 1);
            db.check_derived_tables().unwrap();
        }
        world.restart(a);
        world.restart(b);
        for _ in 0..30 {
            world.turn();
            world.second();
        }
    }
}
