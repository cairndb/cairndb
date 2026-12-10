//! Checking a query against the schema and compiling it to one SQL statement over the record
//! table (`spec/query.md` sections 2 to 8, `spec/storage.md` sections 6.2 and 7).
//!
//! Conditions are two-valued (section 3.4): `$not` is pushed down to the field conditions, and
//! each negated condition is written so that a missing value (`NULL`) gives true, never SQL's
//! unknown. Conditions that are not negated are only joined by `AND` and `OR`, where an unknown
//! result and false select the same records. So no SQL `NOT` ever sees `NULL`.

use std::fmt::Write as _;

use rusqlite::types::Value as SqlValue;
use serde_json::Value as JsonValue;

use super::parse::{After, Cond, Op, Query, SortEntry, Where, invalid};
use crate::database::View;
use crate::encoding::json::base64_decode;
use crate::encoding::typed::{coerce, coerce_set_item, exact_integer, total_bytes};
use crate::error::Result;
use crate::schema::{FieldDef, FieldType, ItemType};
use crate::storage;
use crate::value::{Decimal, Value};

/// The alias of the record table in compiled SQL.
const TABLE: &str = "r";

/// SQL text with its parameters, in order.
#[derive(Debug, Default)]
pub(crate) struct Sql {
    pub text: String,
    pub params: Vec<SqlValue>,
}

impl Sql {
    fn push(&mut self, text: &str) {
        self.text.push_str(text);
    }

    /// Writes a value as a parameter, or as a literal once SQLite's limit on parameters is
    /// near: a query may hold any number of `$in` lists.
    fn param(&mut self, value: SqlValue) {
        if self.params.len() < MAX_PARAMS {
            self.text.push('?');
            self.params.push(value);
        } else {
            write_literal(&mut self.text, &value);
        }
    }
}

/// The parameters one statement uses at most; SQLite allows 32,766.
const MAX_PARAMS: usize = 30_000;

/// Writes a value as an SQL literal: text quoted with `'` doubled, blobs in hexadecimal, reals
/// in the shortest form that reads back as the same number.
fn write_literal(out: &mut String, value: &SqlValue) {
    match value {
        SqlValue::Null => out.push_str("NULL"),
        SqlValue::Integer(i) => {
            let _ = write!(out, "{i}");
        }
        SqlValue::Real(f) => {
            // Debug writes `1.0` for whole numbers, so SQLite reads a real, not an integer.
            let _ = write!(out, "{f:?}");
        }
        SqlValue::Text(s) => {
            out.push('\'');
            out.push_str(&s.replace('\'', "''"));
            out.push('\'');
        }
        SqlValue::Blob(bytes) => {
            out.push_str("X'");
            for b in bytes {
                let _ = write!(out, "{b:02x}");
            }
            out.push('\'');
        }
    }
}

/// Writes `items` joined by `joiner`, each in parentheses, as a balanced tree, so that a long
/// `$and`, `$or` or where object stays within SQLite's limit on expression depth.
fn join_balanced<T>(
    items: &[T],
    joiner: &str,
    out: &mut Sql,
    write_item: &mut dyn FnMut(usize, &T, &mut Sql) -> Result<()>,
) -> Result<()> {
    fn go<T>(
        items: &[T],
        offset: usize,
        joiner: &str,
        out: &mut Sql,
        write_item: &mut dyn FnMut(usize, &T, &mut Sql) -> Result<()>,
    ) -> Result<()> {
        out.push("(");
        if let [item] = items {
            write_item(offset, item, out)?;
        } else {
            let middle = items.len() / 2;
            go(&items[..middle], offset, joiner, out, write_item)?;
            out.push(joiner);
            go(&items[middle..], offset + middle, joiner, out, write_item)?;
        }
        out.push(")");
        Ok(())
    }
    go(items, 0, joiner, out, write_item)
}

/// How a field's values are queried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// `string`, `text` and the primary key: every operator except `$has`.
    Text,
    /// `number`, `integer`, `date`, `counter`, `boolean`, `bytes`: comparisons and `$exists`.
    Ordered,
    /// `array`, as one value or as a set: `$has` and `$exists`.
    Array,
}

