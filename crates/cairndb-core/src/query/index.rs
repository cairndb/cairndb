//! When an index is usable (`spec/query.md` section 10.2), and the index a `slowQuery` warning
//! suggests (section 10.3).
//!
//! The rule is applied to the query as written, not to the plan SQLite picks, so that every
//! implementation gives the same warnings and `noIndex` errors.

use std::collections::BTreeSet;

use super::parse::{Cond, Op, Query, Where};
use crate::schema::{CollectionDef, FieldType};

/// The fields an index can start with: the primary key and the first field of each declared
/// index.
pub(crate) fn first_fields(def: &CollectionDef) -> BTreeSet<&str> {
    let mut out: BTreeSet<&str> = def
        .indexes
        .iter()
        .filter_map(|index| index.first().map(String::as_str))
        .collect();
    out.insert(&def.primary_key);
    out
}

/// Whether the query has conditions or a sort, so that it needs a usable index not to read the
/// whole collection. `hasConflicts` is not a condition here: no index can serve it.
pub(crate) fn needs_index(query: &Query) -> bool {
    !query.sort.is_empty() || has_field_condition(&query.filter)
}

fn has_field_condition(filter: &Where) -> bool {
    filter.0.iter().any(|cond| match cond {
        Cond::Field { .. } => true,
        Cond::And(list) | Cond::Or(list) => list.iter().any(has_field_condition),
        Cond::Not(inner) => has_field_condition(inner),
    })
}

/// Whether an index is usable for the query, by the rule of `spec/query.md` section 10.2.
pub(crate) fn usable(query: &Query, first: &BTreeSet<&str>) -> bool {
    if query
        .sort
        .first()
        .is_some_and(|entry| first.contains(entry.path.as_str()))
    {
        return true;
    }
    let top = conjunctive(&query.filter);
    if direct_condition(&top, first) {
        return true;
    }
    top.iter().any(|cond| match cond {
        Cond::Or(branches) => branches
            .iter()
            .all(|branch| direct_condition(&conjunctive(branch), first)),
        _ => false,
    })
}

/// The entries at the top level of a where object, with those of where objects inside its
/// `$and`. An `$or` branch is read the same way as the top level.
fn conjunctive(filter: &Where) -> Vec<&Cond> {
    let mut out = Vec::new();
    for cond in &filter.0 {
        match cond {
            Cond::And(list) => out.extend(list.iter().flat_map(|w| w.0.iter())),
            other => out.push(other),
        }
    }
    out
}

/// Whether one of `conds` is a field condition that can use an index starting with its field.
fn direct_condition(conds: &[&Cond], first: &BTreeSet<&str>) -> bool {
    conds.iter().any(|cond| match cond {
        Cond::Field { path, ops } => first.contains(path.as_str()) && ops.iter().any(op_uses_index),
        _ => false,
    })
}

/// The declared index a query is read through, when a condition at the top level (or inside a
/// top-level `$and`) makes one usable and no such condition is on the primary key. SQLite is
/// told to use it (`INDEXED BY`): without statistics, its planner may prefer reading the whole
/// table in primary key order to sorting fewer records.
///
/// The index whose first field has the best condition is taken: `$eq`, then `$in`, then a
/// range, then `$exists: false`; then the one with the most leading fields constrained; then the first
/// declared.
pub(crate) fn chosen_index<'d>(query: &Query, def: &'d CollectionDef) -> Option<&'d Vec<String>> {
    let mut best: std::collections::BTreeMap<&str, u8> = std::collections::BTreeMap::new();
    for cond in conjunctive(&query.filter) {
        if let Cond::Field { path, ops } = cond {
            for op in ops {
                let rank = match op {
                    Op::Eq(_) => 0,
                    Op::In(_) => 1,
                    Op::Cmp(..) | Op::StartsWith(_) => 2,
                    // Reading an index for `$exists: true` is no faster than reading the table.
                    Op::Exists(false) => 3,
                    _ => continue,
                };
                let entry = best.entry(path.as_str()).or_insert(rank);
                *entry = (*entry).min(rank);
            }
        }
    }
    if best.contains_key(def.primary_key.as_str()) {
        return None;
    }
    def.indexes
        .iter()
        .enumerate()
        .filter_map(|(position, index)| {
            let rank = *best.get(index.first()?.as_str())?;
            let prefix = index
                .iter()
                .take_while(|p| best.contains_key(p.as_str()))
                .count();
            Some(((rank, std::cmp::Reverse(prefix), position), index))
        })
        .min_by_key(|(score, _)| *score)
        .map(|(_, index)| index)
}

