//! Reading a schema version from its JSON form, and checking it (`spec/data-model.md`
//! sections 2 to 6, `spec/query.md` section 10.1).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value as JsonValue};

use super::{
    AttachmentSettings, CollectionDef, DEFAULT_ATTACHMENT_MAX_SIZE, FieldDef, FieldType, History,
    ItemType, OnDelete, Rule, Schema,
};
use crate::encoding::json::{Json, base64_decode};
use crate::encoding::typed::{coerce, counter_units};
use crate::error::{ErrorKind, Result, err};
use crate::value::Value;

/// The deepest objects may be nested (`spec/data-model.md` section 6.3).
const MAX_OBJECT_DEPTH: usize = 8;

/// The most fields one index may list (`spec/query.md` section 10.1).
const MAX_INDEX_FIELDS: usize = 8;

impl Schema {
    /// Parses and checks a schema version written as JSON text.
    ///
    /// # Errors
    ///
    /// `invalidSchema` if the text is not JSON or the schema breaks a rule;
    /// `notSupported` if it uses a `text` field.
    pub fn parse(text: &str) -> Result<Self> {
        let json: JsonValue = serde_json::from_str(text).map_err(|e| {
            crate::error::Error::new(ErrorKind::InvalidSchema, format!("not JSON: {e}"))
        })?;
        Self::from_json(&json)
    }

    /// Checks a schema version given as parsed JSON.
    ///
    /// # Errors
    ///
    /// `invalidSchema` if the schema breaks a rule; `notSupported` if it uses a `text` field.
    pub fn from_json(json: &JsonValue) -> Result<Self> {
        let object = as_object(json, "the schema")?;
        only_keys(
            object,
            &["version", "conflicts", "collections"],
            "the schema",
        )?;
        let version = object
            .get("version")
            .and_then(JsonValue::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v >= 1)
            .ok_or_else(|| invalid("the schema needs a `version`, a whole number from 1"))?;
        let conflicts = optional_rule(object, "conflicts", "the schema")?;
        let collections = as_object(
            object
                .get("collections")
                .ok_or_else(|| invalid("the schema needs `collections`"))?,
            "`collections`",
        )?;
        if collections.is_empty() {
            return err(
                ErrorKind::InvalidSchema,
                "the schema needs at least one collection",
            );
        }
        let mut out = BTreeMap::new();
        for (name, json) in collections {
            check_name(name, &format!("collection `{name}`"))?;
            out.insert(
                name.clone(),
                parse_collection(name, json, conflicts.as_ref())?,
            );
        }
        Ok(Self {
            version,
            collections: out,
        })
    }
}

fn invalid(message: impl Into<String>) -> crate::error::Error {
    crate::error::Error::new(ErrorKind::InvalidSchema, message)
}

fn as_object<'a>(json: &'a JsonValue, what: &str) -> Result<&'a Map<String, JsonValue>> {
    json.as_object()
        .ok_or_else(|| invalid(format!("{what} must be a JSON object")))
}

fn only_keys(object: &Map<String, JsonValue>, allowed: &[&str], what: &str) -> Result<()> {
    match object.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(key) => err(
            ErrorKind::InvalidSchema,
            format!("{what}: unknown setting `{key}`"),
        ),
        None => Ok(()),
    }
}

/// Checks a collection or field name: 1 to 64 characters from `a-z`, `A-Z`, `0-9` and `_`,
/// starting with a letter.
fn check_name(name: &str, what: &str) -> Result<()> {
    let valid = (1..=64).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphabetic()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if valid {
        Ok(())
    } else {
        err(
            ErrorKind::InvalidSchema,
            format!(
                "{what}: a name is 1 to 64 characters from a-z, A-Z, 0-9 and _, starting with a letter"
            ),
        )
    }
}

