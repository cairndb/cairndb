//! What the relay's store uses of `rusqlite`, over the SQL API of a Cloudflare Durable Object, so
//! that the store (`cairndb-relay-sqlite`) is the same source there as in a file. That crate uses
//! this one under the name `rusqlite` when it is built for WebAssembly.
//!
//! What differs from SQLite in a file:
//!
//! - **Transactions.** `BEGIN`, `COMMIT` and `ROLLBACK` are not allowed there: a transaction is a
//!   function given to `transactionSync`, here [`Connection::transaction`].
//! - **Durability.** The platform holds back what an object sends until its writes are on disk, so
//!   every commit waits, also those for which the store asks less.
//! - **Pragmas.** `application_id` and `user_version` are kept in a table. `recursive_triggers`
//!   is set, since the store's sums need it. The others are the platform's own business.
//! - **Numbers** cross as JavaScript numbers, exact to 2^53. A larger one goes in as text, which a
//!   column of integers keeps exactly; read as a number it is an error, never rounded, so a query
//!   that may give one casts it to text.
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
    /// `ctx.storage`.
    #[derive(Clone)]
    pub type DurableStorage;
    #[wasm_bindgen(method, getter)]
    fn sql(this: &DurableStorage) -> SqlStorage;
    #[wasm_bindgen(method, catch, js_name = transactionSync)]
    fn transaction_sync(
        this: &DurableStorage,
        work: &mut dyn FnMut() -> std::result::Result<JsValue, JsValue>,
    ) -> std::result::Result<JsValue, JsValue>;

    #[derive(Clone)]
    type SqlStorage;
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
    static ROWS: Cell<(f64, f64)> = const { Cell::new((0.0, 0.0)) };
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
fn whole(value: i64) -> JsValue {
    if value.unsigned_abs() > EXACT.unsigned_abs() {
        return JsValue::from_str(&value.to_string());
    }
    #[allow(clippy::cast_precision_loss)]
    JsValue::from_f64(value as f64)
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
        Ok(whole(i64::from(*self)))
    }
}
macro_rules! whole_in {
    ($($t:ty),*) => {$(impl ToSql for $t {
        fn to_js(&self) -> Result<JsValue> {
            Ok(whole(
                i64::try_from(*self).map_err(|e| Error::Host(e.to_string()))?,
            ))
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

/// How many tables and the like the file holds: the store asks it to tell a new file. The platform's
/// own are not counted.
pub const COUNT_TABLES: &str = "SELECT COUNT(*) FROM sqlite_schema";

#[derive(Clone)]
pub struct Connection {
    storage: DurableStorage,
    sql: SqlStorage,
    /// Keeps it off other threads, as rusqlite's is not shared either.
    _here: Rc<()>,
}
impl Connection {
    /// The database of the object whose `ctx.storage` is `storage`.
    #[must_use]
    pub fn of_object(storage: DurableStorage) -> Self {
        Self {
            sql: storage.sql(),
            storage,
            _here: Rc::new(()),
        }
    }

    /// Runs `work` in one transaction, inside the one open now if there is one: its writes are
    /// kept if it returns true.
    pub fn transaction(&self, work: &mut dyn FnMut() -> bool) -> Result<()> {
        // `None` until `work` has returned.
        let mut kept = None;
        let mut started = false;
        let done = self.storage.transaction_sync(&mut || {
            started = true;
            let keep = work();
            kept = Some(keep);
            if keep {
                Ok(JsValue::UNDEFINED)
            } else {
                // Thrown, which is how the platform is told to undo the writes.
                Err(JsValue::NULL)
            }
        });
        match (done, kept) {
            (Ok(_), _) | (Err(_), Some(false)) => Ok(()),
            // `work` failed as a fault of the code does: its memory cannot be trusted.
            (Err(fault), None) if started => wasm_bindgen::throw_val(fault),
            (Err(error), _) => Err(host(error)),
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
            // The platform's own business.
            (
                "locking_mode" | "foreign_keys" | "journal_mode" | "synchronous"
                | "journal_size_limit",
                _,
            ) => Ok(()),
            _ => Err(Error::InvalidParameterName(name.to_owned())),
        }
    }
    pub fn execute_batch(&self, text: &str) -> Result<()> {
        self.run(text)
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
        if text == COUNT_TABLES {
            // Without the platform's own tables.
            let text =
                "SELECT COUNT(*) FROM sqlite_schema WHERE name NOT LIKE '\\_cf\\_%' ESCAPE '\\'";
            return self.prepare(text)?.query_row(params, f);
        }
        if let Some(name) = text.strip_prefix("PRAGMA ") {
            if !matches!(name, "application_id" | "user_version") {
                return Err(Error::InvalidParameterName(name.to_owned()));
            }
            let made = "SELECT 1 FROM sqlite_schema WHERE name = 'cairndb_pragmas'";
            let value = if self.prepare(made)?.exists([] as [&dyn ToSql; 0])? {
                self.prepare("SELECT value FROM cairndb_pragmas WHERE name = ?1")?
                    .query_row([name], |row| row.get::<_, i64>(0))
                    .optional()?
            } else {
                None
            };
            return f(&Row(Array::of1(&whole(value.unwrap_or(0)))));
        }
        self.prepare(text)?.query_row(params, f)
    }
}
