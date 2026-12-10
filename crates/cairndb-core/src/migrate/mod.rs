//! Data migrations (`spec/migrations.md`, `spec/storage.md` section 13).
//!
//! A schema version may declare migration steps per collection. A migration never writes:
//! each write made under an older version is **translated** into the newer version's shape
//! when its record is computed, and the translated writes merge like any others.
//!
//! - [`steps`]: the steps as a schema declares them, and the checks on them.
//! - [`run`]: running one step: built-in expressions, custom functions, examples.
//! - [`translate`]: a record's writes in their shapes at each version, the merge with them,
//!   and the derived rows of `cairn_migrated`, `cairn_migrated_changes` and
//!   `cairn_migration_failures`.
//! - [`moving`]: moving to a version with steps: translating in batches before the move's
//!   last transaction, progress, development mode, the functions build and retries.
//!
//! Custom steps call functions the app registers by name ([`Migrations`]), as custom merge
//! rules do.

pub(crate) mod moving;
pub(crate) mod run;
pub(crate) mod steps;
pub(crate) mod translate;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::chain::Chain;
use crate::database::Database;
use crate::error::{ErrorKind, Result, err};
use crate::merge::WriteId;
use crate::value::Value;

pub use steps::Step;
pub(crate) use translate::{Reuse, compute, held_rows, write_rows};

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
    functions: BTreeMap<String, Arc<MigrationFunction>>,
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

/// Settings for opening a database with migrations ([`Database::open_with`]).
pub struct OpenOptions {
    /// The custom migration functions of every schema version the app lists.
    pub migrations: Migrations,
    /// The **functions build**: a string the app changes whenever it changes its custom
    /// migration functions or merge rules. When it differs from the last opening, the
    /// translations that failed are tried again (`spec/migrations.md` section 4.4).
    pub functions_build: String,
    /// Development mode: a migration function that fails while the database moves to a new
    /// version makes the move fail with `migrationFailed`, and the database stays on the
    /// version it had. Off by default; never on in release builds.
    pub development: bool,
    /// Told the progress of each move to a version with migration steps
    /// (`spec/migrations.md` section 5.2).
    pub on_progress: Option<Box<ProgressHandler>>,
    /// About how many writes one batch translates, each batch in its own SQLite transaction,
    /// before the move's last transaction. At least 1.
    pub batch_writes: usize,
    /// The custom merge rules, in place before the database computes anything while it opens
    /// (a migration step that reads a field merged by one sees its result, not `keepBoth`).
    /// None by default. When the functions build differs from the last opening's, the records
    /// these rules merge are computed again; change the build whenever the rules change.
    pub rules: crate::merge::custom::Rules,
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            migrations: Migrations::new(),
            functions_build: String::new(),
            development: false,
            on_progress: None,
            batch_writes: 1000,
            rules: crate::merge::custom::Rules::new(),
        }
    }
}

impl OpenOptions {
    /// Sets the custom migration functions.
    #[must_use]
    pub fn with_migrations(mut self, migrations: Migrations) -> Self {
        self.migrations = migrations;
        self
    }

    /// Sets the functions build.
    #[must_use]
    pub fn with_functions_build(mut self, build: impl Into<String>) -> Self {
        self.functions_build = build.into();
        self
    }

    /// Sets development mode.
    #[must_use]
    pub fn with_development(mut self, on: bool) -> Self {
        self.development = on;
        self
    }

    /// Tells `handler` the progress of each move to a version with migration steps.
    #[must_use]
    pub fn with_progress_handler(mut self, handler: Box<ProgressHandler>) -> Self {
        self.on_progress = Some(handler);
        self
    }

    /// Sets the custom merge rules.
    #[must_use]
    pub fn with_rules(mut self, rules: crate::merge::custom::Rules) -> Self {
        self.rules = rules;
        self
    }

    /// Sets about how many writes one batch of a move translates (at least 1).
    #[must_use]
    pub fn with_batch_writes(mut self, writes: usize) -> Self {
        self.batch_writes = writes;
        self
    }
}

impl std::fmt::Debug for OpenOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenOptions")
            .field("migrations", &self.migrations)
            .field("functions_build", &self.functions_build)
            .field("development", &self.development)
            .field("batch_writes", &self.batch_writes)
            .field("rules", &self.rules)
            .finish_non_exhaustive()
    }
}

/// A handler of [`MigrationProgress`] events.
pub type ProgressHandler = dyn FnMut(&MigrationProgress) + Send;