fn optional_rule(object: &Map<String, JsonValue>, key: &str, what: &str) -> Result<Option<Rule>> {
    match object.get(key) {
        None => Ok(None),
        Some(json) => json
            .as_str()
            .and_then(Rule::parse)
            .map(Some)
            .ok_or_else(|| invalid(format!("{what}: `{key}` is not a merge rule"))),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one check after another on the keys of a collection, in their order"
)]
fn parse_collection(
    name: &str,
    json: &JsonValue,
    inherited: Option<&Rule>,
) -> Result<CollectionDef> {
    let what = format!("collection `{name}`");
    let object = as_object(json, &what)?;
    only_keys(
        object,
        &[
            "primaryKey",
            "conflicts",
            "onDelete",
            "history",
            "indexes",
            "fields",
            "migrate",
            "local",
            "attachments",
        ],
        &what,
    )?;
    let local = match object.get("local") {
        None => false,
        Some(JsonValue::Bool(local)) => *local,
        Some(_) => {
            return err(
                ErrorKind::InvalidSchema,
                format!("{what}: `local` is true or false"),
            );
        }
    };
    let primary_key = object
        .get("primaryKey")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| invalid(format!("{what} needs a `primaryKey`")))?
        .to_owned();
    check_name(
        &primary_key,
        &format!("{what}: the primary key, a top-level field,"),
    )?;
    let conflicts = optional_rule(object, "conflicts", &what)?.or_else(|| inherited.cloned());
    let on_delete = match object.get("onDelete") {
        None => OnDelete::KeepBoth,
        Some(json) => match json.as_str() {
            Some("keepBoth") => OnDelete::KeepBoth,
            Some("editWins") => OnDelete::EditWins,
            Some("deleteWins") => OnDelete::DeleteWins,
            _ => {
                return err(
                    ErrorKind::InvalidSchema,
                    format!("{what}: `onDelete` is keepBoth, editWins or deleteWins"),
                );
            }
        },
    };
    let history = match object.get("history") {
        None => History::Days(90),
        Some(json) => parse_history(json).ok_or_else(|| {
            invalid(format!(
                "{what}: `history` is {{\"days\": n}}, {{\"changes\": n}}, \"forever\" or \"off\", with n from 1"
            ))
        })?,
    };
    let fields_json = as_object(
        object
            .get("fields")
            .ok_or_else(|| invalid(format!("{what} needs `fields`")))?,
        &format!("{what}: `fields`"),
    )?;
    let mut fields = BTreeMap::new();
    let context = FieldContext {
        collection: name,
        primary_key: &primary_key,
    };
    parse_fields(
        &context,
        fields_json,
        "",
        0,
        conflicts.as_ref(),
        &mut fields,
    )?;
    match fields.get(&primary_key) {
        Some(f) if f.ty == FieldType::String => {}
        Some(_) => {
            return err(
                ErrorKind::InvalidSchema,
                format!("{what}: the primary key must have type string"),
            );
        }
        None => {
            return err(
                ErrorKind::InvalidSchema,
                format!("{what}: the primary key `{primary_key}` is not a field"),
            );
        }
    }
    let indexes = parse_indexes(object.get("indexes"), &primary_key, &fields, &what)?;
    let migrate = match object.get("migrate") {
        Some(json) => crate::migrate::steps::parse(json, name)?,
        None => Vec::new(),
    };
    let attachments = parse_attachments(object.get("attachments"), conflicts.as_ref(), &what)?;
    Ok(CollectionDef {
        primary_key,
        on_delete,
        history,
        indexes,
        fields,
        migrate,
        local,
        attachments,
    })
}

