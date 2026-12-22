//! Merging: several devices of one database agree (`spec/merge-rules.md`).
//!
//! - [`clock`]: clock readings, this device's own and received ones.
//! - [`exchange`]: a device's version vector, the change log entries another device lacks, and
//!   applying entries received from another device (`spec/storage.md` sections 5.5, 5.6, 9.2).
//! - [`record_log`]: a record's writes as the change log holds them, and what each saw.
//! - [`record`]: computing a record from its writes, by the field rules, with conflicts, delete
//!   conflicts and counter totals (`spec/storage.md` section 9.3).
//! - [`rounds`]: a field's current versions at each earlier round of a conflict, for its base.
//! - [`standing`]: how a record stands after some of its writes, to add one more to them.
//! - [`attachments`]: merging a record's attachments per attachment id (`spec/merge-rules.md`
//!   section 5.7).
//! - [`conflicts`]: reading a record's conflicts, and resolving them.
//! - [`history`]: reading a record's history, and restoring a value from it.
//! - [`custom`]: custom rules the app registers.
//! - [`quarantine`]: setting aside received transactions that a schema move finds bad
//!   (`spec/storage.md` section 5.7).

mod attachments;
pub(crate) mod clock;
pub(crate) mod conflicts;
pub(crate) mod custom;
pub(crate) mod exchange;
pub(crate) mod history;
#[cfg(test)]
pub(crate) mod made;
pub(crate) mod quarantine;
pub(crate) mod record;
pub(crate) mod record_log;
mod rounds;
#[cfg(test)]
mod rounds_tests;
pub(crate) mod standing;

use crate::database::{Database, View};
use crate::encoding::typed::{FieldValue, column_to_value};
use crate::platform::DeviceId;
use crate::schema::FieldDef;
use crate::schema::chain::{CollectionId, FieldId};
use crate::value::Value;

/// A write id: the device that made the write and its write number
/// (`spec/merge-rules.md` section 3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WriteId {
    /// The device that made the write.
    pub device: DeviceId,
    /// The device's write number, from 1.
    pub number: u64,
}

/// A field's value as the app reads it; [`Value::Null`] for unset.
pub(crate) fn to_value(value: Option<FieldValue>, def: &FieldDef) -> Value {
    value
        .and_then(|v| column_to_value(&v.to_sql(), def))
        .unwrap_or(Value::Null)
}

impl Database {
    /// The running version's view of a collection, by collection id.
    pub(crate) fn view_by_id(&self, collection: CollectionId) -> Option<View<'_>> {
        let ids = self.chain.version_ids(self.version);
        let name = ids
            .collections
            .iter()
            .find_map(|(name, &id)| (id == collection).then_some(name))?;
        self.view(name).ok()
    }

    /// A field's `default` in schema `version`, or in the running version if this device does
    /// not hold `version` yet (`spec/storage.md` section 8).
    pub(crate) fn default_in(
        &self,
        version: u32,
        view: &View<'_>,
        field: FieldId,
    ) -> Option<FieldValue> {
        if version == 0 || version > self.version {
            let path = view
                .ids
                .iter()
                .find_map(|(p, &id)| (id == field).then_some(p))?;
            return view.def.fields.get(path)?.default.clone();
        }
        let ids = self.chain.version_ids(version);
        let (name, _) = ids.collections.iter().find(|(_, id)| **id == view.id)?;
        let path = ids
            .fields
            .get(&view.id)?
            .iter()
            .find_map(|(p, &id)| (id == field).then_some(p))?;
        self.chain
            .schema(version)
            .collections
            .get(name)?
            .fields
            .get(path)?
            .default
            .clone()
    }
}
