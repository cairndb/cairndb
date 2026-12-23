//! The list of schema versions: ids for collections and fields, chained schema hashes
//! (`spec/storage.md` section 4.3), and the changes allowed between versions
//! (`spec/data-model.md` section 9.1).
//!
//! Every step depends only on the list, so every device with the same list gives out the same
//! ids, whichever versions it skipped.

use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest, Sha256};

use super::{CollectionDef, FieldDef, FieldType, Schema};
use crate::error::{ErrorKind, Result, err};

/// A collection id.
pub type CollectionId = i64;
/// A field id, numbered per collection.
pub type FieldId = i64;

/// One collection id over the whole list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollectionInfo {
    /// The id.
    pub id: CollectionId,
    /// The collection's name.
    pub name: String,
    /// The version that added it.
    pub added: u32,
    /// The version that removed it.
    pub removed: Option<u32>,
    /// Its field ids, by id.
    pub fields: BTreeMap<FieldId, FieldInfo>,
}

/// One field id over the whole list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldInfo {
    /// The path in the newest version that has the field.
    pub path: String,
    /// The type's name.
    pub ty: &'static str,
    /// The version that added it.
    pub added: u32,
    /// The version that removed it.
    pub removed: Option<u32>,
}

/// The ids one version uses.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VersionIds {
    /// Collection id by name.
    pub collections: BTreeMap<String, CollectionId>,
    /// Field id by collection id and path.
    pub fields: BTreeMap<CollectionId, BTreeMap<String, FieldId>>,
}

/// A collection's fields in the version before, and their ids.
type OldFields<'a> = (
    &'a BTreeMap<String, FieldDef>,
    &'a BTreeMap<String, FieldId>,
);

/// The full list of schema versions, walked: ids and hashes.
#[derive(Clone, Debug)]
pub struct Chain {
    /// The versions, version 1 first.
    pub schemas: Vec<Schema>,
    /// Each version's chained hash.
    pub hashes: Vec<[u8; 32]>,
    /// Each version's ids.
    pub ids: Vec<VersionIds>,
    /// Every collection id given out.
    pub collections: BTreeMap<CollectionId, CollectionInfo>,
}

impl Chain {
    /// Walks the list: checks it starts at 1 with no gap, gives out ids, computes the hashes, and
    /// checks each change between versions.
    ///
    /// # Errors
    ///
    /// `invalidSchema` for a list that does not start at 1, has a gap, or has a `renamedFrom`
    /// that names no field or the same field twice; `schemaChangeNotAllowed` for a change that
    /// is not allowed.
    pub fn build(schemas: &[Schema]) -> Result<Self> {
        if schemas.is_empty() {
            return err(
                ErrorKind::InvalidSchema,
                "the list of schema versions is empty",
            );
        }
        for (index, schema) in schemas.iter().enumerate() {
            if usize::try_from(schema.version).ok() != Some(index + 1) {
                return err(
                    ErrorKind::InvalidSchema,
                    format!(
                        "the list of schema versions must be 1, 2, 3 and so on; found {} at place {}",
                        schema.version,
                        index + 1
                    ),
                );
            }
        }
        let mut chain = Self {
            schemas: schemas.to_vec(),
            hashes: Vec::with_capacity(schemas.len()),
            ids: Vec::with_capacity(schemas.len()),
            collections: BTreeMap::new(),
        };
        let mut previous_hash: Option<[u8; 32]> = None;
        for (index, schema) in schemas.iter().enumerate() {
            let previous_ids = index.checked_sub(1).map(|i| chain.ids[i].clone());
            let previous = index
                .checked_sub(1)
                .map(|i| &schemas[i])
                .zip(previous_ids.as_ref());
            let ids = chain.give_ids(schema, previous)?;
            if let Some((old, old_ids)) = previous {
                check_change(old, old_ids, schema, &ids)?;
            }
            crate::migrate::steps::check(previous.map(|(old, _)| old), schema)?;
            let mut hasher = Sha256::new();
            if let Some(hash) = previous_hash {
                hasher.update(hash);
            }
            hasher.update(schema.resolved_json(false).as_bytes());
            let hash: [u8; 32] = hasher.finalize().into();
            previous_hash = Some(hash);
            chain.hashes.push(hash);
            chain.ids.push(ids);
        }
        Ok(chain)
    }

