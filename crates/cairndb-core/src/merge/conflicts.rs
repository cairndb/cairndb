//! A record's conflicts, and resolving them (`spec/merge-rules.md` sections 6 to 8).
//!
//! Conflicts are read from `cairn_conflicts` and `cairn_delete_conflicts`, whose rows point to
//! writes in the log. So the values an open conflict refers to stay readable whatever the
//! history setting (`spec/data-model.md` section 8.2).

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, params};

use crate::database::{Database, View};
use crate::encoding::cbor::{self, Item};
use crate::encoding::typed::{FieldValue, coerce, decode_field};
use crate::error::{Error, ErrorKind, Result, err};
use crate::merge::custom::Version;
use crate::merge::{WriteId, to_value};
use crate::migrate::stand_in;
use crate::migrate::translate::{ChangeBytes, change_bytes};
use crate::platform::DeviceId;
use crate::schema::chain::FieldId;
use crate::schema::{FieldDef, FieldType};
use crate::sort::sort_by_key;
use crate::storage::derived::role;
use crate::storage::{kind, op};
use crate::value::Value;
use crate::write::{Change, Transaction};

/// A record's open conflicts.
#[derive(Clone, Debug, PartialEq)]
pub struct Conflicts {
    /// Field conflicts, by field path.
    pub fields: BTreeMap<String, FieldConflict>,
    /// The delete conflict, if the record has one.
    pub delete: Option<DeleteConflict>,
}

/// One field's open conflict (`spec/merge-rules.md` section 6.1).
#[derive(Clone, Debug, PartialEq)]
pub struct FieldConflict {
    /// The value before the competing changes; [`Value::Null`] if absent.
    pub base: Value,
    /// The competing versions, in write order, latest last.
    pub versions: Vec<Version>,
    /// The value the field shows meanwhile: the latest version's.
    pub provisional: Value,
}

/// A record's open delete conflict (`spec/merge-rules.md` section 8).
#[derive(Clone, Debug, PartialEq)]
pub struct DeleteConflict {
    /// Every open delete, in write order. Where one device and time is shown, it is the last.
    pub deletes: Vec<Deletion>,
}

/// One delete of a delete conflict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deletion {
    /// The person who deleted the record. Always `None` until the shared spaces add-on.
    pub author: Option<String>,
    /// The device that deleted it.
    pub device: DeviceId,
    /// When: the wall part of the delete's clock reading.
    pub time: i64,
    /// The delete's write id.
    pub write: WriteId,
}

/// A write as conflicts show it: its device id, clock reading and number.
struct WriteInfo {
    device: DeviceId,
    wall: i64,
    count: i64,
    number: i64,
}

fn corrupt(what: &str) -> Error {
    Error::new(ErrorKind::Storage, format!("the change log holds {what}"))
}

