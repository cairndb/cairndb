//! Records whose conflicts came round after round, each merged from the one before
//! (`spec/merge-rules.md` section 6.2).

use super::made::Made;
use crate::encoding::typed::FieldValue;
use crate::storage::kind;
use crate::{
    CustomInput, Database, Entry, Location, OpenOptions, Rules, Schema, TestPlatform, Value,
};

/// `price` merges by the custom rule `sum`.
fn schema() -> Schema {
    Schema::parse(
        r#"{"version": 1, "collections": {"items": {"primaryKey": "id", "fields": {
            "id": {"type": "string"},
            "price": {"type": "integer", "conflicts": "custom:sum"}}}}}"#,
    )
    .unwrap()
}

/// The base plus what each version changed: its result depends on every round before.
#[expect(clippy::unnecessary_wraps, reason = "the type of a custom rule")]
fn sum(input: &CustomInput<'_>) -> Result<Value, String> {
    let number = |value: &Value| match value {
        Value::Integer(n) => *n,
        _ => 0,
    };
    let base = number(input.base);
    let changes: i64 = input.versions.iter().map(|v| number(&v.value) - base).sum();
    Ok(Value::Integer(base + changes))
}

fn open(device: u8, rules: Rules) -> Database {
    let platform = TestPlatform::new(1_000, u64::from(device)).with_device_byte(device);
    Database::open_with(
        Location::Memory,
        "test",
        &[schema()],
        Box::new(platform),
        OpenOptions::default().with_rules(rules),
    )
    .unwrap()
}

/// The entries of a record that two devices edited at the same time `rounds` times, each write
/// having seen both of the round before.
fn rounds(db: &Database, rounds: i64) -> Vec<Entry> {
    let write = |device, number, saw, kind, price| {
        Made {
            device,
            number,
            saw,
            wall: number,
            kind,
            on_delete: 1,
            set: vec![("price".to_owned(), FieldValue::Int(price))],
        }
        .entry(db, "items", 1)
    };
    let (a, b) = (1, 2);
    let mut entries = vec![write(a, 1, vec![], kind::INSERT, 0)];
    for n in 1..=rounds {
        let saw_b = if n == 1 { vec![] } else { vec![(b, n - 1)] };
        entries.push(write(a, n + 1, saw_b, kind::UPDATE, 2 * n));
        entries.push(write(b, n, vec![(a, n)], kind::UPDATE, 2 * n + 1));
    }
    entries
}

/// Taking in the rounds needs no more stack for many than for few.
#[test]
fn many_rounds_of_conflict_fit_a_small_stack() {
    const ROUNDS: i64 = 10_000;
    std::thread::Builder::new()
        .stack_size(1 << 20)
        .spawn(move || {
            let mut c = open(b'C', Rules::new().with("sum", sum));
            let entries = rounds(&c, ROUNDS);
            assert_eq!(c.apply(&entries).unwrap().applied, entries.len());
            // Round n: the base s, then (2n - s) + (2n + 1 - s) + s = 4n + 1 - s.
            let expected = (1..=ROUNDS).fold(0, |s, n| 4 * n + 1 - s);
            let k = c.get("items", "k").unwrap().unwrap();
            assert_eq!(k.values["price"], Value::Integer(expected));
            assert!(!k.in_conflict);
        })
        .unwrap()
        .join()
        .unwrap();
}
