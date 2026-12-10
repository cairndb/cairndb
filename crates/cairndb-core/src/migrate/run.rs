//! Running one step on one input (`spec/migrations.md` sections 3.1, 3.3 and 3.4): built-in
//! expressions, custom functions, and checking a custom step against its examples.
//!
//! A step's input maps each `from` field that has a value to its value; a field with no value
//! is absent. A failure is an `Err` with a message for the app; it never stops the caller
//! (section 4.4).

use std::collections::BTreeMap;

use serde_json::Value as JsonValue;

use crate::encoding::typed::{FieldValue, coerce};
use crate::migrate::Migrations;
use crate::migrate::steps::{Action, Expr, Step};
use crate::schema::{FieldDef, FieldType, ItemType, bytes_as_base64};
use crate::value::Value;

/// A step's failure, with a message for the app.
pub(crate) type Failure = String;

/// The code points `trim` removes (`spec/migrations.md` section 3.3).
const WHITE_SPACE: [char; 6] = ['\t', '\n', '\u{b}', '\u{c}', '\r', ' '];

/// The value of a field of the input, which must be a string or absent.
fn string<'a>(input: &'a BTreeMap<String, Value>, field: &str) -> Result<Option<&'a str>, Failure> {
    match input.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(format!("`{field}` is not a string")),
    }
}

/// Whether `text` matches `-?[0-9]+`, or `-?[0-9]+(\.[0-9]+)?` with `fraction`.
fn is_decimal(text: &str, fraction: bool) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    let (whole, part) = match digits.split_once('.') {
        Some((w, p)) if fraction => (w, Some(p)),
        Some(_) => return false,
        None => (digits, None),
    };
    let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    all_digits(whole) && part.is_none_or(all_digits)
}

/// One expression's value; `None` for no value. `output` is the output's field, or `None`
/// inside `concat`, where every part must give a string.
fn expression(
    expr: &Expr,
    input: &BTreeMap<String, Value>,
    output: Option<&FieldDef>,
) -> Result<Option<Value>, Failure> {
    Ok(match expr {
        Expr::Copy(field) => input.get(field).filter(|v| **v != Value::Null).cloned(),
        Expr::Value(json) => match (json, output) {
            // No value for an output; inside `concat`, `null` is not a string and fails like
            // any other value that is not one (`spec/migrations.md` section 3.3).
            (JsonValue::Null, Some(_)) => None,
            (_, Some(def)) => {
                let value = bytes_as_base64(json, def)
                    .ok_or_else(|| "a `value` does not fit its output".to_owned())?;
                Some(value)
            }
            (JsonValue::String(s), None) => Some(Value::String(s.clone())),
            (_, None) => return Err("a `value` inside `concat` must be a string".to_owned()),
        },
        Expr::Split { field, by, part } => {
            string(input, field)?.and_then(|s| match (s.split_once(by.as_str()), part) {
                (Some((before, _)), 0) => Some(Value::String(before.to_owned())),
                (Some((_, after)), _) => Some(Value::String(after.to_owned())),
                (None, 0) => Some(Value::String(s.to_owned())),
                (None, _) => None,
            })
        }
        Expr::Join { fields, by } => {
            let mut parts = Vec::new();
            for field in fields {
                if let Some(s) = string(input, field)? {
                    parts.push(s);
                }
            }
            (!parts.is_empty()).then(|| Value::String(parts.join(by)))
        }
        Expr::Concat(parts) => {
            let mut out = String::new();
            for part in parts {
                match expression(part, input, None)? {
                    None => {}
                    Some(Value::String(s)) => out.push_str(&s),
                    Some(_) => return Err("a part of `concat` is not a string".to_owned()),
                }
            }
            Some(Value::String(out))
        }
        Expr::Trim(field) => string(input, field)?
            .map(|s| Value::String(s.trim_matches(&WHITE_SPACE[..]).to_owned())),
        Expr::Lower(field) => string(input, field)?.map(|s| Value::String(s.to_ascii_lowercase())),
        Expr::Upper(field) => string(input, field)?.map(|s| Value::String(s.to_ascii_uppercase())),
        Expr::Number(field) => match string(input, field)? {
            None => None,
            Some(s) => Some(number(s, output)?),
        },
    })
}

