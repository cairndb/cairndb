//! The query form (`spec/query.md` sections 2, 3, 5 to 8): reading a query written as JSON into
//! its parts, and checking its shape. Checks that need the schema (paths, types, values) are in
//! [`super::compile`].

use std::collections::BTreeSet;

use serde_json::{Map, Value as JsonValue};

use crate::error::{Error, ErrorKind, Result};

/// How deep `$and`, `$or` and `$not` may nest (`spec/query.md` section 3.5).
pub(crate) const MAX_DEPTH: usize = 16;

/// The most values a `$in` or `$nin` list may hold (`spec/query.md` section 3.2).
pub(crate) const MAX_IN_VALUES: usize = 1000;

/// The most entries a `sort` list may hold (`spec/query.md` section 5).
pub(crate) const MAX_SORT_ENTRIES: usize = 8;

/// The parts of a query that `count` takes (`spec/query.md` section 7).
const COUNT_PARTS: [&str; 2] = ["where", "hasConflicts"];

/// Every part of a query (`spec/query.md` section 2.1).
const PARTS: [&str; 7] = [
    "where",
    "hasConflicts",
    "sort",
    "limit",
    "skip",
    "after",
    "select",
];

/// An `invalidQuery` error saying which part of the query is wrong.
pub(crate) fn invalid(at: &str, message: impl std::fmt::Display) -> Error {
    Error::new(ErrorKind::InvalidQuery, format!("{at}: {message}"))
}

/// A query: the conditions, order, paging and fields to return, as `spec/query.md` writes them.
///
/// Make one from the JSON form with [`Query::parse`] or [`Query::from_json`]; the default query
/// matches every record, ordered by primary key. A query is checked against the schema when it
/// runs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Query {
    pub(crate) filter: Where,
    pub(crate) has_conflicts: Option<bool>,
    pub(crate) sort: Vec<SortEntry>,
    pub(crate) limit: Option<u64>,
    pub(crate) skip: u64,
    pub(crate) after: Option<After>,
    pub(crate) select: Option<Vec<String>>,
    /// The parts given that `count` does not take, by name.
    pub(crate) not_for_count: Vec<&'static str>,
}

/// A where object: all its conditions must hold. Empty, it matches every record.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Where(pub Vec<Cond>);

/// One entry of a where object.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Cond {
    /// A field path with the operators that must all hold.
    Field { path: String, ops: Vec<Op> },
    /// `$and`: every where object holds.
    And(Vec<Where>),
    /// `$or`: at least one where object holds.
    Or(Vec<Where>),
    /// `$not`: the where object does not hold.
    Not(Box<Where>),
}

/// A field operator (`spec/query.md` section 3.2), with its value as written.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Op {
    /// `$eq`, or the shorthand: a plain value or `null`.
    Eq(JsonValue),
    /// `$ne`.
    Ne(JsonValue),
    /// `$gt`, `$gte`, `$lt` or `$lte`.
    Cmp(Cmp, JsonValue),
    /// `$in`.
    In(Vec<JsonValue>),
    /// `$nin`.
    Nin(Vec<JsonValue>),
    /// `$exists`.
    Exists(bool),
    /// `$startsWith`.
    StartsWith(String),
    /// `$contains`.
    Contains(String),
    /// `$has`.
    Has(JsonValue),
}

/// A range comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cmp {
    Gt,
    Gte,
    Lt,
    Lte,
}

impl Cmp {
    /// The SQL operator.
    pub fn sql(self) -> &'static str {
        match self {
            Self::Gt => ">",
            Self::Gte => ">=",
            Self::Lt => "<",
            Self::Lte => "<=",
        }
    }

    /// The SQL operator of the negation, for values that are not missing.
    pub fn negated_sql(self) -> &'static str {
        match self {
            Self::Gt => "<=",
            Self::Gte => "<",
            Self::Lt => ">=",
            Self::Lte => ">",
        }
    }
}

