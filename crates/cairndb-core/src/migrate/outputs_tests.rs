//! What the database keeps of the values migration steps gave, and what a retry computes again
//! (`spec/storage.md` section 13).

use std::collections::BTreeMap;

use crate::encoding::typed::FieldValue;
use crate::merge::made::Made;
use crate::storage::kind;
use crate::{
    Database, ErrorKind, HistoryChange, Location, OpenOptions, Rules, Schema, TestPlatform, Value,
};

/// One version of a collection of string fields, with a conflict rule for each.
fn version(version: u32, fields: &[(&str, &str)], steps: &str) -> Schema {
    let fields: Vec<String> = fields
        .iter()
        .map(|(name, rule)| format!(r#""{name}": {{"type": "string", "conflicts": "{rule}"}}"#))
        .collect();
    Schema::parse(&format!(
        r#"{{"version": {version}, "collections": {{"notes": {{"primaryKey": "id",
            "history": "forever", "fields": {{"id": {{"type": "string"}}, {}}}{steps}}}}}}}"#,
        fields.join(", ")
    ))
    .unwrap()
}

fn write(device: u16, number: i64, saw: Vec<(u16, i64)>, set: &[(&str, &str)]) -> Made {
    Made {
        device,
        number,
        kind: if saw.is_empty() && number == 1 {
            kind::INSERT
        } else {
            kind::UPDATE
        },
        saw,
        wall: number * 10 + i64::from(device),
        on_delete: 1,
        set: (set.iter())
            .map(|&(field, value)| (field.to_owned(), FieldValue::Str(value.to_owned())))
            .collect(),
    }
}

fn apply(db: &mut Database, made: &[Made]) {
    let entries: Vec<_> = made.iter().map(|m| m.entry(db, "notes", 1)).collect();
    assert_eq!(db.apply(&entries).unwrap().applied, entries.len());
    db.check_derived_tables().unwrap();
}

/// The rule `long`: the length and the last two characters of the base and of each version.
fn lengths() -> Rules {
    Rules::new().with("long", |input| {
        let length = |v: &Value| match v {
            Value::String(s) => format!("{}:{}", s.len(), &s[s.len() - 2..]),
            _ => "none".to_owned(),
        };
        let versions: Vec<String> = input.versions.iter().map(|v| length(&v.value)).collect();
        Ok(Value::from(format!(
            "{} {}",
            length(input.base),
            versions.join(" ")
        )))
    })
}

/// Version 2 joins `a` and `b` into `c`, which merges by `rule`.
fn joined(rule: &str) -> Database {
    let fields = [("a", "keepBoth"), ("b", "keepBoth"), ("c", rule)];
    let step =
        r#", "migrate": [{"from": ["a", "b"], "set": {"c": {"join": ["a", "b"], "by": " "}}}]"#;
    let schemas = [version(1, &fields[..2], ""), version(2, &fields, step)];
    let platform = Box::new(TestPlatform::new(1_000, 9).with_device_byte(b'Z'));
    let options = OpenOptions::default().with_rules(lengths());
    Database::open_with(Location::Memory, "test", &schemas, platform, options).unwrap()
}

