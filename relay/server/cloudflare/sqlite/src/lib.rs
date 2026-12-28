//! What the relay's store uses of `rusqlite`, over the SQL API of a Cloudflare Durable Object, so
//! that the store (`cairndb-relay-sqlite`) is the same source there as in a file. That crate uses
//! this one under the name `rusqlite` when it is built for WebAssembly.
//!
//! What differs from SQLite in a file:
//!
//! - **Transactions.** `BEGIN`, `COMMIT` and `ROLLBACK` are not allowed there. The host runs each
//!   event of the relay in one `transactionSync`. A rollback is noted here
//!   ([`take_rolled_back`]), and the host then throws, which undoes every write of the event.
//! - **Durability.** The platform holds back what an object sends until its writes are on disk, so
//!   every commit waits, also those for which the store asks less.
//! - **Pragmas.** `application_id` and `user_version` are kept in a table. `recursive_triggers`
//!   is set, since the store's sums need it. The others are the platform's own business.
//! - **Numbers** cross as JavaScript numbers. One past 2^53 is an error, never rounded.
//!
//! On targets other than `wasm32-unknown-unknown` the crate is empty.

#![cfg(all(target_family = "wasm", target_os = "unknown"))]
#![allow(
    clippy::missing_errors_doc,
    missing_docs,
    clippy::needless_pass_by_value,
    reason = "the names and errors are rusqlite's, whose documentation says what each does"
)]

use std::cell::Cell;
use std::rc::Rc;

use js_sys::{Array, ArrayBuffer, Uint8Array};
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
extern "C" {
    /// `ctx.storage.sql`.
    #[derive(Clone)]
    pub type SqlStorage;
    #[wasm_bindgen(method, catch, variadic)]
    fn exec(
        this: &SqlStorage,
        query: &str,
        bindings: &Array,
    ) -> std::result::Result<Cursor, JsValue>;

    type Cursor;
    #[wasm_bindgen(method, catch)]
    fn raw(this: &Cursor) -> std::result::Result<RawRows, JsValue>;
    #[wasm_bindgen(method, getter, js_name = rowsRead)]
    fn rows_read(this: &Cursor) -> f64;
    #[wasm_bindgen(method, getter, js_name = rowsWritten)]
    fn rows_written(this: &Cursor) -> f64;

    type RawRows;
    #[wasm_bindgen(method, catch)]
    fn next(this: &RawRows) -> std::result::Result<Step, JsValue>;

    type Step;
    #[wasm_bindgen(method, getter)]
    fn done(this: &Step) -> bool;
    #[wasm_bindgen(method, getter)]
    fn value(this: &Step) -> Array;
}

thread_local! {
    static ROLLED_BACK: Cell<bool> = const { Cell::new(false) };
    static ROWS: Cell<(f64, f64)> = const { Cell::new((0.0, 0.0)) };
}

/// Whether a transaction was rolled back since the last call.
#[must_use]
pub fn take_rolled_back() -> bool {
    ROLLED_BACK.replace(false)
}

/// The rows read and written since the last call, as Cloudflare bills them.
#[must_use]
pub fn take_rows() -> (f64, f64) {
    ROWS.replace((0.0, 0.0))
}

fn count(cursor: &Cursor) {
    let (read, written) = ROWS.get();
    ROWS.set((read + cursor.rows_read(), written + cursor.rows_written()));
}

#[derive(Debug)]
pub enum Error {
    QueryReturnedNoRows,
    InvalidParameterName(String),
    Host(String),
}
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Error {}

fn host(error: JsValue) -> Error {
    let text = error
        .dyn_ref::<js_sys::Error>()
        .map_or_else(|| format!("{error:?}"), |e| String::from(e.message()));
    Error::Host(text)
}

// Values in.

pub trait ToSql {
    fn to_js(&self) -> Result<JsValue>;
}
fn blob(bytes: &[u8]) -> JsValue {
    Uint8Array::from(bytes).buffer().into()
}
const EXACT: i64 = 1 << 53;
fn whole(value: i64) -> Result<JsValue> {
    if value.abs() > EXACT {
        return Err(Error::Host(format!("{value} is past 2^53")));
    }
    #[allow(clippy::cast_precision_loss)]
    Ok(JsValue::from_f64(value as f64))
}
impl ToSql for [u8] {
    fn to_js(&self) -> Result<JsValue> {
        Ok(blob(self))
    }
}
impl<const N: usize> ToSql for [u8; N] {
    fn to_js(&self) -> Result<JsValue> {
        Ok(blob(self))
    }
}
impl ToSql for Vec<u8> {
    fn to_js(&self) -> Result<JsValue> {
        Ok(blob(self))
    }
}
impl ToSql for str {
    fn to_js(&self) -> Result<JsValue> {
        Ok(JsValue::from_str(self))
    }
}
impl ToSql for String {
    fn to_js(&self) -> Result<JsValue> {
        Ok(JsValue::from_str(self))
    }
}
impl ToSql for bool {
    fn to_js(&self) -> Result<JsValue> {
        whole(i64::from(*self))
    }
}
macro_rules! whole_in {
    ($($t:ty),*) => {$(impl ToSql for $t {
        fn to_js(&self) -> Result<JsValue> {
            whole(i64::try_from(*self).map_err(|e| Error::Host(e.to_string()))?)
        }
    })*};
}
whole_in!(i64, u64, u32, i32, usize);
impl<T: ToSql> ToSql for Option<T> {
    fn to_js(&self) -> Result<JsValue> {
        self.as_ref().map_or(Ok(JsValue::NULL), ToSql::to_js)
    }
}
impl<T: ToSql + ?Sized> ToSql for &T {
    fn to_js(&self) -> Result<JsValue> {
        (**self).to_js()
    }
}

