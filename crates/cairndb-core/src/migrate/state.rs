//! A database's migration functions, settings and reports, as it holds them while open.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use super::functions::{Migrations, check_name};
use super::reports::{MigrationFailure, ProgressHandler};
use super::{run, translate};
use crate::database::OpenOptions;
use crate::error::{ErrorKind, Result, err};
use crate::schema::chain::Chain;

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
            batch_writes: options.batch_writes,
            progress: RefCell::new(options.on_progress),
            failures: RefCell::new(Vec::new()),
            reported: Cell::new(0),
            reported_up_to: Cell::new(None),
        }
    }

    /// Checks that every custom step of `chain` names a registered function, and runs every
    /// custom step's examples (`spec/migrations.md` sections 3.2 and 3.4).
    pub fn check(&mut self, chain: &Chain) -> Result<()> {
        if self.batch_writes == 0 {
            return err(
                ErrorKind::InvalidValue,
                "`batch_writes` must be at least 1: each batch translates at least one write",
            );
        }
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
