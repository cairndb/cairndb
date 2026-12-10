//! Queries: `find`, `findOne` and `count` over one collection (`spec/query.md`), compiled to
//! SQL over the record tables (`spec/storage.md` section 7).
//!
//! A query is read from its JSON form ([`Query`]), checked against the schema version the
//! database runs, and compiled to one SQL statement, so it reads one committed state. The
//! usable-index rule of section 10.2 decides `noIndex` and the `slowQuery` warning.

mod compile;
mod index;
mod parse;

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};

use rusqlite::types::Value as SqlValue;
use serde_json::Value as Json;

pub use index::SlowQuery;
pub use parse::Query;

use crate::database::Database;
use crate::error::{Error, ErrorKind, Result};
use crate::json::base64;
use crate::storage;
use crate::typed::column_to_value;
use crate::value::{Record, Value};
use compile::{Columns, Compiled, Sql};

/// A function that receives `slowQuery` warnings.
pub type SlowQueryHandler = Box<dyn Fn(&SlowQuery) + Send>;

/// Database options for queries (`spec/query.md` section 10.3). All are off by default.
#[derive(Default)]
pub struct QueryOptions {
    /// `requireIndex`: a query with conditions or a sort but no usable index fails with
    /// `noIndex` instead of reading the whole collection.
    pub require_index: bool,
    /// Development mode: a query with no usable index gives a [`SlowQuery`] warning.
    pub development: bool,
    /// Where `slowQuery` warnings go in development mode. With none, they go to the
    /// platform's logger as `warn` entries with the event `slowQuery`, and are dropped if the
    /// platform has no logger.
    pub on_slow_query: Option<SlowQueryHandler>,
}

impl QueryOptions {
    /// Makes a query with conditions or a sort but no usable index fail with `noIndex`.
    #[must_use]
    pub fn with_require_index(mut self, on: bool) -> Self {
        self.require_index = on;
        self
    }

    /// Sets development mode.
    #[must_use]
    pub fn with_development(mut self, on: bool) -> Self {
        self.development = on;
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

/// A position in a query's order: the values of one record for each `sort` entry (`Null` for
/// no value), and its primary key (`spec/query.md` section 6.2).
#[derive(Clone, Debug, PartialEq)]
pub struct Cursor {
    /// One value per `sort` entry, in order.
    pub values: Vec<Value>,
    /// The record's primary key.
    pub key: String,
}

impl Cursor {
    /// The cursor in the query form: `{"values": [...], "key": "..."}`, for the `after` part.
    #[must_use]
    pub fn to_json(&self) -> Json {
        serde_json::json!({
            "values": self.values.iter().map(value_to_json).collect::<Vec<_>>(),
            "key": self.key,
        })
    }
}

/// What `find` returns: the records in order, and the cursor of the last one.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    /// The records that match, in the query's order, after `skip` and `limit`.
    pub records: Vec<Record>,
    /// The position of the last record returned, to read the next page with
    /// [`Query::with_after`]. `None` when no record was returned.
    pub cursor: Option<Cursor>,
}

/// The three reads of a collection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Read {
    /// The records that match, in order.
    Find,
    /// The first record `find` would return.
    FindOne,
    /// How many records match.
    Count,
}

/// How a query is run: whether it needs and has a usable index, its SQL, and SQLite's plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Explanation {
    /// Whether the query has conditions or a sort.
    pub needs_index: bool,
    /// Whether an index is usable by the rule of `spec/query.md` section 10.2.
    pub index_usable: bool,
    /// The SQL statement.
    pub sql: String,
    /// The `detail` lines of SQLite's `EXPLAIN QUERY PLAN`, in order.
    pub plan: Vec<String>,
}

/// What one read gives, for live queries: the records of `find` or `findOne` (at most one),
/// or the number `count` gives.
pub(crate) enum ReadOutput {
    Records(Vec<Record>),
    Count(u64),
}

/// A query checked and compiled for one read.
struct Prepared<'v> {
    columns: Columns<'v>,
    sql: Sql,
    sort: Vec<(String, bool)>,
    select: Option<&'v [String]>,
    needs_index: bool,
    index_usable: bool,
    slow: Option<SlowQuery>,
}

impl Database {
    /// Sets the query options (`requireIndex`, development mode).
    pub fn set_query_options(&mut self, options: QueryOptions) {
        self.query_options = options;
    }

    /// The records of `collection` that match `query`, in its order, with the cursor of the
    /// last one.
    ///
    /// # Errors
    ///
    /// - `invalidQuery` if the query does not fit the collection's current schema, saying which
    ///   part is wrong;
    /// - `noIndex` if `requireIndex` is on and no index is usable;
    /// - `invalidValue` if there is no such collection; `storage` if SQLite fails.
    pub fn find(&self, collection: &str, query: &Query) -> Result<Found> {
        let view = self.view(collection)?;
        let prepared = self.prepare(&view, query, Read::Find)?;
        self.warn(&prepared);
        self.run_find(&prepared)
    }

