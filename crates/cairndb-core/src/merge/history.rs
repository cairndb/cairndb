//! A record's history, read from the change log, and restoring a value from it
//! (`spec/data-model.md` section 8, `spec/storage.md` section 12).
//!
//! The collection's history setting only decides which writes history reads return. Writes it
//! leaves out are **expired**; they stay in the log, are sent to other devices, and merging uses
//! them like any other write (`spec/storage.md` section 12.2), until compaction, with sync,
//! removes those no write still to come can need (section 5.8).

use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, params};

use crate::database::{Database, View};
use crate::encoding::cbor::{self, Item};
use crate::encoding::typed::decode_field;
use crate::error::{Error, ErrorKind, Result, err};
use crate::merge::record_log::RecordLog;
use crate::merge::{WriteId, to_value};
use crate::migrate::translate::{ChangeBytes, change_bytes};
use crate::platform::DeviceId;
use crate::schema::chain::FieldId;
use crate::schema::{FieldDef, FieldType, History};
use crate::storage::{kind, op};
use crate::value::{Decimal, Value};
use crate::write::Transaction;

/// Milliseconds in a day.
const DAY: i64 = 86_400_000;

/// The kind of a history entry (`spec/data-model.md` section 8.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum HistoryKind {
    /// The record was inserted.
    Insert,
    /// Fields were changed, a counter added to, or a set value added or removed.
    Update,
    /// The record was deleted, or a delete conflict resolved by deleting it.
    Delete,
    /// A field's conflict was resolved.
    Resolve,
    /// A delete conflict was resolved by keeping the record.
    Keep,
}

impl HistoryKind {
    /// The kind's name as the spec writes it, such as `insert`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Insert => "insert",
            Self::Update => "update",
            Self::Delete => "delete",
            Self::Resolve => "resolve",
            Self::Keep => "keep",
        }
    }
}

/// What one write did to one field.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum HistoryChange {
    /// The field was set to this value; [`Value::Null`] if it was unset. For a set in an
    /// insert, its starting values.
    Set(Value),
    /// This amount was added to a counter, as a [`Value::Decimal`] in the counter's scale.
    Add(Value),
    /// This value was added to a set.
    SetAdd(Value),
    /// This value was removed from a set.
    SetRemove(Value),
}

impl HistoryChange {
    /// The operation's name as the spec writes it: `set`, `add`, `setAdd` or `setRemove`.
    #[must_use]
    pub fn op(&self) -> &'static str {
        match self {
            Self::Set(_) => "set",
            Self::Add(_) => "add",
            Self::SetAdd(_) => "setAdd",
            Self::SetRemove(_) => "setRemove",
        }
    }

    /// The value the operation set, added or removed.
    #[must_use]
    pub fn value(&self) -> &Value {
        match self {
            Self::Set(v) | Self::Add(v) | Self::SetAdd(v) | Self::SetRemove(v) => v,
        }
    }
}

/// One history entry: one write with its changes to the fields this device's schema knows.
/// Non-exhaustive: features add fields, such as `attachments`.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct HistoryEntry {
    /// The write's id.
    pub write: WriteId,
    /// What kind of write it was.
    pub kind: HistoryKind,
    /// The person who made it. Always `None` until the shared spaces add-on.
    pub author: Option<String>,
    /// The device that made it.
    pub device: DeviceId,
    /// Its time: the wall part of its clock reading.
    pub time: i64,
    /// Its changes, by field path. Inserts and deletes concern the whole record.
    pub changes: BTreeMap<String, HistoryChange>,
    /// Its attachment puts and removals, by attachment id: the attachment it put, or `None`
    /// for a removal (`spec/data-model.md` section 4.1). History keeps their metadata, never
    /// their content.
    #[cfg(feature = "attachments")]
    pub attachments: BTreeMap<String, Option<crate::attachments::AttachmentInfo>>,
}

fn corrupt(what: &str) -> Error {
    Error::new(ErrorKind::Storage, format!("the change log holds {what}"))
}