/// `number`: a string read as an output's number (`spec/migrations.md` section 3.3).
fn number(text: &str, output: Option<&FieldDef>) -> Result<Value, Failure> {
    let bad = || format!("{text:?} is not a number this output can hold");
    match output.map(|d| d.ty) {
        Some(FieldType::Integer | FieldType::Date) if is_decimal(text, false) => {
            text.parse::<i64>().map(Value::Integer).map_err(|_| bad())
        }
        Some(FieldType::Number) if is_decimal(text, true) => {
            // Rust reads decimal text as the nearest float, ties to even.
            let n: f64 = text.parse().map_err(|_| bad())?;
            if n.is_finite() {
                Ok(Value::Number(if n == 0.0 { 0.0 } else { n }))
            } else {
                Err(bad())
            }
        }
        _ => Err(bad()),
    }
}

/// Whether a value has exactly the output's type: only an `integer` or `date` value converts,
/// to a `number` output, and only when a float holds it exactly (checked by [`coerce`]).
fn exact_type(value: &Value, ty: Option<ItemType>) -> bool {
    matches!(
        (ty, value),
        (Some(ItemType::String), Value::String(_))
            | (Some(ItemType::Number), Value::Number(_) | Value::Integer(_))
            | (Some(ItemType::Integer | ItemType::Date), Value::Integer(_))
            | (Some(ItemType::Boolean), Value::Bool(_))
            | (Some(ItemType::Bytes), Value::Bytes(_))
    )
}

/// An output's value, checked against its field: `None` unsets it.
pub(crate) fn fit(
    value: Option<&Value>,
    def: &FieldDef,
    path: &str,
) -> Result<Option<FieldValue>, Failure> {
    let value = match value {
        None | Some(Value::Null) if def.required => {
            return Err(format!("the required output `{path}` has no value"));
        }
        None | Some(Value::Null) => return Ok(None),
        Some(value) => value,
    };
    let exact = match (def.ty, value) {
        (FieldType::Array, Value::Array(items)) => items.iter().all(|i| exact_type(i, def.items)),
        (ty, value) => exact_type(value, ty.scalar()),
    };
    if !exact {
        return Err(format!(
            "the output `{path}` is a {}; the step gave another type",
            def.ty.name()
        ));
    }
    coerce(value, def, path)
        .map(Some)
        .map_err(|e| e.message().to_owned())
}

/// The outputs of a value step, by path, run on `input`. `outputs` holds each output's field.
pub(crate) fn value_step(
    step: &Step,
    input: &BTreeMap<String, Value>,
    outputs: &BTreeMap<String, &FieldDef>,
    functions: &Migrations,
) -> Result<BTreeMap<String, Option<FieldValue>>, Failure> {
    let mut out = BTreeMap::new();
    match &step.action {
        Action::Set(set) => {
            for (path, expr) in set {
                let def = outputs[path];
                let value = expression(expr, input, Some(def))?;
                out.insert(path.clone(), fit(value.as_ref(), def, path)?);
            }
        }
        Action::Run { function, to, .. } => {
            let result = call(functions, function, input)?;
            let Value::Object(values) = result else {
                return Err(format!("`{function}` did not return an object of outputs"));
            };
            if let Some(extra) = values.keys().find(|k| !to.contains(k)) {
                return Err(format!(
                    "`{function}` returned `{extra}`, which is not an output"
                ));
            }
            for path in to {
                out.insert(path.clone(), fit(values.get(path), outputs[path], path)?);
            }
        }
        Action::DeleteIf(_) | Action::Delete { .. } => {
            return Err("a delete step sets no fields".to_owned());
        }
    }
    Ok(out)
}

