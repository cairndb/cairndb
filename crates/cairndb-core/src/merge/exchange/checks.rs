//! Check 3 of `spec/storage.md` section 5.5: a received transaction's writes fit their kinds,
//! keys and fields, and its clock readings are in range.

use super::entry::{Received, ReceivedWrite};
use super::invalid;
use crate::database::Database;
use crate::encoding::cbor::Item;
use crate::encoding::typed::{MAX_VALUE_BYTES, check_key};
use crate::error::Result;
use crate::merge::clock::{self, WallCache};
use crate::schema::{FieldDef, FieldType, ItemType};
use crate::storage::{kind, op};

impl Database {
    /// Check 3 of `spec/storage.md` section 5.5, against the schema version the transaction
    /// states: it writes only to that version's collections and fields. For a version this
    /// device does not hold yet, against the running one, as far as that can tell; the rest is
    /// checked when the device moves to it ([`crate::merge::quarantine`]).
    pub(super) fn check_values(&self, received: &Received, walls: &mut WallCache) -> Result<()> {
        let held = received.schema <= self.version;
        let at = received.schema.min(self.version);
        // The largest wall each write follows: of the writes the transaction saw and the
        // sender's earlier writes (read only when a write is beyond the ceiling, which an
        // honest device's writes never are), and of the transaction's earlier writes
        // (`spec/merge-rules.md` section 3.2).
        let mut before: Option<i64> = None;
        let mut earlier = 0;
        for write in &received.writes {
            if !(kind::INSERT..=kind::KEEP).contains(&write.kind) {
                return Err(invalid(format!("unknown write kind {}", write.kind)));
            }
            if !(1..=3).contains(&write.on_delete) {
                return Err(invalid(format!("unknown delete rule {}", write.on_delete)));
            }
            // Above the ceiling, a reading must be at most one past the largest wall the
            // transaction follows. That depends only on writes every device taking the
            // transaction in holds, so every device decides the same.
            clock::check_received((write.wall, write.count), earlier, || {
                if let Some(wall) = before {
                    return Ok(wall);
                }
                let wall = walls.causal_wall(
                    &self.conn,
                    received.device,
                    received.first,
                    &received.saw,
                )?;
                before = Some(wall);
                Ok(wall)
            })?;
            earlier = earlier.max(write.wall);
            check_kind(write)?;
            check_key(&write.key)?;
            check_attachments(write)?;
            let Some(view) = self.view_at(at, write.collection) else {
                // An id is never used again: a version after one that lacks a collection an
                // earlier one had lacks it too.
                if held || self.chain.knows_collection(at, write.collection) {
                    return Err(invalid(format!(
                        "a write to collection id {}, which schema version {} does not have",
                        write.collection, received.schema
                    )));
                }
                continue;
            };
            if view.def.local {
                // Writes to a local-only collection never leave their device
                // (`spec/storage.md` section 4.7).
                return Err(invalid(format!(
                    "a write to the local-only collection `{}`",
                    view.name
                )));
            }
            for change in &write.changes {
                let def = (view.ids.iter())
                    .find_map(|(path, &id)| (id == change.field).then(|| &view.def.fields[path]));
                match def {
                    Some(def) => check_change(
                        def,
                        write.kind,
                        change.op,
                        change.rule.as_deref(),
                        &change.item,
                    )?,
                    None if held
                        || (self.chain).knows_field(at, write.collection, change.field) =>
                    {
                        return Err(invalid(format!(
                            "a change to field id {} of collection `{}`, which schema version {} \
                             does not have",
                            change.field, view.name, received.schema
                        )));
                    }
                    None => {}
                }
            }
        }
        Ok(())
    }
}

/// Whether a value fits a field's type and range (`spec/data-model.md` section 6.2).
pub(crate) fn value_fits(item: &Item, ty: ItemType) -> bool {
    match (ty, item) {
        (ItemType::String, Item::Text(s)) => s.len() <= MAX_VALUE_BYTES && !s.contains('\0'),
        (ItemType::Number, Item::Float(f)) => f.is_finite(),
        (ItemType::Integer | ItemType::Date, _) => item.as_i64().is_some(),
        (ItemType::Boolean, Item::Bool(_)) => true,
        (ItemType::Bytes, Item::Bytes(b)) => b.len() <= MAX_VALUE_BYTES,
        _ => false,
    }
}

