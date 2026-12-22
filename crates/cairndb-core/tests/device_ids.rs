//! Device ids: a file database keeps its id, copies of one file on one machine move to a new
//! id, several databases open at once each have their own, and a write number that cannot be
//! recorded rolls its transaction back (`spec/storage.md` section 4.5).

#![allow(
    clippy::too_many_lines,
    clippy::type_complexity,
    reason = "tests read whole log rows and check many cases in a row"
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use cairndb_core::{Database, Decimal, ErrorKind, Location, Platform, TestPlatform, Value};
use serde_json::json;

mod support;

use support::every_type::{full_fields, items_schema, values};
use support::shop::{open_with, sync, v1};
use support::{kind, record, sql, temp_dir, temp_file};

#[test]
fn copies_of_one_file_on_one_machine_move_to_a_new_id() {
    let dir = temp_dir("copies");
    let first = dir.join("a.sqlite");
    let second = dir.join("b.sqlite");
    let platform = Arc::new(TestPlatform::new(1_000, 3));
    let mut a = open_with(&platform, Location::File(&first));
    a.insert("items", &record(&json!({ "id": "one", "name": "One" })))
        .unwrap();
    a.close().unwrap();
    std::fs::copy(&first, &second).unwrap();
    let mut a = open_with(&platform, Location::File(&first));
    let mut b = open_with(&platform, Location::File(&second));
    // Both copies pass the check at opening: the record holds their `held`.
    assert_eq!(a.device_id(), b.device_id());
    let shared = a.device_id();
    a.insert("items", &record(&json!({ "id": "two", "name": "Two" })))
        .unwrap();
    // B's transaction finds the record changed and moves to a new id before it commits.
    b.write(|tx| {
        tx.insert("items", &record(&json!({ "id": "three", "name": "Three" })))?;
        tx.add("items", "one", "stock", &Value::Integer(5))?;
        Ok(())
    })
    .unwrap();
    assert_eq!(a.device_id(), shared);
    assert_ne!(b.device_id(), shared);
    assert_eq!(b.version_vector().unwrap()[&b.device_id()], 2);
    assert_eq!(platform.load_write_number(&b.device_id()).unwrap(), Some(2));
    b.check_derived_tables().unwrap();
    // The two copies exchange their writes with no reused write id.
    sync(&a, &mut b);
    sync(&b, &mut a);
    for db in [&a, &b] {
        for key in ["one", "two", "three"] {
            assert!(db.get("items", key).unwrap().is_some(), "{key}");
        }
        assert_eq!(
            db.get("items", "one").unwrap().unwrap().values["stock"],
            Value::Decimal(cairndb_core::Decimal::new(5, 0).unwrap())
        );
        db.check_derived_tables().unwrap();
    }
    assert_eq!(a.version_vector().unwrap(), b.version_vector().unwrap());
    // B goes on under its new id.
    b.insert("items", &record(&json!({ "id": "four", "name": "Four" })))
        .unwrap();
    assert_eq!(b.version_vector().unwrap()[&b.device_id()], 3);
    sync(&b, &mut a);
}

#[test]
fn several_databases_open_at_once_each_with_its_own_id() {
    let dir = temp_dir("several");
    let platform = Arc::new(TestPlatform::new(1_000, 4));
    let mut one = open_with(&platform, Location::File(&dir.join("one.sqlite")));
    let mut two = open_with(&platform, Location::File(&dir.join("two.sqlite")));
    let three = open_with(&platform, Location::Memory);
    assert_ne!(one.device_id(), two.device_id());
    assert_ne!(two.device_id(), three.device_id());
    one.insert("items", &record(&json!({ "id": "a", "name": "A" })))
        .unwrap();
    two.insert("items", &record(&json!({ "id": "b", "name": "B" })))
        .unwrap();
    assert!(one.get("items", "b").unwrap().is_none());
    assert!(two.get("items", "a").unwrap().is_none());
    // One file is open once at a time.
    let again = Database::open(
        Location::File(&dir.join("one.sqlite")),
        "test",
        &[v1()],
        Box::new(Arc::clone(&platform)),
    );
    assert_eq!(kind(again), ErrorKind::DatabaseLocked);
    one.close().unwrap();
    let one = open_with(&platform, Location::File(&dir.join("one.sqlite")));
    assert!(one.get("items", "a").unwrap().is_some());
}

