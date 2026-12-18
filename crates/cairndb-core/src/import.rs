//! Import (`spec/data-model.md` section 12): an export read back into a database.
//!
//! An import checks every record like an insert and stores all of them or none: in as many
//! CairnDB transactions as the size limit of a transaction needs, committed together in one
//! SQLite transaction. It reads its input a line at a time, so it holds no more than one line
//! in memory, and refuses a line longer than the app's limit.
//!
//! A binding whose input arrives in pieces, between other requests, stages it in the database
//! first (`spec/storage.md` section 4.9): [`Database::import_begin`],
//! [`Database::import_chunk`] for each piece, then [`Database::import_finish`], which reads
//! the staged text as one import. For a database in a file the input is then never in memory
//! whole, and the import is still all or nothing.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value as JsonValue;

use crate::database::{Database, View};
use crate::encoding::json::base64_decode;
use crate::error::{Error, ErrorKind, Result, err};
use crate::export::EXPORT_FORMAT;
use crate::log::LogLevel;
use crate::schema::{FieldType, ItemType};
use crate::value::Value;
use crate::write::Transaction;

/// The longest line an import reads by default, line end not counted: 4 MiB
/// ([`ImportOptions::max_line_bytes`]).
pub const DEFAULT_MAX_LINE_BYTES: usize = 4 << 20;

/// How many bytes of a line's limit each value inside its arrays and objects takes, keys
/// counted: a line may hold one value for each 16 bytes of the limit (262,144 at the default),
/// which bounds the memory its parsed form takes.
const BYTES_PER_VALUE: usize = 16;

/// The highest [`ImportOptions::max_line_bytes`]: 64 MiB. An import needs up to about 20 times
/// its line limit in memory (measured worst case 19 times: a set of very many short strings),
/// some 1.2 GiB here, near what a 32-bit program, such as one in a web browser, can hold.
pub const MAX_LINE_LIMIT: usize = 64 << 20;

/// What an import does with a record whose key the database already holds as a live record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum OnExisting {
    /// The import fails with `exists`, and nothing is stored. The default.
    #[default]
    Fail,
    /// The record is left as it is, and the line is not written.
    Skip,
    /// The record is made to show the line's values, through ordinary writes of this device
    /// (`spec/data-model.md` section 12).
    Replace,
}

/// How an import reads its records ([`Database::import_with`]). Build it with
/// [`ImportOptions::default`] and the `with_*` methods.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ImportOptions {
    /// What happens to a record whose key the database holds already.
    pub on_existing: OnExisting,
    /// The longest line the import reads, line end not counted; [`DEFAULT_MAX_LINE_BYTES`] by
    /// default. A longer line, or one with more than one value for each 16 bytes of this limit
    /// inside its arrays and objects, keys counted, fails with `invalidValue`. The memory an
    /// import needs is up to about 20 times this limit (80 MiB at the default): raise it only to
    /// import larger records, from input you trust.
    pub max_line_bytes: usize,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            on_existing: OnExisting::default(),
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
        }
    }
}

impl ImportOptions {
    /// Sets the longest line the import reads: 1 byte to [`MAX_LINE_LIMIT`]. An import with a
    /// limit out of that range fails with `invalidValue` before it reads anything.
    #[must_use]
    pub fn with_max_line_bytes(mut self, bytes: usize) -> Self {
        self.max_line_bytes = bytes;
        self
    }

    /// Fails with `invalidValue` if an option is out of its range.
    fn check(&self) -> Result<()> {
        if (1..=MAX_LINE_LIMIT).contains(&self.max_line_bytes) {
            Ok(())
        } else {
            err(
                ErrorKind::InvalidValue,
                format!(
                    "`maxLineBytes` must be from 1 to {MAX_LINE_LIMIT} bytes; got {}",
                    self.max_line_bytes
                ),
            )
        }
    }

    /// Sets what happens to a record whose key the database holds already.
    #[must_use]
    pub fn with_on_existing(mut self, on_existing: OnExisting) -> Self {
        self.on_existing = on_existing;
        self
    }
}

