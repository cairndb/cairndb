//! Long logs of one record that migrations translate: neither the depth nor the time of the
//! computation follows the square of the log (`spec/migrations.md` section 5.4).

use crate::encoding::typed::FieldValue;
use crate::merge::made::Made;
use crate::migrate::stand_in::KEPT;
use crate::storage::kind;
use crate::test_random::Random;
use crate::{Database, Location, OpenOptions, Rules, Schema, TestPlatform, Value};

/// Version 1, then versions 2 and 3, each with a step that sets a field and one that deletes,
/// so that translating a write reads the states before and after it at every version. `small`
/// merges by `rule`, and `copied` by `copied`.
fn schemas(rule: &str, copied: &str) -> [Schema; 3] {
    let fields = format!(
        r#""id": {{"type": "string"}}, "other": {{"type": "string"}},
        "small": {{"type": "string", "conflicts": "{rule}"}}"#
    );
    let version = |version: u32, more: &str, steps: &str| {
        Schema::parse(&format!(
            r#"{{"version": {version}, "collections": {{"notes": {{"primaryKey": "id",
                "fields": {{{fields}{more}}}{steps}}}}}}}"#
        ))
        .unwrap()
    };
    [
        version(1, "", ""),
        version(
            2,
            &format!(r#", "copied": {{"type": "string", "conflicts": "{copied}"}}"#),
            r#", "migrate": [{"from": ["small"], "set": {"copied": {"copy": "small"}}},
                {"from": ["small"], "deleteIf": {"small": "gone"}}]"#,
        ),
        version(
            3,
            &format!(
                r#", "copied": {{"type": "string", "conflicts": "{copied}"}},
                    "upper": {{"type": "string"}}"#
            ),
            r#", "migrate": [{"from": ["copied"], "set": {"upper": {"upper": "copied"}}},
                {"from": ["copied"], "deleteIf": {"copied": "gone"}}]"#,
        ),
    ]
}

fn open() -> Database {
    let platform = Box::new(TestPlatform::new(1_000, 9).with_device_byte(b'Z'));
    Database::open(
        Location::Memory,
        "test",
        &schemas("keepBoth", "keepBoth"),
        platform,
    )
    .unwrap()
}

/// As [`open`], where the fields merge by the rules given; `custom:join` joins the base and the
/// versions, so that a value shows every round it came from.
fn open_custom(small: &str, copied: &str) -> Database {
    open_list(&schemas(small, copied))
}

/// As [`open_custom`], with these schema versions.
fn open_list(schemas: &[Schema]) -> Database {
    let platform = Box::new(TestPlatform::new(1_000, 9).with_device_byte(b'Z'));
    let rules = Rules::new().with("join", |input| {
        let text = |value: &Value| match value {
            Value::String(text) => text.clone(),
            _ => "-".to_owned(),
        };
        let versions: Vec<String> = input.versions.iter().map(|v| text(&v.value)).collect();
        let joined = format!("({} {})", text(input.base), versions.join(" "));
        // Too long a value stands for a rule that fails.
        if joined.len() > 1_500 {
            return Err("too long".to_owned());
        }
        Ok(Value::from(joined))
    });
    let options = OpenOptions::default().with_rules(rules);
    Database::open_with(Location::Memory, "test", schemas, platform, options).unwrap()
}

/// Write `number` of `device`, setting `small`; its first inserts the record if it saw nothing.
fn write(device: u16, number: i64, saw: Vec<(u16, i64)>, wall: i64, value: &str) -> Made {
    Made {
        device,
        number,
        kind: if number == 1 && saw.is_empty() {
            kind::INSERT
        } else {
            kind::UPDATE
        },
        saw,
        wall,
        on_delete: 1,
        set: vec![("small".to_owned(), FieldValue::Str(value.to_owned()))],
    }
}