pub trait Params {
    fn bind(self) -> Result<Array>;
}
impl Params for &[&dyn ToSql] {
    fn bind(self) -> Result<Array> {
        let out = Array::new();
        for value in self {
            out.push(&value.to_js()?);
        }
        Ok(out)
    }
}
impl Params for [&dyn ToSql; 0] {
    fn bind(self) -> Result<Array> {
        Ok(Array::new())
    }
}
impl<T: ToSql> Params for [T; 1] {
    fn bind(self) -> Result<Array> {
        Ok(Array::of1(&self[0].to_js()?))
    }
}

#[macro_export]
macro_rules! params {
    ($($value:expr),* $(,)?) => { &[$(&$value as &dyn $crate::ToSql),*] as &[&dyn $crate::ToSql] };
}

// Values out.

pub trait FromSql: Sized {
    fn from_js(value: &JsValue) -> Option<Self>;
}
impl FromSql for Vec<u8> {
    fn from_js(value: &JsValue) -> Option<Self> {
        Some(Uint8Array::new(value.dyn_ref::<ArrayBuffer>()?).to_vec())
    }
}
impl<const N: usize> FromSql for [u8; N] {
    fn from_js(value: &JsValue) -> Option<Self> {
        Vec::<u8>::from_js(value)?.try_into().ok()
    }
}
impl FromSql for String {
    fn from_js(value: &JsValue) -> Option<Self> {
        value.as_string()
    }
}
impl FromSql for i64 {
    fn from_js(value: &JsValue) -> Option<Self> {
        let number = value.as_f64()?;
        #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
        (number.fract() == 0.0 && number.abs() <= EXACT as f64).then_some(number as i64)
    }
}
impl FromSql for u64 {
    fn from_js(value: &JsValue) -> Option<Self> {
        i64::from_js(value)?.try_into().ok()
    }
}
impl FromSql for bool {
    fn from_js(value: &JsValue) -> Option<Self> {
        i64::from_js(value).map(|n| n != 0)
    }
}
impl<T: FromSql> FromSql for Option<T> {
    fn from_js(value: &JsValue) -> Option<Self> {
        if value.is_null() || value.is_undefined() {
            Some(None)
        } else {
            T::from_js(value).map(Some)
        }
    }
}

pub struct Row(Array);
impl Row {
    pub fn get<I: Into<Index>, T: FromSql>(&self, index: I) -> Result<T> {
        let index = index.into().0;
        T::from_js(&self.0.get(index)).ok_or_else(|| Error::Host(format!("column {index}")))
    }
}
pub struct Index(u32);
impl From<i32> for Index {
    fn from(value: i32) -> Self {
        Self(value.unsigned_abs())
    }
}

pub struct Rows {
    cursor: Cursor,
    raw: RawRows,
    row: Option<Row>,
}
impl Rows {
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<&Row>> {
        let step = self.raw.next().map_err(host)?;
        self.row = (!step.done()).then(|| Row(step.value()));
        Ok(self.row.as_ref())
    }
}
impl Drop for Rows {
    fn drop(&mut self) {
        count(&self.cursor);
    }
}

pub struct MappedRows<F> {
    rows: Rows,
    f: F,
}
impl<T, F: FnMut(&Row) -> Result<T>> Iterator for MappedRows<F> {
    type Item = Result<T>;
    fn next(&mut self) -> Option<Self::Item> {
        match self.rows.next() {
            Ok(Some(row)) => Some((self.f)(row)),
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        }
    }
}

pub struct Statement {
    sql: SqlStorage,
    text: String,
}
impl Statement {
    pub fn query<P: Params>(&mut self, params: P) -> Result<Rows> {
        let cursor = self.sql.exec(&self.text, &params.bind()?).map_err(host)?;
        let raw = cursor.raw().map_err(host)?;
        Ok(Rows {
            cursor,
            raw,
            row: None,
        })
    }
    pub fn query_map<T, P: Params, F: FnMut(&Row) -> Result<T>>(
        &mut self,
        params: P,
        f: F,
    ) -> Result<MappedRows<F>> {
        Ok(MappedRows {
            rows: self.query(params)?,
            f,
        })
    }
    pub fn query_row<T, P: Params, F: FnOnce(&Row) -> Result<T>>(
        &mut self,
        params: P,
        f: F,
    ) -> Result<T> {
        let mut rows = self.query(params)?;
        rows.next()?.map_or(Err(Error::QueryReturnedNoRows), f)
    }
    pub fn exists<P: Params>(&mut self, params: P) -> Result<bool> {
        Ok(self.query(params)?.next()?.is_some())
    }
    pub fn execute<P: Params>(&mut self, params: P) -> Result<usize> {
        let cursor = self.sql.exec(&self.text, &params.bind()?).map_err(host)?;
        count(&cursor);
        let changed = self
            .sql
            .exec("SELECT changes()", &Array::new())
            .map_err(host)?;
        let step = changed.raw().map_err(host)?.next().map_err(host)?;
        Row(step.value())
            .get::<_, u64>(0)
            .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
    }
}

