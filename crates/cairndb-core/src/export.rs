//! Export and import as JSON lines (`spec/data-model.md` section 12).
//!
//! An export is UTF-8 text, one canonical JSON object per line: a header, then one line per
//! record, collections by name and records by key. It holds each record's current values, not
//! its history. An import reads one back into a database whose schema has its collections,
//! checking every record like an insert, all or nothing: stored in as many transactions as the
//! size limit of a transaction needs, committed together. Both stream: neither holds more
//! than one record in memory.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};

use rusqlite::types::Value as SqlValue;
use serde_json::Value as JsonValue;

use crate::database::{Database, View};
use crate::encoding::json::{Json, base64, base64_decode};
use crate::encoding::typed::column_to_value;
use crate::error::{Error, ErrorKind, Result, err};
use crate::log::LogLevel;
use crate::merge::conflicts::Conflicts;
use crate::schema::{FieldType, ItemType};
use crate::storage;
use crate::value::Value;

/// The version of the export format this core writes and the newest it reads.
pub const EXPORT_FORMAT: i64 = 1;

/// How an export is written ([`Database::export_with`]). Build it with
/// [`ExportOptions::default`] and the `with_*` methods.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExportOptions {
    /// The collections to export, or every collection if `None`.
    pub collections: Option<Vec<String>>,
    /// Adds each record's open conflicts to its line: every field in conflict with its base and
    /// its versions' values, and whether the record has a delete conflict. Off by default.
    pub conflicts: bool,
}

impl ExportOptions {
    /// Sets the collections to export.
    #[must_use]
    pub fn with_collections<S: Into<String>>(mut self, names: impl IntoIterator<Item = S>) -> Self {
        self.collections = Some(names.into_iter().map(Into::into).collect());
        self
    }

    /// Sets whether each record's open conflicts are written.
    #[must_use]
    pub fn with_conflicts(mut self, on: bool) -> Self {
        self.conflicts = on;
        self
    }
}

/// What an import stored.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ImportReport {
    /// How many records it inserted.
    pub records: u64,
}

fn write_error(error: &std::io::Error) -> Error {
    Error::new(
        ErrorKind::Storage,
        format!("cannot write the export: {error}"),
    )
}

fn at_line(line: u64, error: &Error) -> Error {
    Error::new(error.kind(), format!("line {line}: {}", error.message()))
}

/// A value as an export writes it: the field's typed canonical form, with bytes as base64 and
/// counters as exact decimal strings.
fn to_json(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Integer(i) => Json::Int(i128::from(*i)),
        Value::Number(n) => Json::Float(*n),
        Value::String(s) => Json::Str(s.clone()),
        Value::Bytes(b) => Json::Str(base64(b)),
        Value::Array(items) => Json::Array(items.iter().map(to_json).collect()),
        Value::Object(map) => {
            Json::Object(map.iter().map(|(k, v)| (k.clone(), to_json(v))).collect())
        }
        Value::Decimal(d) => Json::Str(d.to_string()),
    }
}

/// A record's open conflicts as an export writes them: `fields`, each field in conflict by its
/// path with its `base` and its `versions`' values in write order (an absent value as `null`),
/// and `delete`, `true` when the record has a delete conflict.
fn conflicts_json(conflicts: &Conflicts) -> Json {
    let fields = conflicts
        .fields
        .iter()
        .map(|(path, conflict)| {
            let versions = conflict.versions.iter().map(|v| to_json(&v.value));
            let field = BTreeMap::from([
                ("base".to_owned(), to_json(&conflict.base)),
                ("versions".to_owned(), Json::Array(versions.collect())),
            ]);
            (path.clone(), Json::Object(field))
        })
        .collect();
    Json::Object(BTreeMap::from([
        ("fields".to_owned(), Json::Object(fields)),
        ("delete".to_owned(), Json::Bool(conflicts.delete.is_some())),
    ]))
}

/// Puts `value` at a dotted `path` in nested JSON objects.
fn place(values: &mut BTreeMap<String, Json>, path: &str, value: Json) {
    match path.split_once('.') {
        None => {
            values.insert(path.to_owned(), value);
        }
        Some((head, rest)) => {
            let entry = values
                .entry(head.to_owned())
                .or_insert_with(|| Json::Object(BTreeMap::new()));
            if let Json::Object(inner) = entry {
                place(inner, rest, value);
            }
        }
    }
}

