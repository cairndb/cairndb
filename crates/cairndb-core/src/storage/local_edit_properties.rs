//! Property test of the local edit shortcut (`spec/storage.md` section 9.1,
//! [`crate::storage::derived::local_edit`]), also as received writes take it
//! ([`crate::storage::derived::received_edit`]): random local writes, writes received from other
//! devices, conflicts, deletes, transactions of several writes, a local-only collection and schema
//! moves, on 2 or 3 devices; at the end of some cases, entries with a forged `saw`. After every
//! step, every device's derived tables must equal what its log gives (`spec/storage.md` section
//! 9.3). In debug builds the shortcut also checks itself against the full computation after each
//! write it makes.
//!
//! The number of cases and the seed come from `CAIRNDB_LOCAL_EDIT_CASES` (default 1000) and
//! `CAIRNDB_LOCAL_EDIT_SEED` (default a fixed seed). A failing case prints its own seed;
//! `CAIRNDB_LOCAL_EDIT_CASE=<seed>` runs that case alone.

use crate::test_random as random;

use random::Random;
use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::json;

use crate::{Database, Entry, ErrorKind, Location, Schema, TestPlatform, Value};

const KEYS: [&str; 2] = ["k1", "k2"];
const NAMES: [&str; 3] = ["Tea", "Coffee", "Cocoa"];
const TAGS: [&str; 3] = ["a", "b", "c"];
const COLLECTIONS: [&str; 2] = ["items", "drafts"];

/// Four schema versions without migration steps. Version 2 adds `colour` with a default, makes
/// `name` `lastWins` and changes `onDelete`; version 3 removes `meta` and its `note`, changes the
/// default of `colour` and makes `price` `keepBoth`; version 4 only removes `level`, so the move
/// computes no record again and conflicts of `level` stay until a record is.
fn schemas(on_delete: [&str; 4]) -> Vec<Schema> {
    let collection = |version: u32, on_delete: &str| {
        let mut fields = json!({
            "id": { "type": "string" },
            "name": { "type": "string", "conflicts": if version >= 2 { "lastWins" } else { "keepBoth" } },
            "price": { "type": "number", "conflicts": if version >= 3 { "keepBoth" } else { "lastWins" } },
            "level": { "type": "integer" },
            "stock": { "type": "counter" },
            "tags": { "type": "array", "items": "string", "conflicts": "set" },
            "meta": { "type": "object", "fields": { "note": { "type": "string" } } }
        });
        if version >= 2 {
            fields["colour"] =
                json!({ "type": "string", "default": if version >= 3 { "blue" } else { "red" } });
        }
        if version >= 3 {
            fields.as_object_mut().expect("an object").remove("meta");
        }
        if version >= 4 {
            fields.as_object_mut().expect("an object").remove("level");
        }
        json!({ "primaryKey": "id", "onDelete": on_delete, "history": "forever", "fields": fields })
    };
    (1..=4u32)
        .map(|version| {
            let on_delete = on_delete[version as usize - 1];
            let mut drafts = collection(version, on_delete);
            drafts["local"] = json!(true);
            Schema::from_json(&json!({
                "version": version,
                "collections": { "items": collection(version, on_delete), "drafts": drafts }
            }))
            .expect("the schema is valid")
        })
        .collect()
}

struct Device {
    db: Database,
    platform: Arc<TestPlatform>,
    version: usize,
}

fn open(index: usize, schemas: &[Schema], version: usize) -> Device {
    let letter = b"ABC"[index];
    let platform = Arc::new(TestPlatform::new(0, index as u64 + 1).with_device_byte(letter));
    let db = Database::open(
        Location::Memory,
        "test",
        &schemas[..version],
        Box::new(Arc::clone(&platform)),
    )
    .expect("opens");
    Device {
        db,
        platform,
        version,
    }
}

fn values(pairs: &[(&str, Value)]) -> BTreeMap<String, Value> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), v.clone()))
        .collect()
}