/// A collection's `attachments` setting (`spec/data-model.md` section 4.1). `inherited` is the
/// collection's `conflicts`, or else the schema's.
fn parse_attachments(
    json: Option<&JsonValue>,
    inherited: Option<&Rule>,
    what: &str,
) -> Result<Option<AttachmentSettings>> {
    let wrong = || {
        invalid(format!(
            "{what}: `attachments` is true, false, or an object with `maxSize` (1 to 4 GiB) and \
             `conflicts` (keepBoth or lastWins)"
        ))
    };
    let object = match json {
        None | Some(JsonValue::Bool(false)) => return Ok(None),
        Some(JsonValue::Bool(true)) => None,
        Some(JsonValue::Object(object)) => Some(object),
        Some(_) => return Err(wrong()),
    };
    let mut settings = AttachmentSettings {
        max_size: DEFAULT_ATTACHMENT_MAX_SIZE,
        rule: if inherited == Some(&Rule::LastWins) {
            Rule::LastWins
        } else {
            Rule::KeepBoth
        },
    };
    if let Some(object) = object {
        if object.keys().any(|k| k != "maxSize" && k != "conflicts") {
            return Err(wrong());
        }
        if let Some(max) = object.get("maxSize") {
            settings.max_size = max
                .as_u64()
                .filter(|n| (1..=crate::attachment::MAX_ATTACHMENT_SIZE).contains(n))
                .ok_or_else(wrong)?;
        }
        if let Some(rule) = object.get("conflicts") {
            settings.rule = match rule.as_str() {
                Some("keepBoth") => Rule::KeepBoth,
                Some("lastWins") => Rule::LastWins,
                _ => return Err(wrong()),
            };
        }
    }
    if !cfg!(feature = "attachments") {
        return err(
            ErrorKind::NotSupported,
            format!(
                "{what}: attachments need the attachments add-on (in JavaScript, give `attachments` from `cairndb/attachments` to createDatabase; in Rust, turn on the feature `attachments`)"
            ),
        );
    }
    Ok(Some(settings))
}

fn parse_history(json: &JsonValue) -> Option<History> {
    match json {
        JsonValue::String(s) if s == "forever" => Some(History::Forever),
        JsonValue::String(s) if s == "off" => Some(History::Off),
        JsonValue::Object(map) if map.len() == 1 => {
            let (key, n) = map.iter().next()?;
            let n = n.as_u64().filter(|&n| n >= 1)?;
            match key.as_str() {
                "days" => Some(History::Days(n)),
                "changes" => Some(History::Changes(n)),
                _ => None,
            }
        }
        _ => None,
    }
}

struct FieldContext<'a> {
    collection: &'a str,
    primary_key: &'a str,
}

