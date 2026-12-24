//! Starting over (`spec/storage.md` section 15.1) against databases that never set anything aside,
//! with random writes and cut-offs, and what becomes of devices that reused write ids.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use cairndb_core::{
    Database, DeviceId, ExportOptions, LiveEvent, LiveResult, Location, Platform, Query, Read,
    Schema, SnapshotLoad, StartOverWork, SyncBatch, SyncChange, SyncMeta, TestPlatform, Value,
};
use serde_json::json;

/// Random numbers (xorshift64*).
struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) % n
    }
}

fn schema() -> Schema {
    Schema::from_json(&json!({ "version": 1, "collections": {
        "items": { "primaryKey": "id", "fields": {
            "id": { "type": "string" },
            "name": { "type": "string", "conflicts": "lastWins" },
            "text": { "type": "string" },
            "tags": { "type": "array", "items": "string", "conflicts": "set" },
            "stock": { "type": "counter" }
        } },
        "drafts": { "primaryKey": "id", "local": true, "fields": {
            "id": { "type": "string" }, "text": { "type": "string" } } }
    } }))
    .unwrap()
}

fn open(seed: u64, time: i64) -> (Database, Arc<TestPlatform>) {
    let platform = Arc::new(TestPlatform::new(time, seed));
    let db = Database::open(
        Location::Memory,
        "t",
        &[schema()],
        Box::new(Arc::clone(&platform)),
    )
    .unwrap();
    (db, platform)
}

