//! Custom merge rules: functions the app registers by name (`spec/merge-rules.md` section 5.6).

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use crate::database::Database;
use crate::error::{ErrorKind, Result, err};
use crate::merge::WriteId;
use crate::platform::DeviceId;
use crate::storage::derived;
use crate::value::Value;

/// One current version of a field in conflict, or given to a custom rule.
#[derive(Clone, Debug, PartialEq)]
pub struct Version {
    /// The value the write set; [`Value::Null`] if it unset the field.
    pub value: Value,
    /// The person who made the write. Always `None` until the shared spaces add-on.
    pub author: Option<String>,
    /// The device that made the write.
    pub device: DeviceId,
    /// The write's time: the wall part of its clock reading, in milliseconds since 1970.
    pub time: i64,
    /// The write's id.
    pub write: WriteId,
}

/// What a custom rule gets: the field's base and its current versions, in write order.
#[derive(Debug)]
pub struct CustomInput<'a> {
    /// The collection's name.
    pub collection: &'a str,
    /// The field's path.
    pub field: &'a str,
    /// The base: the value before the competing changes, [`Value::Null`] if absent.
    pub base: &'a Value,
    /// The current versions, ordered by write order, latest last. Equal values count as one.
    pub versions: &'a [Version],
}

/// A custom rule's function. It MUST be deterministic: the same input gives the same output on
/// every device, and it reads nothing but its input. It returns a value of the field's type
/// ([`Value::Null`] unsets an optional field), or a message saying why it failed.
pub type RuleFunction =
    dyn Fn(&CustomInput<'_>) -> std::result::Result<Value, String> + Send + Sync;

/// The custom merge rules an app gives when it opens a database ([`crate::OpenOptions`]), by
/// the names its schemas use as `custom:<name>`. Rules given here are in place before the
/// database computes anything while opening; [`Database::register_rule`] adds one later.
#[derive(Clone, Default)]
pub struct Rules {
    pub(crate) functions: BTreeMap<String, Arc<RuleFunction>>,
}

impl std::fmt::Debug for Rules {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.functions.keys()).finish()
    }
}

impl Rules {
    /// No rules.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `function` as the rule `name`, replacing a rule of that name. A name is one or
    /// more of `a-z`, `A-Z`, `0-9`, `_` and `.`; opening with any other fails with
    /// `invalidValue`.
    #[must_use]
    pub fn with<F>(mut self, name: &str, function: F) -> Self
    where
        F: Fn(&CustomInput<'_>) -> std::result::Result<Value, String> + Send + Sync + 'static,
    {
        self.functions.insert(name.to_owned(), Arc::new(function));
        self
    }
}

/// Checks a rule name: one or more of `a-z`, `A-Z`, `0-9`, `_` and `.`.
pub(crate) fn check_rule_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.');
    if valid {
        Ok(())
    } else {
        err(
            ErrorKind::InvalidValue,
            format!("`{name}` is not a rule name: use a-z, A-Z, 0-9, `_` and `.`"),
        )
    }
}

/// A custom rule that failed or returned a value of the wrong type. The field is merged as
/// `keepBoth` until a later write replaces its versions.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RuleFailure {
    /// The collection's name.
    pub collection: String,
    /// The record's key.
    pub key: String,
    /// The field's path.
    pub field: String,
    /// The rule, as `custom:<name>`.
    pub rule: String,
    /// What went wrong.
    pub message: String,
}

/// The custom rule failures waiting for the app, each once, oldest first.
#[derive(Debug, Default)]
pub(crate) struct RuleFailures {
    found: Vec<RuleFailure>,
    /// Those of `found`, to know one again without reading the list.
    known: HashSet<RuleFailure>,
}

impl RuleFailures {
    fn add(&mut self, failure: RuleFailure) {
        if self.known.insert(failure.clone()) {
            self.found.push(failure);
        }
    }

    pub fn len(&self) -> usize {
        self.found.len()
    }

    /// Drops all but the first `count`.
    pub fn truncate(&mut self, count: usize) {
        for failure in self.found.drain(count.min(self.found.len())..) {
            self.known.remove(&failure);
        }
    }
}