/// The bytes and the rows the database holds of the values steps gave.
fn stored(db: &Database) -> (i64, i64) {
    db.conn
        .query_row(
            "SELECT coalesce(sum(length(value)), 0), count(*) FROM cairn_migrated_changes",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

/// `a` is long and set once, and each update of `b` gives a `c` as long: only the last is
/// kept, and history still gives every one.
#[test]
fn an_output_a_later_write_replaced_is_not_kept() {
    const LONG: usize = 10_000;
    let long = "x".repeat(LONG);
    let value = |n: i64| format!("{long} {n:02}");
    let mut made = vec![write(1, 1, vec![], &[("a", &long), ("b", "01")])];
    made.extend((2..=60).map(|n| write(1, n, vec![], &[("b", &format!("{n:02}"))])));
    let mut db = joined("keepBoth");
    apply(&mut db, &made[..40]);
    apply(&mut db, &made[40..]);
    let (bytes, rows) = stored(&db);
    assert_eq!(rows, 60);
    assert!(bytes < 13_000, "{bytes} bytes");
    let history = db.history("notes", "k").unwrap();
    assert_eq!(history.len(), 60);
    for (entry, n) in history.iter().zip(1..) {
        let c = &entry.changes["c"];
        assert_eq!(*c, HistoryChange::Set(Value::from(value(n))), "write {n}");
    }
    db.restore("notes", "k", "c", history[6].write).unwrap();
    let k = db.get("notes", "k").unwrap().unwrap();
    assert_eq!(k.values["c"], Value::from(value(7)));
    db.check_derived_tables().unwrap();
}

/// Two devices go on from a write whose long output a later one had replaced on another: it
/// is the base of their conflict, so its value is kept again, and a rule gets it.
#[test]
fn an_output_that_becomes_a_base_is_worked_out_again() {
    let long = "x".repeat(1_000);
    let mut made = vec![write(1, 1, vec![], &[("a", &long), ("b", "01")])];
    made.extend((2..=9).map(|n| write(1, n, vec![], &[("b", &format!("0{n}"))])));
    let late = write(2, 1, vec![(1, 5)], &[("b", "zz")]);
    for rule in ["keepBoth", "custom:long"] {
        let mut db = joined(rule);
        // `b` conflicts too, so the two versions of `c` are not joined into one.
        apply(&mut db, &made);
        let before = db.translating.get().again;
        apply(&mut db, std::slice::from_ref(&late));
        let k = db.get("notes", "k").unwrap().unwrap();
        if rule == "keepBoth" {
            let conflicts = db.conflicts("notes", "k").unwrap().unwrap();
            let c = &conflicts.fields["c"];
            assert_eq!(c.base, Value::from(format!("{long} 05")));
            assert_eq!(c.versions.len(), 2);
        } else {
            assert_eq!(k.values["c"], Value::from("1003:05 1003:zz 1003:09"));
        }
        assert!(
            db.translating.get().again > before,
            "{rule}: worked out again"
        );
    }
}

/// D's write read what C's showed, and C's read what a failed translation left, but D's does
/// not say it saw the failed one: a retry translates all three again.
#[test]
fn a_retry_follows_what_a_failure_fed_through_others() {
    let rule = "lastWins";
    let all = [
        ("a", rule),
        ("b", rule),
        ("c", rule),
        ("two", rule),
        ("three", rule),
        ("four", rule),
    ];
    let join = |from: &str, with: &str, to: &str| {
        format!(
            r#", "migrate": [{{"from": ["{from}", "{with}"],
                "set": {{"{to}": {{"join": ["{from}", "{with}"], "by": " "}}}}}}]"#
        )
    };
    let custom = r#", "migrate": [{"from": ["a"], "to": ["two"], "run": "app.two",
        "examples": [{"input": {"a": "x"}, "output": {"two": "x"}}]}]"#;
    let schemas = [
        version(1, &all[..3], ""),
        version(2, &all[..4], custom),
        version(3, &all[..5], &join("two", "b", "three")),
        version(4, &all, &join("three", "c", "four")),
    ];
    let function = |fixed: bool| {
        move |input: &BTreeMap<String, Value>| match &input["a"] {
            Value::String(a) if a == "bad" && !fixed => Err("bad".to_owned()),
            a => Ok(Value::Object(BTreeMap::from([(
                "two".to_owned(),
                a.clone(),
            )]))),
        }
    };
    let open = |fixed: bool| {
        let platform = Box::new(TestPlatform::new(1_000, 9).with_device_byte(b'Z'));
        let mut db = Database::open(Location::Memory, "test", &schemas[..1], platform).unwrap();
        db.register_migration("app.two", function(fixed)).unwrap();
        db.migrate(&schemas).unwrap();
        db
    };
    let made = [
        write(1, 1, vec![], &[("a", "good"), ("b", "b"), ("c", "c")]),
        write(2, 1, vec![(1, 1)], &[("a", "bad")]),
        write(3, 1, vec![(1, 1), (2, 1)], &[("b", "B")]),
        write(4, 1, vec![(1, 1), (3, 1)], &[("c", "C")]),
    ];
    let mut db = open(false);
    apply(&mut db, &made);
    db.register_migration("app.two", function(true)).unwrap();
    db.retry_migrations().unwrap();
    db.check_derived_tables().unwrap();
    let mut fresh = open(true);
    apply(&mut fresh, &made);
    assert_eq!(
        db.get("notes", "k").unwrap(),
        fresh.get("notes", "k").unwrap()
    );
    let k = db.get("notes", "k").unwrap().unwrap();
    assert_eq!(k.values["four"], Value::from("bad B C"));
}