/// The records and open conflicts, without the device ids.
fn shown(db: &mut Database) -> String {
    let mut out = Vec::new();
    let options = ExportOptions::default()
        .with_conflicts(true)
        .with_collections(["items".to_owned()]);
    db.export_with(&options, &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    text.lines().skip(1).collect::<Vec<_>>().join("\n")
}

/// One random write; one that does not fit the record is refused.
fn act(db: &mut Database, random: &mut Random, n: u64) {
    let key = format!("r{}", random.below(4));
    let v = Value::from(format!("v{n}").as_str());
    let one = |f: &str| BTreeMap::from([(f.to_owned(), v.clone())]);
    let tag = Value::from(format!("t{}", random.below(3)).as_str());
    let _ = match random.below(9) {
        0 | 1 => db
            .insert(
                "items",
                &BTreeMap::from([("id".to_owned(), Value::from(key.as_str()))]),
            )
            .map(drop),
        2 => db.update("items", &key, &one("name")).map(drop),
        3 | 4 => db.update("items", &key, &one("text")).map(drop),
        5 => db.add("items", &key, "stock", &Value::from(1)).map(drop),
        6 => db.set_add("items", &key, "tags", &tag).map(drop),
        7 => db.set_remove("items", &key, "tags", &tag).map(drop),
        _ => db.delete("items", &key).map(drop),
    };
}

fn all(db: &Database) -> Vec<cairndb_core::Entry> {
    db.entries_since(&BTreeMap::new()).unwrap()
}

fn start_over(db: &mut Database, leave_out: &[DeviceId]) -> StartOverWork {
    let leave_out: Vec<_> = leave_out.iter().map(|id| (*id, 0)).collect();
    let leave_out = leave_out.as_slice();
    let preview = db.start_over_preview(leave_out).unwrap();
    let ids = db.ids_to_start_over(&preview).unwrap();
    let work = db
        .start_over(
            leave_out,
            &ids,
            &[SyncChange::Meta(SyncMeta::SyncId, Some(&[7; 16]))],
            |_| Ok(()),
            &mut |_, _| (),
        )
        .unwrap();
    assert_eq!(work, preview);
    db.check_derived_tables().unwrap();
    work
}

/// What the random runs reached.
#[derive(Default)]
struct Reached {
    conflicts: u64,
    left_out: u64,
}

/// The number of random runs comes from `CAIRNDB_START_OVER_CASES`, 100 by default.
#[test]
fn a_database_that_starts_over_shows_what_one_that_set_nothing_aside_shows() {
    let cases = std::env::var("CAIRNDB_START_OVER_CASES").ok();
    let cases = cases.and_then(|n| n.parse().ok()).unwrap_or(100);
    let mut reached = Reached::default();
    for seed in 1..=cases {
        // Shown when a run fails.
        println!("seed {seed}");
        run(seed, &mut reached);
    }
    assert!(reached.conflicts > 0 && reached.left_out > 0);
}

/// Four databases write and exchange, and the first sets some of it aside, by random cut-offs. It
/// starts over, and shows what a database shows that took everything in and applies only the
/// cut-offs of what is left out.
#[allow(clippy::too_many_lines, reason = "one step after another")]
fn run(seed: u64, reached: &mut Reached) {
    let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut dbs: Vec<_> = (0..4)
        .map(|at| {
            open(
                seed * 100 + at,
                1_000 + i64::try_from(random.below(3)).unwrap(),
            )
        })
        .collect();
    let draft = |t: &str| {
        BTreeMap::from([
            ("id".to_owned(), Value::from("d")),
            ("text".to_owned(), Value::from(t)),
        ])
    };
    dbs[0].0.insert("drafts", &draft("a")).unwrap();
    // Holds what the first was ever given, and applies only the cut-offs of what is left out.
    let mut all_in = open(seed * 100 + 50, 1_000).0;
    let mut cut: BTreeMap<DeviceId, u64> = BTreeMap::new();
    for n in 0..60 {
        let at = usize::try_from(random.below(4)).unwrap();
        match random.below(6) {
            0 => {
                let to = usize::try_from(random.below(4)).unwrap();
                if at != to && to != 0 {
                    let entries = all(&dbs[at].0);
                    dbs[to].0.apply(&entries).unwrap();
                } else if at != 0 {
                    let entries = all(&dbs[at].0);
                    // As sync does: what a cut-off excludes is set aside, the rest applied.
                    let excluded = dbs[0].0.excluded_ids().unwrap();
                    if excluded.is_empty() {
                        dbs[0].0.apply(&entries).unwrap();
                    } else {
                        dbs[0].0.quarantine_received(&entries).unwrap();
                        dbs[0].0.cutoff([1; 16], None).unwrap();
                    }
                    all_in.apply(&entries).unwrap();
                }
            }
            1 if n > 30 && random.below(4) == 0 => {
                let id = dbs[at].0.device_id();
                let at = random.below(6);
                dbs[0].0.cutoff(id, Some(at)).unwrap();
                cut.insert(id, at);
            }
            2 => {
                dbs[at]
                    .1
                    .set_time(1_000 + i64::try_from(random.below(30)).unwrap());
            }
            _ => {
                act(&mut dbs[at].0, &mut random, n);
                if at == 0 {
                    let entries = all(&dbs[0].0);
                    all_in.apply(&entries).unwrap();
                }
            }
        }
    }
    let a = &mut dbs[0].0;
    let own: BTreeSet<_> = a.own_device_ids().unwrap().into_iter().collect();
    let leave: Vec<DeviceId> = cut
        .keys()
        .filter(|id| !own.contains(*id) && random.below(2) == 0)
        .copied()
        .collect();
    for id in &leave {
        all_in.cutoff(*id, Some(cut[id])).unwrap();
    }
    let (_live, events) = a
        .subscribe_channel("items", &Query::default(), Read::Find)
        .unwrap();
    let work = start_over(a, &leave);
    let mine = shown(a);
    assert_eq!(
        mine,
        shown(&mut all_in),
        "seed {seed} leave {}",
        leave.len()
    );
    reached.conflicts += u64::from(mine.contains("conflicts"));
    let stays_out = work.set_aside.values().any(|work| work.stays_out > 0);
    reached.left_out += u64::from(stays_out);
    let mut last = None;
    while let Ok(event) = events.try_recv() {
        if let LiveEvent::Update(update) = event {
            last = Some(update.result);
        }
    }
    let now = a.find("items", &Query::default()).unwrap().records;
    match last {
        Some(LiveResult::Records(records)) => assert_eq!(records, now, "live, seed {seed}"),
        other => panic!("{other:?}"),
    }
    // A new device, and both write on.
    let mut second = open(seed * 100 + 60, 1_010).0;
    let report = second.apply(&all(a)).unwrap();
    assert_eq!((report.held_back, report.refused.len()), (0, 0));
    second.check_derived_tables().unwrap();
    assert_eq!(shown(&mut second), mine, "seed {seed}");
    for n in 100..115 {
        if random.below(2) == 0 {
            act(a, &mut random, n);
        } else {
            act(&mut second, &mut random, n);
        }
    }
    let (first_log, second_log) = (all(a), all(&second));
    assert_eq!(a.apply(&second_log).unwrap().refused.len(), 0);
    assert_eq!(second.apply(&first_log).unwrap().refused.len(), 0);
    assert_eq!(shown(a), shown(&mut second), "seed {seed}");
    a.check_derived_tables().unwrap();
    let before = shown(a);
    start_over(a, &[]);
    assert_eq!(shown(a), before);
    assert_eq!(
        a.get("drafts", "d").unwrap().unwrap().values["text"],
        Value::from("a")
    );
}

/// A device that was rolled back once reused its write ids, so A refuses more of it but keeps
/// what it had. A thief's cut-off sets that aside; nothing is left out by choice.
#[test]
fn a_refused_device_that_was_cut_off_comes_back() {
    let (mut a, _) = open(1, 1_000);
    let ((mut b, _), (mut rolled_back, _)) = (open(2, 1_000), open(2, 1_000));
    assert_eq!(b.device_id(), rolled_back.device_id());
    let id = b.device_id();
    let one = |k: &str| BTreeMap::from([("id".to_owned(), Value::from(k))]);
    b.insert("items", &one("x")).unwrap();
    b.insert("items", &one("y")).unwrap();
    rolled_back.insert("items", &one("other")).unwrap();
    a.apply(&all(&b)).unwrap();
    assert_eq!(a.apply(&all(&rolled_back)).unwrap().refused.len(), 1);
    let before = shown(&mut a);
    a.cutoff(id, Some(0)).unwrap();
    let work = a.start_over_preview(&[]).unwrap();
    assert_eq!(work.set_aside[&id].stays_out, 0);
    start_over(&mut a, &[]);
    assert_eq!(shown(&mut a), before);
}

#[test]
fn a_refused_device_whose_cut_off_goes_comes_back() {
    let (mut a, _) = open(1, 1_000);
    let ((mut b, _), (mut rolled_back, _)) = (open(2, 1_000), open(2, 1_000));
    let id = b.device_id();
    let one = |k: &str| BTreeMap::from([("id".to_owned(), Value::from(k))]);
    b.insert("items", &one("x")).unwrap();
    rolled_back.insert("items", &one("other")).unwrap();
    a.apply(&all(&b)).unwrap();
    a.apply(&all(&rolled_back)).unwrap();
    let before = shown(&mut a);
    a.cutoff(id, Some(0)).unwrap();
    a.cutoff(id, None).unwrap();
    assert_eq!(shown(&mut a), before);
}

/// The first device of a new database may have ids for 512 at most, so only those that wrote what
/// comes along count.
#[test]
fn only_ids_with_writes_get_new_ones() {
    let ((mut a, _), (mut b, _)) = (open(1, 1_000), open(2, 1_000));
    let one = |k: &str| BTreeMap::from([("id".to_owned(), Value::from(k))]);
    b.insert("items", &one("x")).unwrap();
    a.insert("items", &one("a")).unwrap();
    a.apply(&all(&b)).unwrap();
    let both = a.start_over_preview(&[]).unwrap().writers;
    assert_eq!(both.len(), 2);
    a.cutoff(b.device_id(), Some(0)).unwrap();
    assert_eq!(a.start_over_preview(&[]).unwrap().writers, both);
    for _ in 0..2 {
        let leave_out = [(b.device_id(), 0)];
        let work = a.start_over_preview(&leave_out).unwrap();
        assert_eq!(work.writers, [a.device_id()]);
        start_over(&mut a, &[b.device_id()]);
    }
}

fn open_file(path: &std::path::Path, platform: &Arc<TestPlatform>) -> Database {
    let platform = Box::new(Arc::clone(platform));
    Database::open(Location::File(path), "t", &[schema()], platform).unwrap()
}

fn batch(device: [u8; 16], number: u64, first: u64, last: u64) -> SyncBatch {
    SyncBatch {
        device,
        number,
        first,
        last,
        previous: [0; 32],
        hash: [u8::try_from(number).unwrap(); 32],
        quarantined: false,
    }
}

/// A copy goes on under A's earlier id. What it wrote can be left out, also when A has it from a
/// snapshot and so holds no batch of it.
#[test]
fn what_a_copy_wrote_can_be_left_out_also_from_a_snapshot() {
    let dir = std::env::temp_dir().join(format!("cairndb-start-over-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut stays_out = Vec::new();
    for snapshot in [false, true] {
        let (one, two) = (
            dir.join(format!("a{snapshot}.sqlite")),
            dir.join(format!("t{snapshot}.sqlite")),
        );
        let platform = Arc::new(TestPlatform::new(1_000, 3));
        let mut a = open_file(&one, &platform);
        a.write_sync(&[SyncChange::Meta(SyncMeta::SyncId, Some(&[3; 16]))])
            .unwrap();
        let item = BTreeMap::from([("id".to_owned(), Value::from("one"))]);
        a.insert("items", &item).unwrap();
        let old = a.device_id();
        let own = [SyncChange::Batch(&batch(old, 1, 1, 1))];
        assert!(a.claim_batch(old, 1, &own).unwrap());
        a.close().unwrap();
        std::fs::copy(&one, &two).unwrap();
        // The whole machine was copied: the copy has its own record outside the file.
        let copied = Arc::new(TestPlatform::new(2_000, 4));
        copied
            .store_write_number(&old, platform.load_write_number(&old).unwrap().unwrap())
            .unwrap();
        let mut thief = open_file(&two, &copied);
        assert_eq!(thief.device_id(), old);
        thief.delete("items", "one").unwrap();

        let mut a = open_file(&one, &platform);
        a.write_sync(&[SyncChange::TakeDeviceId {
            id: [9; 16],
            from: &[(old, 1)],
            offset: 7,
        }])
        .unwrap();
        if snapshot {
            let mut content = Vec::new();
            let frontier = thief.version_vector().unwrap();
            thief.export_snapshot(&frontier, &mut content).unwrap();
            let mut options = SnapshotLoad::default();
            options.restart = true;
            a.load_snapshot(&mut &content[..], &options).unwrap();
        } else {
            let entries = thief.entries_since(&a.version_vector().unwrap()).unwrap();
            assert_eq!(a.apply(&entries).unwrap().applied, 1);
            a.write_sync(&[SyncChange::Batch(&batch(old, 2, 2, 2))])
                .unwrap();
        }
        assert!(a.get("items", "one").unwrap().is_none());
        // The earlier keys are removed, naming the last batch this device sealed.
        a.cutoff(old, Some(1)).unwrap();
        assert!(a.get("items", "one").unwrap().is_some());
        let work = a.start_over_preview(&[(old, 1)]).unwrap();
        let work = &work.set_aside[&old];
        stays_out.push((work.stays_out, work.maybe_own));
        a.close().unwrap();
        thief.close().unwrap();
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(stays_out, [(1, 1), (1, 1)], "from batches, from a snapshot");
}