/// Writes of as many devices, each of which saw the insert and the write before it, but not
/// what that one had seen: no honest device makes them. The last comes in its own call, once
/// the database holds the others' shapes at its own version only.
#[test]
fn a_chain_that_does_not_name_all_it_follows_fits_a_small_stack() {
    const CHAIN: u16 = 2_000;
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(|| {
            let mut db = open();
            let entries: Vec<_> = (1..=CHAIN)
                .map(|device| {
                    let saw = match device {
                        1 => vec![],
                        2 => vec![(1, 1)],
                        _ => vec![(1, 1), (device - 1, 1)],
                    };
                    write(device, 1, saw, i64::from(device), &format!("v{device}"))
                        .entry(&db, "notes", 1)
                })
                .collect();
            let (last, first) = entries.split_last().unwrap();
            assert_eq!(db.apply(first).unwrap().applied, first.len());
            db.translating.take();
            let report = db.apply(std::slice::from_ref(last)).unwrap();
            assert_eq!(report.applied, 1);
            let deepest = db.translating.get().deepest;
            assert!(deepest <= 3, "{deepest} translations inside one another");
            let k = db.get("notes", "k").unwrap().unwrap();
            assert_eq!(k.values["small"], Value::from(format!("v{CHAIN}")));
            assert_eq!(k.values["upper"], Value::from(format!("V{CHAIN}")));
        })
        .unwrap()
        .join()
        .unwrap();
}

/// Makes a log of about that many writes.
type Make<'a> = &'a dyn Fn(i64) -> Vec<Made>;

/// How many states a call that took in `entries` computed, and how many of them by merging
/// all their writes.
fn states(mut db: Database, entries: &[Made]) -> (u64, u64) {
    let entries: Vec<_> = entries.iter().map(|m| m.entry(&db, "notes", 1)).collect();
    assert_eq!(db.apply(&entries).unwrap().applied, entries.len());
    let counts = db.translating.get();
    assert!(db.get("notes", "k").unwrap().is_some());
    (counts.states, counts.merged)
}