/// What an import stored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ImportReport {
    /// How many records it inserted.
    pub records: u64,
    /// How many existing records it replaced ([`OnExisting::Replace`]), whether or not their
    /// values changed.
    pub replaced: u64,
    /// How many existing records it left as they were ([`OnExisting::Skip`]).
    pub skipped: u64,
}

/// The staged imports of an open database: their options by number, and the next number.
#[derive(Debug, Default)]
pub(crate) struct StagedImports {
    open: BTreeMap<u64, ImportOptions>,
    next: u64,
}

impl StagedImports {
    /// Whether no staged import is under way.
    pub(crate) fn is_empty(&self) -> bool {
        self.open.is_empty()
    }
}

/// Where staged import text waits for [`Database::import_finish`] (`spec/storage.md` section
/// 4.9): a table made by the first staged import and dropped when the last one ends, when the
/// database closes, and when it opens (text left by a database that was not closed).
const STAGED_TABLE: &str = "cairn_import";

/// Drops staged import text left in the file, if there is any.
pub(crate) fn drop_staged_text(conn: &Connection) -> Result<()> {
    let left: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [STAGED_TABLE],
            |r| r.get(0),
        )
        .optional()?;
    if left.is_some() {
        conn.execute_batch(&format!("DROP TABLE {STAGED_TABLE}"))?;
        crate::database::give_back_free_pages(conn)?;
    }
    Ok(())
}

fn at_line(line: u64, error: &Error) -> Error {
    Error::new(error.kind(), format!("line {line}: {}", error.message()))
}

impl Database {
    /// Reads an export written by [`Database::export`] and inserts its records: all of them or,
    /// if any fails, none (`spec/data-model.md` section 12). As
    /// [`Database::import_with`] with the default options: a record whose key the database
    /// holds already fails the import with `exists`.
    ///
    /// # Errors
    ///
    /// As [`Database::import_with`].
    pub fn import(&mut self, input: &mut dyn BufRead) -> Result<ImportReport> {
        self.import_with(&ImportOptions::default(), input)
    }

    /// Reads an export written by [`Database::export`] and writes its records: all of them or,
    /// if any fails, none (`spec/data-model.md` section 12). Each record is checked against
    /// this database's schema, as an insert is. A record whose key the database holds already
    /// is handled as [`ImportOptions::on_existing`] says. The records are stored as several
    /// transactions if one would be larger than a transaction may be, all in one SQLite
    /// transaction, so an export of any size can be imported again, as long as each record's
    /// encoding fits in a transaction. It reads `input` a line at a time.
    ///
    /// # Errors
    ///
    /// The first record that fails, with its line number in the message:
    /// - `invalidValue` if the input is not an export, a line is not a record of a collection
    ///   the header lists, is longer than [`ImportOptions::max_line_bytes`] or holds more values
    ///   than it allows, the schema has no such collection or field, or a value does not fit;
    /// - `exists` if the database already has a record with the key, with
    ///   [`OnExisting::Fail`];
    /// - `required` if a required field has no value;
    /// - `counterOverflow` if replacing a record would take a counter's total of this device
    ///   out of 64 bits;
    /// - `formatTooNew` if the export was written in a newer export format;
    /// - `storage` if SQLite fails or `input` cannot be read.
    pub fn import_with(
        &mut self,
        options: &ImportOptions,
        input: &mut dyn BufRead,
    ) -> Result<ImportReport> {
        options.check()?;
        let report = self.write(|tx| read_import(tx, options, input))?;
        self.log(LogLevel::Info, "imported", |_| {
            format!(
                "imported {} records, replaced {}, skipped {}",
                report.records, report.replaced, report.skipped
            )
        });
        Ok(report)
    }

