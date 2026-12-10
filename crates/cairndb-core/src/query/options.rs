//! Query options: whether a query must use an index, development mode, and the handler of
//! `slowQuery` warnings (`spec/query.md` section 10).

use std::fmt::{self};

use super::index::SlowQuery;
use crate::database::Database;

/// A function that receives `slowQuery` warnings.
pub type SlowQueryHandler = Box<dyn Fn(&SlowQuery) + Send>;

/// Changes to a database's options for queries (`spec/query.md` section 10.3): each option
/// given replaces the database's, and each left out (`None`) keeps it. All are off when a
/// database opens. Build one with [`QueryOptions::default`] and the `with_*` methods.
#[derive(Default)]
#[non_exhaustive]
pub struct QueryOptions {
    /// `requireIndex`: a query with conditions or a sort but no usable index fails with
    /// `noIndex` instead of reading the whole collection.
    pub require_index: Option<bool>,
    /// Development mode: a query with no usable index gives a [`SlowQuery`] warning.
    pub development: Option<bool>,
    /// Where `slowQuery` warnings go in development mode. With none ever given, they go to
    /// the platform's logger as `warn` entries with the event `slowQuery`, and are dropped if
    /// the platform has no logger. Once a handler is given, a later one replaces it; there is no
    /// way back to the logger.
    pub on_slow_query: Option<SlowQueryHandler>,
}

impl QueryOptions {
    /// Turns on or off `requireIndex`: a query with conditions or a sort but no usable index
    /// fails with `noIndex`.
    #[must_use]
    pub fn with_require_index(mut self, on: bool) -> Self {
        self.require_index = Some(on);
        self
    }

    /// Turns on or off development mode.
    #[must_use]
    pub fn with_development(mut self, on: bool) -> Self {
        self.development = Some(on);
        self
    }

    /// Sends `slowQuery` warnings to `handler`.
    #[must_use]
    pub fn with_slow_query_handler(mut self, handler: SlowQueryHandler) -> Self {
        self.on_slow_query = Some(handler);
        self
    }
}

impl fmt::Debug for QueryOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QueryOptions")
            .field("require_index", &self.require_index)
            .field("development", &self.development)
            .field("on_slow_query", &self.on_slow_query.is_some())
            .finish()
    }
}

/// A database's options for queries, as [`QueryOptions`] last left them.
#[derive(Default)]
pub(crate) struct ActiveQueryOptions {
    pub(crate) require_index: bool,
    pub(crate) development: bool,
    pub(crate) on_slow_query: Option<SlowQueryHandler>,
}

impl Database {
    /// Changes the options for queries (`requireIndex`, development mode, the `slowQuery`
    /// handler): each option `options` gives replaces the current one, and each it leaves out
    /// keeps its value.
    pub fn set_query_options(&mut self, options: QueryOptions) {
        let active = &mut self.query_options;
        if let Some(on) = options.require_index {
            active.require_index = on;
        }
        if let Some(on) = options.development {
            active.development = on;
        }
        if let Some(handler) = options.on_slow_query {
            active.on_slow_query = Some(handler);
        }
    }
}