/// The operators that can make an index usable.
fn op_uses_index(op: &Op) -> bool {
    matches!(
        op,
        Op::Eq(_) | Op::In(_) | Op::Cmp(..) | Op::StartsWith(_) | Op::Exists(_)
    )
}

/// A `slowQuery` warning: a query read the whole collection because no index was usable
/// (`spec/query.md` section 10.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlowQuery {
    /// The collection the query read.
    pub collection: String,
    /// The fields the query's conditions name, then those only its sort names. A query object
    /// keeps no key order, so the fields of one object of conditions come in alphabetical
    /// order; `$and` and `$or` lists keep theirs.
    pub fields: Vec<String>,
    /// An index that would serve the query: equality fields first, then the range field, then
    /// the sort fields. Empty when no index can serve its conditions (such as `$contains`).
    pub suggested_index: Vec<String>,
}

impl std::fmt::Display for SlowQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "slowQuery: a query on `{}` read the whole collection; no index is usable for its fields {:?}",
            self.collection, self.fields
        )?;
        if self.suggested_index.is_empty() {
            write!(f, ". No index can serve these conditions.")
        } else {
            write!(
                f,
                ". Add the index {:?} to the collection's `indexes`.",
                self.suggested_index
            )
        }
    }
}

/// The warning for a query with no usable index.
pub(crate) fn slow_query(collection: &str, def: &CollectionDef, query: &Query) -> SlowQuery {
    let mut fields = Vec::new();
    collect_paths(&query.filter, &mut fields);
    for entry in &query.sort {
        push_once(&mut fields, &entry.path);
    }
    let indexable = |path: &str| {
        path != def.primary_key
            && def.fields.get(path).is_some_and(|f| {
                matches!(
                    f.ty,
                    FieldType::String
                        | FieldType::Number
                        | FieldType::Integer
                        | FieldType::Boolean
                        | FieldType::Date
                        | FieldType::Counter
                )
            })
    };
    let (mut equality, mut range) = (Vec::new(), Vec::new());
    let top = conjunctive(&query.filter);
    let conds: Vec<&Cond> = if top.iter().any(|c| matches!(c, Cond::Field { .. })) {
        top
    } else {
        // No condition at the top: suggest from the conditions wherever they are.
        let mut all = Vec::new();
        all_fields(&query.filter, &mut all);
        all
    };
    for cond in conds {
        if let Cond::Field { path, ops } = cond {
            if !indexable(path) {
                continue;
            }
            if ops.iter().any(|op| matches!(op, Op::Eq(_) | Op::In(_))) {
                push_once(&mut equality, path);
            } else if ops
                .iter()
                .any(|op| matches!(op, Op::Cmp(..) | Op::StartsWith(_) | Op::Exists(_)))
            {
                push_once(&mut range, path);
            }
        }
    }
    let mut suggested = equality;
    if let Some(first_range) = range.first() {
        push_once(&mut suggested, first_range);
    }
    for entry in &query.sort {
        if indexable(&entry.path) {
            push_once(&mut suggested, &entry.path);
        }
    }
    suggested.truncate(crate::query::parse::MAX_SORT_ENTRIES);
    SlowQuery {
        collection: collection.to_owned(),
        fields,
        suggested_index: suggested,
    }
}

fn push_once(list: &mut Vec<String>, path: &str) {
    if !list.iter().any(|p| p == path) {
        list.push(path.to_owned());
    }
}

fn collect_paths(filter: &Where, out: &mut Vec<String>) {
    for cond in &filter.0 {
        match cond {
            Cond::Field { path, .. } => push_once(out, path),
            Cond::And(list) | Cond::Or(list) => list.iter().for_each(|w| collect_paths(w, out)),
            Cond::Not(inner) => collect_paths(inner, out),
        }
    }
}

