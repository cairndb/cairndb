//! Schemas: parsing and checking one version (`spec/data-model.md` sections 2 to 6,
//! `spec/query.md` section 10.1), its resolved form (`spec/storage.md` section 4.3), and the
//! list of versions.
//!
//! - [`fields`]: the parts of a version: field types, rules, fields and collections.
//! - [`parse`]: reading a version from its JSON form, and checking it.
//! - [`resolved`]: the resolved form, as canonical JSON.
//! - [`chain`]: the list of versions, with ids and chained hashes, and the changes allowed
//!   between versions.

pub(crate) mod chain;
mod fields;
mod parse;
mod resolved;

use std::collections::BTreeMap;

pub(crate) use fields::{
    AttachmentSettings, CollectionDef, DEFAULT_ATTACHMENT_MAX_SIZE, FieldDef, History, OnDelete,
    Rule,
};
pub use fields::{FieldType, ItemType};
pub(crate) use parse::bytes_as_base64;

/// One schema version, checked and resolved.
///
/// Make one with [`Schema::parse`] or [`Schema::from_json`] from the form of
/// `spec/data-model.md`, then give the full list of versions to the database.
#[derive(Clone, Debug, PartialEq)]
pub struct Schema {
    pub(crate) version: u32,
    pub(crate) collections: BTreeMap<String, CollectionDef>,
}

impl Schema {
    /// The version number.
    #[must_use]
    pub fn version(&self) -> u32 {
        self.version
    }
}