fn write_info(conn: &Connection, dev: i64, number: i64) -> Result<WriteInfo> {
    let (device, wall, count): (Vec<u8>, i64, i64) = conn
        .prepare_cached(
            "SELECT d.id, w.wall, w.count FROM cairn_writes w JOIN cairn_devices d ON d.dev = w.dev
             WHERE w.dev = ?1 AND w.number = ?2",
        )?
        .query_row(params![dev, number], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    Ok(WriteInfo {
        device: device
            .try_into()
            .map_err(|_| corrupt("a device id that is not 16 bytes"))?,
        wall,
        count,
        number,
    })
}

/// The value a write sets a field to, in its shape at the device's version (`spec/storage.md`
/// section 8).
fn change_value(
    db: &Database,
    dev: i64,
    number: i64,
    field: FieldId,
    def: &FieldDef,
) -> Result<Value> {
    let bytes = change_bytes(db, dev, number, field)?;
    match bytes {
        Some(ChangeBytes::Known(bytes)) => decode_value(&bytes, def),
        // The base of a conflict that its step does not give again shows as no value.
        Some(ChangeBytes::Unknown) | None => Ok(Value::Null),
    }
}

fn decode_value(bytes: &[u8], def: &FieldDef) -> Result<Value> {
    let item =
        cbor::decode(bytes).map_err(|_| corrupt("a value that is not deterministic CBOR"))?;
    if matches!(item, Item::Null) {
        return Ok(Value::Null);
    }
    let value: Option<FieldValue> = decode_field(&item, def);
    if value.is_none() {
        return Err(corrupt("a value that does not fit its field"));
    }
    Ok(to_value(value, def))
}

fn write_id(info: &WriteInfo) -> WriteId {
    WriteId {
        device: info.device,
        number: u64::try_from(info.number).unwrap_or(0),
    }
}

impl Database {
    /// A record's open conflicts, or `None` if there is no such record.
    ///
    /// # Errors
    ///
    /// `invalidValue` if there is no such collection; `storage` if SQLite fails.
    pub fn conflicts(&self, collection: &str, key: &str) -> Result<Option<Conflicts>> {
        let view = self.view(collection)?;
        let exists = self
            .conn
            .query_row(
                &format!(
                    "SELECT 1 FROM {} WHERE key = ?1",
                    crate::storage::table(view.id)
                ),
                [key],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !exists {
            return Ok(None);
        }
        self.read_conflicts(&view, key).map(Some)
    }

    /// Fills in the conflicts of the records in conflict among `records`, of the collection
    /// with id `collection`.
    pub(crate) fn attach_conflicts(
        &self,
        collection: crate::schema::chain::CollectionId,
        records: &mut [crate::value::Record],
    ) -> Result<()> {
        let Some(view) = self.view_by_id(collection) else {
            return Ok(());
        };
        for record in records.iter_mut().filter(|r| r.in_conflict) {
            record.conflicts = Some(self.read_conflicts(&view, &record.key)?);
        }
        Ok(())
    }

    /// The open conflicts of a record that exists.
    pub(crate) fn read_conflicts(&self, view: &View<'_>, key: &str) -> Result<Conflicts> {
        let rows = self
            .conn
            .prepare_cached(
                "SELECT field, role, dev, number, value FROM cairn_conflicts
                 WHERE collection = ?1 AND key = ?2",
            )?
            .query_map(params![view.id, key], |r| {
                Ok((
                    r.get::<_, FieldId>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, Option<Vec<u8>>>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let paths: BTreeMap<FieldId, &String> = view.ids.iter().map(|(p, &id)| (id, p)).collect();
        let mut fields: BTreeMap<String, FieldConflict> = BTreeMap::new();
        let mut order: BTreeMap<String, Vec<(i64, i64, DeviceId)>> = BTreeMap::new();
        for (field, row_role, dev, number, value) in rows {
            let (Some(path), Some(def)) = (
                paths.get(&field),
                paths.get(&field).and_then(|p| view.def.fields.get(*p)),
            ) else {
                continue;
            };
            let entry = fields.entry((*path).clone()).or_insert(FieldConflict {
                base: Value::Null,
                versions: Vec::new(),
                provisional: Value::Null,
            });
            match (row_role, dev, number) {
                (role::VERSION | role::COMPUTED, Some(dev), Some(number)) => {
                    let info = write_info(&self.conn, dev, number)?;
                    let value = match value {
                        Some(bytes) if row_role == role::COMPUTED => decode_value(&bytes, def)?,
                        _ => change_value(self, dev, number, field, def)?,
                    };
                    entry.versions.push(Version {
                        value,
                        author: None,
                        device: info.device,
                        time: info.wall,
                        write: write_id(&info),
                    });
                    order.entry((*path).clone()).or_default().push((
                        info.wall,
                        info.count,
                        info.device,
                    ));
                }
                (role::BASE_WRITE, Some(dev), Some(number)) => {
                    entry.base = change_value(self, dev, number, field, def)?;
                }
                (role::BASE_VALUE, _, _) => {
                    let value = value.unwrap_or_default();
                    // An unknown base shows as no value, as one from a write does.
                    entry.base = if stand_in::is_one(&value) {
                        Value::Null
                    } else {
                        decode_value(&value, def)?
                    };
                }
                _ => return Err(corrupt("a conflict row of an unknown role")),
            }
        }
        for (path, conflict) in &mut fields {
            let keys = order.remove(path).unwrap_or_default();
            let mut paired: Vec<_> = keys.into_iter().zip(conflict.versions.drain(..)).collect();
            sort_by_key(&mut paired, |a| a.0);
            conflict.versions = paired.into_iter().map(|(_, v)| v).collect();
            conflict.provisional = conflict
                .versions
                .last()
                .map_or(Value::Null, |v| v.value.clone());
        }
        let delete = self.delete_conflict(view, key)?;
        Ok(Conflicts { fields, delete })
    }

    /// A record's delete conflict, its open deletes in write order.
    fn delete_conflict(&self, view: &View<'_>, key: &str) -> Result<Option<DeleteConflict>> {
        let deletes = self
            .conn
            .prepare_cached(
                "SELECT dev, number FROM cairn_delete_conflicts WHERE collection = ?1 AND key = ?2",
            )?
            .query_map(params![view.id, key], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut infos = deletes
            .into_iter()
            .map(|(dev, number)| write_info(&self.conn, dev, number))
            .collect::<Result<Vec<_>>>()?;
        sort_by_key(&mut infos, |i| (i.wall, i.count, i.device, i.number));
        Ok((!infos.is_empty()).then(|| DeleteConflict {
            deletes: infos
                .iter()
                .map(|info| Deletion {
                    author: None,
                    device: info.device,
                    time: info.wall,
                    write: write_id(info),
                })
                .collect(),
        }))
    }

    /// Resolves a field's conflict in its own transaction.
    ///
    /// # Errors
    ///
    /// As [`Transaction::resolve`].
    pub fn resolve(
        &mut self,
        collection: &str,
        key: &str,
        field: &str,
        value: &Value,
    ) -> Result<()> {
        self.write(|tx| tx.resolve(collection, key, field, value))
    }

    /// Resolves a record's delete conflict in its own transaction.
    ///
    /// # Errors
    ///
    /// As [`Transaction::resolve_delete`].
    pub fn resolve_delete(&mut self, collection: &str, key: &str, keep: bool) -> Result<()> {
        self.write(|tx| tx.resolve_delete(collection, key, keep))
    }
}

/// Whether a field of a record has an open conflict on this device.
fn has_field_conflict(db: &Database, view: &View<'_>, key: &str, field: FieldId) -> Result<bool> {
    Ok(db
        .conn
        .prepare_cached(
            "SELECT 1 FROM cairn_conflicts WHERE collection = ?1 AND key = ?2 AND field = ?3 AND role IN (2, 4)",
        )?
        .query_row(params![view.id, key, field], |_| Ok(()))
        .optional()?
        .is_some())
}

impl Transaction<'_> {
    /// Resolves a field's conflict: writes `value` to the field, which replaces every version
    /// this device holds (`spec/merge-rules.md` section 7). The value may be one of the
    /// versions or a new one; [`Value::Null`] unsets the field.
    ///
    /// # Errors
    ///
    /// - `noConflict` if the field has no open conflict on this device;
    /// - `invalidValue` if the field is unknown, a counter or a set, or the value does not fit;
    /// - `required` if the value unsets a required field.
    pub fn resolve(
        &mut self,
        collection: &str,
        key: &str,
        field: &str,
        value: &Value,
    ) -> Result<()> {
        let result = self.resolve_unguarded(collection, key, field, value);
        self.guard(result)
    }

    /// Resolves a record's delete conflict (`spec/merge-rules.md` section 8): `keep` keeps the
    /// record, otherwise it is deleted.
    ///
    /// # Errors
    ///
    /// `noConflict` if the record has no delete conflict on this device.
    pub fn resolve_delete(&mut self, collection: &str, key: &str, keep: bool) -> Result<()> {
        let result = self.resolve_delete_unguarded(collection, key, keep);
        self.guard(result)
    }

    fn resolve_unguarded(
        &mut self,
        collection: &str,
        key: &str,
        path: &str,
        value: &Value,
    ) -> Result<()> {
        let db = self.db;
        let view = db.view(collection)?;
        let (id, def) = Self::field(&view, path)?;
        if !def.has_value() || def.ty == FieldType::Counter || def.is_set() {
            return err(
                ErrorKind::InvalidValue,
                format!("{path}: only value fields have conflicts to resolve"),
            );
        }
        let value = match value {
            Value::Null if def.required => {
                return err(ErrorKind::Required, format!("{path} is required"));
            }
            Value::Null => None,
            value => Some(coerce(value, def, path)?),
        };
        if !has_field_conflict(db, &view, key, id)? {
            return err(
                ErrorKind::NoConflict,
                format!("{path} of `{key}` has no open conflict"),
            );
        }
        let change = Change {
            field: id,
            op: op::SET,
            rule: def.rule.clone(),
            value: value.map_or_else(|| vec![0xf6], |v| v.to_cbor()),
        };
        self.push(&view, kind::RESOLVE, key, vec![change])
    }

    fn resolve_delete_unguarded(&mut self, collection: &str, key: &str, keep: bool) -> Result<()> {
        let db = self.db;
        let view = db.view(collection)?;
        let open = db
            .conn
            .prepare_cached(
                "SELECT 1 FROM cairn_delete_conflicts WHERE collection = ?1 AND key = ?2",
            )?
            .query_row(params![view.id, key], |_| Ok(()))
            .optional()?
            .is_some();
        if !open {
            return err(
                ErrorKind::NoConflict,
                format!("`{key}` has no delete conflict"),
            );
        }
        let write_kind = if keep { kind::KEEP } else { kind::DELETE };
        self.push(&view, write_kind, key, Vec::new())
    }
}
