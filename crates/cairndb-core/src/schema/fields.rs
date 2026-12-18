//! The parts of a schema version: field types, merge rules, delete rules, history settings,
//! and each field and collection as its settings take effect (`spec/data-model.md` sections 3
//! to 6).

use std::collections::BTreeMap;

use crate::encoding::typed::FieldValue;

/// A field's type (`spec/data-model.md` section 6.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FieldType {
    /// Unicode text.
    String,
    /// A 64-bit float.
    Number,
    /// A 64-bit integer.
    Integer,
    /// `true` or `false`.
    Boolean,
    /// Milliseconds since 1970-01-01T00:00:00Z.
    Date,
    /// Binary data.
    Bytes,
    /// Nested fields.
    Object,
    /// A list of one item type.
    Array,
    /// Collaborative text (not supported yet).
    Text,
    /// A whole number changed by additions.
    Counter,
}

impl FieldType {
    pub(super) fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "string" => Self::String,
            "number" => Self::Number,
            "integer" => Self::Integer,
            "boolean" => Self::Boolean,
            "date" => Self::Date,
            "bytes" => Self::Bytes,
            "object" => Self::Object,
            "array" => Self::Array,
            "text" => Self::Text,
            "counter" => Self::Counter,
            _ => return None,
        })
    }

    /// The type's name in the schema.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Number => "number",
            Self::Integer => "integer",
            Self::Boolean => "boolean",
            Self::Date => "date",
            Self::Bytes => "bytes",
            Self::Object => "object",
            Self::Array => "array",
            Self::Text => "text",
            Self::Counter => "counter",
        }
    }

    /// The scalar type with the same values as an item type (`string` when there is none).
    pub(crate) fn from_item(item: Option<ItemType>) -> Self {
        match item {
            None | Some(ItemType::String) => Self::String,
            Some(ItemType::Number) => Self::Number,
            Some(ItemType::Integer) => Self::Integer,
            Some(ItemType::Boolean) => Self::Boolean,
            Some(ItemType::Date) => Self::Date,
            Some(ItemType::Bytes) => Self::Bytes,
        }
    }

    /// The item type with the same values, for the scalar types.
    pub(crate) fn scalar(self) -> Option<ItemType> {
        Some(match self {
            Self::String => ItemType::String,
            Self::Number => ItemType::Number,
            Self::Integer => ItemType::Integer,
            Self::Boolean => ItemType::Boolean,
            Self::Date => ItemType::Date,
            Self::Bytes => ItemType::Bytes,
            _ => return None,
        })
    }
}

/// The type of an array's items.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemType {
    /// Unicode text.
    String,
    /// A 64-bit float.
    Number,
    /// A 64-bit integer.
    Integer,
    /// `true` or `false`.
    Boolean,
    /// Milliseconds since 1970-01-01T00:00:00Z.
    Date,
    /// Binary data.
    Bytes,
}

impl ItemType {
    pub(super) fn parse(name: &str) -> Option<Self> {
        FieldType::parse(name).and_then(FieldType::scalar)
    }

    /// The type's name in the schema.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Number => "number",
            Self::Integer => "integer",
            Self::Boolean => "boolean",
            Self::Date => "date",
            Self::Bytes => "bytes",
        }
    }
}

/// A merge rule (`spec/merge-rules.md` section 2).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rule {
    /// Concurrent different values conflict; the later one shows.
    KeepBoth,
    /// The later value wins.
    LastWins,
    /// Additions add up.
    Counter,
    /// Values are added and removed one by one.
    Set,
    /// Collaborative text.
    Text,
    /// A function the app registers under this name.
    Custom(String),
}