    /// The newest version's number.
    pub fn newest(&self) -> u32 {
        self.schemas.last().map_or(0, Schema::version)
    }

    /// A version's schema.
    pub fn schema(&self, version: u32) -> &Schema {
        &self.schemas[version as usize - 1]
    }

    /// A version's ids.
    pub fn version_ids(&self, version: u32) -> &VersionIds {
        &self.ids[version as usize - 1]
    }

    /// A version's chained hash.
    pub fn hash(&self, version: u32) -> [u8; 32] {
        self.hashes[version as usize - 1]
    }

    /// The definition of field `field` of collection `collection` in the newest version up to
    /// `up_to` that has it; `None` if none does. Each version that has the field gives it the
    /// same type, items and scale, and is or is not a counter or a set in all of them
    /// (`spec/data-model.md` section 9.1), so what a change to it may hold does not depend on
    /// which one is read.
    pub(crate) fn field_def(
        &self,
        up_to: u32,
        collection: CollectionId,
        field: FieldId,
    ) -> Option<&FieldDef> {
        let version = self.last_with(up_to, collection)?;
        let info = self.collections[&collection].fields.get(&field)?;
        let version = info.removed.map_or(version, |v| version.min(v - 1));
        if info.added > version {
            return None;
        }
        let (path, _) =
            (self.version_ids(version).fields[&collection].iter()).find(|&(_, &id)| id == field)?;
        let name = &self.collections[&collection].name;
        Some(&self.schema(version).collections[name].fields[path])
    }

    /// The definition of collection `collection`, with its name, in the newest version up to
    /// `up_to` that has it; `None` if none does.
    pub(crate) fn collection_def(
        &self,
        up_to: u32,
        collection: CollectionId,
    ) -> Option<(&str, &CollectionDef)> {
        let version = self.last_with(up_to, collection)?;
        let name = &self.collections[&collection].name;
        Some((name, &self.schema(version).collections[name]))
    }

    /// The newest version up to `up_to` that has collection `collection`.
    fn last_with(&self, up_to: u32, collection: CollectionId) -> Option<u32> {
        let info = self.collections.get(&collection)?;
        let version = info.removed.map_or(up_to, |v| up_to.min(v - 1));
        (info.added <= version).then_some(version)
    }

    fn give_ids(
        &mut self,
        schema: &Schema,
        previous: Option<(&Schema, &VersionIds)>,
    ) -> Result<VersionIds> {
        let version = schema.version;
        let mut ids = VersionIds::default();
        // Collections: keep the id of a name in the version before; new names in name order.
        let mut next_collection = self.collections.keys().next_back().map_or(1, |id| id + 1);
        for name in schema.collections.keys() {
            let id = if let Some(&id) = previous.and_then(|(_, old)| old.collections.get(name)) {
                id
            } else {
                {
                    let id = next_collection;
                    next_collection += 1;
                    self.collections.insert(
                        id,
                        CollectionInfo {
                            id,
                            name: name.clone(),
                            added: version,
                            removed: None,
                            fields: BTreeMap::new(),
                        },
                    );
                    id
                }
            };
            ids.collections.insert(name.clone(), id);
        }
        if let Some((_, old)) = previous {
            for (name, id) in &old.collections {
                if !ids.collections.contains_key(name)
                    && let Some(info) = self.collections.get_mut(id)
                {
                    info.removed = Some(version);
                }
            }
        }
        for (name, collection) in &schema.collections {
            let id = ids.collections[name];
            let old = previous.and_then(|(old_schema, old_ids)| {
                let old_paths = old_ids.fields.get(&id)?;
                Some((&old_schema.collections[name].fields, old_paths))
            });
            let field_ids = self.give_field_ids(id, &collection.fields, old, version, name)?;
            ids.fields.insert(id, field_ids);
        }
        Ok(ids)
    }