/// A field a query names, resolved against the schema.
#[derive(Clone, Copy)]
pub(crate) struct Field<'a> {
    /// The SQL column, qualified with the table alias.
    column: &'a str,
    pub def: &'a FieldDef,
    kind: Kind,
    /// Whether the field always has a value: the primary key, counters and sets.
    always: bool,
}

/// The columns of a view: the primary key, then one per field with a value.
pub(crate) struct Columns<'v> {
    view: &'v View<'v>,
    /// `(path, qualified column, definition)` for each field with a column.
    pub fields: Vec<(&'v str, String, &'v FieldDef)>,
    key_column: String,
}

impl<'v> Columns<'v> {
    /// The collection's id.
    pub fn collection(&self) -> crate::schema::chain::CollectionId {
        self.view.id
    }

    pub fn new(view: &'v View<'v>) -> Self {
        let fields = view
            .value_fields()
            .map(|(path, id, def)| {
                (
                    path.as_str(),
                    format!("{TABLE}.{}", storage::column(id)),
                    def,
                )
            })
            .collect();
        Self {
            view,
            fields,
            key_column: format!("{TABLE}.key"),
        }
    }

    /// Resolves a path, or fails with `invalidQuery` at `at`.
    fn field(&self, path: &str, at: &str) -> Result<Field<'_>> {
        let def = self.view.def.fields.get(path).ok_or_else(|| {
            invalid(
                at,
                format_args!(
                    "`{path}` is not a field of `{}` in the current schema",
                    self.view.name
                ),
            )
        })?;
        if path == self.view.def.primary_key {
            return Ok(Field {
                column: &self.key_column,
                def,
                kind: Kind::Text,
                always: true,
            });
        }
        let kind = match def.ty {
            FieldType::Object => {
                return Err(invalid(
                    at,
                    format_args!("`{path}` is an object; query its fields by path"),
                ));
            }
            FieldType::String | FieldType::Text => Kind::Text,
            FieldType::Array => Kind::Array,
            _ => Kind::Ordered,
        };
        let column = self
            .fields
            .iter()
            .find(|(p, _, _)| *p == path)
            .map(|(_, c, _)| c.as_str())
            .expect("every field with a value has a column");
        let always = def.ty == FieldType::Counter || def.is_set();
        Ok(Field {
            column,
            def,
            kind,
            always,
        })
    }

    /// The primary key field's name.
    pub fn primary_key(&self) -> &str {
        &self.view.def.primary_key
    }

    /// The qualified primary key column.
    pub fn key(&self) -> &str {
        &self.key_column
    }
}

/// A checked and compiled query.
pub(crate) struct Compiled {
    /// The `WHERE` condition: conditions, `hasConflicts` and the cursor.
    pub condition: Sql,
    /// The `ORDER BY` list, without parameters.
    pub order: String,
    /// The sort fields, in order.
    pub sort: Vec<(String, bool)>,
}

/// Checks `query` against the view and compiles its conditions, cursor and order.
pub(crate) fn compile(columns: &Columns<'_>, query: &Query) -> Result<Compiled> {
    let mut condition = Sql::default();
    condition.push("(");
    where_sql(columns, &query.filter, false, "where", &mut condition)?;
    condition.push(")");
    if let Some(flag) = query.has_conflicts {
        let _ = write!(
            condition.text,
            " AND {TABLE}.conflict = {}",
            i32::from(flag)
        );
    }
    let mut sorted = Vec::with_capacity(query.sort.len());
    for (i, entry) in query.sort.iter().enumerate() {
        let at = format!("sort[{i}]");
        let field = columns.field(&entry.path, &at)?;
        if field.kind == Kind::Array {
            return Err(invalid(
                &at,
                format_args!("`{}` is an array; arrays cannot be sorted on", entry.path),
            ));
        }
        sorted.push((entry, field));
    }
    if let Some(after) = &query.after {
        condition.push(" AND ");
        cursor_sql(columns, &sorted, after, &mut condition)?;
    }
    let mut order = String::new();
    for (entry, field) in &sorted {
        let direction = if entry.descending { "DESC" } else { "ASC" };
        let _ = write!(order, "{} {direction}", field.column);
        // SQLite puts NULL first ascending and last descending, the default of section 5.
        if entry
            .empty_first
            .is_some_and(|first| first == entry.descending)
        {
            order.push_str(if entry.nulls_first() {
                " NULLS FIRST"
            } else {
                " NULLS LAST"
            });
        }
        order.push_str(", ");
    }
    let _ = write!(order, "{} ASC", columns.key());
    let sort = sorted
        .iter()
        .map(|(entry, field)| (entry.path.clone(), field.column == columns.key()))
        .collect();
    Ok(Compiled {
        condition,
        order,
        sort,
    })
}

