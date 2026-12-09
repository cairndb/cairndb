//! Custom merge rules: functions the app registers by name (`spec/merge-rules.md` section 5.6).

use std::sync::Arc;

use crate::database::Database;
use crate::derive;
use crate::error::{ErrorKind, Result, err};
use crate::merge::WriteId;
use crate::platform::DeviceId;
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

/// A custom rule that failed or returned a value of the wrong type. The field is merged as
/// `keepBoth` until a later write replaces its versions.
#[derive(Clone, Debug, PartialEq, Eq)]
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

impl Database {
    /// Registers the custom rule `name` (the schema names it `custom:<name>`), and computes
    /// again every record with a change merged by it. Registering a name again replaces its
    /// function.
    ///
    /// A field whose rule is not registered on this device is merged as `keepBoth` until it is.
    ///
    /// # Errors
    ///
    /// `invalidValue` if `name` is not a valid rule name; `storage` if SQLite fails.
    pub fn register_rule<F>(&mut self, name: &str, function: F) -> Result<()>
    where
        F: Fn(&CustomInput<'_>) -> std::result::Result<Value, String> + Send + Sync + 'static,
    {
        let valid = !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.');
        if !valid {
            return err(
                ErrorKind::InvalidValue,
                format!("`{name}` is not a rule name: use a-z, A-Z, 0-9, `_` and `.`"),
            );
        }
        self.rules.insert(name.to_owned(), Arc::new(function));
        self.recompute_rule(&format!("custom:{name}"))?;
        self.notify_live(&crate::live::Touched::everything());
        Ok(())
    }

    /// The custom rule failures found since the last call, oldest first.
    pub fn take_rule_failures(&self) -> Vec<RuleFailure> {
        std::mem::take(&mut *self.rule_failures.borrow_mut())
    }

    pub(crate) fn report_rule_failure(&self, failure: RuleFailure) {
        let mut failures = self.rule_failures.borrow_mut();
        if !failures.contains(&failure) {
            failures.push(failure);
        }
    }

    /// Computes again every record that has a change merged by `rule`.
    fn recompute_rule(&self, rule: &str) -> Result<()> {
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
        let tx = crate::database::SqlTransaction::begin(&self.conn)?;
        // A step's input may read a field the rule merges: translations too are computed again.
        derive::recompute_with(self, records, crate::migrate::Reuse::None)?;
        tx.commit()
    }
}