impl Op {
    /// The operator's name in the query form.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Eq(_) => "$eq",
            Self::Ne(_) => "$ne",
            Self::Cmp(Cmp::Gt, _) => "$gt",
            Self::Cmp(Cmp::Gte, _) => "$gte",
            Self::Cmp(Cmp::Lt, _) => "$lt",
            Self::Cmp(Cmp::Lte, _) => "$lte",
            Self::In(_) => "$in",
            Self::Nin(_) => "$nin",
            Self::Exists(_) => "$exists",
            Self::StartsWith(_) => "$startsWith",
            Self::Contains(_) => "$contains",
            Self::Has(_) => "$has",
        }
    }
}

/// One `sort` entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SortEntry {
    pub path: String,
    pub descending: bool,
    /// Where records with no value go; `None` for the default (smallest: first ascending, last
    /// descending).
    pub empty_first: Option<bool>,
}

impl SortEntry {
    /// Whether records with no value come first in this entry's order.
    pub fn nulls_first(&self) -> bool {
        self.empty_first.unwrap_or(!self.descending)
    }
}

/// A cursor as the query gives it: values as written, and a key.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct After {
    pub values: Vec<JsonValue>,
    pub key: String,
}

impl Query {
    /// The field paths the query reads: in `where`, `sort` and `select`. The result of a query
    /// can change only when one of these fields, or a record's existence or conflicts, changes.
    pub(crate) fn paths(&self) -> BTreeSet<&str> {
        fn walk<'q>(filter: &'q Where, out: &mut BTreeSet<&'q str>) {
            for cond in &filter.0 {
                match cond {
                    Cond::Field { path, .. } => {
                        out.insert(path);
                    }
                    Cond::And(items) | Cond::Or(items) => {
                        for item in items {
                            walk(item, out);
                        }
                    }
                    Cond::Not(inner) => walk(inner, out),
                }
            }
        }
        let mut out = BTreeSet::new();
        walk(&self.filter, &mut out);
        out.extend(self.sort.iter().map(|entry| entry.path.as_str()));
        out.extend(self.select.iter().flatten().map(String::as_str));
        out
    }

    /// Reads a query from its JSON text.
    ///
    /// # Errors
    ///
    /// `invalidQuery` if the text is not JSON or the query's shape is wrong.
    pub fn parse(text: &str) -> Result<Self> {
        let json: JsonValue = serde_json::from_str(text)
            .map_err(|e| invalid("query", format_args!("not JSON: {e}")))?;
        Self::from_json(&json)
    }

    /// Reads a query from its JSON form.
    ///
    /// # Errors
    ///
    /// `invalidQuery` if the query's shape is wrong: a part that is not listed in
    /// `spec/query.md` section 2.1, or a part of the wrong shape. Paths and values are checked
    /// against the schema when the query runs.
    pub fn from_json(json: &JsonValue) -> Result<Self> {
        let object = json
            .as_object()
            .ok_or_else(|| invalid("query", "a query is an object"))?;
        let mut query = Self::default();
        for (part, value) in object {
            let Some(&name) = PARTS.iter().find(|p| *p == part) else {
                return Err(invalid(
                    part,
                    "not a part of a query (where, hasConflicts, sort, limit, skip, after, select)",
                ));
            };
            if !COUNT_PARTS.contains(&name) {
                query.not_for_count.push(name);
            }
            match name {
                "where" => query.filter = parse_where(value, "where", 0)?,
                "hasConflicts" => {
                    query.has_conflicts = Some(
                        value
                            .as_bool()
                            .ok_or_else(|| invalid(part, "must be true or false"))?,
                    );
                }
                "sort" => query.sort = parse_sort(value)?,
                "limit" => query.limit = Some(whole_number(value, part)?),
                "skip" => query.skip = whole_number(value, part)?,
                "after" => query.after = Some(parse_after(value)?),
                _ => query.select = Some(parse_select(value)?),
            }
        }
        Ok(query)
    }

    /// The same query, continuing after `cursor`: the `after` part (`spec/query.md` section
    /// 6.2).
    #[must_use]
    pub fn with_after(mut self, cursor: &super::Cursor) -> Self {
        if !self.not_for_count.contains(&"after") {
            self.not_for_count.push("after");
        }
        self.after = Some(After {
            values: cursor
                .values
                .iter()
                .map(super::read::value_to_json)
                .collect(),
            key: cursor.key.clone(),
        });
        self
    }
}