/// Writes a where object: all its entries hold (or, `negated`, not all of them hold).
fn where_sql(
    columns: &Columns<'_>,
    filter: &Where,
    negated: bool,
    at: &str,
    out: &mut Sql,
) -> Result<()> {
    if filter.0.is_empty() {
        out.push(if negated { "0" } else { "1" });
        return Ok(());
    }
    let joiner = if negated { " OR " } else { " AND " };
    join_balanced(&filter.0, joiner, out, &mut |_, cond, out| {
        cond_sql(columns, cond, negated, at, out)
    })
}

fn cond_sql(
    columns: &Columns<'_>,
    cond: &Cond,
    negated: bool,
    at: &str,
    out: &mut Sql,
) -> Result<()> {
    match cond {
        Cond::Field { path, ops } => {
            let here = format!("{at}.{path}");
            let field = columns.field(path, &here)?;
            let joiner = if negated { " OR " } else { " AND " };
            join_balanced(ops, joiner, out, &mut |_, op, out| {
                op_sql(field, op, negated, &format!("{here}.{}", op.name()), out)
            })
        }
        Cond::And(list) | Cond::Or(list) => {
            let name = if matches!(cond, Cond::And(_)) {
                "$and"
            } else {
                "$or"
            };
            // $and joins with AND, $or with OR; negation swaps them (De Morgan).
            let and = matches!(cond, Cond::And(_)) != negated;
            let joiner = if and { " AND " } else { " OR " };
            join_balanced(list, joiner, out, &mut |i, inner, out| {
                where_sql(columns, inner, negated, &format!("{at}.{name}[{i}]"), out)
            })
        }
        Cond::Not(inner) => where_sql(columns, inner, !negated, &format!("{at}.$not"), out),
    }
}