/// However long the log, the states before and after each write come from the one before, not
/// from a merge of all its writes: along one device's run, along rounds two devices made at
/// the same time, in runs of many devices at once, and where the record is deleted and made
/// again.
#[test]
fn a_long_log_merges_few_states_whole() {
    let run = |length: i64| -> Vec<Made> {
        (1..=length)
            .map(|n| write(1, n, vec![], n, &format!("v{n}")))
            .collect()
    };
    let rounds = |length: i64| -> Vec<Made> {
        let mut made = vec![write(1, 1, vec![], 0, "v")];
        for n in 1..=length / 2 {
            let saw = if n == 1 { vec![] } else { vec![(2, n - 1)] };
            made.push(write(1, n + 1, saw, n, &format!("a{n}")));
            made.push(write(2, n, vec![(1, n)], n, &format!("b{n}")));
        }
        made
    };
    let runs = |length: i64| -> Vec<Made> {
        let mut made = vec![write(1, 1, vec![], 0, "v")];
        for n in 1..=length / 40 {
            made.extend((2..42).map(|d| write(d, n, vec![(1, 1)], n, &format!("v{n}"))));
        }
        made
    };
    let lives = |length: i64| -> Vec<Made> {
        (1..=length)
            .map(|n| {
                let mut one = write(1, n, vec![], n, &format!("v{n}"));
                match n % 4 {
                    1 => one.kind = kind::INSERT,
                    0 => {
                        one.kind = kind::DELETE;
                        one.set.clear();
                    }
                    _ => {}
                }
                one
            })
            .chain([write(2, 1, vec![], length, "last")])
            .collect()
    };
    let shapes: [(&str, Make<'_>); 4] = [
        ("one run", &run),
        ("rounds", &rounds),
        ("runs of forty devices", &runs),
        ("lives", &lives),
    ];
    let join = "custom:join";
    for (what, make) in shapes {
        for (small, copied) in [("keepBoth", "keepBoth"), ("keepBoth", join), (join, join)] {
            let what = format!("{what}, {small} and {copied}");
            let (one, whole) = states(open_custom(small, copied), &make(200));
            assert!(whole <= 5, "{what}: {whole} of {one} states merged whole");
            let (two, whole) = states(open_custom(small, copied), &make(400));
            assert!(whole <= 5, "{what}: {whole} of {two} states merged whole");
            assert!(two <= 3 * one, "{what}: {one} states, then {two}");
        }
    }
}

/// Two devices' runs side by side, each write of the second having seen one more of the
/// first's, taken in one run after the other: the state after a write of the second is not the
/// one before with the last write taken in, since the first's all came earlier.
#[test]
fn runs_side_by_side_in_two_calls_merge_few_states_whole() {
    let merged = |length: i64| {
        let first: Vec<Made> = (1..=length)
            .map(|n| write(1, n, vec![], n, &format!("a{n}")))
            .collect();
        let second: Vec<Made> = (1..=length)
            .map(|n| write(2, n, vec![(1, n)], n, &format!("b{n}")))
            .collect();
        let mut db = open();
        for run in [first, second] {
            let entries: Vec<_> = run.iter().map(|m| m.entry(&db, "notes", 1)).collect();
            assert_eq!(db.apply(&entries).unwrap().applied, entries.len());
        }
        db.check_derived_tables().unwrap();
        let counts = db.translating.get();
        (counts.states, counts.merged)
    };
    for length in [100, 200] {
        let (states, whole) = merged(length);
        assert!(
            whole <= 10,
            "{length}: {whole} of {states} states merged whole"
        );
    }
}

/// Updates that each see one more of another device's deletes, and updates that go on from
/// before a delete: whether the record exists is asked of every one, and few states are merged
/// whole for it.
#[test]
fn updates_beside_open_deletes_merge_few_states_whole() {
    let delete = |device, number, saw, wall| Made {
        kind: kind::DELETE,
        set: vec![],
        ..write(device, number, saw, wall, "")
    };
    let merged = |length: i64, many: bool| {
        let mut made = vec![write(1, 1, vec![], 1, "a")];
        for n in 1..=length {
            if many || n == 1 {
                made.push(delete(2, n, vec![(1, 1)], 10 * n));
            }
            let saw = if many { vec![(2, n)] } else { vec![] };
            made.push(write(1, n + 1, saw, 10 * n + 1, &format!("b{n}")));
        }
        states(open(), &made)
    };
    for many in [true, false] {
        for length in [100, 200] {
            let (all, whole) = merged(length, many);
            assert!(
                whole <= 10,
                "{many}, {length}: {whole} of {all} states merged whole"
            );
        }
    }
}

/// An earlier version left transactions made again on top of a snapshot their low numbers, so the
/// order of the numbers can put a write before those it saw. The shapes are the same, and few
/// states are merged whole for them.
#[test]
fn transactions_numbered_before_what_they_saw_translate_the_same() {
    let mut made = vec![write(1, 1, vec![], 1, "a")];
    for n in 1..=100 {
        made.push(write(2, n, vec![(1, n)], 10 * n, &format!("b{n}")));
        made.push(write(1, n + 1, vec![(2, n)], 10 * n + 1, &format!("a{n}")));
    }
    let mut db = open();
    let entries: Vec<_> = made.iter().map(|m| m.entry(&db, "notes", 1)).collect();
    db.apply(&entries).unwrap();
    db.conn
        .execute_batch(
            "PRAGMA foreign_keys = OFF;
             UPDATE cairn_transactions SET txn = -txn;
             UPDATE cairn_writes SET txn = -txn;",
        )
        .unwrap();
    let before = db.translating.get();
    db.check_derived_tables().unwrap();
    let after = db.translating.get();
    let (whole, all) = (after.merged - before.merged, after.states - before.states);
    assert!(
        all > 0 && whole <= 10,
        "{whole} of {all} states merged whole"
    );
}

/// A random log of three to six devices whose clocks go back and which do not always say all
/// they saw, with inserts, deletes, keeps and resolves among the updates, in an order in
/// which it can be taken in. With `long`, some values are longer than those kept with a write
/// that a later one replaced.
fn random_log(rng: &mut Random, long: bool) -> Vec<Made> {
    let devices = 3 + rng.below(4);
    let mut held = vec![0_i64; devices];
    let mut made = Vec::new();
    for place in 0..5 + rng.below(30) {
        let device = rng.below(devices);
        let id = |d: usize| u16::try_from(d + 1).unwrap();
        let closed = rng.chance(70);
        let saw: Vec<(u16, i64)> = (0..devices)
            .filter(|&other| other != device && held[other] > 0)
            .filter_map(|other| {
                let all = usize::try_from(held[other]).unwrap();
                let number = if closed { all } else { rng.below(all + 1) };
                (number > 0).then(|| (id(other), i64::try_from(number).unwrap()))
            })
            .collect();
        held[device] += 1;
        let value = match *rng.pick(&["a", "b", "c", "gone"]) {
            "c" if long => "c".repeat(KEPT + 1),
            value => value.to_owned(),
        };
        let wall = i64::try_from(rng.below(40)).unwrap();
        let mut one = write(id(device), held[device], saw, wall, &value);
        one.on_delete = *rng.pick(&[1, 2, 2, 3, 3]);
        one.kind = match rng.below(12) {
            _ if place == 0 => kind::INSERT,
            0 => kind::INSERT,
            1 | 2 => kind::DELETE,
            3 => kind::KEEP,
            4 => kind::RESOLVE,
            _ => kind::UPDATE,
        };
        if matches!(one.kind, kind::DELETE | kind::KEEP) {
            one.set.clear();
        } else if rng.chance(20) {
            one.set[0].0 = "other".to_owned();
        }
        made.push(one);
    }
    made
}

/// Whatever the clocks and what the writes say they saw, the order they come in and the calls
/// they come in change nothing. In debug builds each state on the way is also checked against
/// a merge of all its writes.
#[test]
fn a_faulty_log_shows_the_same_on_every_device() {
    let mut rng = Random(5);
    for case in 0..200 {
        let rules = ["keepBoth", "custom:join"];
        let open = || open_custom(rules[case % 2], rules[case / 2 % 2]);
        let log = random_log(&mut rng, case % 8 < 4);
        let read = |entries: &[Made], calls: usize| {
            let mut db = open();
            let entries: Vec<_> = entries.iter().map(|m| m.entry(&db, "notes", 1)).collect();
            let mut applied = 0;
            for call in entries.chunks(calls) {
                applied += db.apply(call).unwrap().applied;
            }
            assert_eq!(applied, entries.len(), "case {case}");
            db.check_derived_tables().unwrap();
            (
                db.get("notes", "k").unwrap(),
                db.conflicts("notes", "k").unwrap(),
                db.history("notes", "k").unwrap(),
            )
        };
        let whole = read(&log, log.len());
        assert_eq!(read(&log, 1), whole, "case {case}: one call each");
        // Another order that puts each write after those it saw: always the ready one of the
        // highest device.
        let mut left = log.clone();
        let mut other: Vec<Made> = Vec::new();
        while !left.is_empty() {
            let holds = |device: u16, number: i64| {
                number == 0
                    || other
                        .iter()
                        .any(|m| (m.device, m.number) == (device, number))
            };
            let next = (0..left.len())
                .filter(|&i| {
                    let m = &left[i];
                    holds(m.device, m.number - 1) && m.saw.iter().all(|&(d, n)| holds(d, n))
                })
                .max_by_key(|&i| left[i].device)
                .unwrap();
            other.push(left.remove(next));
        }
        assert_eq!(read(&other, 3), whole, "case {case}: another order");
    }
}

/// As [`schemas`], but version 2 removes `small`, the field its steps read.
fn removing(small: &str, copied: &str) -> Vec<Schema> {
    let [first, ..] = schemas(small, copied);
    let version = |version: u32, more: &str, steps: &str| {
        Schema::parse(&format!(
            r#"{{"version": {version}, "collections": {{"notes": {{"primaryKey": "id",
                "fields": {{"id": {{"type": "string"}}, "other": {{"type": "string"}},
                    "copied": {{"type": "string", "conflicts": "{copied}"}}{more}}}{steps}}}}}}}"#
        ))
        .unwrap()
    };
    vec![
        first,
        version(
            2,
            "",
            r#", "migrate": [{"from": ["small"], "set": {"copied": {"copy": "small"}}},
                {"from": ["small"], "deleteIf": {"small": "gone"}}]"#,
        ),
        version(
            3,
            r#", "upper": {"type": "string"}"#,
            r#", "migrate": [{"from": ["copied"], "set": {"upper": {"upper": "copied"}}},
                {"from": ["copied"], "deleteIf": {"copied": "gone"}}]"#,
        ),
    ]
}