fn whole_number(json: &JsonValue, at: &str) -> Result<u64> {
    if let Some(n) = json.as_u64() {
        return Ok(n);
    }
    match json.as_f64() {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the float is whole and between 0 and the largest 64-bit unsigned integer"
        )]
        Some(f) if f.fract() == 0.0 && (0.0..1.8e19).contains(&f) => Ok(f as u64),
        _ => Err(invalid(at, "must be a whole number from 0 up")),
    }
}

/// Reads a where object. `depth` is the number of logical operators around it.
fn parse_where(json: &JsonValue, at: &str, depth: usize) -> Result<Where> {
    let object = json
        .as_object()
        .ok_or_else(|| invalid(at, "a where object is an object"))?;
    let mut conds = Vec::with_capacity(object.len());
    for (key, value) in object {
        let here = format!("{at}.{key}");
        let logical = matches!(key.as_str(), "$and" | "$or" | "$not");
        if logical && depth >= MAX_DEPTH {
            return Err(invalid(
                &here,
                format_args!("$and, $or and $not nest at most {MAX_DEPTH} levels"),
            ));
        }
        conds.push(match key.as_str() {
            "$and" => Cond::And(parse_where_list(value, &here, depth + 1)?),
            "$or" => Cond::Or(parse_where_list(value, &here, depth + 1)?),
            "$not" => Cond::Not(Box::new(parse_where(value, &here, depth + 1)?)),
            k if k.starts_with('$') => {
                return Err(invalid(&here, "not a logical operator ($and, $or, $not)"));
            }
            _ => Cond::Field {
                path: key.clone(),
                ops: parse_ops(value, &here)?,
            },
        });
    }
    Ok(Where(conds))
}

fn parse_where_list(json: &JsonValue, at: &str, depth: usize) -> Result<Vec<Where>> {
    let list = json
        .as_array()
        .ok_or_else(|| invalid(at, "must be a list of where objects"))?;
    if list.is_empty() {
        return Err(invalid(at, "the list must have at least one entry"));
    }
    list.iter()
        .enumerate()
        .map(|(i, w)| parse_where(w, &format!("{at}[{i}]"), depth))
        .collect()
}

/// Reads a field's condition: a plain value, `null`, or an operator object.
fn parse_ops(json: &JsonValue, at: &str) -> Result<Vec<Op>> {
    let Some(object) = json.as_object() else {
        // A plain value or null: shorthand for $eq (section 3.1).
        return Ok(vec![Op::Eq(json.clone())]);
    };
    if object.is_empty() {
        return Err(invalid(
            at,
            "an operator object needs at least one operator",
        ));
    }
    object
        .iter()
        .map(|(name, value)| parse_op(name, value, &format!("{at}.{name}")))
        .collect()
}

fn parse_op(name: &str, value: &JsonValue, at: &str) -> Result<Op> {
    let no_null = || {
        if value.is_null() {
            Err(invalid(at, "does not take null"))
        } else {
            Ok(value.clone())
        }
    };
    let string = || {
        value
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| invalid(at, "takes a string"))
    };
    Ok(match name {
        "$eq" => Op::Eq(value.clone()),
        "$ne" => Op::Ne(value.clone()),
        "$gt" => Op::Cmp(Cmp::Gt, no_null()?),
        "$gte" => Op::Cmp(Cmp::Gte, no_null()?),
        "$lt" => Op::Cmp(Cmp::Lt, no_null()?),
        "$lte" => Op::Cmp(Cmp::Lte, no_null()?),
        "$in" => Op::In(value_list(value, at)?),
        "$nin" => Op::Nin(value_list(value, at)?),
        "$exists" => Op::Exists(
            value
                .as_bool()
                .ok_or_else(|| invalid(at, "takes true or false"))?,
        ),
        "$startsWith" => Op::StartsWith(string()?),
        "$contains" => Op::Contains(string()?),
        "$has" => Op::Has(no_null()?),
        _ if name.starts_with('$') => return Err(invalid(at, "not an operator")),
        _ => {
            return Err(invalid(
                at,
                "an operator object holds only operators; to compare a whole object, query its fields by path",
            ));
        }
    })
}