impl Database {
    /// Writes the records of `collections`, or of every collection if `None`, to `out` as JSON
    /// lines (`spec/data-model.md` section 12). Returns how many records it wrote.
    ///
    /// The export holds each record's current values: a field in conflict gives the value it
    /// shows. It does not hold history, conflicts or the change log; [`Database::export_with`]
    /// adds conflicts.
    ///
    /// # Errors
    ///
    /// `invalidValue` if a collection does not exist; `storage` if SQLite fails or `out`
    /// cannot be written.
    pub fn export(&self, collections: Option<&[&str]>, out: &mut dyn Write) -> Result<u64> {
        let options = ExportOptions {
            collections: collections.map(|list| list.iter().map(|&n| n.to_owned()).collect()),
            ..ExportOptions::default()
        };
        self.export_with(&options, out)
    }

    /// Writes an export as [`Database::export`] does, as `options` say: with
    /// [`ExportOptions::conflicts`], each record in conflict gets its conflicts too. The format
    /// is the same, so any version that reads exports reads it, and an import ignores the
    /// conflicts.
    ///
    /// # Errors
    ///
    /// As [`Database::export`].
    pub fn export_with(&self, options: &ExportOptions, out: &mut dyn Write) -> Result<u64> {
        let collections: Option<Vec<&str>> = options
            .collections
            .as_ref()
            .map(|list| list.iter().map(String::as_str).collect());
        let collections = collections.as_deref();
        let schema = self.chain.schema(self.version);
        let mut names: Vec<&str> = match collections {
            None => schema.collections.keys().map(String::as_str).collect(),
            Some(list) => list.to_vec(),
        };
        names.sort_unstable();
        names.dedup();
        let views = names
            .iter()
            .map(|name| self.view(name))
            .collect::<Result<Vec<_>>>()?;
        let header = Json::Object(BTreeMap::from([
            (
                "cairndbExport".to_owned(),
                Json::Int(i128::from(EXPORT_FORMAT)),
            ),
            ("database".to_owned(), Json::Str(self.recorded_name()?)),
            (
                "schemaVersion".to_owned(),
                Json::Int(i128::from(self.version)),
            ),
            (
                "collections".to_owned(),
                Json::Array(names.iter().map(|&n| Json::Str(n.to_owned())).collect()),
            ),
        ]));
        writeln!(out, "{}", header.to_canonical()).map_err(|e| write_error(&e))?;
        let mut count = 0;
        for view in &views {
            count += self.export_collection(view, options.conflicts, out)?;
        }
        out.flush().map_err(|e| write_error(&e))?;
        self.log(LogLevel::Info, "exported", |_| {
            format!("exported {count} records")
        });
        Ok(count)
    }