/// What a device shows of the record, and the steps that failed for it, by write.
fn everything(db: &Database) -> String {
    db.check_derived_tables().unwrap();
    let mut statement = db
        .conn
        .prepare(
            "SELECT hex(d.id), f.number, f.version, f.step FROM cairn_migration_failures f
             JOIN cairn_devices d ON d.dev = f.dev ORDER BY 1, 2, 3, 4",
        )
        .unwrap();
    let failures: Vec<(String, i64, i64, i64)> = statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    format!(
        "{:?}\n{:?}\n{:?}\n{failures:?}",
        db.get("notes", "k").unwrap(),
        db.conflicts("notes", "k").unwrap(),
        db.history("notes", "k").unwrap()
    )
}

/// Random logs with wrong values for the removed field among them: devices at the version
/// that has it and at the one that removed it refuse those writes and no others, and then show
/// the same, as if the wrong ones had never been sent.
#[test]
fn a_faulty_log_with_wrong_values_of_a_removed_field_shows_the_same() {
    let mut rng = Random(11);
    let rules = ["keepBoth", "custom:join"];
    for case in 0..100 {
        let list = removing(rules[case % 2], rules[case / 2 % 2]);
        let log = random_log(&mut rng, case % 8 < 4);
        let mut mixed: Vec<(Made, bool)> = log.iter().map(|m| (m.clone(), false)).collect();
        for device in 50..51 + u16::try_from(rng.below(4)).unwrap() {
            let mut wrong = write(device, 1, vec![(log[0].device, 1)], 20, "");
            wrong.set[0].1 = FieldValue::Int(7);
            mixed.insert(1 + rng.below(mixed.len()), (wrong, true));
        }
        let read = |log: &[(Made, bool)], versions: usize, calls: usize| {
            let mut db = open_list(&list[..versions]);
            for call in log.chunks(calls) {
                let entries: Vec<_> = call.iter().map(|m| m.0.entry(&db, "notes", 1)).collect();
                let report = db.apply(&entries).unwrap();
                let refused: Vec<usize> = report.refused.iter().map(|(at, _)| *at).collect();
                let wrong: Vec<usize> = (0..call.len()).filter(|&i| call[i].1).collect();
                assert_eq!(refused, wrong, "case {case}, version {versions}");
                assert_eq!(report.held_back, 0, "case {case}");
            }
            db.migrate(&list).unwrap();
            everything(&db)
        };
        let honest: Vec<(Made, bool)> = log.iter().map(|m| (m.clone(), false)).collect();
        let expected = read(&honest, 3, honest.len());
        for (versions, calls) in [(3, mixed.len()), (3, 1), (2, 3), (1, 4)] {
            assert_eq!(read(&mixed, versions, calls), expected, "case {case}");
        }
    }
}