/// Writes one operator on one field, two-valued when negated.
fn op_sql(field: Field<'_>, op: &Op, negated: bool, at: &str, out: &mut Sql) -> Result<()> {
    let c = field.column;
    let allowed = match op {
        // `null`, `$eq: null` and `$ne: null` are `$exists`, which every type takes.
        Op::Exists(_) | Op::Eq(JsonValue::Null) | Op::Ne(JsonValue::Null) => true,
        Op::Has(_) => field.kind == Kind::Array,
        Op::StartsWith(_) | Op::Contains(_) => field.kind == Kind::Text,
        _ => field.kind != Kind::Array,
    };
    if !allowed {
        return Err(invalid(
            at,
            format_args!("a field of type {} does not take it", field.def.ty.name()),
        ));
    }
    match op {
        // Counters, sets and the primary key always have a value.
        Op::Eq(JsonValue::Null) | Op::Exists(false) if field.always => {
            out.push(if negated { "1" } else { "0" });
        }
        Op::Ne(JsonValue::Null) | Op::Exists(true) if field.always => {
            out.push(if negated { "0" } else { "1" });
        }
        Op::Eq(JsonValue::Null) | Op::Exists(false) => exists_sql(c, negated, out),
        Op::Ne(JsonValue::Null) | Op::Exists(true) => exists_sql(c, !negated, out),
        Op::Eq(value) | Op::Ne(value) => {
            let value = sql_value(field, value, at)?;
            // $ne is the exact negation of $eq.
            if negated == matches!(op, Op::Eq(_)) {
                // True when the field has no value: `IS NOT` treats NULL as a value.
                let _ = write!(out.text, "{c} IS NOT ");
            } else {
                let _ = write!(out.text, "{c} = ");
            }
            out.param(value);
        }
        Op::Cmp(cmp, value) => {
            let value = sql_value(field, value, at)?;
            if negated {
                let _ = write!(out.text, "{c} IS NULL OR {c} {} ", cmp.negated_sql());
            } else {
                let _ = write!(out.text, "{c} {} ", cmp.sql());
            }
            out.param(value);
        }
        Op::In(list) | Op::Nin(list) => {
            let mut values = Vec::with_capacity(list.len());
            let mut with_null = false;
            for (i, value) in list.iter().enumerate() {
                if value.is_null() {
                    with_null = true;
                } else {
                    values.push(sql_value(field, value, &format!("{at}[{i}]"))?);
                }
            }
            in_sql(
                c,
                values,
                with_null,
                negated != matches!(op, Op::In(_)),
                out,
            );
        }
        Op::StartsWith(prefix) => {
            check_string(prefix, at)?;
            if negated {
                let _ = write!(out.text, "{c} IS NULL OR instr({c}, ");
                out.param(SqlValue::Text(prefix.clone()));
                out.push(") <> 1");
            } else {
                // A range, so an index on the field can serve it. In code point order, the
                // strings that start with `prefix` are those from `prefix` up to, not
                // including, the next string that does not.
                let _ = write!(out.text, "{c} >= ");
                out.param(SqlValue::Text(prefix.clone()));
                if let Some(upper) = prefix_upper_bound(prefix) {
                    let _ = write!(out.text, " AND {c} < ");
                    out.param(SqlValue::Text(upper));
                }
            }
        }
        Op::Contains(part) => {
            check_string(part, at)?;
            if negated {
                let _ = write!(out.text, "{c} IS NULL OR instr({c}, ");
                out.param(SqlValue::Text(part.clone()));
                out.push(") = 0");
            } else {
                let _ = write!(out.text, "instr({c}, ");
                out.param(SqlValue::Text(part.clone()));
                out.push(") > 0");
            }
        }
        Op::Has(item) => {
            let item = item_value(field.def, item, at)?;
            // json_each of NULL has no rows, so EXISTS is false for a field with no value.
            let not = if negated { "NOT " } else { "" };
            let _ = write!(
                out.text,
                "{not}EXISTS (SELECT 1 FROM json_each({c}) AS j WHERE j.value = "
            );
            out.param(item);
            out.push(")");
        }
    }
    Ok(())
}

fn exists_sql(column: &str, exists: bool, out: &mut Sql) {
    let _ = write!(
        out.text,
        "{column} IS {}NULL",
        if exists { "NOT " } else { "" }
    );
}

/// `$in` (`positive`) or its negation `$nin`, with `null` in the list meaning "no value".
fn in_sql(column: &str, values: Vec<SqlValue>, with_null: bool, positive: bool, out: &mut Sql) {
    let list = |out: &mut Sql, values: Vec<SqlValue>| {
        out.push("(");
        for (i, value) in values.into_iter().enumerate() {
            if i > 0 {
                out.push(", ");
            }
            out.param(value);
        }
        out.push(")");
    };
    match (values.is_empty(), positive) {
        (true, _) => exists_sql(column, positive != with_null, out),
        (false, true) => {
            let _ = write!(out.text, "{column} IN ");
            list(out, values);
            if with_null {
                let _ = write!(out.text, " OR {column} IS NULL");
            }
        }
        (false, false) => {
            // With no value, the field is in the list only if the list holds null.
            let joiner = if with_null {
                "IS NOT NULL AND"
            } else {
                "IS NULL OR"
            };
            let _ = write!(out.text, "{column} {joiner} {column} NOT IN ");
            list(out, values);
        }
    }
}