/// All that reads give of the record: its values, conflicts and history.
fn shown(db: &Database) -> impl PartialEq + std::fmt::Debug + use<> {
    (
        db.get("notes", "k").unwrap(),
        db.conflicts("notes", "k").unwrap(),
        db.history("notes", "k").unwrap(),
    )
}

fn base_of(db: &Database, field: &str) -> Value {
    let conflicts = db.conflicts("notes", "k").unwrap().unwrap();
    conflicts.fields[field].base.clone()
}

/// Version 2 copies `a` into `two` by a function that keeps no more than `limit` characters:
/// a value longer than that fails, or is cut where `cuts`. Version 3 joins `two` and `b`.
fn chained(limit: usize, cuts: bool) -> impl Fn(&mut Database) {
    move |db| {
        db.register_migration("app.two", move |input| match &input["a"] {
            Value::String(a) if a.len() > limit && !cuts => Err("too long".to_owned()),
            Value::String(a) => Ok(Value::Object(BTreeMap::from([(
                "two".to_owned(),
                Value::from(a[..a.len().min(limit)].to_owned()),
            )]))),
            _ => Err("no text".to_owned()),
        })
        .unwrap();
    }
}

fn custom_step(from: &str, to: &str) -> String {
    format!(
        r#", "migrate": [{{"from": ["{from}"], "to": ["{to}"], "run": "app.{to}",
            "examples": [{{"input": {{"{from}": "x"}}, "output": {{"{to}": "x"}}}}]}}]"#
    )
}

/// The function of an earlier version's step, whose output feeds a replaced long value, now
/// fails or gives something else. The later step still succeeds, but its value is another: it
/// is not shown, and a restore fails and writes nothing.
#[test]
fn a_value_worked_out_from_a_changed_result_is_not_taken() {
    let rule = "keepBoth";
    let all = [("a", rule), ("b", rule), ("two", rule), ("three", rule)];
    let join = r#", "migrate": [{"from": ["two", "b"],
        "set": {"three": {"join": ["two", "b"], "by": " "}}}]"#;
    let schemas = [
        version(1, &all[..2], ""),
        version(2, &all[..3], &custom_step("a", "two")),
        version(3, &all, join),
    ];
    let long = "x".repeat(1_000);
    let mut made = vec![write(1, 1, vec![], &[("a", &long), ("b", "01")])];
    made.extend((2..=8).map(|n| write(1, n, vec![], &[("b", &format!("0{n}"))])));
    for cuts in [false, true] {
        let platform = Box::new(TestPlatform::new(1_000, 9).with_device_byte(b'Z'));
        let mut db = Database::open(Location::Memory, "test", &schemas[..1], platform).unwrap();
        chained(2_000, false)(&mut db);
        db.migrate(&schemas).unwrap();
        apply(&mut db, &made);
        let whole = db.history("notes", "k").unwrap();
        let third = HistoryChange::Set(Value::from(format!("{long} 03")));
        assert_eq!(whole[2].changes["three"], third);

        chained(500, cuts)(&mut db);
        let history = db.history("notes", "k").unwrap();
        assert_eq!(history.len(), 8);
        for entry in &history[..7] {
            assert!(!entry.changes.contains_key("three"), "cuts: {cuts}");
        }
        let error = db
            .restore("notes", "k", "three", history[2].write)
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::MigrationFailed);
        assert_eq!(db.history("notes", "k").unwrap().len(), 8);
        let k = db.get("notes", "k").unwrap().unwrap();
        assert_eq!(k.values["three"], Value::from(format!("{long} 08")));

        // Once the function gives its results again, so does everything else.
        chained(2_000, false)(&mut db);
        assert_eq!(db.history("notes", "k").unwrap(), whole);
        db.restore("notes", "k", "three", history[2].write).unwrap();
        let k = db.get("notes", "k").unwrap().unwrap();
        assert_eq!(k.values["three"], Value::from(format!("{long} 03")));
    }
}