fn maybe_name(random: &mut Random) -> Value {
    if random.chance(15) {
        Value::Null
    } else {
        Value::from(*random.pick(&NAMES))
    }
}

/// A random update of value fields that version `version` has.
fn field_update(random: &mut Random, version: usize, level: i64) -> BTreeMap<String, Value> {
    match random.below(if version >= 2 { 5 } else { 4 }) {
        0 => values(&[("name", maybe_name(random))]),
        1 => values(&[("price", Value::Integer(level))]),
        2 if version < 4 => values(&[
            ("level", Value::Integer(level)),
            ("name", maybe_name(random)),
        ]),
        2 => values(&[
            ("price", Value::Integer(level)),
            ("name", maybe_name(random)),
        ]),
        3 if version < 3 => values(&[("meta.note", maybe_name(random))]),
        3 if version < 4 => values(&[("level", Value::Null)]),
        3 => values(&[("name", Value::Null)]),
        _ => values(&[("colour", maybe_name(random))]),
    }
}

/// One random write, or a transaction of two. It may fail with an error a real app can meet;
/// a failed write writes nothing.
///
/// With `rare_deletes`, records are seldom deleted, so more edits meet records in conflict: the
/// shortcut never runs for a record with a delete write.
fn random_write(
    random: &mut Random,
    device: &mut Device,
    collection: &str,
    key: &str,
    rare_deletes: bool,
) {
    let version = device.version;
    let db = &mut device.db;
    let level = i64::try_from(random.below(5)).expect("small");
    let exists = db.get(collection, key).expect("reads").is_some();
    let choice = if exists {
        if random.below(if rare_deletes { 80 } else { 14 }) == 0 {
            5
        } else if rare_deletes {
            *random.pick(&[2, 3, 4, 6, 7, 8, 10, 13])
        } else {
            *random.pick(&[2, 3, 4, 6, 7, 8, 9, 10, 11, 12, 13])
        }
    } else if random.chance(70) {
        0
    } else {
        2 + random.below(12)
    };
    let update = |random: &mut Random| field_update(random, version, level);
    let resolvable: &[&str] = if version < 4 {
        &["name", "price", "level"]
    } else {
        &["name", "price"]
    };
    let result = match choice {
        0 | 1 => db
            .insert(
                collection,
                &values(&[
                    ("id", Value::from(key)),
                    ("name", maybe_name(random)),
                    ("price", Value::Integer(level)),
                    ("stock", Value::Integer(level)),
                    ("tags", Value::Array(vec![Value::from(*random.pick(&TAGS))])),
                ]),
            )
            .map(|_| ()),
        2 | 3 => {
            let update = update(random);
            db.update(collection, key, &update)
        }
        4 => db.add(collection, key, "stock", &Value::Integer(level - 2)),
        5 => db.delete(collection, key),
        6 => db.set_add(collection, key, "tags", &Value::from(*random.pick(&TAGS))),
        7 => db.set_remove(collection, key, "tags", &Value::from(*random.pick(&TAGS))),
        8 => {
            let field = *random.pick(resolvable);
            db.resolve(collection, key, field, &Value::Integer(level))
                .or_else(|e| {
                    if e.kind() == ErrorKind::InvalidValue {
                        db.resolve(collection, key, field, &maybe_name(random))
                    } else {
                        Err(e)
                    }
                })
        }
        9 => db.resolve_delete(collection, key, random.chance(50)),
        10 => {
            // Two edits in one transaction: the second is checked against the first.
            let first = update(random);
            let second = update(random);
            let amount = Value::Integer(level);
            db.write(|tx| {
                tx.update(collection, key, &first)?;
                tx.add(collection, key, "stock", &amount)?;
                tx.update(collection, key, &second)
            })
        }
        11 => {
            // An edit, then a delete, in one transaction.
            let update = update(random);
            db.write(|tx| {
                tx.update(collection, key, &update)?;
                tx.delete(collection, key)
            })
        }
        13 => {
            // An upsert: an update where the record exists.
            let record = values(&[("id", Value::from(key)), ("name", maybe_name(random))]);
            db.upsert(collection, &record).map(|_| ())
        }
        _ => {
            // An insert and edits of it in one transaction, where there is no record.
            let update = update(random);
            let amount = Value::Integer(level + 1);
            db.write(|tx| {
                tx.insert(
                    collection,
                    &values(&[("id", Value::from(key)), ("price", Value::Integer(level))]),
                )?;
                tx.update(collection, key, &update)?;
                tx.add(collection, key, "stock", &amount)
            })
        }
    };
    if let Err(e) = result {
        assert!(
            matches!(
                e.kind(),
                ErrorKind::Exists | ErrorKind::NotFound | ErrorKind::NoConflict
            ),
            "unexpected error {e}"
        );
    }
}

