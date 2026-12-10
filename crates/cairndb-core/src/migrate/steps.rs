//! Migration steps as a schema declares them (`spec/migrations.md` section 3): parsing, their
//! part of the resolved form, and the checks against the versions before and after.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value as JsonValue};

use crate::encoding::json::Json;
use crate::error::{Error, ErrorKind, Result, err};
use crate::schema::{FieldType, Rule, Schema};

/// One step of a collection's `migrate` list.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    /// The fields of the version before that the step reads, as written.
    pub from: Vec<String>,
    /// What the step does.
    pub action: Action,
    /// The step in its resolved form (`spec/storage.md` section 4.3).
    pub(crate) form: Json,
    /// The step's place in the `migrate` list as written, from 0, for messages to the app. The
    /// list itself is kept in resolved order, and a step's place in it is what the core stores
    /// (`spec/migrations.md` section 4.5).
    pub(crate) written: usize,
}

/// What a step does.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// A built-in value step: each output path with its expression.
    Set(BTreeMap<String, Expr>),
    /// A built-in delete step: each field with the value it must equal (`null`: no value).
    DeleteIf(BTreeMap<String, JsonValue>),
    /// A custom value step: the function's name and its outputs.
    Run {
        /// The function's name.
        function: String,
        /// The outputs.
        to: Vec<String>,
        /// The examples it must reproduce.
        examples: Vec<Example>,
    },
    /// A custom delete step: the function's name.
    Delete {
        /// The function's name.
        function: String,
        /// The examples it must reproduce.
        examples: Vec<Example>,
    },
}

/// One example of a custom step: an input and the result the function must give for it.
#[derive(Clone, Debug, PartialEq)]
pub struct Example {
    /// The input, by field path of the version before.
    pub input: Map<String, JsonValue>,
    /// The outputs by path, or `true` or `false` for a delete step.
    pub output: JsonValue,
}

/// A built-in expression (`spec/migrations.md` section 3.3).
#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    /// The value of a field.
    Copy(String),
    /// A value, written as a default of the output's type is written.
    Value(JsonValue),
    /// A string cut at the first place a separator occurs: part 0 or 1.
    Split {
        /// The field.
        field: String,
        /// The separator, never empty.
        by: String,
        /// 0 for the text before it, 1 for the text after it.
        part: u8,
    },
    /// The strings among the fields that have a value, with a separator between them.
    Join {
        /// The fields.
        fields: Vec<String>,
        /// The separator.
        by: String,
    },
    /// The strings the expressions give, one after another.
    Concat(Vec<Expr>),
    /// A string without white space at its start and end.
    Trim(String),
    /// A string with `A` to `Z` lowered.
    Lower(String),
    /// A string with `a` to `z` raised.
    Upper(String),
    /// A string read as a number.
    Number(String),
}

impl Expr {
    /// The fields the expression reads.
    fn reads(&self, out: &mut Vec<String>) {
        match self {
            Self::Copy(f) | Self::Trim(f) | Self::Lower(f) | Self::Upper(f) | Self::Number(f) => {
                out.push(f.clone());
            }
            Self::Split { field, .. } => out.push(field.clone()),
            Self::Join { fields, .. } => out.extend(fields.iter().cloned()),
            Self::Concat(parts) => parts.iter().for_each(|p| p.reads(out)),
            Self::Value(_) => {}
        }
    }
}

impl Step {
    /// The step's outputs: the fields it sets. A delete step has none.
    pub fn outputs(&self) -> Vec<&str> {
        match &self.action {
            Action::Set(set) => set.keys().map(String::as_str).collect(),
            Action::Run { to, .. } => to.iter().map(String::as_str).collect(),
            Action::DeleteIf(_) | Action::Delete { .. } => Vec::new(),
        }
    }

    /// Whether the step deletes records rather than setting fields.
    pub fn is_delete(&self) -> bool {
        matches!(self.action, Action::DeleteIf(_) | Action::Delete { .. })
    }

    /// The custom function the step names, if any.
    pub fn function(&self) -> Option<&str> {
        match &self.action {
            Action::Run { function, .. } | Action::Delete { function, .. } => Some(function),
            _ => None,
        }
    }

    /// The custom step's examples; empty for a built-in step.
    pub fn examples(&self) -> &[Example] {
        match &self.action {
            Action::Run { examples, .. } | Action::Delete { examples, .. } => examples,
            _ => &[],
        }
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidSchema, message)
}