/// The progress of a move to a schema version with migration steps (`migrationProgress`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MigrationProgress {
    /// The version the database moves to.
    pub version: u32,
    /// How many writes are translated so far.
    pub translated: u64,
    /// How many writes the move translates in all.
    pub total: u64,
}

/// A translation whose step failed (`migrationFailed`, `spec/migrations.md` section 4.4). The
/// step's outputs keep older values for that write until a retry succeeds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationFailure {
    /// The schema version of the step.
    pub version: u32,
    /// The collection.
    pub collection: String,
    /// The record's key.
    pub key: String,
    /// The step's place in that version's `migrate` list as the app wrote it, from 0.
    pub step: u32,
    /// The write whose translation failed.
    pub write: WriteId,
    /// What went wrong.
    pub message: String,
}

/// A database's migration settings and what it has to tell the app.
pub(crate) struct State {
    pub functions: Migrations,
    /// Custom steps whose examples do not match, by version, collection and place, with why.
    pub bad_steps: BTreeMap<(u32, String, u32), String>,
    pub development: bool,
    pub build: String,
    pub batch_writes: usize,
    pub progress: RefCell<Option<Box<ProgressHandler>>>,
    /// Failures not yet taken by the app.
    pub failures: RefCell<Vec<MigrationFailure>>,
    /// Failures reported since the database was opened: development mode checks it on a move.
    pub reported: Cell<u64>,
    /// During a move's last transaction, the last version whose failures were reported.
    pub reported_up_to: Cell<Option<u32>>,
}

impl Default for State {
    fn default() -> Self {
        Self::new(OpenOptions::default())
    }
}

impl State {
    pub fn new(options: OpenOptions) -> Self {
        Self {
            functions: options.migrations,
            bad_steps: BTreeMap::new(),
            development: options.development,
            build: options.functions_build,
            batch_writes: options.batch_writes.max(1),
            progress: RefCell::new(options.on_progress),
            failures: RefCell::new(Vec::new()),
            reported: Cell::new(0),
            reported_up_to: Cell::new(None),
        }
    }

    /// Checks that every custom step of `chain` names a registered function, and runs every
    /// custom step's examples (`spec/migrations.md` sections 3.2 and 3.4).
    pub fn check(&mut self, chain: &Chain) -> Result<()> {
        for name in self.functions.functions.keys() {
            check_name(name)?;
        }
        let mut bad = BTreeMap::new();
        for version in 2..=chain.newest() {
            let schema = chain.schema(version);
            let old = chain.schema(version - 1);
            for (name, collection) in &schema.collections {
                for (place, step) in collection.migrate.iter().enumerate() {
                    let Some(function) = step.function() else {
                        continue;
                    };
                    if self.functions.get(function).is_none() {
                        return err(
                            ErrorKind::InvalidSchema,
                            format!(
                                "version {version}, collection `{name}`: no migration function `{function}` is registered"
                            ),
                        );
                    }
                    let old_collection = &old.collections[name];
                    let inputs = step
                        .from
                        .iter()
                        .filter_map(|p| Some((p.clone(), translate::input_def(old_collection, p)?)))
                        .collect();
                    let outputs = step
                        .outputs()
                        .into_iter()
                        .map(|p| (p.to_owned(), &collection.fields[p]))
                        .collect();
                    if let Err(why) = run::check_examples(step, &inputs, &outputs, &self.functions)
                    {
                        let place = u32::try_from(place).unwrap_or(u32::MAX);
                        bad.insert((version, name.clone(), place), why);
                    }
                }
            }
        }
        self.bad_steps = bad;
        Ok(())
    }
}

/// Checks a migration function's name.
fn check_name(name: &str) -> Result<()> {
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

    /// The failed translations found since the last call, oldest first (`migrationFailed`).
    pub fn take_migration_failures(&self) -> Vec<MigrationFailure> {
        std::mem::take(&mut *self.migrations.failures.borrow_mut())
    }

    /// Sets the handler told the progress of later moves to versions with migration steps.
    pub fn on_migration_progress<F>(&mut self, handler: F)
    where
        F: FnMut(&MigrationProgress) + Send + 'static,
    {
        *self.migrations.progress.borrow_mut() = Some(Box::new(handler));
    }

    pub(crate) fn report_migration_failure(&self, failure: MigrationFailure) {
        self.migrations
            .reported
            .set(self.migrations.reported.get() + 1);
        self.migrations.failures.borrow_mut().push(failure);
    }
}
