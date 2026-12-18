//! The resolved form of a schema version (`spec/storage.md` section 4.3): every setting as it
//! takes effect, as canonical JSON, the input of the schema hash.

use std::collections::BTreeMap;

use super::{CollectionDef, FieldDef, FieldType, History, Schema};
use crate::encoding::json::Json;

impl History {
    fn to_json(self) -> Json {
        let one = |key: &str, n: u64| {
            Json::Object(BTreeMap::from([(key.to_owned(), Json::Int(i128::from(n)))]))
        };
        match self {
            Self::Days(n) => one("days", n),
            Self::Changes(n) => one("changes", n),
            Self::Forever => Json::Str("forever".into()),
            Self::Off => Json::Str("off".into()),
        }
    }
}

impl FieldDef {
    fn to_json(&self) -> Json {
        let mut map = BTreeMap::new();
        map.insert("type".to_owned(), Json::Str(self.ty.name().into()));
        if let Some(rule) = &self.rule {
            map.insert("rule".to_owned(), Json::Str(rule.name()));
            map.insert("required".to_owned(), Json::Bool(self.required));
            if self.ty == FieldType::Counter {
                map.insert("scale".to_owned(), Json::Int(i128::from(self.scale)));
            }
            if let Some(items) = self.items {
                map.insert("items".to_owned(), Json::Str(items.name().into()));
            }
            if let Some(default) = &self.default {
                map.insert("default".to_owned(), default.to_json());
            }
            if let Some(units) = self.counter_default {
                map.insert("default".to_owned(), Json::Int(i128::from(units)));
            }
        }
        if let Some(old) = &self.renamed_from {
            map.insert("renamedFrom".to_owned(), Json::Str(old.clone()));
        }
        Json::Object(map)
    }
}

impl CollectionDef {
    fn to_json(&self, with_local_settings: bool) -> Json {
        let mut map = BTreeMap::new();
        map.insert("primaryKey".to_owned(), Json::Str(self.primary_key.clone()));
        map.insert(
            "onDelete".to_owned(),
            Json::Str(self.on_delete.name().into()),
        );
        if self.local {
            map.insert("local".to_owned(), Json::Bool(true));
        }
        if let Some(settings) = &self.attachments {
            // `maxSize` limits only this device's own writes: not in the schema hash.
            let mut attachments =
                BTreeMap::from([("conflicts".to_owned(), Json::Str(settings.rule.name()))]);
            if with_local_settings {
                attachments.insert(
                    "maxSize".to_owned(),
                    Json::Int(i128::from(settings.max_size)),
                );
            }
            map.insert("attachments".to_owned(), Json::Object(attachments));
        }
        if with_local_settings {
            map.insert("history".to_owned(), self.history.to_json());
            let indexes = self
                .indexes
                .iter()
                .map(|index| Json::Array(index.iter().map(|p| Json::Str(p.clone())).collect()))
                .collect();
            map.insert("indexes".to_owned(), Json::Array(indexes));
        }
        let fields = self
            .fields
            .iter()
            .map(|(path, f)| (path.clone(), f.to_json()))
            .collect();
        map.insert("fields".to_owned(), Json::Object(fields));
        if !self.migrate.is_empty() {
            map.insert(
                "migrate".to_owned(),
                crate::migrate::steps::resolved(&self.migrate),
            );
        }
        Json::Object(map)
    }
}

impl Schema {
    /// The resolved form as canonical JSON. With `with_local_settings` false, each collection's
    /// `history` and `indexes` are left out: that is the input of the schema hash.
    pub(crate) fn resolved_json(&self, with_local_settings: bool) -> String {
        let collections = self
            .collections
            .iter()
            .map(|(name, c)| (name.clone(), c.to_json(with_local_settings)))
            .collect();
        let map = BTreeMap::from([
            ("version".to_owned(), Json::Int(i128::from(self.version))),
            ("collections".to_owned(), Json::Object(collections)),
        ]);
        Json::Object(map).to_canonical()
    }
}
