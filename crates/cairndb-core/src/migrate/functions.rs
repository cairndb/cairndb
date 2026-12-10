//! Custom migration functions: the app registers them by name for each schema version
//! (`spec/migrations.md` section 3.4).

use std::collections::BTreeMap;
use std::sync::Arc;

use super::moving;
use crate::database::Database;
use crate::error::{ErrorKind, Result, err};
use crate::value::Value;

/// A custom migration function (`spec/migrations.md` section 3.4).
///
/// It gets the step's input: each `from` field that has a value, by its path in the version
/// before, with exact types (`integer` and `date` as [`Value::Integer`], `number` as
/// [`Value::Number`]); a field with no value is absent. A value step's function returns a
/// [`Value::Object`] of outputs by path (an output left out, or [`Value::Null`], is unset); a
/// delete step's returns [`Value::Bool`], `true` to delete the record. An `Err` is a failure,
/// with a message for the app.
///
/// It MUST be deterministic, read nothing but its input, and never change its result for an
/// input: translations are computed again whenever a record is.
pub type MigrationFunction =
    dyn Fn(&BTreeMap<String, Value>) -> std::result::Result<Value, String> + Send + Sync;

/// The custom migration functions an app registers, by the names its schemas use in `run` and
/// `delete`.
#[derive(Clone, Default)]
pub struct Migrations {
    pub(super) functions: BTreeMap<String, Arc<MigrationFunction>>,
}

impl std::fmt::Debug for Migrations {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.functions.keys()).finish()
    }
}

impl Migrations {
    /// No functions.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers `function` under `name`, replacing a function of that name.
    #[must_use]
    pub fn with<F>(mut self, name: &str, function: F) -> Self
    where
        F: Fn(&BTreeMap<String, Value>) -> std::result::Result<Value, String>
            + Send
            + Sync
            + 'static,
    {
        self.functions.insert(name.to_owned(), Arc::new(function));
        self
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Arc<MigrationFunction>> {
        self.functions.get(name)
    }
}

/// Checks a migration function's name.
pub(super) fn check_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.');
    if valid {
        Ok(())
    } else {
        err(
            ErrorKind::InvalidValue,
            format!("`{name}` is not a function name: use a-z, A-Z, 0-9, `_` and `.`"),
        )
    }
}

impl Database {
    /// Registers the custom migration function `name`, replacing the function of that name,
    /// and runs the examples of every step that uses it (`spec/migrations.md` section 3.4).
    ///
    /// The translations that failed are not tried again until the app asks
    /// ([`Database::retry_migrations`]) or opens the database with another functions build.
    ///
    /// # Errors
    ///
    /// `invalidValue` if `name` is not a valid function name.
    pub fn register_migration<F>(&mut self, name: &str, function: F) -> Result<()>
    where
        F: Fn(&BTreeMap<String, Value>) -> std::result::Result<Value, String>
            + Send
            + Sync
            + 'static,
    {
        check_name(name)?;
        let functions = std::mem::take(&mut self.migrations.functions).with(name, function);
        self.migrations.functions = functions;
        self.migrations.check(&self.chain)
    }

    /// Computes again every record with a translation that failed, with all its translations
    /// (`spec/migrations.md` section 4.4). A result replaces a failure; a step that still fails
    /// stays listed, and is not reported again.
    ///
    /// # Errors
    ///
    /// `storage` if SQLite fails.
    pub fn retry_migrations(&mut self) -> Result<()> {
        moving::retry(self)?;
        self.notify_live(&crate::live::Touched::everything());
        Ok(())
    }
}