impl Database {
    /// Registers the custom rule `name` (the schema names it `custom:<name>`), and computes
    /// again every record with a change merged by it. Registering a name again replaces its
    /// function.
    ///
    /// A field whose rule is not registered on this device is merged as `keepBoth` until it is.
    ///
    /// # Errors
    ///
    /// `invalidValue` if `name` is not a valid rule name; `storage` if SQLite fails. After an
    /// error the rule is not registered, and a function registered before under `name` stays.
    pub fn register_rule<F>(&mut self, name: &str, function: F) -> Result<()>
    where
        F: Fn(&CustomInput<'_>) -> std::result::Result<Value, String> + Send + Sync + 'static,
    {
        check_rule_name(name)?;
        // The records are computed with the new function, so it goes in first; if computing
        // them fails, the function they had stays, so that the record tables still match it.
        let previous = self.rules.insert(name.to_owned(), Arc::new(function));
        if let Err(error) = self.recompute_rule(&format!("custom:{name}")) {
            match previous {
                Some(previous) => self.rules.insert(name.to_owned(), previous),
                None => self.rules.remove(name),
            };
            return Err(error);
        }
        self.notify_live(&crate::live::Touched::everything());
        Ok(())
    }

    /// The custom rule failures found since the last call, oldest first.
    pub fn take_rule_failures(&self) -> Vec<RuleFailure> {
        self.rule_failures.take().found
    }

    pub(crate) fn report_rule_failure(&self, failure: RuleFailure) {
        self.rule_failures.borrow_mut().add(failure);
    }

    /// Computes again every record that has a change merged by one of the rules given at
    /// opening, inside a SQLite transaction the caller holds. Called when the functions build
    /// changes, as it does whenever the app changes its merge rules (`spec/migrations.md`
    /// section 4.4).
    pub(crate) fn recompute_given_rules(&self) -> Result<()> {
        let names: Vec<String> = self.rules.keys().map(|n| format!("custom:{n}")).collect();
        for rule in &names {
            self.recompute_rule_records(rule)?;
        }
        Ok(())
    }

    /// Computes again every record that has a change merged by `rule`.
    fn recompute_rule(&self, rule: &str) -> Result<()> {
        let tx = crate::database::SqlTransaction::begin(&self.conn)?;
        self.recompute_rule_records(rule)?;
        tx.commit()
    }

    /// [`Database::recompute_rule`] inside a SQLite transaction the caller holds.
    fn recompute_rule_records(&self, rule: &str) -> Result<()> {
        let mut statement = self.conn.prepare(
            "SELECT w.collection, w.key FROM cairn_changes c
             JOIN cairn_rules r ON r.rule = c.rule
             JOIN cairn_writes w ON w.dev = c.dev AND w.number = c.number
             WHERE r.name = ?1
             UNION
             SELECT w.collection, w.key FROM cairn_migrated_changes c
             JOIN cairn_rules r ON r.rule = c.rule
             JOIN cairn_writes w ON w.dev = c.dev AND w.number = c.number
             WHERE r.name = ?1 AND c.shape <= ?2",
        )?;
        let records = statement
            .query_map(rusqlite::params![rule, self.version], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(statement);
        // A step's input may read a field the rule merges: translations too are computed again.
        derived::recompute_with(self, records, crate::migrate::Reuse::None)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::RuleFailures;
    use crate::{CustomInput, Database, Location, RuleFailure, Schema, TestPlatform, Value};

    fn device(letter: u8, schema: &Schema) -> Database {
        let platform = TestPlatform::new(1_000, u64::from(letter)).with_device_byte(letter);
        Database::open(
            Location::Memory,
            "test",
            std::slice::from_ref(schema),
            Box::new(platform),
        )
        .expect("opens")
    }

    fn price(n: f64) -> BTreeMap<String, Value> {
        BTreeMap::from([("price".to_owned(), Value::Number(n))])
    }

    fn send(from: &Database, to: &mut Database) {
        let entries = from
            .entries_since(&to.version_vector().expect("vector"))
            .expect("entries");
        to.apply(&entries).expect("applies");
    }

    #[test]
    fn a_dropped_failure_can_be_reported_again() {
        let failure = |key: &str| RuleFailure {
            collection: "items".to_owned(),
            key: key.to_owned(),
            field: "price".to_owned(),
            rule: "custom:max".to_owned(),
            message: "no".to_owned(),
        };
        let mut failures = RuleFailures::default();
        for key in ["a", "b", "a", "b"] {
            failures.add(failure(key));
        }
        assert_eq!(failures.len(), 2);
        failures.truncate(1);
        failures.add(failure("a"));
        failures.add(failure("b"));
        assert_eq!(failures.found, [failure("a"), failure("b")]);
    }

    #[test]
    fn a_rule_whose_records_cannot_be_computed_again_is_not_registered() {
        let schema = Schema::parse(
            r#"{"version": 1, "collections": {"items": {"primaryKey": "id", "fields": {
                "id": {"type": "string"}, "price": {"type": "number", "conflicts": "custom:max"}
            }}}}"#,
        )
        .expect("schema");
        let mut a = device(b'A', &schema);
        let mut b = device(b'B', &schema);
        let mut first = price(3.0);
        first.insert("id".to_owned(), Value::from("r1"));
        a.insert("items", &first).expect("inserts");
        send(&a, &mut b);
        a.update("items", "r1", &price(5.0)).expect("updates");
        b.update("items", "r1", &price(4.0)).expect("updates");
        send(&b, &mut a);
        // Writes fail, so computing the records again fails.
        a.conn
            .execute_batch("PRAGMA query_only = ON")
            .expect("pragma");
        let max = |_: &CustomInput<'_>| Ok(Value::Number(5.0));
        assert!(a.register_rule("max", max).is_err());
        assert!(!a.rules.contains_key("max"));
        a.conn
            .execute_batch("PRAGMA query_only = OFF")
            .expect("pragma");
        a.check_derived_tables().expect("tables equal the log");
        // Registered once it can be.
        a.register_rule("max", max).expect("registers");
        a.check_derived_tables().expect("tables equal the log");
    }
}