/// A replaced long value came from a field that a custom rule had merged, and the app does not
/// register the rule any more: the same.
#[test]
fn a_value_worked_out_without_its_merge_rule_is_not_taken() {
    let all = [("a", "custom:both"), ("b", "keepBoth"), ("c", "keepBoth")];
    let step =
        r#", "migrate": [{"from": ["a", "b"], "set": {"c": {"join": ["a", "b"], "by": " "}}}]"#;
    let schemas = [version(1, &all[..2], ""), version(2, &all, step)];
    let rules = Rules::new().with("both", |input| {
        let texts: Vec<String> = (input.versions.iter())
            .map(|v| match &v.value {
                Value::String(text) => text.clone(),
                _ => String::new(),
            })
            .collect();
        Ok(Value::from(texts.join("+")))
    });
    let platform = Box::new(TestPlatform::new(1_000, 9).with_device_byte(b'Z'));
    let options = OpenOptions::default().with_rules(rules);
    let mut db =
        Database::open_with(Location::Memory, "test", &schemas, platform, options).unwrap();
    let (x, y) = ("x".repeat(400), "y".repeat(400));
    let mut made = vec![
        write(1, 1, vec![], &[("a", "a"), ("b", "0")]),
        write(1, 2, vec![], &[("a", &x)]),
        write(2, 1, vec![(1, 1)], &[("a", &y)]),
    ];
    made.extend((3..=6).map(|n| write(1, n, vec![(2, 1)], &[("b", &n.to_string())])));
    apply(&mut db, &made);
    let whole = db.history("notes", "k").unwrap();
    let place = whole
        .iter()
        .position(|e| e.changes.get("b") == Some(&HistoryChange::Set(Value::from("4"))))
        .unwrap();
    let merged = |n: u32| Value::from(format!("{y}+{x} {n}"));
    let other = Value::from(format!("{x}+{y} 4"));
    let c = whole[place].changes["c"].clone();
    assert!(c == HistoryChange::Set(merged(4)) || c == HistoryChange::Set(other));

    let rules = std::mem::take(&mut db.rules);
    let history = db.history("notes", "k").unwrap();
    assert!(!history[place].changes.contains_key("c"));
    let error = db
        .restore("notes", "k", "c", history[place].write)
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::MigrationFailed);
    assert_eq!(db.history("notes", "k").unwrap().len(), made.len());

    db.rules = rules;
    assert_eq!(db.history("notes", "k").unwrap(), whole);
}