    /// Field ids of one collection in one version (`spec/storage.md` section 4.3).
    #[expect(
        clippy::too_many_lines,
        reason = "the id rules of the spec, in one place and in order"
    )]
    fn give_field_ids(
        &mut self,
        collection: CollectionId,
        fields: &BTreeMap<String, FieldDef>,
        old: Option<OldFields<'_>>,
        version: u32,
        name: &str,
    ) -> Result<BTreeMap<String, FieldId>> {
        let info = self
            .collections
            .get_mut(&collection)
            .expect("collection id given out above");
        let mut out: BTreeMap<String, FieldId> = BTreeMap::new();
        // The old path of each kept field; `None` for a field that is new.
        let mut old_paths: BTreeMap<&str, Option<String>> = BTreeMap::new();
        // Parents before children: by depth, then by path.
        let mut paths: Vec<&String> = fields.keys().collect();
        paths.sort_by_key(|p| (p.matches('.').count(), p.as_str()));
        for path in paths {
            let field = &fields[path];
            let (parent, own) = match path.rsplit_once('.') {
                Some((parent, own)) => (Some(parent), own),
                None => (None, path.as_str()),
            };
            let what = format!("field `{path}` of collection `{name}`");
            let Some((old_fields, old_ids)) = old else {
                if field.renamed_from.is_some() {
                    return err(
                        ErrorKind::InvalidSchema,
                        format!("{what}: `renamedFrom` names no field of the version before"),
                    );
                }
                old_paths.insert(path, None);
                continue;
            };
            // The old path of the enclosing object, or the top; `None` if the object is new.
            let old_parent: Option<Option<String>> = match parent {
                None => Some(None),
                Some(parent) => old_paths.get(parent).cloned().flatten().map(Some),
            };
            let join = |base: &Option<String>, own: &str| match base {
                Some(base) => format!("{base}.{own}"),
                None => own.to_owned(),
            };
            let old_path = match (&old_parent, &field.renamed_from) {
                (None, Some(_)) => {
                    return err(
                        ErrorKind::InvalidSchema,
                        format!("{what}: `renamedFrom` names no field of the version before"),
                    );
                }
                (None, None) => None,
                (Some(base), Some(from)) => {
                    let candidate = join(base, from);
                    if !old_fields.contains_key(&candidate) {
                        return err(
                            ErrorKind::InvalidSchema,
                            format!("{what}: `renamedFrom` names no field of the version before"),
                        );
                    }
                    let siblings = fields.iter().filter(|(p, f)| {
                        p.rsplit_once('.').map(|(q, _)| q) == parent
                            && f.renamed_from.as_deref() == Some(from.as_str())
                    });
                    if siblings.count() > 1 {
                        return err(
                            ErrorKind::InvalidSchema,
                            format!("{what}: two fields are renamed from `{from}`"),
                        );
                    }
                    Some(candidate)
                }
                (Some(base), None) => {
                    let taken_by_rename = fields.iter().any(|(p, f)| {
                        p.rsplit_once('.').map(|(q, _)| q) == parent
                            && f.renamed_from.as_deref() == Some(own)
                    });
                    let candidate = join(base, own);
                    (!taken_by_rename && old_fields.contains_key(&candidate)).then_some(candidate)
                }
            };
            if let Some(old_path) = &old_path {
                out.insert(path.clone(), old_ids[old_path]);
            }
            old_paths.insert(path, old_path);
        }
        // Every other path gets the next unused id, in order of path.
        let mut next = info.fields.keys().next_back().map_or(1, |id| id + 1);
        for path in fields.keys() {
            if !out.contains_key(path) {
                out.insert(path.clone(), next);
                info.fields.insert(
                    next,
                    FieldInfo {
                        path: path.clone(),
                        ty: fields[path].ty.name(),
                        added: version,
                        removed: None,
                    },
                );
                next += 1;
            }
        }
        let kept: BTreeSet<FieldId> = out.values().copied().collect();
        if let Some((_, old_ids)) = old {
            for id in old_ids.values() {
                if !kept.contains(id)
                    && let Some(field) = info.fields.get_mut(id)
                {
                    field.removed = Some(version);
                }
            }
        }
        for (path, id) in &out {
            if let Some(field) = info.fields.get_mut(id) {
                field.path.clone_from(path);
            }
        }
        Ok(out)
    }
}