/// Sends some of the entries `from` holds that `to` lacks, in a random order. Returns how many
/// received writes took the shortcut.
fn random_send(random: &mut Random, devices: &mut [Device], from: usize, to: usize) -> u64 {
    let vector = if random.chance(20) {
        BTreeMap::new()
    } else {
        devices[to].db.version_vector().expect("a vector")
    };
    let mut entries = devices[from].db.entries_since(&vector).expect("entries");
    random.shuffle(&mut entries);
    if random.chance(50) {
        let keep = random.below(entries.len() + 1);
        entries.truncate(keep);
    }
    let before = devices[to].db.received_edits.get();
    let report = devices[to].db.apply(&entries).expect("applies");
    assert!(report.refused.is_empty(), "refused: {report:?}");
    devices[to].db.received_edits.get() - before
}

/// A random `saw` another device could send `to`: some of the devices `to` holds writes of, by
/// id, each with a number from 1 to what `to` holds of it, never its local id. It may claim
/// writes the sender never held, or leave out writes it saw.
fn random_saw(random: &mut Random, to: &Device) -> BTreeMap<crate::DeviceId, u64> {
    let devices: Vec<(Vec<u8>, i64)> = to
        .db
        .conn
        .prepare("SELECT id, held FROM cairn_devices WHERE held > 0 ORDER BY dev")
        .expect("prepares")
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("reads")
        .collect::<rusqlite::Result<_>>()
        .expect("reads");
    let mut saw = BTreeMap::new();
    for (id, held) in devices {
        if id.as_slice() == to.db.local.id.as_slice() || !random.chance(60) {
            continue;
        }
        let held = usize::try_from(held).expect("positive");
        let id: crate::DeviceId = id.try_into().expect("16 bytes");
        saw.insert(id, 1 + random.below(held) as u64);
    }
    saw
}

/// Sends `to` the entries `from` holds that it lacks, some of them with a forged `saw`
/// ([`random_saw`]), which the sender's own `saw` check (`decode`) leaves without the sender.
/// Such an entry takes in a transaction the sender never made, so it ends a case: `from` could
/// never send `to` that transaction again. An entry may be refused; whatever is taken in must
/// still give the derived tables the log gives. Returns how many received writes took the
/// shortcut.
fn forged_send(random: &mut Random, devices: &mut [Device], from: usize, to: usize) -> u64 {
    let vector = devices[to].db.version_vector().expect("a vector");
    let entries: Vec<Entry> = devices[from]
        .db
        .entries_since(&vector)
        .expect("entries")
        .into_iter()
        .map(|entry| {
            if random.chance(50) {
                let saw = random_saw(random, &devices[to]);
                Entry::from_bytes(crate::merge::exchange::with_saw(entry.as_bytes(), &saw))
            } else {
                entry
            }
        })
        .collect();
    let before = devices[to].db.received_edits.get();
    devices[to].db.apply(&entries).expect("applies");
    devices[to].db.received_edits.get() - before
}

/// What the cases reached, to show the test covers the interesting states.
#[derive(Default)]
struct Reached {
    /// Local edits that took the shortcut.
    shortcuts: u64,
    /// Of those, edits of a record in conflict.
    in_conflict: u64,
    /// Received writes that took the shortcut.
    received: u64,
    /// Received writes that took it in a send with forged `saw` vectors.
    forged: u64,
    /// Steps that ended with a field conflict or a delete conflict on some device.
    conflicts: u64,
    moves: u64,
}