fn all_fields<'a>(filter: &'a Where, out: &mut Vec<&'a Cond>) {
    for cond in &filter.0 {
        match cond {
            Cond::Field { .. } => out.push(cond),
            Cond::And(list) | Cond::Or(list) => list.iter().for_each(|w| all_fields(w, out)),
            Cond::Not(inner) => all_fields(inner, out),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Schema;

    fn def() -> CollectionDef {
        let schema = Schema::parse(
            r#"{"version": 1, "collections": {"p": {"primaryKey": "id",
                "fields": {"id": {"type": "string"}, "a": {"type": "string"},
                           "b": {"type": "number"}, "c": {"type": "integer"},
                           "t": {"type": "array", "items": "string"}},
                "indexes": [["a", "b"]]}}}"#,
        )
        .unwrap();
        schema.collections["p"].clone()
    }

    fn is_usable(text: &str) -> bool {
        let d = def();
        usable(&Query::parse(text).unwrap(), &first_fields(&d))
    }

    #[test]
    fn the_rule_of_section_10_2() {
        assert!(is_usable(r#"{"where": {"a": "x"}}"#));
        assert!(is_usable(r#"{"where": {"a": null}}"#));
        assert!(is_usable(r#"{"where": {"a": {"$exists": false}}}"#));
        assert!(is_usable(r#"{"where": {"a": {"$startsWith": "x"}}}"#));
        assert!(is_usable(r#"{"where": {"a": {"$ne": 1, "$gt": "x"}}}"#));
        assert!(is_usable(
            r#"{"where": {"$and": [{"c": 1}, {"a": {"$in": ["x"]}}]}}"#
        ));
        assert!(is_usable(
            r#"{"where": {"$or": [{"a": "x"}, {"id": "k"}]}}"#
        ));
        assert!(is_usable(
            r#"{"where": {"$and": [{"$or": [{"a": "x"}, {"id": "k"}]}]}}"#
        ));
        assert!(is_usable(r#"{"sort": [{"a": "desc"}, {"c": "asc"}]}"#));
        assert!(is_usable(r#"{"sort": [{"id": "asc"}]}"#));

        assert!(!is_usable(r#"{"where": {"b": 1}}"#));
        assert!(!is_usable(r#"{"where": {"a": {"$ne": "x"}}}"#));
        assert!(!is_usable(r#"{"where": {"a": {"$nin": ["x"]}}}"#));
        assert!(!is_usable(r#"{"where": {"a": {"$contains": "x"}}}"#));
        assert!(!is_usable(r#"{"where": {"$not": {"a": "x"}}}"#));
        assert!(!is_usable(r#"{"where": {"$or": [{"a": "x"}, {"c": 1}]}}"#));
        assert!(!is_usable(
            r#"{"where": {"$and": [{"$and": [{"a": "x"}]}]}}"#
        ));
        assert!(is_usable(
            r#"{"where": {"$or": [{"$and": [{"a": "x"}]}, {"a": "y"}]}}"#
        ));
        assert!(!is_usable(r#"{"sort": [{"c": "asc"}, {"a": "asc"}]}"#));
    }

    #[test]
    fn needs_an_index_only_with_conditions_or_a_sort() {
        assert!(!needs_index(&Query::parse("{}").unwrap()));
        assert!(!needs_index(
            &Query::parse(r#"{"hasConflicts": true, "limit": 3}"#).unwrap()
        ));
        assert!(!needs_index(
            &Query::parse(r#"{"where": {"$and": [{}]}}"#).unwrap()
        ));
        assert!(needs_index(
            &Query::parse(r#"{"where": {"$not": {"c": 1}}}"#).unwrap()
        ));
        assert!(needs_index(
            &Query::parse(r#"{"sort": [{"c": "asc"}]}"#).unwrap()
        ));
    }

    #[test]
    fn suggestion_puts_equality_then_range_then_sort() {
        let d = def();
        let q = Query::parse(
            r#"{"where": {"b": {"$gt": 1}, "c": 2, "t": {"$has": "x"}}, "sort": [{"a": "asc"}]}"#,
        )
        .unwrap();
        let warning = slow_query("p", &d, &q);
        assert_eq!(warning.suggested_index, vec!["c", "b", "a"]);
        assert_eq!(warning.fields, vec!["b", "c", "t", "a"]);
        assert!(warning.to_string().contains("slowQuery"));
        let q = Query::parse(r#"{"where": {"$not": {"c": 1}}}"#).unwrap();
        assert_eq!(slow_query("p", &d, &q).suggested_index, vec!["c"]);
        let q = Query::parse(r#"{"where": {"t": {"$has": "x"}}}"#).unwrap();
        assert_eq!(
            slow_query("p", &d, &q).suggested_index,
            Vec::<String>::new()
        );
    }
}