    /// **Not part of the API**: for bindings, and may change in any version.
    ///
    /// Begins a staged import, for a binding whose input arrives in pieces: give the text with
    /// [`Database::import_chunk`], then read it with [`Database::import_finish`], or drop it
    /// with [`Database::import_abort`]. Other requests may run in between. Returns the
    /// import's number.
    ///
    /// The text waits in the database: for a database in a file, in the file, not in memory,
    /// so the input can be larger than memory. The file grows by the input's size; the space
    /// stays in the file once the import ends, and later writes reuse it. For a database in
    /// memory, the text is in memory.
    ///
    /// # Errors
    ///
    /// `storage` if SQLite fails.
    #[doc(hidden)]
    pub fn import_begin(&mut self, options: &ImportOptions) -> Result<u64> {
        options.check()?;
        if self.staged_imports.next == 0 {
            // Numbers start at random, below 2^48, so that a number given out by another
            // opening of the database (another tab's, in a browser) is not taken for this
            // one's.
            let mut bytes = [0; 8];
            self.platform.fill_random(&mut bytes[2..])?;
            self.staged_imports.next = u64::from_be_bytes(bytes);
        }
        if self.staged_imports.is_empty() {
            // Text left behind: by a drop that failed on open or at an import's end.
            drop_staged_text(&self.conn)?;
        }
        self.conn.execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {STAGED_TABLE} (
               piece  INTEGER PRIMARY KEY,
               import INTEGER NOT NULL,
               text   BLOB NOT NULL
             ) STRICT"
        ))?;
        let staged = &mut self.staged_imports;
        staged.next += 1;
        staged.open.insert(staged.next, options.clone());
        Ok(staged.next)
    }

    /// **Not part of the API**: for bindings. Adds the next piece of a staged import's text:
    /// UTF-8 bytes, split anywhere.
    ///
    /// # Errors
    ///
    /// `invalidValue` if no staged import has the number `import`; `storage` or `storageFull`
    /// if SQLite fails.
    #[doc(hidden)]
    pub fn import_chunk(&mut self, import: u64, text: &[u8]) -> Result<()> {
        self.staged_options(import)?;
        if text.is_empty() {
            return Ok(());
        }
        self.conn.execute(
            &format!("INSERT INTO {STAGED_TABLE} (import, text) VALUES (?1, ?2)"),
            params![staged_number(import)?, text],
        )?;
        Ok(())
    }

    /// **Not part of the API**: for bindings. Reads a staged import's text as
    /// [`Database::import_with`] does, with the options it began with, and ends it: its text is
    /// dropped whether it succeeds or fails. Other requests wait while it runs.
    ///
    /// # Errors
    ///
    /// `invalidValue` if no staged import has the number `import`; otherwise as
    /// [`Database::import_with`]. Once the records are stored, a failure to drop the text is
    /// only logged: the text goes when the database closes or next opens, or when a later staged
    /// import ends with no other under way.
    #[doc(hidden)]
    pub fn import_finish(&mut self, import: u64) -> Result<ImportReport> {
        let options = self.staged_options(import)?.clone();
        let number = staged_number(import)?;
        let result = self.write(|tx| {
            let db = tx.db;
            let mut input = BufReader::new(StagedText {
                conn: &db.conn,
                import: number,
                after: 0,
                text: Vec::new(),
                at: 0,
            });
            read_import(tx, &options, &mut input)
        });
        if let Err(error) = self.end_import(import) {
            let outcome = if result.is_ok() {
                "stored"
            } else {
                "not stored"
            };
            self.log(LogLevel::Warn, "importCleanup", |_| {
                format!("the import is {outcome}, but its staged text was not dropped: {error}")
            });
        }
        let report = result?;
        self.log(LogLevel::Info, "imported", |_| {
            format!(
                "imported {} records, replaced {}, skipped {}",
                report.records, report.replaced, report.skipped
            )
        });
        Ok(report)
    }

    /// **Not part of the API**: for bindings. Ends a staged import without reading it,
    /// dropping its text. Nothing is stored.
    ///
    /// # Errors
    ///
    /// `invalidValue` if no staged import has the number `import`; `storage` if SQLite fails.
    #[doc(hidden)]
    pub fn import_abort(&mut self, import: u64) -> Result<()> {
        self.staged_options(import)?;
        self.end_import(import)
    }

    fn staged_options(&self, import: u64) -> Result<&ImportOptions> {
        self.staged_imports.open.get(&import).ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidValue,
                format!(
                    "no import {import} is under way: it ended, or the database was opened again"
                ),
            )
        })
    }

    /// Forgets a staged import and drops its text, and the table once no import is left.
    fn end_import(&mut self, import: u64) -> Result<()> {
        self.staged_imports.open.remove(&import);
        if self.staged_imports.open.is_empty() {
            self.conn
                .execute_batch(&format!("DROP TABLE IF EXISTS {STAGED_TABLE}"))?;
            crate::database::give_back_free_pages(&self.conn)?;
        } else {
            self.conn.execute(
                &format!("DELETE FROM {STAGED_TABLE} WHERE import = ?1"),
                [staged_number(import)?],
            )?;
        }
        Ok(())
    }
}