fn check(seed: u64, step: usize, devices: &[Device]) {
    for (index, device) in devices.iter().enumerate() {
        device.db.check_derived_tables().unwrap_or_else(|e| {
            panic!("seed {seed}, step {step}: device {index}: {e}");
        });
    }
}

fn run_case(seed: u64, reached: &mut Reached) {
    let mut random = Random(seed);
    let rules = ["keepBoth", "editWins", "deleteWins"];
    let on_delete = [
        *random.pick(&rules),
        *random.pick(&rules),
        *random.pick(&rules),
        *random.pick(&rules),
    ];
    let rare_deletes = random.chance(40);
    let schemas = schemas(on_delete);
    let count = 2 + random.below(2);
    let mut devices: Vec<Device> = (0..count)
        .map(|i| open(i, &schemas, 1 + usize::from(random.chance(20))))
        .collect();
    let steps = 8 + random.below(24);
    for step in 0..steps {
        let roll = random.below(100);
        if roll < 30 {
            let from = random.below(count);
            let to = (from + 1 + random.below(count - 1)) % count;
            reached.received += random_send(&mut random, &mut devices, from, to);
        } else if roll < 36 {
            let device = &mut devices[random.below(count)];
            if device.version < 4 {
                device.version += 1;
                device
                    .db
                    .migrate(&schemas[..device.version])
                    .unwrap_or_else(|e| panic!("seed {seed}: moves up: {e}"));
                reached.moves += 1;
            }
        } else {
            let index = random.below(count);
            let time = 1000 + i64::try_from(random.below(40)).expect("small") * 100;
            devices[index].platform.set_time(time);
            let device = &mut devices[index];
            let collection = *random.pick(&COLLECTIONS);
            let key = *random.pick(&KEYS);
            let before = device.db.local_edits.get();
            let in_conflict = device
                .db
                .conflicts(collection, key)
                .expect("reads")
                .is_some_and(|x| !x.fields.is_empty());
            random_write(&mut random, device, collection, key, rare_deletes);
            let taken = device.db.local_edits.get() - before;
            reached.shortcuts += taken;
            if in_conflict {
                reached.in_conflict += taken;
            }
        }
        check(seed, step, &devices);
        reached.conflicts += u64::from(devices.iter().any(|d| {
            COLLECTIONS.iter().any(|c| {
                KEYS.iter().any(|k| {
                    d.db.conflicts(c, k)
                        .expect("reads")
                        .is_some_and(|x| !x.fields.is_empty() || x.delete.is_some())
                })
            })
        }));
    }
    if random.chance(50) {
        let from = random.below(count);
        let to = (from + 1 + random.below(count - 1)) % count;
        reached.forged += forged_send(&mut random, &mut devices, from, to);
        check(seed, steps, &devices);
    }
}

/// The random cases, in parts that a test runner runs side by side.
mod local_edits_by_the_shortcut_equal_the_full_computation {
    use super::run_part;

    #[test]
    fn part_one() {
        run_part(0);
    }

    #[test]
    fn part_two() {
        run_part(1);
    }

    #[test]
    fn part_three() {
        run_part(2);
    }

    #[test]
    fn part_four() {
        run_part(3);
    }
}

const PARTS: u64 = 4;