fn value_list(json: &JsonValue, at: &str) -> Result<Vec<JsonValue>> {
    let list = json
        .as_array()
        .ok_or_else(|| invalid(at, "takes a list of values"))?;
    if list.is_empty() || list.len() > MAX_IN_VALUES {
        return Err(invalid(
            at,
            format_args!("the list must have from 1 to {MAX_IN_VALUES} values"),
        ));
    }
    Ok(list.clone())
}

fn parse_sort(json: &JsonValue) -> Result<Vec<SortEntry>> {
    let at = "sort";
    let list = json
        .as_array()
        .ok_or_else(|| invalid(at, "must be a list of sort entries"))?;
    if list.is_empty() || list.len() > MAX_SORT_ENTRIES {
        return Err(invalid(
            at,
            format_args!("the list must have from 1 to {MAX_SORT_ENTRIES} entries"),
        ));
    }
    let mut seen = BTreeSet::new();
    let mut entries = Vec::with_capacity(list.len());
    for (i, entry) in list.iter().enumerate() {
        let here = format!("sort[{i}]");
        let object = entry
            .as_object()
            .filter(|o| o.len() == 1)
            .ok_or_else(|| invalid(&here, "a sort entry is an object with one field path"))?;
        let (path, how) = object.iter().next().expect("one entry");
        if !seen.insert(path.clone()) {
            return Err(invalid(&here, format_args!("`{path}` is sorted on twice")));
        }
        let (descending, empty_first) = match how {
            JsonValue::String(order) => (direction(order, &here)?, None),
            JsonValue::Object(long) => long_sort(long, &here)?,
            _ => {
                return Err(invalid(
                    &here,
                    "the order is \"asc\", \"desc\" or an object",
                ));
            }
        };
        entries.push(SortEntry {
            path: path.clone(),
            descending,
            empty_first,
        });
    }
    Ok(entries)
}

fn direction(order: &str, at: &str) -> Result<bool> {
    match order {
        "asc" => Ok(false),
        "desc" => Ok(true),
        _ => Err(invalid(at, "the order is \"asc\" or \"desc\"")),
    }
}

fn long_sort(long: &Map<String, JsonValue>, at: &str) -> Result<(bool, Option<bool>)> {
    if let Some(key) = long.keys().find(|k| *k != "order" && *k != "empty") {
        return Err(invalid(at, format_args!("`{key}` is not order or empty")));
    }
    let order = long
        .get("order")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| invalid(at, "the long form needs `order`"))?;
    let empty = match long.get("empty") {
        None => None,
        Some(JsonValue::String(e)) if e == "first" => Some(true),
        Some(JsonValue::String(e)) if e == "last" => Some(false),
        Some(_) => return Err(invalid(at, "`empty` is \"first\" or \"last\"")),
    };
    Ok((direction(order, at)?, empty))
}

fn parse_after(json: &JsonValue) -> Result<After> {
    let at = "after";
    let object = json
        .as_object()
        .ok_or_else(|| invalid(at, "a cursor is an object with `values` and `key`"))?;
    if let Some(key) = object.keys().find(|k| *k != "values" && *k != "key") {
        return Err(invalid(at, format_args!("`{key}` is not part of a cursor")));
    }
    let values = object
        .get("values")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| invalid(at, "a cursor needs a list `values`"))?;
    let key = object
        .get("key")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| invalid(at, "a cursor needs a string `key`"))?;
    Ok(After {
        values: values.clone(),
        key: key.to_owned(),
    })
}