#[expect(
    clippy::too_many_lines,
    reason = "every field setting is checked here, in the spec's order"
)]
fn parse_fields(
    context: &FieldContext<'_>,
    fields: &Map<String, JsonValue>,
    prefix: &str,
    depth: usize,
    inherited: Option<&Rule>,
    out: &mut BTreeMap<String, FieldDef>,
) -> Result<()> {
    if fields.is_empty() {
        return err(
            ErrorKind::InvalidSchema,
            format!(
                "collection `{}`: `fields` must not be empty",
                context.collection
            ),
        );
    }
    for (name, json) in fields {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        let what = format!("field `{path}` of collection `{}`", context.collection);
        check_name(name, &what)?;
        let object = as_object(json, &what)?;
        only_keys(
            object,
            &[
                "type",
                "required",
                "default",
                "conflicts",
                "scale",
                "items",
                "fields",
                "renamedFrom",
            ],
            &what,
        )?;
        let ty = object
            .get("type")
            .and_then(JsonValue::as_str)
            .and_then(FieldType::parse)
            .ok_or_else(|| invalid(format!("{what}: `type` is missing or not a type")))?;
        if ty == FieldType::Text {
            return err(
                ErrorKind::NotSupported,
                format!(
                    "{what}: `text` fields are not supported yet; they come with collaborative text"
                ),
            );
        }
        let own_rule = optional_rule(object, "conflicts", &what)?;
        let renamed_from = match object.get("renamedFrom") {
            None => None,
            Some(json) => {
                let old = json
                    .as_str()
                    .ok_or_else(|| invalid(format!("{what}: `renamedFrom` must be a name")))?;
                check_name(old, &format!("{what}: `renamedFrom`"))?;
                Some(old.to_owned())
            }
        };
        let not_here = |key: &str| -> Result<()> {
            if object.contains_key(key) {
                err(
                    ErrorKind::InvalidSchema,
                    format!("{what}: `{key}` is not allowed on this field"),
                )
            } else {
                Ok(())
            }
        };
        if ty != FieldType::Object {
            not_here("fields")?;
        }
        if ty != FieldType::Array {
            not_here("items")?;
        }
        if ty != FieldType::Counter {
            not_here("scale")?;
        }
        let required = match object.get("required") {
            None => false,
            Some(JsonValue::Bool(b)) => *b,
            Some(_) => {
                return err(
                    ErrorKind::InvalidSchema,
                    format!("{what}: `required` must be true or false"),
                );
            }
        };

        if prefix.is_empty() && name == context.primary_key {
            not_here("default")?;
            not_here("conflicts")?;
            out.insert(path, key_or_object(ty, renamed_from));
            continue;
        }
        if ty == FieldType::Object {
            not_here("required")?;
            not_here("default")?;
            if depth + 1 > MAX_OBJECT_DEPTH {
                return err(
                    ErrorKind::InvalidSchema,
                    format!("{what}: objects nest at most {MAX_OBJECT_DEPTH} levels"),
                );
            }
            let nested = as_object(
                object
                    .get("fields")
                    .ok_or_else(|| invalid(format!("{what}: an object needs `fields`")))?,
                &what,
            )?;
            let rule = own_rule.as_ref().or(inherited);
            out.insert(path.clone(), key_or_object(ty, renamed_from));
            parse_fields(context, nested, &path, depth + 1, rule, out)?;
            continue;
        }

        let items = if ty == FieldType::Array {
            Some(
                object
                    .get("items")
                    .and_then(JsonValue::as_str)
                    .and_then(ItemType::parse)
                    .ok_or_else(|| {
                        invalid(format!("{what}: an array needs `items`, a scalar type"))
                    })?,
            )
        } else {
            None
        };
        let scale = match object.get("scale") {
            None => 0,
            Some(json) => json
                .as_u64()
                .and_then(|s| u8::try_from(s).ok())
                .filter(|&s| s <= 9)
                .ok_or_else(|| invalid(format!("{what}: `scale` is a whole number from 0 to 9")))?,
        };
        let rule = if ty == FieldType::Counter {
            if own_rule.as_ref().is_some_and(|r| *r != Rule::Counter) {
                return err(
                    ErrorKind::InvalidSchema,
                    format!("{what}: a counter always uses the rule `counter`"),
                );
            }
            Rule::Counter
        } else {
            let rule = own_rule
                .or_else(|| inherited.cloned())
                .unwrap_or(Rule::KeepBoth);
            let fits = match &rule {
                Rule::Counter | Rule::Text => false,
                Rule::Set => matches!(items, Some(ItemType::String | ItemType::Integer)),
                _ => true,
            };
            if !fits {
                return err(
                    ErrorKind::InvalidSchema,
                    format!(
                        "{what}: the rule `{}` does not fit a field of type {}",
                        rule.name(),
                        ty.name()
                    ),
                );
            }
            rule
        };
        let mut field = FieldDef {
            ty,
            rule: Some(rule),
            required,
            scale,
            items,
            default: None,
            counter_default: None,
            renamed_from,
        };
        if let Some(default) = object.get("default") {
            set_default(&mut field, default, &what)?;
        }
        out.insert(path, field);
    }
    Ok(())
}

fn key_or_object(ty: FieldType, renamed_from: Option<String>) -> FieldDef {
    FieldDef {
        ty,
        rule: None,
        required: false,
        scale: 0,
        items: None,
        default: None,
        counter_default: None,
        renamed_from,
    }
}