#[test]
fn a_file_database_reopens_with_its_data_and_device() {
    let path = temp_file("reopen");
    let platform = Arc::new(TestPlatform::new(1_000, 1));
    let schemas = [items_schema(1, &full_fields())];
    let mut db = Database::open(
        Location::File(&path),
        "test",
        &schemas,
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    let device = db.device_id();
    db.insert("items", &record(&json!({ "id": "r1", "name": "Tea" })))
        .unwrap();
    db.close().unwrap();
    let mut db = Database::open(
        Location::File(&path),
        "test",
        &schemas,
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    assert_eq!(db.device_id(), device);
    assert_eq!(values(&db, "r1").unwrap()["name"], Value::from("Tea"));
    db.insert("items", &record(&json!({ "id": "r2", "name": "Coffee" })))
        .unwrap();
    assert_eq!(db.version_vector().unwrap(), BTreeMap::from([(device, 2)]));
    db.close().unwrap();
    let journal: String = sql(&path)
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(journal, "wal");
}

#[test]
fn a_copied_database_takes_a_new_device_id() {
    let path = temp_file("copied");
    let platform = Arc::new(TestPlatform::new(1_000, 1));
    let schemas = [items_schema(
        1,
        &json!({ "id": { "type": "string" }, "n": { "type": "counter" } }),
    )];
    let mut db = Database::open(
        Location::File(&path),
        "test",
        &schemas,
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    let old = db.device_id();
    db.insert("items", &record(&json!({ "id": "r1", "n": 2 })))
        .unwrap();
    db.close().unwrap();
    // On the machine it was copied to there is no record of the device's write numbers.
    platform.forget_write_numbers();
    let mut db = Database::open(
        Location::File(&path),
        "test",
        &schemas,
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    let new = db.device_id();
    assert_ne!(new, old);
    db.add("items", "r1", "n", &Value::Integer(3)).unwrap();
    assert_eq!(
        db.version_vector().unwrap(),
        BTreeMap::from([(old, 1), (new, 1)])
    );
    assert_eq!(
        values(&db, "r1").unwrap()["n"],
        Value::Decimal(Decimal::new(5, 0).unwrap())
    );
    db.check_derived_tables().unwrap();
    db.close().unwrap();
    // A record ahead of the file (a crash between recording and committing) also counts.
    platform.store_write_number(&new, 9).unwrap();
    let db = Database::open(
        Location::File(&path),
        "test",
        &schemas,
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    assert_ne!(db.device_id(), new);
    db.close().unwrap();
    let txn_saw: Vec<u8> = sql(&path)
        .query_row(
            "SELECT saw FROM cairn_transactions
             WHERE first = 1 AND dev = (SELECT dev FROM cairn_devices WHERE id = ?1)",
            [new.to_vec()],
            |r| r.get(0),
        )
        .unwrap();
    let mut expected = vec![0xa1, 0x50];
    expected.extend_from_slice(&old);
    expected.push(0x01);
    assert_eq!(
        txn_saw, expected,
        "the new device's first transaction saw the old id's write"
    );
}

#[test]
fn a_write_number_that_cannot_be_recorded_rolls_the_transaction_back() {
    let schemas = [items_schema(1, &json!({ "id": { "type": "string" } }))];
    let mut db = Database::open(
        Location::Memory,
        "test",
        &schemas,
        Box::new(FailingPlatform(TestPlatform::new(0, 1))),
    )
    .unwrap();
    assert_eq!(
        kind(db.insert("items", &record(&json!({ "id": "r1" })))),
        ErrorKind::Storage
    );
    assert_eq!(values(&db, "r1"), None);
    assert!(db.version_vector().unwrap().is_empty());
}

struct FailingPlatform(TestPlatform);

impl Platform for FailingPlatform {
    fn now(&self) -> i64 {
        self.0.now()
    }
    fn fill_random(&self, bytes: &mut [u8]) -> cairndb_core::Result<()> {
        self.0.fill_random(bytes)
    }
    fn load_write_number(
        &self,
        device: &cairndb_core::DeviceId,
    ) -> cairndb_core::Result<Option<u64>> {
        self.0.load_write_number(device)
    }
    fn store_write_number(
        &self,
        device: &cairndb_core::DeviceId,
        number: u64,
    ) -> cairndb_core::Result<()> {
        if number > 0 {
            return Err(cairndb_core::Error::new(
                ErrorKind::Storage,
                "the disk is full",
            ));
        }
        self.0.store_write_number(device, number)
    }
    fn compare_and_set_write_number(
        &self,
        device: &cairndb_core::DeviceId,
        expected: u64,
        number: u64,
    ) -> cairndb_core::Result<bool> {
        if number > 0 {
            return Err(cairndb_core::Error::new(
                ErrorKind::Storage,
                "the disk is full",
            ));
        }
        self.0
            .compare_and_set_write_number(device, expected, number)
    }
    fn create_write_number(
        &self,
        device: &cairndb_core::DeviceId,
        number: u64,
    ) -> cairndb_core::Result<bool> {
        if number > 0 {
            return Err(cairndb_core::Error::new(
                ErrorKind::Storage,
                "the disk is full",
            ));
        }
        self.0.create_write_number(device, number)
    }
    fn remove_file(&self, path: &std::path::Path) -> cairndb_core::Result<()> {
        self.0.remove_file(path)
    }
    fn file_exists(&self, path: &std::path::Path) -> cairndb_core::Result<bool> {
        self.0.file_exists(path)
    }
}