fn history_kind(write_kind: i64) -> Result<HistoryKind> {
    Ok(match write_kind {
        kind::INSERT => HistoryKind::Insert,
        kind::UPDATE => HistoryKind::Update,
        kind::DELETE | kind::MIGRATION_INSERT_DELETE | kind::MIGRATION_DELETE => {
            HistoryKind::Delete
        }
        kind::RESOLVE => HistoryKind::Resolve,
        kind::KEEP | kind::MIGRATION_KEEP => HistoryKind::Keep,
        _ => return Err(corrupt("an unknown write kind")),
    })
}

fn decode(bytes: &[u8]) -> Result<Item> {
    cbor::decode(bytes).map_err(|_| corrupt("a value that is not deterministic CBOR"))
}

/// What one change did, as the app reads it.
fn read_change(change_op: i64, bytes: &[u8], def: &FieldDef) -> Result<HistoryChange> {
    let item = decode(bytes)?;
    let item_def = || FieldDef {
        ty: FieldType::from_item(def.items),
        ..def.clone()
    };
    Ok(match change_op {
        op::SET => HistoryChange::Set(to_value(decode_field(&item, def), def)),
        op::ADD => {
            let units = item
                .as_i64()
                .ok_or_else(|| corrupt("a counter amount that is not a 64-bit integer"))?;
            HistoryChange::Add(Value::Decimal(
                Decimal::new(i128::from(units), def.scale)
                    .ok_or_else(|| corrupt("a counter with an unknown scale"))?,
            ))
        }
        op::SET_ADD => {
            let def = item_def();
            HistoryChange::SetAdd(to_value(decode_field(&item, &def), &def))
        }
        op::SET_REMOVE => {
            let def = item_def();
            HistoryChange::SetRemove(to_value(decode_field(&item, &def), &def))
        }
        _ => return Err(corrupt("an unknown change operation")),
    })
}

/// The writes the history setting keeps, out of `count` in write order with these times.
pub(crate) fn kept(setting: History, times: &[i64], now: i64) -> Vec<bool> {
    let count = times.len();
    match setting {
        History::Forever => vec![true; count],
        History::Off => vec![false; count],
        History::Changes(n) => {
            let n = usize::try_from(n).unwrap_or(usize::MAX);
            (0..count).map(|i| i + n >= count).collect()
        }
        History::Days(n) => {
            let window = i64::try_from(n).unwrap_or(i64::MAX).saturating_mul(DAY);
            let oldest = now.saturating_sub(window);
            times.iter().map(|&t| t >= oldest).collect()
        }
    }
}

impl Database {
    /// A record's history: its writes in write order, oldest first, as the collection's
    /// `history` setting keeps them (`spec/data-model.md` section 8.2). It includes the writes
    /// of every life of the record, and writes while it was deleted.
    ///
    /// # Errors
    ///
    /// `invalidValue` if there is no such collection; `storage` if SQLite fails.
    pub fn history(&self, collection: &str, key: &str) -> Result<Vec<HistoryEntry>> {
        let view = self.view(collection)?;
        let mut log = RecordLog::load(&self.conn, view.id, key)?;
        let times: Vec<i64> = log.writes.iter().map(|w| w.wall).collect();
        let keep = kept(view.def.history, &times, self.platform.now());
        // Each write in its shape at this version (`spec/migrations.md` section 6).
        crate::migrate::translate::apply_held_shapes(self, &mut log, view.id, key, &keep)?;
        let paths: BTreeMap<FieldId, &String> = view.ids.iter().map(|(p, &id)| (id, p)).collect();
        let mut out = Vec::new();
        for (write, keep) in log.writes.iter().zip(keep) {
            if !keep {
                continue;
            }
            let mut changes = BTreeMap::new();
            for (field, change) in &write.changes {
                let Some(path) = paths.get(field) else {
                    continue;
                };
                let def = &view.def.fields[*path];
                if def.has_value() {
                    changes.insert((*path).clone(), read_change(change.op, &change.value, def)?);
                }
            }
            out.push(HistoryEntry {
                write: WriteId {
                    device: write.device,
                    number: u64::try_from(write.number).unwrap_or(0),
                },
                kind: history_kind(write.kind)?,
                author: None,
                device: write.device,
                time: write.wall,
                changes,
                #[cfg(feature = "attachments")]
                attachments: write
                    .attachments
                    .iter()
                    .map(|(id, change)| {
                        let info = change
                            .value
                            .as_deref()
                            .map(|m| crate::attachment::info(id, m));
                        (id.clone(), info)
                    })
                    .collect(),
            });
        }
        Ok(out)
    }