pub trait OptionalExtension<T> {
    fn optional(self) -> Result<Option<T>>;
}
impl<T> OptionalExtension<T> for Result<T> {
    fn optional(self) -> Result<Option<T>> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(Error::QueryReturnedNoRows) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

pub trait PragmaValue {
    fn number(&self) -> Option<i64>;
}
impl PragmaValue for &str {
    fn number(&self) -> Option<i64> {
        None
    }
}
impl PragmaValue for i64 {
    fn number(&self) -> Option<i64> {
        Some(*self)
    }
}

#[derive(Clone)]
pub struct Connection {
    sql: SqlStorage,
    /// Keeps it off other threads, as rusqlite's is not shared either.
    _here: Rc<()>,
}
impl Connection {
    /// A key of 32 bytes that the object keeps: `fresh` the first time.
    ///
    /// # Errors
    ///
    /// The platform's error.
    pub fn kept_key(&self, fresh: &[u8; 32]) -> Result<[u8; 32]> {
        self.run("CREATE TABLE IF NOT EXISTS cairndb_key (key BLOB NOT NULL)")?;
        let kept = self
            .prepare("SELECT key FROM cairndb_key")?
            .query_row([] as [&dyn ToSql; 0], |row| row.get(0))
            .optional()?;
        if let Some(key) = kept {
            return Ok(key);
        }
        self.prepare("INSERT INTO cairndb_key VALUES (?1)")?
            .execute([fresh])?;
        Ok(*fresh)
    }

    /// The database of the object whose `ctx.storage.sql` is `sql`.
    #[must_use]
    pub fn of_object(sql: SqlStorage) -> Self {
        Self {
            sql,
            _here: Rc::new(()),
        }
    }
    fn run(&self, text: &str) -> Result<()> {
        let cursor = self.sql.exec(text, &Array::new()).map_err(host)?;
        count(&cursor);
        Ok(())
    }
    pub fn pragma_update(
        &self,
        _: Option<&str>,
        name: &str,
        value: impl PragmaValue,
    ) -> Result<()> {
        match (name, value.number()) {
            // The sums of bytes depend on it: a row that `INSERT OR REPLACE` takes away counts.
            ("recursive_triggers", _) => self.run("PRAGMA recursive_triggers = ON"),
            ("application_id" | "user_version", Some(number)) => {
                self.run("CREATE TABLE IF NOT EXISTS cairndb_pragmas (name TEXT PRIMARY KEY, value INTEGER)")?;
                self.run(&format!(
                    "INSERT OR REPLACE INTO cairndb_pragmas VALUES ('{name}', {number})"
                ))
            }
            _ => Ok(()),
        }
    }
    pub fn execute_batch(&self, text: &str) -> Result<()> {
        match text.trim().trim_end_matches(';') {
            "BEGIN IMMEDIATE" | "COMMIT" => Ok(()),
            "ROLLBACK" => {
                ROLLED_BACK.set(true);
                Ok(())
            }
            _ => self.run(text),
        }
    }
    pub fn prepare(&self, text: &str) -> Result<Statement> {
        Ok(Statement {
            sql: self.sql.clone(),
            text: text.to_owned(),
        })
    }
    pub fn prepare_cached(&self, text: &str) -> Result<Statement> {
        self.prepare(text)
    }
    pub fn query_row<T, P: Params, F: FnOnce(&Row) -> Result<T>>(
        &self,
        text: &str,
        params: P,
        f: F,
    ) -> Result<T> {
        if text == "SELECT COUNT(*) FROM sqlite_schema" {
            // Without the platform's own tables.
            let text =
                "SELECT COUNT(*) FROM sqlite_schema WHERE name NOT LIKE '\\_cf\\_%' ESCAPE '\\'";
            return self.prepare(text)?.query_row(params, f);
        }
        if let Some(name) = text.strip_prefix("PRAGMA ") {
            let made = "SELECT 1 FROM sqlite_schema WHERE name = 'cairndb_pragmas'";
            let value = if self.prepare(made)?.exists([] as [&dyn ToSql; 0])? {
                self.prepare("SELECT value FROM cairndb_pragmas WHERE name = ?1")?
                    .query_row([name], |row| row.get::<_, i64>(0))
                    .optional()?
            } else {
                None
            };
            return f(&Row(Array::of1(&whole(value.unwrap_or(0))?)));
        }
        self.prepare(text)?.query_row(params, f)
    }
}