/// Values that do not fit their field in the log already: the steps that read them fail, as if
/// their functions had, and the same on a device that moves with the whole log and on one that
/// takes the rest of it in after its move.
#[test]
fn a_wrong_value_in_the_log_fails_the_steps_that_read_it() {
    let mut rng = Random(12);
    let rules = ["keepBoth", "custom:join"];
    let mut failed = 0;
    for case in 0..100 {
        let list = removing(rules[case % 2], rules[case / 2 % 2]);
        let log = random_log(&mut rng, case % 8 < 4);
        let cut = 1 + rng.below(log.len());
        let wrong: Vec<&Made> = log[..cut].iter().filter(|_| rng.chance(30)).collect();
        let read = |first: usize| {
            let mut db = open_list(&list[..1]);
            let entries: Vec<_> = log.iter().map(|m| m.entry(&db, "notes", 1)).collect();
            assert_eq!(db.apply(&entries[..first]).unwrap().applied, first);
            for m in &wrong {
                db.conn
                    .execute(
                        "UPDATE cairn_changes SET value = x'07'
                         WHERE number = ?1 AND dev = (SELECT dev FROM cairn_devices WHERE id = ?2)
                           AND field = ?3",
                        rusqlite::params![
                            m.number,
                            m.device.to_be_bytes().repeat(8),
                            db.chain.version_ids(1).fields[&1]["small"]
                        ],
                    )
                    .unwrap();
            }
            db.migrate(&list).unwrap();
            for entry in &entries[first..] {
                assert_eq!(db.apply(std::slice::from_ref(entry)).unwrap().applied, 1);
            }
            everything(&db)
        };
        let whole = read(log.len());
        assert_eq!(read(cut), whole, "case {case}");
        failed += usize::from(!whole.ends_with("[]"));
    }
    assert!(failed > 50, "{failed} cases with a failed step");
}