/// Whether a delete step deletes the record, run on `input`. `inputs` holds the field of each
/// `from` path in the version before.
pub(crate) fn delete_step(
    step: &Step,
    input: &BTreeMap<String, Value>,
    inputs: &BTreeMap<String, &FieldDef>,
    functions: &Migrations,
) -> Result<bool, Failure> {
    match &step.action {
        Action::DeleteIf(fields) => Ok(fields.iter().all(|(path, json)| {
            let actual = input.get(path).filter(|v| **v != Value::Null);
            match (actual, json) {
                (None, JsonValue::Null) => true,
                (None, _) | (Some(_), JsonValue::Null) => false,
                (Some(actual), json) => {
                    let def = inputs[path];
                    let typed = |v: &Value| coerce(v, def, path).ok().map(|f| f.to_cbor());
                    let expected = bytes_as_base64(json, def).and_then(|v| typed(&v));
                    expected.is_some() && expected == typed(actual)
                }
            }
        })),
        Action::Delete { function, .. } => match call(functions, function, input)? {
            Value::Bool(b) => Ok(b),
            _ => Err(format!("`{function}` did not return true or false")),
        },
        Action::Set(_) | Action::Run { .. } => Err("a value step deletes nothing".to_owned()),
    }
}

fn call(
    functions: &Migrations,
    name: &str,
    input: &BTreeMap<String, Value>,
) -> Result<Value, Failure> {
    let function = functions
        .get(name)
        .ok_or_else(|| format!("no migration function `{name}` is registered"))?;
    function(input).map_err(|message| format!("`{name}` failed: {message}"))
}