/// The smallest string after every string that starts with `prefix`, in code point order, or
/// `None` if there is none (an empty prefix, or one of only U+10FFFF).
pub(crate) fn prefix_upper_bound(prefix: &str) -> Option<String> {
    let mut chars: Vec<char> = prefix.chars().collect();
    while let Some(last) = chars.pop() {
        let next = match last {
            '\u{D7FF}' => Some('\u{E000}'),
            c => char::from_u32(u32::from(c) + 1),
        };
        if let Some(next) = next {
            chars.push(next);
            return Some(chars.into_iter().collect());
        }
    }
    None
}

fn check_string(s: &str, at: &str) -> Result<()> {
    if s.contains('\0') {
        return Err(invalid(at, "a string must not hold U+0000"));
    }
    Ok(())
}

/// Converts a query value to the value of the field's column, or fails with `invalidQuery`.
pub(crate) fn sql_value(field: Field<'_>, json: &JsonValue, at: &str) -> Result<SqlValue> {
    column_value(field.def, field.kind == Kind::Text, json, at)
}

fn column_value(def: &FieldDef, text: bool, json: &JsonValue, at: &str) -> Result<SqlValue> {
    let wrong = || {
        invalid(
            at,
            format_args!("the value does not fit a {} field", def.ty.name()),
        )
    };
    if text {
        let s = json.as_str().ok_or_else(wrong)?;
        check_string(s, at)?;
        return Ok(SqlValue::Text(s.to_owned()));
    }
    match def.ty {
        FieldType::Counter => {
            let units = counter_value(json, def.scale).ok_or_else(|| {
                invalid(
                    at,
                    format_args!(
                        "a counter with scale {} takes a whole number or a decimal string with at most {} decimal places",
                        def.scale, def.scale
                    ),
                )
            })?;
            Ok(SqlValue::Blob(total_bytes(units)))
        }
        FieldType::Bytes => {
            let bytes = json.as_str().and_then(base64_decode).ok_or_else(|| {
                invalid(
                    at,
                    "a bytes value is written in standard base64 with padding",
                )
            })?;
            Ok(SqlValue::Blob(bytes))
        }
        _ => {
            let value = Value::from_json(json);
            coerce(&value, def, at)
                .map(|v| v.to_sql())
                .map_err(|e| invalid(at, e.message().trim_start_matches(&format!("{at}: "))))
        }
    }
}

/// A counter value in units of the scale: a whole number, or a decimal string with at most
/// `scale` decimal places. Exact up to 128 bits, as totals are.
fn counter_value(json: &JsonValue, scale: u8) -> Option<i128> {
    let decimal = match json {
        JsonValue::Number(n) => n
            .as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from))
            // A whole float such as `12.0`, as writes take it.
            .or_else(|| n.as_f64().and_then(exact_integer).map(i128::from))
            .and_then(|i| Decimal::new(i, 0))?,
        JsonValue::String(s) => Decimal::parse(s)?,
        _ => return None,
    };
    if decimal.scale() > scale {
        return None;
    }
    decimal.rescale(scale)
}

/// Converts a `$has` value to the item as `json_each` reads it from the column's canonical
/// JSON: bytes stay base64 text, booleans become 0 or 1.
fn item_value(def: &FieldDef, json: &JsonValue, at: &str) -> Result<SqlValue> {
    let items = def.items.unwrap_or(ItemType::String);
    if items == ItemType::Bytes {
        return match json.as_str() {
            Some(s) if base64_decode(s).is_some() => Ok(SqlValue::Text(s.to_owned())),
            _ => Err(invalid(
                at,
                "a bytes item is written in standard base64 with padding",
            )),
        };
    }
    let item = coerce_set_item(&Value::from_json(json), def, at).map_err(|e| {
        invalid(
            at,
            format_args!(
                "the value does not fit the items ({}): {}",
                items.name(),
                e.message()
            ),
        )
    })?;
    Ok(item.to_sql())
}