    /// The first record [`Database::find`] would return with `limit` 1, or `None`.
    ///
    /// # Errors
    ///
    /// As [`Database::find`].
    pub fn find_one(&self, collection: &str, query: &Query) -> Result<Option<Record>> {
        let view = self.view(collection)?;
        let prepared = self.prepare(&view, query, Read::FindOne)?;
        self.warn(&prepared);
        Ok(self.run_find(&prepared)?.records.into_iter().next())
    }

    /// How many records of `collection` match `query`, which may hold only `where` and
    /// `hasConflicts`.
    ///
    /// # Errors
    ///
    /// As [`Database::find`]; `invalidQuery` also for a query with other parts.
    pub fn count(&self, collection: &str, query: &Query) -> Result<u64> {
        let view = self.view(collection)?;
        let prepared = self.prepare(&view, query, Read::Count)?;
        self.warn(&prepared);
        self.run_count(&prepared)
    }

    /// Runs `read` as [`Database::find`], [`Database::find_one`] or [`Database::count`] do,
    /// giving the `slowQuery` warning only if `warn` is set. Live queries warn when they are
    /// subscribed, not on every update.
    pub(crate) fn run_read(
        &self,
        collection: &str,
        query: &Query,
        read: Read,
        warn: bool,
    ) -> Result<ReadOutput> {
        let view = self.view(collection)?;
        let prepared = self.prepare(&view, query, read)?;
        if warn {
            self.warn(&prepared);
        }
        Ok(match read {
            Read::Count => ReadOutput::Count(self.run_count(&prepared)?),
            Read::Find | Read::FindOne => ReadOutput::Records(self.run_find(&prepared)?.records),
        })
    }

    /// Checks and compiles `query` for `read` without running it, and gives its SQL, SQLite's
    /// plan and whether an index is usable. It neither fails with `noIndex` nor warns.
    ///
    /// **Unstable**: for tests and for finding slow queries. The SQL and the plan show how the
    /// core stores records, so this may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `invalidQuery`, `invalidValue` and `storage` as [`Database::find`].
    pub fn explain(&self, collection: &str, query: &Query, read: Read) -> Result<Explanation> {
        let view = self.view(collection)?;
        let prepared = Self::compile(&view, query, read)?;
        let mut statement = self
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {}", prepared.sql.text))?;
        let plan = statement
            .query_map(rusqlite::params_from_iter(&prepared.sql.params), |r| {
                r.get::<_, String>(3)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(Explanation {
            needs_index: prepared.needs_index,
            index_usable: prepared.index_usable,
            sql: prepared.sql.text,
            plan,
        })
    }

    /// Compiles a query and applies `requireIndex`.
    fn prepare<'v>(
        &self,
        view: &'v crate::database::View<'v>,
        query: &'v Query,
        read: Read,
    ) -> Result<Prepared<'v>> {
        let prepared = Self::compile(view, query, read)?;
        if prepared.needs_index && !prepared.index_usable && self.query_options.require_index {
            let warning = index::slow_query(view.name, view.def, query);
            return Err(Error::new(
                ErrorKind::NoIndex,
                format!(
                    "no index is usable for this query on `{}`, and requireIndex is on; suggested index: {:?}",
                    view.name, warning.suggested_index
                ),
            ));
        }
        Ok(prepared)
    }