/// Checks a field's `default` against its type. `bytes` defaults are written as base64.
fn set_default(field: &mut FieldDef, json: &JsonValue, what: &str) -> Result<()> {
    let bad = |e: crate::error::Error| {
        invalid(format!(
            "{what}: the default does not fit the field: {}",
            e.message()
        ))
    };
    if json.is_null() {
        return err(
            ErrorKind::InvalidSchema,
            format!("{what}: a default cannot be null; leave it out"),
        );
    }
    if field.ty == FieldType::Counter {
        let units = counter_units(&Value::from_json(json), field.scale, what).map_err(bad)?;
        field.counter_default = Some(units);
        return Ok(());
    }
    let value = bytes_as_base64(json, field)
        .ok_or_else(|| invalid(format!("{what}: a bytes default is base64")))?;
    field.default = Some(coerce(&value, field, what).map_err(bad)?);
    Ok(())
}

pub(crate) fn bytes_as_base64(json: &JsonValue, field: &FieldDef) -> Option<Value> {
    let decode =
        |json: &JsonValue| -> Option<Value> { Some(Value::Bytes(base64_decode(json.as_str()?)?)) };
    match (field.ty, field.items, json) {
        (FieldType::Bytes, _, _) => decode(json),
        (FieldType::Array, Some(ItemType::Bytes), JsonValue::Array(items)) => Some(Value::Array(
            items.iter().map(decode).collect::<Option<Vec<_>>>()?,
        )),
        _ => Some(Value::from_json(json)),
    }
}