/// Converts JSON to the canonical JSON model: whole numbers exactly, others as floats.
fn to_json(value: &JsonValue) -> Json {
    match value {
        JsonValue::Null => Json::Null,
        JsonValue::Bool(b) => Json::Bool(*b),
        JsonValue::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => Json::Int(i128::from(i)),
            (None, Some(u)) => Json::Int(i128::from(u)),
            _ => Json::Float(n.as_f64().unwrap_or(0.0)),
        },
        JsonValue::String(s) => Json::Str(s.clone()),
        JsonValue::Array(items) => Json::Array(items.iter().map(to_json).collect()),
        JsonValue::Object(map) => {
            Json::Object(map.iter().map(|(k, v)| (k.clone(), to_json(v))).collect())
        }
    }
}

fn name_list(json: Option<&JsonValue>, key: &str, what: &str) -> Result<Vec<String>> {
    let list = json
        .and_then(JsonValue::as_array)
        .filter(|l| !l.is_empty())
        .ok_or_else(|| {
            invalid(format!(
                "{what}: `{key}` is a list of field paths, not empty"
            ))
        })?;
    list.iter()
        .map(|p| {
            p.as_str()
                .map(str::to_owned)
                .ok_or_else(|| invalid(format!("{what}: `{key}` lists field paths")))
        })
        .collect()
}

fn function_name(json: &JsonValue, what: &str) -> Result<String> {
    match json.as_str() {
        Some(name)
            if !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.') =>
        {
            Ok(name.to_owned())
        }
        _ => err(
            ErrorKind::InvalidSchema,
            format!("{what}: a function name uses a-z, A-Z, 0-9, `_` and `.`"),
        ),
    }
}

fn examples(json: Option<&JsonValue>, delete: bool, what: &str) -> Result<Vec<Example>> {
    let list = json
        .and_then(JsonValue::as_array)
        .filter(|l| !l.is_empty())
        .ok_or_else(|| invalid(format!("{what}: a custom step needs `examples`")))?;
    list.iter()
        .map(|example| {
            let object = example
                .as_object()
                .filter(|o| o.len() == 2)
                .ok_or_else(|| invalid(format!("{what}: an example is {{input, output}}")))?;
            let input = object
                .get("input")
                .and_then(JsonValue::as_object)
                .ok_or_else(|| invalid(format!("{what}: an example's `input` is an object")))?;
            let output = object
                .get("output")
                .ok_or_else(|| invalid(format!("{what}: an example needs an `output`")))?;
            let fits = if delete {
                output.is_boolean()
            } else {
                output.is_object()
            };
            if !fits {
                return err(
                    ErrorKind::InvalidSchema,
                    format!(
                        "{what}: an example's `output` is {}",
                        if delete {
                            "true or false"
                        } else {
                            "an object of outputs"
                        }
                    ),
                );
            }
            Ok(Example {
                input: input.clone(),
                output: output.clone(),
            })
        })
        .collect()
}