/// Checks the change from one version to the next (`spec/data-model.md` section 9.1).
fn check_change(
    old: &Schema,
    old_ids: &VersionIds,
    new: &Schema,
    new_ids: &VersionIds,
) -> Result<()> {
    let refuse = |message: String| err(ErrorKind::SchemaChangeNotAllowed, message);
    for (name, collection) in &new.collections {
        let Some(old_collection) = old.collections.get(name) else {
            continue;
        };
        let id = new_ids.collections[name];
        let new_paths = &new_ids.fields[&id];
        let old_paths = &old_ids.fields[&id];
        let by_id: BTreeMap<FieldId, &String> = old_paths.iter().map(|(p, id)| (*id, p)).collect();
        if new_paths.get(&collection.primary_key) != old_paths.get(&old_collection.primary_key) {
            return refuse(format!(
                "collection `{name}`: the primary key field cannot change"
            ));
        }
        if collection.local != old_collection.local {
            // Its records were kept on this device, or already sent to others
            // (`spec/data-model.md` section 3.1).
            return refuse(format!(
                "collection `{name}`: `local` cannot change; add a new collection and move the data"
            ));
        }
        if old_collection.attachments.is_some() && collection.attachments.is_none() {
            // Records may hold attachments (`spec/data-model.md` section 9.1).
            return refuse(format!(
                "collection `{name}`: attachments cannot be turned off once a version turned them on"
            ));
        }
        for (path, field_id) in new_paths {
            let field = &collection.fields[path];
            let what = format!("field `{path}` of collection `{name}`");
            let Some(old_path) = by_id.get(field_id) else {
                let always_has_value =
                    matches!(field.ty, FieldType::Counter | FieldType::Object) || field.is_set();
                if field.required && field.default.is_none() && !always_has_value {
                    return refuse(format!(
                        "{what}: a field added to a collection must be optional or have a default"
                    ));
                }
                continue;
            };
            let before = &old_collection.fields[*old_path];
            let same_type =
                field.ty == before.ty && field.items == before.items && field.scale == before.scale;
            if !same_type {
                return refuse(format!(
                    "{what}: a field's type cannot change; add a new field and move the data"
                ));
            }
            if field.required && !before.required {
                return refuse(format!("{what}: an optional field cannot become required"));
            }
            let structural = |f: &FieldDef| {
                f.rule
                    .as_ref()
                    .is_some_and(crate::schema::Rule::is_structural)
            };
            if field.rule != before.rule && (structural(field) || structural(before)) {
                return refuse(format!(
                    "{what}: the rules text, counter and set are bound to how data is stored and cannot change"
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value as JsonValue, json};

    fn version(v: u32, fields: &JsonValue) -> Schema {
        Schema::from_json(&json!({ "version": v, "collections": { "items": { "primaryKey": "id", "fields": fields } } }))
            .unwrap()
    }

    fn ids(chain: &Chain, v: u32) -> Vec<(String, FieldId)> {
        chain.version_ids(v).fields[&1]
            .iter()
            .map(|(p, i)| (p.clone(), *i))
            .collect()
    }

    fn pairs(list: &[(&str, FieldId)]) -> Vec<(String, FieldId)> {
        list.iter().map(|(p, i)| ((*p).to_owned(), *i)).collect()
    }

    #[test]
    fn first_version_numbers_paths_in_order() {
        let chain = Chain::build(&[version(1, &json!({
            "id": { "type": "string" },
            "b": { "type": "object", "fields": { "z": { "type": "string" }, "a": { "type": "string" } } },
            "a": { "type": "string" }
        }))])
        .unwrap();
        assert_eq!(
            ids(&chain, 1),
            pairs(&[("a", 1), ("b", 2), ("b.a", 3), ("b.z", 4), ("id", 5)])
        );
    }

    #[test]
    fn renames_keep_ids_and_a_reused_name_is_new() {
        let v1 = version(
            1,
            &json!({ "id": { "type": "string" }, "name": { "type": "string" } }),
        );
        let v2 = version(
            2,
            &json!({
                "id": { "type": "string" },
                "title": { "type": "string", "renamedFrom": "name" },
                "name": { "type": "integer" }
            }),
        );
        let chain = Chain::build(&[v1, v2]).unwrap();
        assert_eq!(
            ids(&chain, 2),
            pairs(&[("id", 1), ("name", 3), ("title", 2)])
        );
        let info = &chain.collections[&1].fields;
        assert_eq!(info[&2].path, "title");
        assert_eq!(info[&3].path, "name");
    }

    #[test]
    fn fields_of_a_renamed_object_keep_their_ids() {
        let v1 = version(
            1,
            &json!({ "id": { "type": "string" },
            "address": { "type": "object", "fields": { "city": { "type": "string" } } } }),
        );
        let v2 = version(
            2,
            &json!({ "id": { "type": "string" },
            "home": { "type": "object", "renamedFrom": "address", "fields": {
                "town": { "type": "string", "renamedFrom": "city" } } } }),
        );
        let chain = Chain::build(&[v1, v2]).unwrap();
        assert_eq!(
            ids(&chain, 2),
            pairs(&[("home", 1), ("home.town", 2), ("id", 3)])
        );
    }

    #[test]
    fn removed_ids_are_never_given_again() {
        let v1 = version(
            1,
            &json!({ "id": { "type": "string" }, "a": { "type": "string" } }),
        );
        let v2 = version(2, &json!({ "id": { "type": "string" } }));
        let v3 = version(
            3,
            &json!({ "id": { "type": "string" }, "a": { "type": "string" } }),
        );
        let chain = Chain::build(&[v1, v2, v3]).unwrap();
        assert_eq!(ids(&chain, 3), pairs(&[("a", 3), ("id", 2)]));
        assert_eq!(chain.collections[&1].fields[&1].removed, Some(2));
    }

    #[test]
    fn a_collection_added_again_gets_a_new_id() {
        let one = |v: u32, names: &[&str]| {
            let collections: serde_json::Map<String, JsonValue> = names
                .iter()
                .map(|n| {
                    (
                        (*n).to_owned(),
                        json!({ "primaryKey": "id", "fields": { "id": { "type": "string" } } }),
                    )
                })
                .collect();
            Schema::from_json(&json!({ "version": v, "collections": collections })).unwrap()
        };
        let chain = Chain::build(&[
            one(1, &["b", "a"]),
            one(2, &["b"]),
            one(3, &["a", "b", "c"]),
        ])
        .unwrap();
        assert_eq!(
            chain.version_ids(1).collections,
            BTreeMap::from([("a".into(), 1), ("b".into(), 2)])
        );
        assert_eq!(
            chain.version_ids(3).collections,
            BTreeMap::from([("a".into(), 3), ("b".into(), 2), ("c".into(), 4)])
        );
    }

    #[test]
    fn hashes_are_chained_and_ignore_local_settings() {
        let fields = json!({ "id": { "type": "string" }, "a": { "type": "string" } });
        let v1 = version(1, &fields);
        let v1_indexed = Schema::from_json(&json!({ "version": 1, "collections": { "items": {
            "primaryKey": "id", "indexes": [["a"]], "history": "forever", "fields": fields } } }))
        .unwrap();
        let v1_other = version(
            1,
            &json!({ "id": { "type": "string" }, "a": { "type": "string", "required": true } }),
        );
        let v2 = version(2, &fields);
        let a = Chain::build(&[v1.clone(), v2.clone()]).unwrap();
        let b = Chain::build(&[v1_indexed, v2.clone()]).unwrap();
        let c = Chain::build(&[v1_other, v2]).unwrap();
        assert_eq!(a.hashes, b.hashes);
        assert_ne!(a.hash(2), c.hash(2));
        let expected: [u8; 32] = Sha256::digest(v1.resolved_json(false).as_bytes()).into();
        assert_eq!(a.hash(1), expected);
    }

    #[test]
    fn renamed_and_replaced_give_different_hashes() {
        let v1 = version(
            1,
            &json!({ "id": { "type": "string" }, "a": { "type": "string" } }),
        );
        let renamed = version(
            2,
            &json!({ "id": { "type": "string" }, "b": { "type": "string", "renamedFrom": "a" } }),
        );
        let replaced = version(
            2,
            &json!({ "id": { "type": "string" }, "b": { "type": "string" } }),
        );
        let a = Chain::build(&[v1.clone(), renamed]).unwrap();
        let b = Chain::build(&[v1, replaced]).unwrap();
        assert_ne!(a.hash(2), b.hash(2));
    }

    #[test]
    fn lists_with_gaps_or_bad_renames_are_invalid() {
        let base = json!({ "id": { "type": "string" }, "a": { "type": "string" } });
        let invalid = |list: &[Schema]| Chain::build(list).unwrap_err().kind();
        assert_eq!(invalid(&[version(2, &base)]), ErrorKind::InvalidSchema);
        assert_eq!(
            invalid(&[version(1, &base), version(3, &base)]),
            ErrorKind::InvalidSchema
        );
        assert_eq!(invalid(&[]), ErrorKind::InvalidSchema);
        let rename_nothing = version(
            2,
            &json!({ "id": { "type": "string" }, "b": { "type": "string", "renamedFrom": "x" } }),
        );
        assert_eq!(
            invalid(&[version(1, &base), rename_nothing]),
            ErrorKind::InvalidSchema
        );
        let rename_twice = version(
            2,
            &json!({ "id": { "type": "string" },
            "b": { "type": "string", "renamedFrom": "a" }, "c": { "type": "string", "renamedFrom": "a" } }),
        );
        assert_eq!(
            invalid(&[version(1, &base), rename_twice]),
            ErrorKind::InvalidSchema
        );
        let rename_in_v1 = version(
            1,
            &json!({ "id": { "type": "string" }, "b": { "type": "string", "renamedFrom": "a" } }),
        );
        assert_eq!(invalid(&[rename_in_v1]), ErrorKind::InvalidSchema);
    }

    #[test]
    fn changes_that_are_not_allowed_are_refused() {
        let base = version(
            1,
            &json!({ "id": { "type": "string" }, "a": { "type": "string" },
            "n": { "type": "counter" }, "t": { "type": "array", "items": "string" } }),
        );
        let refused = |fields: JsonValue| {
            Chain::build(&[base.clone(), version(2, &fields)])
                .unwrap_err()
                .kind()
        };
        let not_allowed = ErrorKind::SchemaChangeNotAllowed;
        assert_eq!(
            refused(json!({ "id": { "type": "string" }, "a": { "type": "integer" } })),
            not_allowed
        );
        assert_eq!(
            refused(
                json!({ "id": { "type": "string" }, "a": { "type": "string", "required": true } })
            ),
            not_allowed
        );
        assert_eq!(
            refused(json!({ "id": { "type": "string" }, "n": { "type": "counter", "scale": 2 } })),
            not_allowed
        );
        assert_eq!(
            refused(
                json!({ "id": { "type": "string" }, "t": { "type": "array", "items": "string", "conflicts": "set" } })
            ),
            not_allowed
        );
        assert_eq!(
            refused(
                json!({ "id": { "type": "string" }, "b": { "type": "string", "required": true } })
            ),
            not_allowed
        );
        let new_key = Schema::from_json(&json!({ "version": 2, "collections": { "items": {
            "primaryKey": "id2", "fields": { "id": { "type": "string" }, "id2": { "type": "string" } } } } }))
        .unwrap();
        assert_eq!(
            Chain::build(&[base.clone(), new_key]).unwrap_err().kind(),
            not_allowed
        );
    }

    #[test]
    fn allowed_changes_pass() {
        let base = version(
            1,
            &json!({ "id": { "type": "string" }, "a": { "type": "string", "required": true } }),
        );
        let v2 = version(
            2,
            &json!({
                "id": { "type": "string" },
                "a": { "type": "string", "conflicts": "lastWins", "default": "x" },
                "b": { "type": "string", "required": true, "default": "y" },
                "n": { "type": "counter", "required": true },
                "o": { "type": "object", "fields": { "p": { "type": "integer" } } }
            }),
        );
        assert!(Chain::build(&[base, v2]).is_ok());
    }
}