/// Runs one part of the cases; a single case asked for runs in the first part.
fn run_part(part: u64) {
    if let Some(case) = random::optional_setting("LOCAL_EDIT", "CASE") {
        if part == 0 {
            run_case(case, &mut Reached::default());
        }
        return;
    }
    let cases: u64 = random::setting("LOCAL_EDIT", "CASES", 1000);
    let seed: u64 = random::setting("LOCAL_EDIT", "SEED", 0x1c4e_3e17);
    let mut reached = Reached::default();
    for case_seed in random::part_of_cases(seed, cases, part, PARTS) {
        run_case(case_seed, &mut reached);
    }
    println!(
        "local edits: {cases} random cases, part {part} of {PARTS}, passed (seed {seed}); {} edits took the shortcut, {} of them in a record in conflict; {} received writes took it, and {} more in sends with forged `saw` vectors; {} steps with a conflict; {} schema moves",
        reached.shortcuts,
        reached.in_conflict,
        reached.received,
        reached.forged,
        reached.conflicts,
        reached.moves
    );
    if cases >= 1000 {
        assert!(
            reached.shortcuts > 0
                && reached.in_conflict > 0
                && reached.received > 0
                && reached.forged > 0
                && reached.conflicts > 0
                && reached.moves > 0,
            "the cases no longer reach every interesting state"
        );
    }
}

#[test]
fn finding_a_records_deletes_reads_one_index_entry() {
    let device = open(0, &schemas(["keepBoth"; 4]), 1);
    let plan: Vec<String> = device
        .db
        .conn
        .prepare(&format!(
            "EXPLAIN QUERY PLAN {}",
            crate::storage::derived::ANY_DELETE
        ))
        .expect("prepares")
        .query_map(rusqlite::params![1, "k1"], |r| r.get(3))
        .expect("explains")
        .collect::<rusqlite::Result<_>>()
        .expect("reads the plan");
    assert!(
        plan.iter()
            .any(|step| step.contains("USING COVERING INDEX cairn_writes_deletes")),
        "{plan:?}"
    );
}

/// A schema move that removes a field in conflict computes the record again, which drops the
/// field's conflict rows. A file an earlier core moved may still hold such rows: a local edit
/// then takes the full computation, which drops them too.
#[test]
fn removing_a_field_in_conflict_ends_its_conflict() {
    let schemas = schemas(["keepBoth"; 4]);
    let mut a = open(0, &schemas, 3);
    let mut b = open(1, &schemas, 3);
    a.db.insert("items", &values(&[("id", Value::from("k"))]))
        .expect("inserts");
    let sync = |from: &mut Device, to: &mut Device| {
        let vector = to.db.version_vector().expect("a vector");
        let entries = from.db.entries_since(&vector).expect("entries");
        to.db.apply(&entries).expect("applies");
    };
    sync(&mut a, &mut b);
    a.db.update("items", "k", &values(&[("level", Value::Integer(1))]))
        .expect("updates");
    b.db.update("items", "k", &values(&[("level", Value::Integer(2))]))
        .expect("updates");
    sync(&mut b, &mut a);
    let in_conflict = |db: &Database| {
        db.get("items", "k")
            .expect("reads")
            .expect("exists")
            .in_conflict
    };
    assert!(in_conflict(&a.db), "`level` is in conflict");

    a.db.migrate(&schemas).expect("moves to version 4");
    a.db.check_derived_tables()
        .expect("the tables equal the log");
    assert!(!in_conflict(&a.db), "the move ended the conflict");

    // The rows an earlier core left after such a move: one per version of `level`.
    let ids = a.db.chain.version_ids(3);
    let collection = ids.collections["items"];
    let level = ids.fields[&collection]["level"];
    a.db.conn
        .execute_batch(&format!(
            "INSERT INTO cairn_conflicts (collection, key, field, role, dev, number, value)
               SELECT w.collection, w.key, {level}, 2, w.dev, w.number, NULL
               FROM cairn_writes w JOIN cairn_changes c ON c.dev = w.dev AND c.number = w.number
               WHERE w.key = 'k' AND c.field = {level};
             UPDATE {} SET conflict = 1 WHERE key = 'k';",
            crate::storage::table(collection)
        ))
        .expect("leaves stale rows");
    let before = a.db.local_edits.get();
    a.db.update("items", "k", &values(&[("name", Value::from("Tea"))]))
        .expect("updates");
    assert_eq!(a.db.local_edits.get(), before, "the full computation ran");
    a.db.check_derived_tables()
        .expect("the tables equal the log");
    assert!(!in_conflict(&a.db));
}
