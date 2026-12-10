//! Flattening a record's nested objects into field paths, as the fields of a collection are
//! listed.

use std::collections::BTreeMap;

use crate::database::View;
use crate::error::{ErrorKind, Result, err};
use crate::schema::FieldType;
use crate::value::Value;

/// The field ids and settings a write touches, flattened from nested objects.
pub(super) type Flat<'v> = BTreeMap<String, &'v Value>;

/// Flattens a record or an update into field paths. An object value sets the nested fields it
/// lists; `null` for an object unsets every field inside it.
pub(super) fn flatten<'v>(
    view: &View<'_>,
    prefix: &str,
    values: &'v BTreeMap<String, Value>,
    out: &mut Flat<'v>,
) -> Result<()> {
    for (name, value) in values {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        flatten_one(view, &path, value, out)?;
    }
    Ok(())
}

pub(super) fn flatten_one<'v>(
    view: &View<'_>,
    path: &str,
    value: &'v Value,
    out: &mut Flat<'v>,
) -> Result<()> {
    let Some(field) = view.def.fields.get(path) else {
        return err(
            ErrorKind::InvalidValue,
            format!("collection `{}` has no field `{path}`", view.name),
        );
    };
    if field.ty == FieldType::Object {
        match value {
            Value::Object(inner) => return flatten(view, path, inner, out),
            Value::Null => {
                let inside = format!("{path}.");
                for nested in view.def.fields.keys().filter(|p| p.starts_with(&inside)) {
                    let def = &view.def.fields[nested];
                    let always_set = def.ty == FieldType::Counter || def.is_set();
                    if def.has_value() && !always_set && out.insert(nested.clone(), value).is_some()
                    {
                        return err(
                            ErrorKind::InvalidValue,
                            format!("the field `{nested}` is given twice"),
                        );
                    }
                }
                return Ok(());
            }
            _ => {
                return err(
                    ErrorKind::InvalidValue,
                    format!("{path}: expected an object"),
                );
            }
        }
    }
    if out.insert(path.to_owned(), value).is_some() {
        return err(
            ErrorKind::InvalidValue,
            format!("the field `{path}` is given twice"),
        );
    }
    Ok(())
}