/// Writes "the record comes after the cursor" in the query's full order (section 6.2): for the
/// first entry where the record differs from the cursor, the record is later; with every entry
/// equal, its key is greater.
fn cursor_sql(
    columns: &Columns<'_>,
    sorted: &[(&SortEntry, Field<'_>)],
    after: &After,
    out: &mut Sql,
) -> Result<()> {
    if after.values.len() != sorted.len() {
        return Err(invalid(
            "after.values",
            format_args!(
                "a cursor holds one value per sort entry: {} expected, {} given",
                sorted.len(),
                after.values.len()
            ),
        ));
    }
    let mut values = Vec::with_capacity(sorted.len());
    for (i, ((_, field), json)) in sorted.iter().zip(&after.values).enumerate() {
        values.push(if json.is_null() {
            None
        } else {
            Some(sql_value(*field, json, &format!("after.values[{i}]"))?)
        });
    }
    // later(1) OR (same(1) AND (later(2) OR (same(2) AND … (key > cursor key))))
    out.push("(");
    let mut closing = 1;
    for ((entry, field), value) in sorted.iter().zip(values) {
        let c = field.column;
        out.push("(");
        match &value {
            None if entry.nulls_first() => {
                let _ = write!(out.text, "{c} IS NOT NULL");
            }
            None => out.push("0"),
            Some(v) => {
                let _ = write!(
                    out.text,
                    "{c} {} ",
                    if entry.descending { "<" } else { ">" }
                );
                out.param(v.clone());
                if !entry.nulls_first() {
                    let _ = write!(out.text, " OR {c} IS NULL");
                }
            }
        }
        out.push(") OR ((");
        match value {
            None => {
                let _ = write!(out.text, "{c} IS NULL");
            }
            Some(v) => {
                let _ = write!(out.text, "{c} = ");
                out.param(v);
            }
        }
        out.push(") AND (");
        closing += 2;
    }
    let _ = write!(out.text, "{} > ", columns.key());
    out.param(SqlValue::Text(after.key.clone()));
    for _ in 0..closing {
        out.push(")");
    }
    Ok(())
}

/// Checks the `select` paths: each names a field of the current schema.
pub(crate) fn check_select(columns: &Columns<'_>, select: &[String]) -> Result<()> {
    for (i, path) in select.iter().enumerate() {
        if !columns.view.def.fields.contains_key(path) {
            return Err(invalid(
                &format!("select[{i}]"),
                format_args!(
                    "`{path}` is not a field of `{}` in the current schema",
                    columns.view.name
                ),
            ));
        }
    }
    Ok(())
}

/// A `count` query takes only `where` and `hasConflicts` (section 7).
pub(crate) fn check_count(query: &Query) -> Result<()> {
    match query.not_for_count.first() {
        Some(part) => Err(invalid(part, "count takes only `where` and `hasConflicts`")),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_bounds_follow_code_points() {
        assert_eq!(prefix_upper_bound(""), None);
        assert_eq!(prefix_upper_bound("ab").as_deref(), Some("ac"));
        assert_eq!(
            prefix_upper_bound("a\u{D7FF}").as_deref(),
            Some("a\u{E000}")
        );
        assert_eq!(prefix_upper_bound("a\u{10FFFF}").as_deref(), Some("b"));
        assert_eq!(prefix_upper_bound("\u{10FFFF}\u{10FFFF}"), None);
        assert_eq!(prefix_upper_bound("Z").as_deref(), Some("["));
    }

    #[test]
    fn counter_values_are_exact() {
        assert_eq!(counter_value(&JsonValue::from("12.5"), 2), Some(1250));
        assert_eq!(counter_value(&JsonValue::from("12.50"), 2), Some(1250));
        assert_eq!(counter_value(&JsonValue::from(3), 2), Some(300));
        assert_eq!(counter_value(&JsonValue::from("1.005"), 2), None);
        assert_eq!(counter_value(&JsonValue::from(1.5), 2), None);
        assert_eq!(counter_value(&JsonValue::from(12.0), 2), Some(1200));
        assert_eq!(counter_value(&JsonValue::from(-3.0), 0), Some(-3));
        assert_eq!(
            counter_value(
                &JsonValue::from("170141183460469231731687303715884105727"),
                0
            ),
            Some(i128::MAX)
        );
    }
}