    /// Restores a field's value from a history entry, in its own transaction.
    ///
    /// # Errors
    ///
    /// As [`Transaction::restore`].
    pub fn restore(
        &mut self,
        collection: &str,
        key: &str,
        field: &str,
        write: WriteId,
    ) -> Result<()> {
        self.write(|tx| tx.restore(collection, key, field, write))
    }
}

/// The value `write` set `field` of the record to.
fn old_value(
    db: &Database,
    view: &View<'_>,
    key: &str,
    path: &str,
    write: WriteId,
) -> Result<Value> {
    let not_found = || {
        Error::new(
            ErrorKind::NotFound,
            format!(
                "`{key}` has no write {} of that device setting {path}",
                write.number
            ),
        )
    };
    let (Some(&field), Some(def)) = (view.ids.get(path), view.def.fields.get(path)) else {
        return err(
            ErrorKind::InvalidValue,
            format!("collection `{}` has no field `{path}`", view.name),
        );
    };
    if def.ty == FieldType::Counter || def.is_set() || !def.has_value() {
        return err(
            ErrorKind::InvalidValue,
            format!(
                "{path}: only a field's value can be restored; counters and sets change by additions and removals"
            ),
        );
    }
    let number = i64::try_from(write.number).map_err(|_| not_found())?;
    let dev: Option<i64> = db
        .conn
        .prepare_cached(
            "SELECT w.dev FROM cairn_writes w JOIN cairn_devices d ON d.dev = w.dev
             WHERE d.id = ?1 AND w.number = ?2 AND w.collection = ?3 AND w.key = ?4",
        )?
        .query_row(params![write.device.to_vec(), number, view.id, key], |r| {
            r.get(0)
        })
        .optional()?;
    // The value in the write's shape at this version: a migration step's output if it has one
    // (`spec/data-model.md` section 8.3).
    let bytes = match dev {
        Some(dev) => change_bytes(db, dev, number, field)?,
        None => None,
    };
    let bytes = match bytes.ok_or_else(not_found)? {
        ChangeBytes::Known(bytes) => bytes,
        ChangeBytes::Unknown => {
            return err(
                ErrorKind::MigrationFailed,
                format!(
                    "{path}: the value of write {} came from a migration step, is no longer kept, and cannot be worked out again: a migration function or merge rule it needs fails, is not registered, or gives another result than before",
                    write.number
                ),
            );
        }
    };
    let item = decode(&bytes)?;
    Ok(to_value(decode_field(&item, def), def))
}

impl Transaction<'_> {
    /// Restores a field's value from a history entry: writes the value that `write` set it
    /// to again, as a new, ordinary update (`spec/data-model.md` section 8.3). It does not undo
    /// later writes, and like any write it can conflict with a concurrent one.
    ///
    /// # Errors
    ///
    /// - `notFound` if `write` did not set this field of this record, or the record does not
    ///   exist;
    /// - `invalidValue` if the field is unknown, a counter or a set;
    /// - `migrationFailed` if a migration step gave the value and it cannot be worked out again,
    ///   since a function or merge rule it needs fails or changed; nothing is written;
    /// - `required` if the old value unsets a required field.
    pub fn restore(
        &mut self,
        collection: &str,
        key: &str,
        field: &str,
        write: WriteId,
    ) -> Result<()> {
        let value = {
            let view = self.db.view(collection);
            view.and_then(|view| old_value(self.db, &view, key, field, write))
        };
        match value {
            Ok(value) => self.update(
                collection,
                key,
                &BTreeMap::from([(field.to_owned(), value)]),
            ),
            Err(error) => self.guard(Err(error)),
        }
    }
}
