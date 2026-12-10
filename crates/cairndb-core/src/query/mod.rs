//! Queries: `find`, `findOne` and `count` over one collection (`spec/query.md`), compiled to
//! SQL over the record tables (`spec/storage.md` section 7).
//!
//! A query is read from its JSON form ([`Query`]), checked against the schema version the
//! database runs, and compiled to one SQL statement, so it reads one committed state. The
//! usable-index rule of section 10.2 decides `noIndex` and the `slowQuery` warning.
//!
//! - [`parse`]: a query's JSON form, read and checked.
//! - [`compile`]: a query compiled to SQL against the schema version the database runs.
//! - [`index`]: the usable-index rule, and `slowQuery` warnings.
//! - [`options`]: the options that apply to every query of a database.
//! - [`read`]: running a query, its results and cursors, and `explain`.

mod compile;
mod index;
mod options;
mod parse;
mod read;

pub use index::SlowQuery;
pub(crate) use options::ActiveQueryOptions;
pub use options::{QueryOptions, SlowQueryHandler};
pub use parse::Query;
pub(crate) use read::ReadOutput;
pub use read::{Cursor, Explanation, Found, Read};