    fn export_collection(
        &self,
        view: &View<'_>,
        conflicts: bool,
        out: &mut dyn Write,
    ) -> Result<u64> {
        let fields: Vec<_> = view.value_fields().collect();
        let mut sql = String::from("SELECT key, conflict");
        for (_, id, _) in &fields {
            sql.push_str(", ");
            sql.push_str(&storage::column(*id));
        }
        sql.push_str(" FROM ");
        sql.push_str(&storage::table(view.id));
        sql.push_str(" ORDER BY key");
        let mut statement = self.conn.prepare(&sql)?;
        let mut rows = statement.query([])?;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            let in_conflict: bool = row.get(1)?;
            let mut values = BTreeMap::new();
            for (i, (path, _, def)) in fields.iter().enumerate() {
                let column: SqlValue = row.get(i + 2)?;
                if let Some(value) = column_to_value(&column, def) {
                    place(&mut values, path, to_json(&value));
                }
            }
            let mut line = BTreeMap::from([
                ("collection".to_owned(), Json::Str(view.name.to_owned())),
                ("values".to_owned(), Json::Object(values)),
            ]);
            if conflicts
                && in_conflict
                && let Some(conflicts) = self.conflicts(view.name, &key)?
            {
                line.insert("conflicts".to_owned(), conflicts_json(&conflicts));
            }
            line.insert("key".to_owned(), Json::Str(key));
            let line = Json::Object(line);
            writeln!(out, "{}", line.to_canonical()).map_err(|e| write_error(&e))?;
            count += 1;
        }
        Ok(count)
    }

    /// Reads an export written by [`Database::export`] and inserts its records: all of them or,
    /// if any fails, none (`spec/data-model.md` section 12). Each record is checked against
    /// this database's schema, as an insert is. The records are stored as several
    /// transactions if one would be larger than a transaction may be, all in one SQLite
    /// transaction, so an export of any size can be imported again, as long as each record's
    /// encoding fits in a transaction.
    ///
    /// # Errors
    ///
    /// The first record that fails, with its line number in the message:
    /// - `invalidValue` if the input is not an export, a line is not a record of a collection
    ///   the header lists, the schema has no such collection or field, or a value does not fit;
    /// - `exists` if the database already has a record with the key;
    /// - `required` if a required field has no value;
    /// - `formatTooNew` if the export was written in a newer export format;
    /// - `storage` if SQLite fails or `input` cannot be read.
    pub fn import(&mut self, input: &mut dyn BufRead) -> Result<ImportReport> {
        let mut lines = input.lines();
        let header = match lines.next() {
            Some(line) => read_line(line, 1)?,
            None => return err(ErrorKind::InvalidValue, "the input is empty, not an export"),
        };
        let collections = self.read_header(&header)?;
        let records = self.write(|tx| {
            tx.split_when_full();
            let mut count = 0;
            for (index, line) in lines.enumerate() {
                let number = u64::try_from(index).unwrap_or(u64::MAX).saturating_add(2);
                let line = match line {
                    Ok(line) if line.trim().is_empty() => continue,
                    other => read_line(other, number)?,
                };
                let (collection, record) =
                    record_of(tx.db, &collections, &line).map_err(|e| at_line(number, &e))?;
                tx.insert(&collection, &record)
                    .map_err(|e| at_line(number, &e))?;
                count += 1;
            }
            Ok(count)
        })?;
        self.log(LogLevel::Info, "imported", |_| {
            format!("imported {records} records")
        });
        Ok(ImportReport { records })
    }

    /// The name recorded when the database was created, which a later opening may give
    /// differently.
    fn recorded_name(&self) -> Result<String> {
        Ok(self.conn.query_row(
            "SELECT value FROM cairn_meta WHERE name = 'database'",
            [],
            |r| r.get(0),
        )?)
    }

    /// Checks an export's header and returns the collections it lists.
    fn read_header(&self, header: &JsonValue) -> Result<Vec<String>> {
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
            self.view(name).map_err(|e| at_line(1, &e))?;
            out.push(name.to_owned());
        }
        Ok(out)
    }
}

fn read_line(line: std::io::Result<String>, number: u64) -> Result<JsonValue> {
    let line = line.map_err(|e| {
        // Bytes that are not UTF-8 are bad input, not a failure to read it.
        if e.kind() == std::io::ErrorKind::InvalidData {
            Error::new(
                ErrorKind::InvalidValue,
                format!("line {number}: not UTF-8 text"),
            )
        } else {
            Error::new(ErrorKind::Storage, format!("cannot read the export: {e}"))
        }
    })?;
    serde_json::from_str(&line).map_err(|e| {
        Error::new(
            ErrorKind::InvalidValue,
            format!("line {number}: not JSON: {e}"),
        )
    })
}

/// A record line as the collection's name and the record, values typed by the schema.
fn record_of(
    db: &Database,
    collections: &[String],
    line: &JsonValue,
) -> Result<(String, BTreeMap<String, Value>)> {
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
    let view = db.view(collection)?;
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
    Ok((collection.to_owned(), record))
}

/// Reads exported values by the schema: bytes from base64, counters from decimal strings.
/// Names the schema does not have are passed on, for the insert to refuse.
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
        let value = match (view.def.fields.get(&path), json) {
            (Some(def), JsonValue::Object(inner)) if def.ty == FieldType::Object => {
                Value::Object(typed_values(view, &path, inner)?)
            }
            (Some(def), _) if def.ty == FieldType::Bytes => bytes(json)?,
            // Numbers are written as storage 6.3 writes them, shortest first: read them as
            // floats, not as the whole numbers their digits may spell.
            (Some(def), JsonValue::Number(n)) if def.ty == FieldType::Number => {
                Value::Number(n.as_f64().unwrap_or(f64::NAN))
            }
            (Some(def), JsonValue::Array(items))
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
            (Some(def), JsonValue::Array(items))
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