/// Checks a custom step against its examples (`spec/migrations.md` section 3.4): `Err` names
/// the first that gives another result or fails.
pub(crate) fn check_examples(
    step: &Step,
    inputs: &BTreeMap<String, &FieldDef>,
    outputs: &BTreeMap<String, &FieldDef>,
    functions: &Migrations,
) -> Result<(), Failure> {
    for (index, example) in step.examples().iter().enumerate() {
        let mismatch = |why: &str| format!("example {index} does not match: {why}");
        let mut input = BTreeMap::new();
        for (path, json) in &example.input {
            let def = inputs
                .get(path)
                .ok_or_else(|| mismatch(&format!("`{path}` is not in `from`")))?;
            if json.is_null() {
                continue;
            }
            let value = bytes_as_base64(json, def)
                .and_then(|v| coerce(&v, def, path).ok())
                .ok_or_else(|| mismatch(&format!("the input `{path}` does not fit its field")))?;
            input.insert(path.clone(), crate::merge::to_value(Some(value), def));
        }
        if step.is_delete() {
            let got = delete_step(step, &input, inputs, functions).map_err(|e| mismatch(&e))?;
            if Some(got) != example.output.as_bool() {
                return Err(mismatch(&format!("the function gives {got}")));
            }
            continue;
        }
        let got = value_step(step, &input, outputs, functions).map_err(|e| mismatch(&e))?;
        let expected = example
            .output
            .as_object()
            .ok_or_else(|| mismatch("the output is not an object"))?;
        if let Some(extra) = expected.keys().find(|k| !outputs.contains_key(*k)) {
            return Err(mismatch(&format!("`{extra}` is not an output")));
        }
        for (path, value) in &got {
            let def = outputs[path];
            let want = match expected.get(path) {
                None | Some(JsonValue::Null) => None,
                Some(json) => Some(
                    bytes_as_base64(json, def)
                        .and_then(|v| coerce(&v, def, path).ok())
                        .ok_or_else(|| mismatch(&format!("the output `{path}` does not fit")))?,
                ),
            };
            if want.as_ref().map(FieldValue::to_cbor) != value.as_ref().map(FieldValue::to_cbor) {
                return Err(mismatch(&format!("`{path}` differs")));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Schema;

    fn field(ty: &str) -> FieldDef {
        let schema = Schema::parse(&format!(
            r#"{{"version": 1, "collections": {{"c": {{"primaryKey": "id",
                "fields": {{"id": {{"type": "string"}}, "f": {{"type": "{ty}"}}}}}}}}}}"#
        ))
        .unwrap();
        schema.collections["c"].fields["f"].clone()
    }

    fn eval(expr: &str, input: &[(&str, Value)], ty: &str) -> Result<Option<Value>, Failure> {
        let json: JsonValue = serde_json::from_str(expr).unwrap();
        let steps = crate::migrate::steps::parse(
            &serde_json::json!([{"from": ["a", "b"], "set": {"out": json}}]),
            "c",
        )
        .unwrap();
        let crate::migrate::steps::Action::Set(set) = &steps[0].action else {
            unreachable!()
        };
        let input = input
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect();
        let def = field(ty);
        expression(&set["out"], &input, Some(&def))
    }

    fn s(text: &str) -> Value {
        Value::String(text.to_owned())
    }

    #[test]
    fn split_cuts_at_the_first_separator() {
        let name = [("a", s("Ada King Lovelace"))];
        let split = |part| format!(r#"{{"split": "a", "by": " ", "part": {part}}}"#);
        assert_eq!(eval(&split(0), &name, "string"), Ok(Some(s("Ada"))));
        assert_eq!(
            eval(&split(1), &name, "string"),
            Ok(Some(s("King Lovelace")))
        );
        let one = [("a", s("Grace"))];
        assert_eq!(eval(&split(0), &one, "string"), Ok(Some(s("Grace"))));
        assert_eq!(eval(&split(1), &one, "string"), Ok(None));
        assert_eq!(eval(&split(0), &[], "string"), Ok(None));
        assert!(eval(&split(0), &[("a", Value::Integer(1))], "string").is_err());
    }

    #[test]
    fn join_concat_and_value() {
        let both = [("a", s("Ada")), ("b", s("King"))];
        assert_eq!(
            eval(r#"{"join": ["a", "b"], "by": " "}"#, &both, "string"),
            Ok(Some(s("Ada King")))
        );
        assert_eq!(
            eval(
                r#"{"join": ["a", "b"], "by": " "}"#,
                &[("b", s("K"))],
                "string"
            ),
            Ok(Some(s("K")))
        );
        assert_eq!(
            eval(r#"{"join": ["a", "b"], "by": " "}"#, &[], "string"),
            Ok(None)
        );
        assert_eq!(
            eval(
                r#"{"concat": [{"copy": "a"}, {"value": "-"}, {"copy": "b"}]}"#,
                &[("a", s("x"))],
                "string"
            ),
            Ok(Some(s("x-")))
        );
        // Inside `concat`, a `value` that is not a string fails, `null` included.
        assert!(eval(r#"{"concat": [{"value": 3}]}"#, &[], "string").is_err());
        assert!(eval(r#"{"concat": [{"value": null}]}"#, &[], "string").is_err());
        assert_eq!(
            eval(r#"{"value": 3}"#, &[], "integer"),
            Ok(Some(Value::Integer(3)))
        );
    }

    #[test]
    fn trim_and_case_change_only_what_the_spec_names() {
        let text = [("a", s("\u{a0}\t Ünïcode Ab \r\n"))];
        assert_eq!(
            eval(r#"{"trim": "a"}"#, &text, "string"),
            Ok(Some(s("\u{a0}\t Ünïcode Ab")))
        );
        assert_eq!(
            eval(r#"{"lower": "a"}"#, &[("a", s("ÄbC"))], "string"),
            Ok(Some(s("Äbc")))
        );
        assert_eq!(
            eval(r#"{"upper": "a"}"#, &[("a", s("äbc"))], "string"),
            Ok(Some(s("äBC")))
        );
    }

    #[test]
    fn number_reads_exact_forms_only() {
        let n = |text: &str, ty: &str| eval(r#"{"number": "a"}"#, &[("a", s(text))], ty);
        assert_eq!(n("12.50", "number"), Ok(Some(Value::Number(12.5))));
        assert_eq!(n("-3", "integer"), Ok(Some(Value::Integer(-3))));
        assert!(n("1.5", "integer").is_err());
        assert!(n("1e3", "number").is_err());
        assert!(n(" 1", "number").is_err());
        assert!(n("12,50", "number").is_err());
        assert!(n("1", "string").is_err());
        assert!(n("9223372036854775808", "integer").is_err());
        assert!(n(&format!("1{}", "0".repeat(400)), "number").is_err());
        assert_eq!(n("-0", "number"), Ok(Some(Value::Number(0.0))));
    }

    #[test]
    fn outputs_fit_their_type_exactly() {
        let number = field("number");
        assert_eq!(
            fit(Some(&Value::Integer(3)), &number, "f"),
            Ok(Some(FieldValue::Num(3.0)))
        );
        assert!(fit(Some(&Value::Integer(i64::MAX)), &number, "f").is_err());
        assert!(fit(Some(&Value::Number(3.0)), &field("integer"), "f").is_err());
        assert!(fit(Some(&s("3")), &number, "f").is_err());
        assert_eq!(fit(None, &number, "f"), Ok(None));
    }
}