#[expect(
    clippy::too_many_lines,
    reason = "one arm per built-in expression of section 3.3, kept together"
)]
fn expression(json: &JsonValue, what: &str) -> Result<Expr> {
    let object = json
        .as_object()
        .ok_or_else(|| invalid(format!("{what}: an expression is an object")))?;
    let field = |key: &str| -> Result<String> {
        object
            .get(key)
            .and_then(JsonValue::as_str)
            .map(str::to_owned)
            .ok_or_else(|| invalid(format!("{what}: `{key}` names a field")))
    };
    let only = |keys: &[&str]| -> Result<()> {
        match object.keys().find(|k| !keys.contains(&k.as_str())) {
            Some(k) => err(
                ErrorKind::InvalidSchema,
                format!("{what}: unknown setting `{k}`"),
            ),
            None => Ok(()),
        }
    };
    let by = || -> Result<String> {
        object
            .get("by")
            .and_then(JsonValue::as_str)
            .map(str::to_owned)
            .ok_or_else(|| invalid(format!("{what}: `by` is a string")))
    };
    let kinds = [
        "copy", "value", "split", "join", "concat", "trim", "lower", "upper", "number",
    ];
    let present: Vec<&str> = kinds
        .iter()
        .copied()
        .filter(|k| object.contains_key(*k))
        .collect();
    let [kind] = present[..] else {
        return err(
            ErrorKind::InvalidSchema,
            format!(
                "{what}: an expression has exactly one of {}",
                kinds.join(", ")
            ),
        );
    };
    Ok(match kind {
        "copy" => {
            only(&["copy"])?;
            Expr::Copy(field("copy")?)
        }
        "value" => {
            only(&["value"])?;
            Expr::Value(object["value"].clone())
        }
        "split" => {
            only(&["split", "by", "part"])?;
            let by = by()?;
            if by.is_empty() {
                return err(
                    ErrorKind::InvalidSchema,
                    format!("{what}: `split` needs a `by` that is not empty"),
                );
            }
            let part = match object.get("part").and_then(JsonValue::as_u64) {
                Some(0) => 0,
                Some(1) => 1,
                _ => {
                    return err(
                        ErrorKind::InvalidSchema,
                        format!("{what}: `part` is 0 or 1"),
                    );
                }
            };
            Expr::Split {
                field: field("split")?,
                by,
                part,
            }
        }
        "join" => {
            only(&["join", "by"])?;
            Expr::Join {
                fields: name_list(object.get("join"), "join", what)?,
                by: by()?,
            }
        }
        "concat" => {
            only(&["concat"])?;
            let parts = object
                .get("concat")
                .and_then(JsonValue::as_array)
                .ok_or_else(|| invalid(format!("{what}: `concat` is a list of expressions")))?;
            Expr::Concat(
                parts
                    .iter()
                    .map(|p| expression(p, what))
                    .collect::<Result<_>>()?,
            )
        }
        "trim" => {
            only(&["trim"])?;
            Expr::Trim(field("trim")?)
        }
        "lower" => {
            only(&["lower"])?;
            Expr::Lower(field("lower")?)
        }
        "upper" => {
            only(&["upper"])?;
            Expr::Upper(field("upper")?)
        }
        _ => {
            only(&["number"])?;
            Expr::Number(field("number")?)
        }
    })
}