fn parse_indexes(
    json: Option<&JsonValue>,
    primary_key: &str,
    fields: &BTreeMap<String, FieldDef>,
    what: &str,
) -> Result<Vec<Vec<String>>> {
    let Some(json) = json else {
        return Ok(Vec::new());
    };
    let list = json.as_array().ok_or_else(|| {
        invalid(format!(
            "{what}: `indexes` is a list of lists of field paths"
        ))
    })?;
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for index in list {
        let paths = index
            .as_array()
            .filter(|p| (1..=MAX_INDEX_FIELDS).contains(&p.len()))
            .ok_or_else(|| {
                invalid(format!(
                    "{what}: an index lists 1 to {MAX_INDEX_FIELDS} field paths"
                ))
            })?;
        let mut names = Vec::new();
        for path in paths {
            let path = path
                .as_str()
                .ok_or_else(|| invalid(format!("{what}: an index lists field paths")))?;
            let field = fields.get(path).ok_or_else(|| {
                invalid(format!("{what}: the index field `{path}` is not a field"))
            })?;
            if path == primary_key {
                return err(
                    ErrorKind::InvalidSchema,
                    format!("{what}: the primary key always has an index; it is not declared"),
                );
            }
            let indexable = matches!(
                field.ty,
                FieldType::String
                    | FieldType::Number
                    | FieldType::Integer
                    | FieldType::Boolean
                    | FieldType::Date
                    | FieldType::Counter
            );
            if !indexable {
                return err(
                    ErrorKind::InvalidSchema,
                    format!(
                        "{what}: a field of type {} cannot be indexed",
                        field.ty.name()
                    ),
                );
            }
            if names.iter().any(|n| n == path) {
                return err(
                    ErrorKind::InvalidSchema,
                    format!("{what}: an index names `{path}` twice"),
                );
            }
            names.push(path.to_owned());
        }
        if !seen.insert(names.clone()) {
            return err(
                ErrorKind::InvalidSchema,
                format!("{what}: two indexes list the same fields"),
            );
        }
        out.push(names);
    }
    out.sort_by_key(|index| {
        Json::Array(index.iter().map(|p| Json::Str(p.clone())).collect()).to_canonical()
    });
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema(collection: &JsonValue) -> Result<Schema> {
        Schema::from_json(&json!({ "version": 1, "collections": { "items": collection } }))
    }

    fn kind(result: Result<Schema>) -> ErrorKind {
        result.unwrap_err().kind()
    }

    #[test]
    fn resolved_form_states_every_setting() {
        let s = Schema::from_json(&json!({
            "version": 1,
            "conflicts": "lastWins",
            "collections": { "items": {
                "primaryKey": "id",
                "indexes": [["price"], ["name", "price"]],
                "fields": {
                    "id": { "type": "string" },
                    "name": { "type": "string", "required": true, "conflicts": "keepBoth" },
                    "price": { "type": "number", "default": 1 },
                    "stock": { "type": "counter", "scale": 2, "default": "1.5" },
                    "tags": { "type": "array", "items": "string", "conflicts": "set", "default": ["b", "a", "b"] },
                    "data": { "type": "bytes", "default": "AQI=" },
                    "address": { "type": "object", "conflicts": "keepBoth", "fields": {
                        "city": { "type": "string" }
                    } }
                }
            } }
        }))
        .unwrap();
        assert_eq!(
            s.resolved_json(true),
            concat!(
                r#"{"collections":{"items":{"fields":{"#,
                r#""address":{"type":"object"},"#,
                r#""address.city":{"required":false,"rule":"keepBoth","type":"string"},"#,
                r#""data":{"default":"AQI=","required":false,"rule":"lastWins","type":"bytes"},"#,
                r#""id":{"type":"string"},"#,
                r#""name":{"required":true,"rule":"keepBoth","type":"string"},"#,
                r#""price":{"default":1,"required":false,"rule":"lastWins","type":"number"},"#,
                r#""stock":{"default":150,"required":false,"rule":"counter","scale":2,"type":"counter"},"#,
                r#""tags":{"default":["a","b"],"items":"string","required":false,"rule":"set","type":"array"}},"#,
                r#""history":{"days":90},"indexes":[["name","price"],["price"]],"#,
                r#""onDelete":"keepBoth","primaryKey":"id"}},"version":1}"#
            )
        );
        assert!(!s.resolved_json(false).contains("history"));
    }

    #[test]
    fn equal_meaning_gives_equal_form() {
        let a = schema(&json!({ "primaryKey": "id", "fields": {
            "id": { "type": "string" }, "n": { "type": "counter", "conflicts": "counter" },
            "s": { "type": "string", "conflicts": "keepBoth", "required": false }
        }}))
        .unwrap();
        let b = schema(&json!({ "primaryKey": "id", "onDelete": "keepBoth", "fields": {
            "id": { "type": "string" }, "n": { "type": "counter", "scale": 0 }, "s": { "type": "string" }
        }}))
        .unwrap();
        assert_eq!(a.resolved_json(true), b.resolved_json(true));
    }

    #[test]
    fn text_fields_are_not_supported_yet() {
        let result = schema(&json!({ "primaryKey": "id", "fields": {
            "id": { "type": "string" }, "notes": { "type": "text" }
        }}));
        assert_eq!(kind(result), ErrorKind::NotSupported);
    }

    #[test]
    fn invalid_schemas_are_refused() {
        let id = json!({ "type": "string" });
        let cases = [
            json!({ "primaryKey": "id", "fields": { "id": { "type": "integer" } } }),
            json!({ "primaryKey": "nope", "fields": { "id": id } }),
            json!({ "primaryKey": "id", "fields": { "id": id, "9x": { "type": "string" } } }),
            json!({ "primaryKey": "id", "fields": { "id": id, "x": { "type": "float" } } }),
            json!({ "primaryKey": "id", "fields": { "id": id, "x": { "type": "string", "colour": 1 } } }),
            json!({ "primaryKey": "id", "fields": { "id": id, "x": { "type": "string", "conflicts": "set" } } }),
            json!({ "primaryKey": "id", "fields": { "id": id, "x": { "type": "array", "items": "number", "conflicts": "set" } } }),
            json!({ "primaryKey": "id", "fields": { "id": id, "x": { "type": "array" } } }),
            json!({ "primaryKey": "id", "fields": { "id": id, "x": { "type": "array", "items": "object" } } }),
            json!({ "primaryKey": "id", "fields": { "id": id, "x": { "type": "counter", "conflicts": "lastWins" } } }),
            json!({ "primaryKey": "id", "fields": { "id": id, "x": { "type": "counter", "scale": 10 } } }),
            json!({ "primaryKey": "id", "fields": { "id": id, "x": { "type": "string", "conflicts": "counter" } } }),
            json!({ "primaryKey": "id", "fields": { "id": id, "x": { "type": "integer", "default": "1" } } }),
            json!({ "primaryKey": "id", "fields": { "id": id, "x": { "type": "integer", "default": null } } }),
            json!({ "primaryKey": "id", "fields": { "id": id, "x": { "type": "counter", "scale": 1, "default": "1.25" } } }),
            json!({ "primaryKey": "id", "fields": { "id": id, "x": { "type": "object", "fields": {} } } }),
            json!({ "primaryKey": "id", "fields": { "id": id, "x": { "type": "object", "required": true, "fields": { "y": id } } } }),
            json!({ "primaryKey": "id", "fields": { "id": { "type": "string", "default": "a" } } }),
            json!({ "primaryKey": "id", "conflicts": "custom:", "fields": { "id": id } }),
            json!({ "primaryKey": "id", "onDelete": "never", "fields": { "id": id } }),
            json!({ "primaryKey": "id", "history": { "days": 0 }, "fields": { "id": id } }),
            json!({ "primaryKey": "id", "indexes": [["x"]], "fields": { "id": id } }),
            json!({ "primaryKey": "id", "indexes": [["id"]], "fields": { "id": id } }),
            json!({ "primaryKey": "id", "indexes": [[]], "fields": { "id": id } }),
            json!({ "primaryKey": "id", "indexes": [["b", "b"]], "fields": { "id": id, "b": { "type": "boolean" } } }),
            json!({ "primaryKey": "id", "indexes": [["b"], ["b"]], "fields": { "id": id, "b": { "type": "boolean" } } }),
            json!({ "primaryKey": "id", "indexes": [["t"]], "fields": { "id": id, "t": { "type": "array", "items": "string" } } }),
        ];
        for case in cases {
            assert_eq!(kind(schema(&case)), ErrorKind::InvalidSchema, "{case}");
        }
        assert_eq!(kind(Schema::parse("{")), ErrorKind::InvalidSchema);
        assert_eq!(
            kind(Schema::from_json(
                &json!({ "version": 0, "collections": { "a": {} } })
            )),
            ErrorKind::InvalidSchema
        );
        assert_eq!(
            kind(Schema::from_json(
                &json!({ "version": 1, "collections": {} })
            )),
            ErrorKind::InvalidSchema
        );
    }

    #[test]
    fn objects_nest_at_most_eight_levels() {
        fn nested(levels: usize) -> JsonValue {
            let mut field = json!({ "type": "string" });
            for _ in 0..levels {
                field = json!({ "type": "object", "fields": { "a": field } });
            }
            json!({ "primaryKey": "id", "fields": { "id": { "type": "string" }, "o": field } })
        }
        assert!(schema(&nested(8)).is_ok());
        assert_eq!(kind(schema(&nested(9))), ErrorKind::InvalidSchema);
    }

    #[test]
    fn nested_fields_inherit_the_innermost_rule() {
        let s = schema(
            &json!({ "primaryKey": "id", "conflicts": "lastWins", "fields": {
                "id": { "type": "string" },
                "a": { "type": "object", "conflicts": "custom:max", "fields": {
                    "b": { "type": "object", "fields": { "c": { "type": "number" } } }
                } },
                "d": { "type": "string" }
            }}),
        )
        .unwrap();
        let fields = &s.collections["items"].fields;
        assert_eq!(fields["a.b.c"].rule, Some(Rule::Custom("max".into())));
        assert_eq!(fields["d"].rule, Some(Rule::LastWins));
    }
}