impl Rule {
    pub(super) fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "keepBoth" => Self::KeepBoth,
            "lastWins" => Self::LastWins,
            "counter" => Self::Counter,
            "set" => Self::Set,
            "text" => Self::Text,
            _ => {
                let name = text.strip_prefix("custom:")?;
                let valid = !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.');
                if !valid {
                    return None;
                }
                Self::Custom(name.to_owned())
            }
        })
    }

    /// The rule's name as the schema and the log write it, such as `custom:max`.
    pub fn name(&self) -> String {
        match self {
            Self::KeepBoth => "keepBoth".into(),
            Self::LastWins => "lastWins".into(),
            Self::Counter => "counter".into(),
            Self::Set => "set".into(),
            Self::Text => "text".into(),
            Self::Custom(name) => format!("custom:{name}"),
        }
    }

    /// Whether the rule is bound to how data is stored (`spec/data-model.md` section 9.1).
    pub(crate) fn is_structural(&self) -> bool {
        matches!(self, Self::Counter | Self::Set | Self::Text)
    }
}

/// A collection's delete rule (`spec/merge-rules.md` section 8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnDelete {
    /// The record stays, with a delete conflict.
    KeepBoth = 1,
    /// The record stays.
    EditWins = 2,
    /// The record stays deleted.
    DeleteWins = 3,
}

impl OnDelete {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::KeepBoth => "keepBoth",
            Self::EditWins => "editWins",
            Self::DeleteWins => "deleteWins",
        }
    }
}

/// A collection's history setting (`spec/data-model.md` section 8.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum History {
    /// Entries at most this many days old.
    Days(u64),
    /// The latest writes per record.
    Changes(u64),
    /// All entries.
    Forever,
    /// No entries.
    Off,
}

/// One field of one schema version, with its settings as they take effect.
#[derive(Clone, Debug, PartialEq)]
pub struct FieldDef {
    /// The type.
    pub ty: FieldType,
    /// The effective merge rule; `None` for the primary key and `object` fields.
    pub rule: Option<Rule>,
    /// Whether the field must have a value.
    pub required: bool,
    /// A counter's scale.
    pub scale: u8,
    /// An array's item type.
    pub items: Option<ItemType>,
    /// The default of a value field or array.
    pub default: Option<FieldValue>,
    /// The default of a counter, in units of its scale.
    pub counter_default: Option<i64>,
    /// The field's name in the version before, when it was renamed in this version.
    pub renamed_from: Option<String>,
}

impl FieldDef {
    /// Whether the field has a column and changes of its own: not the primary key, not an object.
    pub fn has_value(&self) -> bool {
        self.rule.is_some()
    }

    /// Whether the field is a set.
    pub fn is_set(&self) -> bool {
        self.rule == Some(Rule::Set)
    }
}

/// One collection of one schema version, resolved.
#[derive(Clone, Debug, PartialEq)]
pub struct CollectionDef {
    /// The primary key field's name.
    pub primary_key: String,
    /// The delete rule.
    pub on_delete: OnDelete,
    /// The history setting.
    pub history: History,
    /// The declared indexes, each a list of field paths, sorted by their canonical JSON.
    pub indexes: Vec<Vec<String>>,
    /// Every field path, nested ones and objects included.
    pub fields: BTreeMap<String, FieldDef>,
    /// The migration steps from the version before (`spec/migrations.md` section 3).
    pub migrate: Vec<crate::migrate::Step>,
    /// Whether the collection is local-only: its records never leave this device
    /// (`spec/data-model.md` section 3.1).
    pub local: bool,
    /// Its attachment settings, when it turns attachments on (`spec/data-model.md` section 4.1).
    pub attachments: Option<AttachmentSettings>,
}

/// A collection's attachment settings (`spec/data-model.md` section 4.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentSettings {
    /// The largest content a write on this device may put, in bytes.
    pub max_size: u64,
    /// The merge rule of its attachments: `keepBoth` or `lastWins`.
    pub rule: Rule,
}

/// The default `maxSize`: 64 MiB.
pub(crate) const DEFAULT_ATTACHMENT_MAX_SIZE: u64 = 64 << 20;