/// Parses a collection's `migrate` list, with the checks that need no other version
/// (`spec/migrations.md` section 3.2).
pub(crate) fn parse(json: &JsonValue, collection: &str) -> Result<Vec<Step>> {
    let what = format!("collection `{collection}`: `migrate`");
    let list = json
        .as_array()
        .ok_or_else(|| invalid(format!("{what} is a list of steps")))?;
    let mut steps = Vec::with_capacity(list.len());
    for (index, json) in list.iter().enumerate() {
        let what = format!("{what}, step {index}");
        let object = json
            .as_object()
            .ok_or_else(|| invalid(format!("{what}: a step is an object")))?;
        if let Some(key) = object.keys().find(|k| {
            !["from", "set", "deleteIf", "to", "run", "delete", "examples"].contains(&k.as_str())
        }) {
            return err(
                ErrorKind::InvalidSchema,
                format!("{what}: unknown setting `{key}`"),
            );
        }
        let actions: Vec<&str> = ["set", "deleteIf", "run", "delete"]
            .into_iter()
            .filter(|k| object.contains_key(*k))
            .collect();
        let [action] = actions[..] else {
            return err(
                ErrorKind::InvalidSchema,
                format!("{what}: a step has exactly one of `set`, `deleteIf`, `run` and `delete`"),
            );
        };
        if action != "run" && object.contains_key("to") {
            return err(
                ErrorKind::InvalidSchema,
                format!("{what}: only a `run` step has `to`"),
            );
        }
        if matches!(action, "set" | "deleteIf") && object.contains_key("examples") {
            return err(
                ErrorKind::InvalidSchema,
                format!("{what}: only a custom step has `examples`"),
            );
        }
        let from = name_list(object.get("from"), "from", &what)?;
        let action = match action {
            "set" => {
                let set = object
                    .get("set")
                    .and_then(JsonValue::as_object)
                    .ok_or_else(|| invalid(format!("{what}: `set` maps outputs to expressions")))?;
                let mut out = BTreeMap::new();
                for (path, json) in set {
                    out.insert(path.clone(), expression(json, &what)?);
                }
                Action::Set(out)
            }
            "deleteIf" => {
                let fields = object
                    .get("deleteIf")
                    .and_then(JsonValue::as_object)
                    .ok_or_else(|| invalid(format!("{what}: `deleteIf` maps fields to values")))?;
                Action::DeleteIf(fields.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            }
            "run" => Action::Run {
                function: function_name(&object["run"], &what)?,
                to: name_list(object.get("to"), "to", &what)?,
                examples: examples(object.get("examples"), false, &what)?,
            },
            _ => Action::Delete {
                function: function_name(&object["delete"], &what)?,
                examples: examples(object.get("examples"), true, &what)?,
            },
        };
        let mut reads = Vec::new();
        match &action {
            Action::Set(set) => set.values().for_each(|e| e.reads(&mut reads)),
            Action::DeleteIf(fields) => reads.extend(fields.keys().cloned()),
            Action::Run { .. } | Action::Delete { .. } => {}
        }
        if let Some(path) = reads.iter().find(|p| !from.contains(p)) {
            return err(
                ErrorKind::InvalidSchema,
                format!("{what}: it reads `{path}`, which is not in its `from`"),
            );
        }
        // The resolved form: the step as written, with `from` and `to` sorted.
        let mut form = to_json(json);
        if let Json::Object(map) = &mut form {
            for key in ["from", "to"] {
                if let Some(Json::Array(items)) = map.get_mut(key) {
                    items.sort_by_key(Json::to_canonical);
                }
            }
        }
        steps.push(Step {
            from,
            action,
            form,
            written: index,
        });
    }
    // Resolved order: the order of the resolved form, which the schema hash covers, so that a
    // step's place does not change when the list is written in another order.
    steps.sort_by_cached_key(|step| step.form.to_canonical());
    Ok(steps)
}

/// The `migrate` list in the resolved form: each step's form, sorted by its canonical JSON.
pub(crate) fn resolved(steps: &[Step]) -> Json {
    let mut forms: Vec<Json> = steps.iter().map(|s| s.form.clone()).collect();
    forms.sort_by_key(Json::to_canonical);
    Json::Array(forms)
}

/// Checks version `new`'s steps against the version before (`spec/migrations.md` section 3.2):
/// inputs, outputs and where a `migrate` list may be. `old` is `None` for version 1.
pub(crate) fn check(old: Option<&Schema>, new: &Schema) -> Result<()> {
    for (name, collection) in &new.collections {
        if collection.migrate.is_empty() {
            continue;
        }
        let what = format!("collection `{name}`: `migrate`");
        let Some(old_collection) = old.and_then(|s| s.collections.get(name)) else {
            return err(
                ErrorKind::InvalidSchema,
                format!(
                    "{what}: version 1, and a collection new in a version, have nothing to migrate"
                ),
            );
        };
        let plain =
            |rule: Option<&Rule>| !matches!(rule, Some(Rule::Counter | Rule::Set | Rule::Text));
        let mut outputs = BTreeSet::new();
        let mut deletes = 0;
        for step in &collection.migrate {
            let what = format!("{what}, step {}", step.written);
            for path in &step.from {
                let readable = path == &old_collection.primary_key
                    || old_collection.fields.get(path).is_some_and(|f| {
                        f.ty != FieldType::Object && f.has_value() && plain(f.rule.as_ref())
                    });
                if !readable {
                    return err(
                        ErrorKind::InvalidSchema,
                        format!(
                            "{what}: `{path}` is not a field of the version before that a step may read (not an object, counter, set or text)"
                        ),
                    );
                }
            }
            if step.is_delete() {
                deletes += 1;
            }
            for path in step.outputs() {
                let settable = path != collection.primary_key
                    && collection.fields.get(path).is_some_and(|f| {
                        f.ty != FieldType::Object && f.has_value() && plain(f.rule.as_ref())
                    });
                if !settable {
                    return err(
                        ErrorKind::InvalidSchema,
                        format!(
                            "{what}: `{path}` is not a field of this version that a step may set (not the primary key, an object, counter, set or text)"
                        ),
                    );
                }
                if !outputs.insert(path.to_owned()) {
                    return err(
                        ErrorKind::InvalidSchema,
                        format!("{what}: `{path}` is an output of two steps"),
                    );
                }
            }
        }
        if deletes > 1 {
            return err(
                ErrorKind::InvalidSchema,
                format!("{what}: a version has at most one delete step per collection"),
            );
        }
    }
    Ok(())
}