/// The step fails now for the write that becomes the base of a conflict. Only the base is
/// unknown: the record keeps its values, a rule waits for it, and a retry after the function
/// is fixed gives what a device shows whose function never failed.
#[test]
fn a_base_that_cannot_be_worked_out_hides_nothing_else() {
    let long = "x".repeat(1_000);
    let mut made = vec![write(1, 1, vec![], &[("a", &long), ("b", "01")])];
    made.extend((2..=9).map(|n| write(1, n, vec![], &[("b", &format!("0{n}"))])));
    let late = write(2, 1, vec![(1, 5)], &[("b", "zz")]);
    let function = |bad: &'static str| {
        move |input: &BTreeMap<String, Value>| match (input.get("a"), input.get("b")) {
            (Some(Value::String(a)), Some(Value::String(b))) if b != bad => Ok(Value::Object(
                BTreeMap::from([("c".to_owned(), Value::from(format!("{a} {b}")))]),
            )),
            _ => Err("bad".to_owned()),
        }
    };
    for rule in ["keepBoth", "custom:long"] {
        let fields = [("a", "keepBoth"), ("b", "keepBoth"), ("c", rule)];
        let step = r#", "migrate": [{"from": ["a", "b"], "to": ["c"], "run": "app.c",
            "examples": [{"input": {"a": "x", "b": "y"}, "output": {"c": "x y"}}]}]"#;
        let schemas = [version(1, &fields[..2], ""), version(2, &fields, step)];
        let open = || {
            let platform = Box::new(TestPlatform::new(1_000, 9).with_device_byte(b'Z'));
            let options = OpenOptions::default().with_rules(lengths());
            let mut db =
                Database::open_with(Location::Memory, "test", &schemas[..1], platform, options)
                    .unwrap();
            db.register_migration("app.c", function("none")).unwrap();
            db.migrate(&schemas).unwrap();
            apply(&mut db, &made);
            db
        };
        let mut good = open();
        apply(&mut good, std::slice::from_ref(&late));

        let mut db = open();
        db.register_migration("app.c", function("05")).unwrap();
        let entry = late.entry(&db, "notes", 1);
        assert_eq!(db.apply(&[entry]).unwrap().applied, 1);
        let k = db.get("notes", "k").unwrap().unwrap();
        assert_eq!(k.values["c"], Value::from(format!("{long} 09")), "{rule}");
        let conflicts = db.conflicts("notes", "k").unwrap().unwrap();
        let c = &conflicts.fields["c"];
        assert_eq!(c.base, Value::Null, "{rule}");
        let versions: Vec<Value> = c.versions.iter().map(|v| v.value.clone()).collect();
        let value = |b: &str| Value::from(format!("{long} {b}"));
        assert_eq!(versions, [value("zz"), value("09")], "{rule}");
        // A retry while the step still fails changes nothing.
        let before = shown(&db);
        db.retry_migrations().unwrap();
        assert_eq!(shown(&db), before, "{rule}");

        db.register_migration("app.c", function("none")).unwrap();
        db.retry_migrations().unwrap();
        db.check_derived_tables().unwrap();
        assert_eq!(shown(&db), shown(&good), "{rule}");
    }
}

/// Working out the unknown base of a late write's conflict runs an older version's step for
/// writes that hold its result, and it fails now. That is no failure of theirs: a retry while
/// it still fails takes nothing from the record.
#[test]
fn working_out_a_base_lists_no_failure_for_shapes_that_are_held() {
    let rule = "keepBoth";
    let all = [("a", rule), ("b", rule), ("two", rule), ("three", rule)];
    let join = r#", "migrate": [{"from": ["two", "b"],
        "set": {"three": {"join": ["two", "b"], "by": " "}}}]"#;
    let schemas = [
        version(1, &all[..2], ""),
        version(2, &all[..3], &custom_step("a", "two")),
        version(3, &all, join),
    ];
    let long = "x".repeat(1_000);
    let mut made = vec![write(1, 1, vec![], &[("a", &long), ("b", "01")])];
    made.extend((2..=8).map(|n| write(1, n, vec![], &[("b", &format!("0{n}"))])));
    let late = write(2, 1, vec![(1, 5)], &[("three", "late")]);
    let open = || {
        let platform = Box::new(TestPlatform::new(1_000, 9).with_device_byte(b'Z'));
        let mut db = Database::open(Location::Memory, "test", &schemas[..1], platform).unwrap();
        chained(2_000, false)(&mut db);
        db.migrate(&schemas).unwrap();
        apply(&mut db, &made);
        db
    };
    let mut good = open();
    let entry = late.entry(&good, "notes", 3);
    assert_eq!(good.apply(&[entry]).unwrap().applied, 1);

    let mut db = open();
    chained(500, false)(&mut db);
    let entry = late.entry(&db, "notes", 3);
    assert_eq!(db.apply(&[entry]).unwrap().applied, 1);
    let failures = |db: &Database| -> i64 {
        db.conn
            .query_row("SELECT count(*) FROM cairn_migration_failures", [], |r| {
                r.get(0)
            })
            .unwrap()
    };
    assert_eq!(failures(&db), 0);
    assert_eq!(db.take_migration_failures(), Vec::new());
    assert_eq!(base_of(&db, "three"), Value::Null);
    let before = shown(&db);
    db.retry_migrations().unwrap();
    assert_eq!(failures(&db), 0);
    assert_eq!(shown(&db), before);
    let k = db.get("notes", "k").unwrap().unwrap();
    assert_eq!(k.values["two"], Value::from(long.clone()));

    chained(2_000, false)(&mut db);
    db.retry_migrations().unwrap();
    db.check_derived_tables().unwrap();
    assert_eq!(base_of(&db, "three"), Value::from(format!("{long} 05")));
    assert_eq!(shown(&db), shown(&good));
}