fn staged_number(import: u64) -> Result<i64> {
    i64::try_from(import)
        .map_err(|_| Error::new(ErrorKind::InvalidValue, "an import number beyond 63 bits"))
}

/// A staged import's text, read from the database a piece at a time.
struct StagedText<'c> {
    conn: &'c Connection,
    import: i64,
    /// The last piece read.
    after: i64,
    text: Vec<u8>,
    at: usize,
}

impl Read for StagedText<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.at == self.text.len() {
            let next: Option<(i64, Vec<u8>)> = self
                .conn
                .prepare_cached(&format!(
                    "SELECT piece, text FROM {STAGED_TABLE}
                     WHERE piece > ?1 AND import = ?2 ORDER BY piece LIMIT 1"
                ))
                .and_then(|mut s| {
                    s.query_row(params![self.after, self.import], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .optional()
                })
                .map_err(std::io::Error::other)?;
            let Some((piece, text)) = next else {
                return Ok(0);
            };
            self.after = piece;
            self.text = text;
            self.at = 0;
        }
        let n = out.len().min(self.text.len() - self.at);
        out[..n].copy_from_slice(&self.text[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// Reads an export from `input` into the transaction: the header, then each record line.
fn read_import(
    tx: &mut Transaction<'_>,
    options: &ImportOptions,
    input: &mut dyn BufRead,
) -> Result<ImportReport> {
    tx.split_when_full();
    let max = options.max_line_bytes;
    let mut line = Vec::new();
    if !next_line(input, 1, max, &mut line)? {
        return err(ErrorKind::InvalidValue, "the input is empty, not an export");
    }
    let header = parse_line(&line, 1, max)?;
    let collections = read_header(tx.db, &header)?;
    let mut report = ImportReport::default();
    let mut number: u64 = 1;
    loop {
        number = number.saturating_add(1);
        if !next_line(input, number, max, &mut line)? {
            break;
        }
        // Blank: JSON's whitespace only.
        if line
            .iter()
            .all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        {
            continue;
        }
        let json = parse_line(&line, number, max)?;
        import_record(tx, options, &collections, &json, &mut report)
            .map_err(|e| at_line(number, &e))?;
    }
    Ok(report)
}

/// Writes one record line as `options` say, and counts it in `report`.
fn import_record(
    tx: &mut Transaction<'_>,
    options: &ImportOptions,
    collections: &[String],
    line: &JsonValue,
    report: &mut ImportReport,
) -> Result<()> {
    let (collection, key, values) = record_line(collections, line)?;
    let view = tx.db.view(collection)?;
    let existing = options.on_existing != OnExisting::Fail && tx.exists(&view, key)?;
    if existing && options.on_existing == OnExisting::Skip {
        report.skipped += 1;
        return Ok(());
    }
    let mut record = typed_values(&view, "", values)?;
    let given = record.insert(view.def.primary_key.clone(), Value::String(key.to_owned()));
    if given.is_some_and(|given| given != Value::String(key.to_owned())) {
        return err(
            ErrorKind::InvalidValue,
            format!(
                "`values` gives the primary key `{}` another value than `key`",
                view.def.primary_key
            ),
        );
    }
    if existing {
        tx.replace(collection, key, &record)?;
        report.replaced += 1;
    } else {
        tx.insert(collection, &record)?;
        report.records += 1;
    }
    Ok(())
}

/// Reads the next line into `line`, without its line end (`\n` or `\r\n`). Returns `false` at
/// the end of the input.
fn next_line(input: &mut dyn BufRead, number: u64, max: usize, line: &mut Vec<u8>) -> Result<bool> {
    line.clear();
    // Room for the longest line and its `\r\n`: a longer one stops before its end.
    let limit = u64::try_from(max).unwrap_or(u64::MAX).saturating_add(2);
    let read = Read::take(&mut *input, limit)
        .read_until(b'\n', line)
        .map_err(|e| Error::new(ErrorKind::Storage, format!("cannot read the export: {e}")))?;
    if read == 0 {
        return Ok(false);
    }
    if line.last() == Some(&b'\n') {
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
    }
    if line.len() > max {
        return err(
            ErrorKind::InvalidValue,
            format!("line {number}: longer than the import's limit of {max} bytes"),
        );
    }
    Ok(true)
}

/// A line as JSON, once it is known to be UTF-8 and to hold no more values than a line may.
fn parse_line(line: &[u8], number: u64, max: usize) -> Result<JsonValue> {
    let text = std::str::from_utf8(line).map_err(|_| {
        Error::new(
            ErrorKind::InvalidValue,
            format!("line {number}: not UTF-8 text"),
        )
    })?;
    let most = max / BYTES_PER_VALUE;
    if values_in(text) > most {
        return err(
            ErrorKind::InvalidValue,
            format!(
                "line {number}: more than {most} values, one for each {BYTES_PER_VALUE} bytes of the import's line limit"
            ),
        );
    }
    serde_json::from_str(text).map_err(|e| {
        Error::new(
            ErrorKind::InvalidValue,
            format!("line {number}: not JSON: {e}"),
        )
    })
}

/// An upper bound of the values inside a JSON text's arrays and objects: each follows an
/// opening bracket or a comma outside strings. Counted before parsing, so that a short line of
/// many small values cannot take much more memory than its length.
fn values_in(text: &str) -> usize {
    let mut count = 0;
    let mut in_string = false;
    let mut escaped = false;
    for byte in text.bytes() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
        } else {
            match byte {
                b'"' => in_string = true,
                // `:` counts an object's key, which takes memory as its value does.
                b'[' | b'{' | b',' | b':' => count += 1,
                _ => {}
            }
        }
    }
    count
}

/// Checks an export's header and returns the collections it lists.
fn read_header(db: &Database, header: &JsonValue) -> Result<Vec<String>> {
    let not_export = || {
        Error::new(
            ErrorKind::InvalidValue,
            "line 1: not a CairnDB export header",
        )
    };
    let format = header.get("cairndbExport").ok_or_else(not_export)?;
    // A whole number too large for 64 bits is still a format number, and a newer one.
    let beyond_64_bits = format.as_i64().is_none()
        && format.is_number()
        && format.to_string().bytes().all(|b| b.is_ascii_digit());
    if beyond_64_bits {
        return err(
            ErrorKind::FormatTooNew,
            format!(
                "the export uses export format {format}; this version of CairnDB knows up to {EXPORT_FORMAT}"
            ),
        );
    }
    let format = format.as_i64().ok_or_else(not_export)?;
    if format > EXPORT_FORMAT {
        return err(
            ErrorKind::FormatTooNew,
            format!(
                "the export uses export format {format}; this version of CairnDB knows up to {EXPORT_FORMAT}"
            ),
        );
    }
    if format < 1 {
        return Err(not_export());
    }
    let list = header
        .get("collections")
        .and_then(JsonValue::as_array)
        .ok_or_else(not_export)?;
    let mut out = Vec::with_capacity(list.len());
    for name in list {
        let name = name.as_str().ok_or_else(not_export)?;
        db.view(name).map_err(|e| at_line(1, &e))?;
        out.push(name.to_owned());
    }
    Ok(out)
}

/// A record line's collection, key and values, checked for their form only.
fn record_line<'l>(
    collections: &[String],
    line: &'l JsonValue,
) -> Result<(&'l str, &'l str, &'l serde_json::Map<String, JsonValue>)> {
    let shape = || {
        Error::new(
            ErrorKind::InvalidValue,
            "a record line is {\"collection\": …, \"key\": …, \"values\": {…}}",
        )
    };
    let collection = line
        .get("collection")
        .and_then(JsonValue::as_str)
        .ok_or_else(shape)?;
    if !collections.iter().any(|c| c == collection) {
        return err(
            ErrorKind::InvalidValue,
            format!("the collection `{collection}` is not in the header"),
        );
    }
    let key = line
        .get("key")
        .and_then(JsonValue::as_str)
        .ok_or_else(shape)?;
    let values = line
        .get("values")
        .and_then(JsonValue::as_object)
        .ok_or_else(shape)?;
    Ok((collection, key, values))
}

