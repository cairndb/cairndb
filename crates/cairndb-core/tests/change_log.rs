//! The change log that writes leave (`spec/storage.md` section 5): each transaction as the spec
//! lays it out, a clock that never goes back, derived tables equal to the log, and the size
//! limit of a transaction.

#![allow(
    clippy::too_many_lines,
    clippy::type_complexity,
    reason = "tests read whole log rows and check many cases in a row"
)]

use std::sync::Arc;

use cairndb_core::{Database, ErrorKind, Location, Platform, TestPlatform, Value};
use serde_json::json;
use sha2::{Digest, Sha256};

mod support;

use support::every_type::{items_schema, open_full, values};
use support::{record, schema, sql, temp_file};

/// The change log of one transaction, checked byte by byte against `spec/storage.md`.
#[test]
fn the_log_holds_each_transaction_as_the_spec_lays_it_out() {
    let path = temp_file("log");
    let platform = Arc::new(TestPlatform::new(5_000, 1));
    let s = schema(
        &json!({ "version": 1, "collections": { "c": { "primaryKey": "id", "fields": {
        "id": { "type": "string" }, "n": { "type": "number" }, "k": { "type": "counter" } } } } }),
    );
    let mut db = Database::open(
        Location::File(&path),
        "test",
        &[s],
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    let device = db.device_id();
    db.write(|tx| {
        tx.insert("c", &record(&json!({ "id": "r1", "n": 1.5 })))?;
        tx.add("c", "r1", "k", &Value::Integer(-2))?;
        Ok(())
    })
    .unwrap();
    db.close().unwrap();

    let conn = sql(&path);
    let (first, last, saw, version, hash, digest): (i64, i64, Vec<u8>, i64, Vec<u8>, Vec<u8>) =
        conn.query_row(
            "SELECT first, last, saw, schema, hash, digest FROM cairn_transactions",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!((first, last, version), (1, 2, 1));
    assert_eq!(
        saw,
        [0xa0],
        "a device that holds no other device's writes saw nothing"
    );
    let canonical = r#"{"collections":{"c":{"fields":{"id":{"type":"string"},"k":{"required":false,"rule":"counter","scale":0,"type":"counter"},"n":{"required":false,"rule":"keepBoth","type":"number"}},"onDelete":"keepBoth","primaryKey":"id"}},"version":1}"#;
    assert_eq!(hash, Sha256::digest(canonical.as_bytes()).to_vec());
    let writes: Vec<(i64, i64, i64, i64, i64, String, i64)> = conn
        .prepare("SELECT number, wall, count, kind, collection, key, onDelete FROM cairn_writes ORDER BY number")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        writes,
        [
            (1, 5_000, 0, 1, 1, "r1".into(), 1),
            (2, 5_000, 1, 2, 1, "r1".into(), 1)
        ]
    );
    let changes: Vec<(i64, i64, i64, Option<i64>, Vec<u8>)> = conn
        .prepare("SELECT number, field, op, rule, value FROM cairn_changes ORDER BY number, field")
        .unwrap()
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    // Field ids: id 1, k 2, n 3. The insert has no change for a counter starting at 0.
    assert_eq!(
        changes,
        [
            (1, 3, 1, Some(1), vec![0xf9, 0x3e, 0x00]),
            (2, 2, 2, None, vec![0x21])
        ]
    );

    // The canonical encoding, built by hand: [device, first, saw, schema, hash, writes].
    let mut body = vec![0x86, 0x50];
    body.extend_from_slice(&device);
    body.extend_from_slice(&[0x01, 0xa0, 0x01, 0x58, 0x20]);
    body.extend_from_slice(&hash);
    body.push(0x82);
    // [wall, count, kind, collection, key, onDelete, changes]; 5000 is 0x19 0x13 0x88.
    body.extend_from_slice(&[
        0x87, 0x19, 0x13, 0x88, 0x00, 0x01, 0x01, 0x62, b'r', b'1', 0x01, 0x81,
    ]);
    body.extend_from_slice(&[0x84, 0x03, 0x01, 0x68]);
    body.extend_from_slice(b"keepBoth");
    body.extend_from_slice(&[0xf9, 0x3e, 0x00]);
    body.extend_from_slice(&[
        0x87, 0x19, 0x13, 0x88, 0x01, 0x02, 0x01, 0x62, b'r', b'1', 0x01, 0x81,
    ]);
    body.extend_from_slice(&[0x84, 0x02, 0x02, 0xf6, 0x21]);
    assert_eq!(digest, Sha256::digest(&body).to_vec());

    let held: i64 = conn
        .query_row(
            "SELECT held FROM cairn_devices WHERE id = ?1",
            [device.to_vec()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(held, 2);
    assert_eq!(platform.load_write_number(&device).unwrap(), Some(2));
    let total: Vec<u8> = conn
        .query_row("SELECT f2 FROM cairn_c1", [], |r| r.get(0))
        .unwrap();
    let mut expected = (-2i128).to_be_bytes();
    expected[0] ^= 0x80;
    assert_eq!(total, expected);
}

#[test]
fn the_clock_never_goes_back() {
    let path = temp_file("clock");
    let platform = Arc::new(TestPlatform::new(5_000, 1));
    let s = items_schema(1, &json!({ "id": { "type": "string" } }));
    let mut db = Database::open(
        Location::File(&path),
        "test",
        std::slice::from_ref(&s),
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    db.insert("items", &record(&json!({ "id": "a" }))).unwrap();
    platform.set_time(4_000);
    db.insert("items", &record(&json!({ "id": "b" }))).unwrap();
    db.close().unwrap();
    let mut db = Database::open(
        Location::File(&path),
        "test",
        &[s],
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    db.insert("items", &record(&json!({ "id": "c" }))).unwrap();
    platform.set_time(6_000);
    db.insert("items", &record(&json!({ "id": "d" }))).unwrap();
    db.close().unwrap();
    let readings: Vec<(i64, i64)> = sql(&path)
        .prepare("SELECT wall, count FROM cairn_writes ORDER BY number")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(readings, [(5_000, 0), (5_000, 1), (5_000, 2), (6_000, 0)]);
}

/// Random transactions over every type, some failing part way; after each the record tables
/// must equal what the log gives, and a failed transaction must change nothing.
#[test]
fn random_transactions_keep_the_tables_equal_to_the_log() {
    let (mut db, platform) = open_full();
    let mut state: u64 = 0x5eed;
    let mut next = |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };
    let keys = ["a", "b", "c", "d"];
    let mut committed = 0;
    for round in 0..400 {
        platform.set_time(1_000 + i64::try_from(next(50)).unwrap() * 10);
        let writes: Vec<(u64, &str, u64)> = (0..=next(3))
            .map(|_| (next(9), keys[usize::try_from(next(4)).unwrap()], next(1000)))
            .collect();
        let before: Vec<_> = keys.iter().map(|k| values(&db, k)).collect();
        let result = db.write(|tx| {
            for &(op, key, n) in &writes {
                let n = i64::try_from(n).unwrap();
                match op {
                    0 => tx
                        .insert(
                            "items",
                            &record(&json!({ "id": key, "name": format!("n{n}"), "stock": n,
                        "tags": [format!("t{}", n % 3)], "address": { "city": "x" } })),
                        )
                        .map(|_| ()),
                    1 => tx.update(
                        "items",
                        key,
                        &record(&json!({ "name": format!("u{n}"), "price": f64::from(i32::try_from(n).unwrap()) / 4.0 })),
                    ),
                    2 => tx.update(
                        "items",
                        key,
                        &record(&json!({ "qty": null, "address.geo.lat": n })),
                    ),
                    3 => tx.delete("items", key),
                    4 => tx.add("items", key, "stock", &Value::Integer(n - 500)),
                    5 => tx.add(
                        "items",
                        key,
                        "money",
                        &Value::from(format!("{}.{:02}", n / 100, n % 100)),
                    ),
                    6 => tx.set_add("items", key, "tags", &Value::from(format!("t{}", n % 5))),
                    7 => tx.set_remove("items", key, "tags", &Value::from(format!("t{}", n % 5))),
                    _ => tx.update(
                        "items",
                        key,
                        &record(&json!({ "list": [n, n % 7], "ok": n % 2 == 0 })),
                    ),
                }?;
            }
            Ok(())
        });
        let after: Vec<_> = keys.iter().map(|k| values(&db, k)).collect();
        match result {
            Ok(()) => committed += 1,
            Err(e) => {
                assert!(
                    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::Exists),
                    "round {round}: {e}"
                );
                assert_eq!(
                    before, after,
                    "round {round}: a failed transaction changed records"
                );
            }
        }
        db.check_derived_tables()
            .unwrap_or_else(|e| panic!("round {round}: {e}"));
    }
    assert!(committed > 100, "only {committed} transactions committed");
}

#[test]
fn a_transaction_larger_than_other_devices_take_in_is_refused_when_written() {
    let (mut db, platform) = open_full();
    let device = db.device_id();
    // Five names of 1 MiB each: every value fits its field, the transaction does not fit.
    let big = "x".repeat(1 << 20);
    let error = db
        .write(|tx| {
            for n in 0..5 {
                tx.insert(
                    "items",
                    &record(&json!({ "id": format!("r{n}"), "name": big })),
                )?;
            }
            Ok(())
        })
        .expect_err("too large");
    assert_eq!(error.kind(), ErrorKind::InvalidValue);
    assert!(values(&db, "r0").is_none());
    // Nothing of it was recorded: the next write keeps the device id and its numbers.
    db.insert("items", &record(&json!({ "id": "small", "name": "Tea" })))
        .expect("inserts");
    assert_eq!(db.device_id(), device);
    assert_eq!(platform.load_write_number(&device).expect("reads"), Some(1));
    // Three of them fit.
    db.write(|tx| {
        for n in 0..3 {
            tx.insert(
                "items",
                &record(&json!({ "id": format!("r{n}"), "name": big })),
            )?;
        }
        Ok(())
    })
    .expect("fits");
}