    fn compile<'v>(
        view: &'v crate::database::View<'v>,
        query: &'v Query,
        read: Read,
    ) -> Result<Prepared<'v>> {
        if read == Read::Count {
            compile::check_count(query)?;
        }
        let columns = Columns::new(view);
        let Compiled {
            condition,
            order,
            sort,
        } = compile::compile(&columns, query)?;
        if let Some(select) = &query.select {
            compile::check_select(&columns, select)?;
        }
        let mut table = storage::table(view.id);
        table.push_str(" AS r");
        if let Some(index) = index::chosen_index(query, view.def) {
            let ids: Vec<_> = index.iter().map(|path| view.ids[path]).collect();
            table.push_str(" INDEXED BY ");
            table.push_str(&storage::index_name(view.id, &ids));
        }
        let mut sql = Sql::default();
        if read == Read::Count {
            sql.text = format!("SELECT count(*) FROM {table} WHERE ");
        } else {
            sql.text = format!("SELECT {}, r.conflict", columns.key());
            for (_, column, _) in &columns.fields {
                sql.text.push_str(", ");
                sql.text.push_str(column);
            }
            let _ = write!(sql.text, " FROM {table} WHERE ");
        }
        sql.text.push_str(&condition.text);
        sql.params = condition.params;
        if read != Read::Count {
            sql.text.push_str(" ORDER BY ");
            sql.text.push_str(&order);
            let limit = match read {
                Read::FindOne => Some(1),
                _ => query.limit,
            };
            match (limit, query.skip) {
                (None, 0) => {}
                (limit, skip) => {
                    let limit = limit.map_or(-1, |n| i64::try_from(n).unwrap_or(i64::MAX));
                    let skip = i64::try_from(skip).unwrap_or(i64::MAX);
                    let _ = write!(sql.text, " LIMIT {limit} OFFSET {skip}");
                }
            }
        }
        let needs_index = index::needs_index(query);
        let index_usable = index::usable(query, &index::first_fields(view.def));
        let slow =
            (needs_index && !index_usable).then(|| index::slow_query(view.name, view.def, query));
        Ok(Prepared {
            columns,
            sql,
            sort,
            select: query.select.as_deref(),
            needs_index,
            index_usable,
            slow,
        })
    }

    /// Gives the `slowQuery` warning in development mode.
    fn warn(&self, prepared: &Prepared<'_>) {
        let options = &self.query_options;
        if let (true, Some(warning)) = (options.development, &prepared.slow) {
            match &options.on_slow_query {
                Some(handler) => handler(warning),
                // The core writes nothing itself: the platform's logger, if any, gets it.
                None => self.log(crate::log::LogLevel::Warn, "slowQuery", |_| {
                    warning.to_string()
                }),
            }
        }
    }

    fn run_count(&self, prepared: &Prepared<'_>) -> Result<u64> {
        let n: i64 = self.conn.query_row(
            &prepared.sql.text,
            rusqlite::params_from_iter(&prepared.sql.params),
            |r| r.get(0),
        )?;
        u64::try_from(n).map_err(|_| Error::new(ErrorKind::Storage, "a negative count"))
    }

    fn run_find(&self, prepared: &Prepared<'_>) -> Result<Found> {
        let mut statement = self.conn.prepare_cached(&prepared.sql.text)?;
        let width = 2 + prepared.columns.fields.len();
        let rows = statement
            .query_map(rusqlite::params_from_iter(&prepared.sql.params), |r| {
                (0..width).map(|i| r.get::<_, SqlValue>(i)).collect()
            })?
            .collect::<rusqlite::Result<Vec<Vec<SqlValue>>>>()?;
        let mut records: Vec<Record> = rows
            .iter()
            .map(|row| prepared.record(row, prepared.select))
            .collect();
        // Each returned record carries its conflicts (`spec/query.md` section 9).
        self.attach_conflicts(prepared.columns.collection(), &mut records)?;
        let cursor = rows.last().map(|row| prepared.cursor(row));
        Ok(Found { records, cursor })
    }
}

impl Prepared<'_> {
    fn key(row: &[SqlValue]) -> String {
        match &row[0] {
            SqlValue::Text(key) => key.clone(),
            _ => String::new(),
        }
    }

    /// The record of one row, with only the selected fields if the query has `select`.
    fn record(&self, row: &[SqlValue], select: Option<&[String]>) -> Record {
        let key = Self::key(row);
        let wanted = |path: &str| {
            select.is_none_or(|paths| {
                paths.iter().any(|p| {
                    path == p
                        || path
                            .strip_prefix(p.as_str())
                            .is_some_and(|rest| rest.starts_with('.'))
                })
            })
        };
        let mut values = BTreeMap::new();
        values.insert(
            self.columns.primary_key().to_owned(),
            Value::String(key.clone()),
        );
        for ((path, _, def), column) in self.columns.fields.iter().zip(&row[2..]) {
            if wanted(path)
                && let Some(value) = column_to_value(column, def)
            {
                place(&mut values, path, value);
            }
        }
        Record {
            key,
            values,
            in_conflict: matches!(row[1], SqlValue::Integer(1)),
            conflicts: None,
        }
    }

    /// The cursor of one row.
    fn cursor(&self, row: &[SqlValue]) -> Cursor {
        let key = Self::key(row);
        let values = self
            .sort
            .iter()
            .map(|(path, is_key)| {
                if *is_key {
                    return Value::String(key.clone());
                }
                self.columns
                    .fields
                    .iter()
                    .zip(&row[2..])
                    .find(|((p, _, _), _)| p == path)
                    .and_then(|((_, _, def), column)| column_to_value(column, def))
                    .unwrap_or(Value::Null)
            })
            .collect();
        Cursor { values, key }
    }
}

/// Puts `value` at a dotted `path` in a record's nested maps.
fn place(values: &mut BTreeMap<String, Value>, path: &str, value: Value) {
    match path.split_once('.') {
        None => {
            values.insert(path.to_owned(), value);
        }
        Some((head, rest)) => {
            let entry = values
                .entry(head.to_owned())
                .or_insert_with(|| Value::Object(BTreeMap::new()));
            if let Value::Object(inner) = entry {
                place(inner, rest, value);
            }
        }
    }
}

/// A value in the query form's JSON: bytes as base64, decimals with their scale's places.
pub(crate) fn value_to_json(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Integer(i) => Json::from(*i),
        Value::Number(n) => serde_json::Number::from_f64(*n).map_or(Json::Null, Json::Number),
        Value::String(s) => Json::String(s.clone()),
        Value::Bytes(b) => Json::String(base64(b)),
        Value::Array(items) => Json::Array(items.iter().map(value_to_json).collect()),
        Value::Object(map) => Json::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), value_to_json(v)))
                .collect(),
        ),
        Value::Decimal(d) => match i64::try_from(d.units()) {
            Ok(units) if d.scale() == 0 => Json::from(units),
            _ => Json::String(d.to_string()),
        },
    }
}