/// Reads exported values by the schema: bytes from base64, counters from decimal strings.
/// Names the schema does not have are passed on, for the write to refuse.
fn typed_values(
    view: &View<'_>,
    prefix: &str,
    values: &serde_json::Map<String, JsonValue>,
) -> Result<BTreeMap<String, Value>> {
    let mut out = BTreeMap::new();
    for (name, json) in values {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        let bytes = |json: &JsonValue| -> Result<Value> {
            json.as_str()
                .and_then(base64_decode)
                .map(Value::Bytes)
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::InvalidValue,
                        format!("{path}: bytes are written in standard base64 with padding"),
                    )
                })
        };
        // Refused before anything of it is copied: a line's unknown fields could otherwise
        // double the memory its parsed form takes.
        let Some(def) = view.def.fields.get(&path) else {
            return err(
                ErrorKind::InvalidValue,
                format!("collection `{}` has no field `{path}`", view.name),
            );
        };
        let value = match (def, json) {
            (def, JsonValue::Object(inner)) if def.ty == FieldType::Object => {
                Value::Object(typed_values(view, &path, inner)?)
            }
            (def, _) if def.ty == FieldType::Bytes => bytes(json)?,
            // Numbers are written as storage 6.3 writes them, shortest first: read them as
            // floats, not as the whole numbers their digits may spell.
            (def, JsonValue::Number(n)) if def.ty == FieldType::Number => {
                Value::Number(n.as_f64().unwrap_or(f64::NAN))
            }
            (def, JsonValue::Array(items))
                if def.ty == FieldType::Array && def.items == Some(ItemType::Number) =>
            {
                Value::Array(
                    items
                        .iter()
                        .map(|item| match item {
                            JsonValue::Number(n) => Value::Number(n.as_f64().unwrap_or(f64::NAN)),
                            other => Value::from_json(other),
                        })
                        .collect(),
                )
            }
            (def, JsonValue::Array(items))
                if def.ty == FieldType::Array && def.items == Some(ItemType::Bytes) =>
            {
                Value::Array(items.iter().map(bytes).collect::<Result<_>>()?)
            }
            _ => Value::from_json(json),
        };
        out.insert(name.clone(), value);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_counted_outside_strings_only() {
        assert_eq!(values_in(r#"{"a":[1,2,3],"b":"x,[{"}"#), 7);
        assert_eq!(values_in(r#"{"a":"\"[,"}"#), 2);
        assert_eq!(values_in("7"), 0);
    }

    #[test]
    fn a_line_ends_at_a_line_feed_with_or_without_a_carriage_return() {
        let mut input: &[u8] = b"one\r\ntwo\nthree";
        let mut line = Vec::new();
        let mut lines = Vec::new();
        while next_line(&mut input, 1, 100, &mut line).unwrap() {
            lines.push(String::from_utf8(line.clone()).unwrap());
        }
        assert_eq!(lines, ["one", "two", "three"]);
    }

    #[test]
    fn a_line_longer_than_the_limit_is_refused_without_reading_past_it() {
        let long = vec![b'x'; 1001];
        let mut input = std::io::Cursor::new(long);
        let mut line = Vec::new();
        let error = next_line(&mut input, 4, 1000, &mut line).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidValue);
        assert!(error.message().starts_with("line 4: longer"), "{error}");
        assert!(line.len() <= 1002);

        let mut exact = vec![b'x'; 1000];
        exact.extend_from_slice(b"\r\n");
        let mut input = std::io::Cursor::new(exact);
        assert!(next_line(&mut input, 1, 1000, &mut line).unwrap());
        assert_eq!(line.len(), 1000);
    }
}