/// Two writes conflict, a third that saw both settles it, and a fourth that saw only the two
/// comes when their values cannot be worked out: the base is what the rule gave for the two,
/// so it is unknown, and nothing else is.
#[test]
fn a_base_from_an_earlier_round_that_cannot_be_worked_out_hides_nothing_else() {
    let fields = [("a", "keepBoth"), ("b", "keepBoth"), ("c", "custom:long")];
    let step = r#", "migrate": [{"from": ["a", "b"], "to": ["c"], "run": "app.c",
        "examples": [{"input": {"a": "x", "b": "y"}, "output": {"c": "x y"}}]}]"#;
    let schemas = [version(1, &fields[..2], ""), version(2, &fields, step)];
    let function = |fails: bool| {
        move |input: &BTreeMap<String, Value>| match (input.get("a"), input.get("b")) {
            (Some(Value::String(a)), Some(Value::String(b))) if !(fails && a.len() > 1) => {
                Ok(Value::Object(BTreeMap::from([(
                    "c".to_owned(),
                    Value::from(format!("{a} {b}")),
                )])))
            }
            _ => Err("bad".to_owned()),
        }
    };
    let long = "x".repeat(1_000);
    let made = [
        write(1, 1, vec![], &[("a", &long), ("b", "01")]),
        write(1, 2, vec![], &[("b", "02")]),
        write(2, 1, vec![(1, 1)], &[("b", "zz")]),
        write(1, 3, vec![(2, 1)], &[("b", "03")]),
    ];
    let late = write(3, 1, vec![(1, 2), (2, 1)], &[("c", "late")]);
    let open = || {
        let platform = Box::new(TestPlatform::new(1_000, 9).with_device_byte(b'Z'));
        let options = OpenOptions::default().with_rules(lengths());
        let mut db =
            Database::open_with(Location::Memory, "test", &schemas[..1], platform, options)
                .unwrap();
        db.register_migration("app.c", function(false)).unwrap();
        db.migrate(&schemas).unwrap();
        apply(&mut db, &made);
        db
    };
    let mut good = open();
    let entry = late.entry(&good, "notes", 2);
    assert_eq!(good.apply(&[entry]).unwrap().applied, 1);
    // The base is the rule's result for the two, over the first write's value.
    let merged = good.get("notes", "k").unwrap().unwrap().values["c"].clone();
    assert_eq!(merged, Value::from("23:02 4:te 1003:03"));

    let mut db = open();
    db.register_migration("app.c", function(true)).unwrap();
    let entry = late.entry(&db, "notes", 2);
    assert_eq!(db.apply(&[entry]).unwrap().applied, 1);
    let conflicts = db.conflicts("notes", "k").unwrap().unwrap();
    let c = &conflicts.fields["c"];
    assert_eq!(c.base, Value::Null);
    let values: Vec<Value> = c.versions.iter().map(|v| v.value.clone()).collect();
    let current = Value::from(format!("{long} 03"));
    assert_eq!(values, [Value::from("late"), current.clone()]);
    let k = db.get("notes", "k").unwrap().unwrap();
    assert_eq!(k.values["c"], current);
    assert_eq!(db.take_migration_failures(), Vec::new());
    let before = shown(&db);
    db.retry_migrations().unwrap();
    assert_eq!(shown(&db), before);

    db.register_migration("app.c", function(false)).unwrap();
    db.retry_migrations().unwrap();
    db.check_derived_tables().unwrap();
    assert_eq!(shown(&db), shown(&good));
}