/// The changes each kind of write has (`spec/storage.md` sections 5.3 and 15.2), whatever the
/// fields: an attachment change counts as a change.
fn check_kind(write: &ReceivedWrite) -> Result<()> {
    let ops = |allowed: &[i64]| write.changes.iter().all(|c| allowed.contains(&c.op));
    let attachments = write.attachments.len();
    let fits = match write.kind {
        kind::INSERT => {
            ops(&[op::SET, op::ADD])
                && write
                    .attachments
                    .iter()
                    .all(|a| !matches!(a.item, Item::Null))
        }
        kind::UPDATE => {
            (!write.changes.is_empty() || attachments > 0)
                && ops(&[op::SET, op::ADD, op::SET_ADD, op::SET_REMOVE])
        }
        kind::RESOLVE => {
            (write.changes.len() == 1 && attachments == 0 && ops(&[op::SET]))
                || (write.changes.is_empty() && attachments == 1)
        }
        _ => write.changes.is_empty() && attachments == 0,
    };
    if fits {
        Ok(())
    } else {
        Err(invalid(format!(
            "a write of kind {} with changes it cannot have",
            write.kind
        )))
    }
}

/// Check 3 of `spec/storage.md` section 15.2 for a write's attachment changes. None needs the
/// schema, so every device makes all of them on receipt.
fn check_attachments(write: &ReceivedWrite) -> Result<()> {
    for change in &write.attachments {
        crate::attachment::check_id(&change.id)
            .map_err(|_| invalid("an attachment id is 1 to 255 bytes, without U+0000"))?;
        if !matches!(change.rule.as_str(), "keepBoth" | "lastWins") {
            return Err(invalid("an attachment change records keepBoth or lastWins"));
        }
        if !matches!(change.item, Item::Null)
            && crate::attachment::AttachmentManifest::from_item(&change.item).is_none()
        {
            return Err(invalid(
                "an attachment is a media type, a size of at most 4 GiB, a hash, a key and an \
                 address of 32 bytes, and a stream length its size allows",
            ));
        }
    }
    Ok(())
}

/// Check 3 of `spec/storage.md` section 5.5 for one change to a known field. It reads only what
/// no schema version can change of a field, so devices at different versions decide the same.
pub(crate) fn check_change(
    def: &FieldDef,
    write_kind: i64,
    change_op: i64,
    rule: Option<&str>,
    item: &Item,
) -> Result<()> {
    let wrong = |what: &str| Err(invalid(format!("a change does not fit its field: {what}")));
    if !def.has_value() {
        return wrong("the primary key and object fields have no changes");
    }
    let item_type = def.items.unwrap_or(ItemType::String);
    match change_op {
        op::ADD => {
            if def.ty != FieldType::Counter || rule.is_some() || item.as_i64().is_none() {
                return wrong("a counter addition");
            }
        }
        op::SET_ADD | op::SET_REMOVE => {
            if !def.is_set() || rule.is_some() || !value_fits(item, item_type) {
                return wrong("a set addition or removal");
            }
        }
        op::SET if def.is_set() => {
            let Item::Array(items) = item else {
                return wrong("a set's starting values");
            };
            if write_kind != kind::INSERT || rule.is_some() {
                return wrong("a set's values are set only by an insert");
            }
            if items.is_empty() {
                return wrong("an empty set's starting values are left out");
            }
            if !items.iter().all(|i| value_fits(i, item_type)) {
                return wrong("a set value");
            }
            let encoded: Vec<Vec<u8>> = items
                .iter()
                .map(|i| match i {
                    Item::Text(s) => s.as_bytes().to_vec(),
                    _ => Vec::new(),
                })
                .collect();
            let in_order = items
                .windows(2)
                .zip(encoded.windows(2))
                .all(|(pair, bytes)| match (&pair[0], &pair[1]) {
                    (Item::Text(_), Item::Text(_)) => bytes[0] < bytes[1],
                    (a, b) => a.as_i64().zip(b.as_i64()).is_some_and(|(a, b)| a < b),
                });
            if !in_order {
                return wrong("a set's starting values in set order, each once");
            }
        }
        op::SET => {
            if def.ty == FieldType::Counter {
                return wrong("a counter changes only by additions");
            }
            let rule_ok = matches!(rule, Some("keepBoth" | "lastWins"))
                || rule
                    .and_then(|r| r.strip_prefix("custom:"))
                    .is_some_and(|name| {
                        !name.is_empty()
                            && name
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
                    });
            if !rule_ok {
                return wrong("a value change records keepBoth, lastWins or a custom rule");
            }
            let fits = match item {
                Item::Null => true,
                Item::Array(items) if def.ty == FieldType::Array => {
                    items.iter().all(|i| value_fits(i, item_type))
                }
                _ => def.ty.scalar().is_some_and(|ty| value_fits(item, ty)),
            };
            if !fits {
                return wrong("a value of another type");
            }
        }
        _ => return wrong("an unknown operation"),
    }
    Ok(())
}
