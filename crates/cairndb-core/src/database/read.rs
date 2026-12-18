//! Reading records by key, the version vector, and the check of the derived tables
//! (`spec/storage.md` section 7).

use std::collections::BTreeMap;

use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, params};

use super::meta::to_u64;
use super::{Database, View};
use crate::encoding::typed::column_to_value;
use crate::error::{Error, ErrorKind, Result, err};
use crate::platform::DeviceId;
use crate::schema::chain::{CollectionId, FieldId};
use crate::storage;
use crate::storage::derived;
use crate::value::{Record, Value};

/// Whether a collection has an open conflict on one of `fields`.
pub(super) fn any_conflict_on<'f>(
    conn: &Connection,
    collection: CollectionId,
    fields: impl IntoIterator<Item = &'f FieldId>,
) -> Result<bool> {
    let mut statement = conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM cairn_conflicts WHERE collection = ?1 AND field = ?2)",
    )?;
    for field in fields {
        if statement.query_row(params![collection, field], |r| r.get::<_, bool>(0))? {
            return Ok(true);
        }
    }
    Ok(false)
}

impl Database {
    /// What the platform's write-number record holds for `device`, as this file knows it
    /// (`spec/storage.md` sections 4.5 and 15.1): the id's write number plus the batch numbers
    /// claimed under it, which only a database that syncs claims; 0 for an id the file does
    /// not know. A number the platform recorded for a write is at or below it once that write
    /// is stored.
    ///
    /// **Unstable**: for the wasm package's forwarded writes. It may change or go in any
    /// version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` if SQLite fails.
    pub fn recorded_number(&self, device: &DeviceId) -> Result<u64> {
        let row: Option<(i64, i64)> = self
            .conn
            .query_row(
                "SELECT held, claimed FROM cairn_devices WHERE id = ?1 AND local = 0",
                [device.to_vec()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(match row {
            Some((held, claimed)) => to_u64(held)? + to_u64(claimed)?,
            None => 0,
        })
    }

    /// The device's version vector: for each device whose writes it holds, the highest write
    /// number held.
    ///
    /// **Unstable**: for tests and experiments, until sync between devices is built in a
    /// later version. It may change or go in any version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` if SQLite fails.
    pub fn version_vector(&self) -> Result<BTreeMap<DeviceId, u64>> {
        let mut statement = self
            .conn
            .prepare("SELECT id, held FROM cairn_devices WHERE held > 0 AND local = 0")?;
        let rows =
            statement.query_map([], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, i64>(1)?)))?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (id, held) = row?;
            let id: DeviceId = id
                .try_into()
                .map_err(|_| Error::new(ErrorKind::Storage, "a device id that is not 16 bytes"))?;
            out.insert(id, to_u64(held)?);
        }
        Ok(out)
    }

    pub(crate) fn view(&self, collection: &str) -> Result<View<'_>> {
        let schema = self.chain.schema(self.version);
        let ids = self.chain.version_ids(self.version);
        match (
            schema.collections.get_key_value(collection),
            ids.collections.get(collection),
        ) {
            (Some((name, def)), Some(&id)) => Ok(View {
                id,
                name,
                def,
                ids: &ids.fields[&id],
            }),
            _ => err(
                ErrorKind::InvalidValue,
                format!("there is no collection `{collection}`"),
            ),
        }
    }

    /// Reads one record by its primary key, or `None` if there is no such record.
    ///
    /// # Errors
    ///
    /// `invalidValue` if there is no such collection; `storage` if SQLite fails.
    pub fn get(&self, collection: &str, key: &str) -> Result<Option<Record>> {
        let view = self.view(collection)?;
        let fields: Vec<_> = view.value_fields().collect();
        let mut sql = String::from("SELECT conflict");
        for (_, id, _) in &fields {
            sql.push_str(", ");
            sql.push_str(&storage::column(*id));
        }
        sql.push_str(" FROM ");
        sql.push_str(&storage::table(view.id));
        sql.push_str(" WHERE key = ?1");
        let row: Option<Vec<SqlValue>> = self
            .conn
            .query_row(&sql, [key], |r| {
                (0..=fields.len()).map(|i| r.get(i)).collect()
            })
            .optional()?;
        let Some(row) = row else { return Ok(None) };
        let mut values = BTreeMap::new();
        values.insert(view.def.primary_key.clone(), Value::String(key.to_owned()));
        for ((path, _, def), column) in fields.iter().zip(&row[1..]) {
            if let Some(value) = column_to_value(column, def) {
                place(&mut values, path, value);
            }
        }
        let in_conflict = matches!(row[0], SqlValue::Integer(1));
        Ok(Some(Record {
            key: key.to_owned(),
            values,
            in_conflict,
            conflicts: if in_conflict {
                Some(self.read_conflicts(&view, key)?)
            } else {
                None
            },
        }))
    }

    /// Computes every record again from the change log and compares the result with the
    /// record tables and counter totals the database holds. The two must always be equal
    /// (`spec/storage.md` section 1).
    ///
    /// **Unstable**: a check for tests, which reads every record. It may change or go in any
    /// version, without notice.
    ///
    /// # Errors
    ///
    /// `storage` naming the first record that differs, or if SQLite fails.
    pub fn check_derived_tables(&self) -> Result<()> {
        let schema = self.chain.schema(self.version);
        for name in schema.collections.keys() {
            let view = self.view(name)?;
            derived::check_collection(self, &view)?;
        }
        Ok(())
    }
}

/// Puts `value` at a dotted `path` in a record's nested maps.
pub(crate) fn place(values: &mut BTreeMap<String, Value>, path: &str, value: Value) {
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
