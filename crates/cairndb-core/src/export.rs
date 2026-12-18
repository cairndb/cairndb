//! Export as JSON lines (`spec/data-model.md` section 12).
//!
//! An export is UTF-8 text, one canonical JSON object per line: a header, then one line per
//! record, collections by name and records by key. It holds each record's current values, not
//! its history. It streams: it holds no more than one record in memory. [`crate::import`]
//! reads one back.

use std::collections::BTreeMap;
use std::io::Write;

use rusqlite::types::Value as SqlValue;

use crate::database::{Database, View};
use crate::encoding::json::{Json, base64};
use crate::encoding::typed::column_to_value;
use crate::error::{Error, ErrorKind, Result};
use crate::log::LogLevel;
use crate::merge::conflicts::Conflicts;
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

fn write_error(error: &std::io::Error) -> Error {
    Error::new(
        ErrorKind::Storage,
        format!("cannot write the export: {error}"),
    )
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

    /// The name recorded when the database was created, which a later opening may give
    /// differently.
    fn recorded_name(&self) -> Result<String> {
        Ok(self.conn.query_row(
            "SELECT value FROM cairn_meta WHERE name = 'database'",
            [],
            |r| r.get(0),
        )?)
    }
}