fn parse_select(json: &JsonValue) -> Result<Vec<String>> {
    let at = "select";
    let list = json
        .as_array()
        .ok_or_else(|| invalid(at, "must be a list of field paths"))?;
    if list.is_empty() {
        return Err(invalid(at, "the list must have at least one path"));
    }
    let mut seen = BTreeSet::new();
    let mut paths = Vec::with_capacity(list.len());
    for (i, path) in list.iter().enumerate() {
        let path = path
            .as_str()
            .ok_or_else(|| invalid(&format!("select[{i}]"), "a path is a string"))?;
        if !seen.insert(path) {
            return Err(invalid(
                &format!("select[{i}]"),
                format_args!("`{path}` is listed twice"),
            ));
        }
        paths.push(path.to_owned());
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Query> {
        Query::parse(text)
    }

    #[test]
    fn shorthand_and_null_are_eq() {
        let q = parse(r#"{"where": {"a": "x", "b": null}}"#).unwrap();
        assert_eq!(
            q.filter.0,
            vec![
                Cond::Field {
                    path: "a".into(),
                    ops: vec![Op::Eq(JsonValue::from("x"))]
                },
                Cond::Field {
                    path: "b".into(),
                    ops: vec![Op::Eq(JsonValue::Null)]
                },
            ]
        );
    }

    #[test]
    fn shapes_that_fail() {
        for text in [
            "[]",
            r#"{"orderBy": "a"}"#,
            r#"{"where": []}"#,
            r#"{"where": {"a": {}}}"#,
            r#"{"where": {"a": {"$regex": "x"}}}"#,
            r#"{"where": {"a": {"b": 1}}}"#,
            r#"{"where": {"$nor": []}}"#,
            r#"{"where": {"$or": []}}"#,
            r#"{"where": {"$and": {}}}"#,
            r#"{"where": {"a": {"$gt": null}}}"#,
            r#"{"where": {"a": {"$has": null}}}"#,
            r#"{"where": {"a": {"$in": []}}}"#,
            r#"{"where": {"a": {"$exists": 1}}}"#,
            r#"{"where": {"a": {"$startsWith": 1}}}"#,
            r#"{"sort": []}"#,
            r#"{"sort": [{"a": "up"}]}"#,
            r#"{"sort": [{"a": "asc", "b": "asc"}]}"#,
            r#"{"sort": [{"a": "asc"}, {"a": "desc"}]}"#,
            r#"{"sort": [{"a": {"empty": "last"}}]}"#,
            r#"{"sort": [{"a": {"order": "asc", "empty": "middle"}}]}"#,
            r#"{"limit": -1}"#,
            r#"{"limit": 1.5}"#,
            r#"{"skip": "2"}"#,
            r#"{"hasConflicts": 1}"#,
            r#"{"after": {"values": []}}"#,
            r#"{"after": {"values": [], "key": "k", "extra": 1}}"#,
            r#"{"select": []}"#,
            r#"{"select": ["a", "a"]}"#,
        ] {
            let e = parse(text).expect_err(text);
            assert_eq!(e.kind(), ErrorKind::InvalidQuery, "{text}");
        }
    }

    #[test]
    fn in_lists_hold_at_most_a_thousand_values() {
        let list = |n: usize| {
            format!(
                r#"{{"where": {{"a": {{"$in": [{}]}}}}}}"#,
                vec!["1"; n].join(",")
            )
        };
        assert!(parse(&list(1000)).is_ok());
        assert!(parse(&list(1001)).is_err());
    }

    #[test]
    fn logical_operators_nest_sixteen_levels() {
        let nested = |n: usize| {
            let mut text = r#"{"a": 1}"#.to_owned();
            for _ in 0..n {
                text = format!(r#"{{"$not": {text}}}"#);
            }
            format!(r#"{{"where": {text}}}"#)
        };
        assert!(parse(&nested(16)).is_ok());
        let e = parse(&nested(17)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidQuery);
    }

    #[test]
    fn errors_say_where() {
        let e = parse(r#"{"where": {"$or": [{"a": 1}, {"b": {"$gt": null}}]}}"#).unwrap_err();
        assert!(
            e.message().starts_with("where.$or[1].b.$gt:"),
            "{}",
            e.message()
        );
    }

    #[test]
    fn count_parts_are_tracked() {
        let q = parse(r#"{"where": {}, "hasConflicts": true, "limit": 1, "sort": [{"a": "asc"}]}"#)
            .unwrap();
        let mut parts = q.not_for_count.clone();
        parts.sort_unstable();
        assert_eq!(parts, vec!["limit", "sort"]);
    }
}
