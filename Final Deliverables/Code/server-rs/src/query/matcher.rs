//! Exact NeDB matching semantics, in Rust.
//!
//! This is a deliberate reimplementation of `model.js` from NeDB rather than a
//! reasonable-looking approximation, because it has to agree with the data
//! that is already on disk and with the `sift` filter the SDK's realtime
//! subscriptions were written against. The quirks reproduced here, all of
//! which differ from what an intuitive implementation would do:
//!
//!   * Comparison operators (`$lt`/`$lte`/`$gt`/`$gte`) only compare values of
//!     the *same* type, and only strings, numbers and dates. `{a: {$lt: 5}}`
//!     does not match `a: null` or a missing `a`.
//!   * `$ne` matches when the field is absent.
//!   * `{a: null}` does *not* match a document with no `a` field.
//!   * When a field holds an array and the query value is a plain value, the
//!     array is matched element-wise -- but when the query value is itself an
//!     array, only whole-array equality is tried.
//!   * `$size` and `$elemMatch` suppress element-wise matching and apply to
//!     the array itself.
//!   * A dotted path crossing an array maps over it, unless the next segment
//!     is an integer, in which case it indexes.

use serde_json::{Map, Value};

use super::{FieldCond, FieldPath, Query, SortDirection, SortSpec};

/// The result of resolving a dotted path, preserving the distinction between
/// "absent" (JavaScript `undefined`) and "present and null", which NeDB treats
/// very differently.
#[derive(Debug, Clone, PartialEq)]
enum Resolved {
    Undefined,
    Defined(Value),
    /// A path that crossed an array of subdocuments, producing one result per
    /// element. Behaves as an array for matching purposes.
    Mapped(Vec<Resolved>),
}

impl Resolved {
    fn is_array_like(&self) -> bool {
        matches!(self, Resolved::Defined(Value::Array(_)) | Resolved::Mapped(_))
    }

    fn as_elements(&self) -> Vec<Resolved> {
        match self {
            Resolved::Defined(Value::Array(items)) => {
                items.iter().cloned().map(Resolved::Defined).collect()
            }
            Resolved::Mapped(items) => items.clone(),
            _ => Vec::new(),
        }
    }

    /// Collapses to a plain JSON value where possible, for comparisons that do
    /// not care about the undefined/null distinction.
    fn to_value(&self) -> Option<Value> {
        match self {
            Resolved::Undefined => None,
            Resolved::Defined(value) => Some(value.clone()),
            Resolved::Mapped(items) => Some(Value::Array(
                items.iter().map(|item| item.to_value().unwrap_or(Value::Null)).collect(),
            )),
        }
    }
}

/// NeDB's `getDotValue`.
fn resolve(value: &Value, path: &[String]) -> Resolved {
    if path.is_empty() {
        return Resolved::Defined(value.clone());
    }

    let Some(object) = value.as_object() else {
        return Resolved::Undefined;
    };

    let Some(head) = object.get(&path[0]) else {
        return Resolved::Undefined;
    };

    if path.len() == 1 {
        return Resolved::Defined(head.clone());
    }

    match head {
        Value::Array(items) => {
            // `a.0.b` indexes; `a.b` maps.
            if let Ok(index) = path[1].parse::<usize>() {
                match items.get(index) {
                    Some(item) => resolve(item, &path[2..]),
                    None => Resolved::Undefined,
                }
            } else {
                Resolved::Mapped(items.iter().map(|item| resolve(item, &path[1..])).collect())
            }
        }
        other => resolve(other, &path[1..]),
    }
}

/// NeDB's `areThingsEqual`.
fn things_equal(a: &Resolved, b: &Value) -> bool {
    let a = match a {
        Resolved::Undefined => return false, // `undefined === <json value>` is never true
        Resolved::Defined(value) => value.clone(),
        Resolved::Mapped(_) => a.to_value().unwrap_or(Value::Null),
    };

    // Scalars and null short-circuit to strict equality on either side.
    let scalar = |v: &Value| {
        matches!(v, Value::Null | Value::String(_) | Value::Bool(_) | Value::Number(_))
    };
    if scalar(&a) || scalar(b) {
        return a == *b;
    }

    // Arrays only equal arrays; objects compare key by key.
    match (&a, b) {
        (Value::Array(_), Value::Array(_)) => a == *b,
        (Value::Array(_), _) | (_, Value::Array(_)) => false,
        _ => a == *b,
    }
}

/// NeDB's `areComparable`: same JavaScript type, and that type is one of
/// string, number or date. Dates arrive as ISO-8601 strings after migration,
/// so they fall under the string case.
fn comparable(a: &Value, b: &Value) -> bool {
    matches!(
        (a, b),
        (Value::Number(_), Value::Number(_)) | (Value::String(_), Value::String(_))
    )
}

/// Ordering within a comparable pair. Strings use Rust's byte-wise ordering,
/// which matches JavaScript's UTF-16 code-unit ordering for the BMP.
fn compare(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            x.as_f64().partial_cmp(&y.as_f64())
        }
        (Value::String(x), Value::String(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

fn compile_regex(pattern: &str, flags: &str) -> Option<regex::Regex> {
    let mut builder = regex::RegexBuilder::new(pattern);
    builder.case_insensitive(flags.contains('i'));
    builder.multi_line(flags.contains('m'));
    builder.dot_matches_new_line(flags.contains('s'));
    match builder.build() {
        Ok(regex) => Some(regex),
        Err(err) => {
            // JavaScript regexes permit constructs (lookaround, backreferences)
            // that the `regex` crate does not. Rather than fail the whole
            // query, the condition evaluates to false and the reason is logged.
            tracing::warn!(pattern, %err, "unsupported regular expression; treated as no-match");
            None
        }
    }
}

/// Does `doc` satisfy `query`?
pub fn matches(doc: &Value, query: &Query) -> bool {
    match query {
        Query::All => true,
        Query::And(branches) => branches.iter().all(|branch| matches(doc, branch)),
        Query::Or(branches) => branches.iter().any(|branch| matches(doc, branch)),
        Query::Not(inner) => !matches(doc, inner),
        Query::Field { path, cond } => match_field(doc, path, cond),
    }
}

pub fn matches_map(doc: &Map<String, Value>, query: &Query) -> bool {
    matches(&Value::Object(doc.clone()), query)
}

fn match_field(doc: &Value, path: &FieldPath, cond: &FieldCond) -> bool {
    let resolved = resolve(doc, &path.0);
    match_resolved(&resolved, cond, false)
}

/// NeDB's `matchQueryPart`. `treat_as_value` corresponds to its
/// `treatObjAsValue` flag, which suppresses element-wise array matching.
fn match_resolved(value: &Resolved, cond: &FieldCond, treat_as_value: bool) -> bool {
    if value.is_array_like() && !treat_as_value {
        // A query value that is itself an array asks for whole-array equality.
        if let FieldCond::Eq(Value::Array(_)) = cond {
            return match_resolved(value, cond, true);
        }

        // `$size` and `$elemMatch` apply to the array, not to its elements.
        if cond_targets_array(cond) {
            return match_resolved(value, cond, true);
        }

        // Otherwise the array matches if any element matches.
        return value
            .as_elements()
            .iter()
            .any(|element| match_resolved(element, cond, false));
    }

    apply(value, cond)
}

/// `$size` and `$elemMatch` are NeDB's `arrayComparisonFunctions`. A compound
/// condition containing either is treated as array-targeting as a whole, which
/// is what NeDB does when it scans the operator document's keys.
fn cond_targets_array(cond: &FieldCond) -> bool {
    match cond {
        FieldCond::Size(_) | FieldCond::ElemMatch(_) => true,
        FieldCond::All(conds) => conds.iter().any(cond_targets_array),
        _ => false,
    }
}

fn apply(value: &Resolved, cond: &FieldCond) -> bool {
    match cond {
        FieldCond::Eq(expected) => things_equal(value, expected),

        // The one operator that is true for an absent field.
        FieldCond::Ne(expected) => match value {
            Resolved::Undefined => true,
            _ => !things_equal(value, expected),
        },

        FieldCond::Lt(bound) => ordered(value, bound, |o| o.is_lt()),
        FieldCond::Lte(bound) => ordered(value, bound, |o| o.is_le()),
        FieldCond::Gt(bound) => ordered(value, bound, |o| o.is_gt()),
        FieldCond::Gte(bound) => ordered(value, bound, |o| o.is_ge()),

        FieldCond::In(candidates) => {
            candidates.iter().any(|candidate| things_equal(value, candidate))
        }
        FieldCond::Nin(candidates) => {
            !candidates.iter().any(|candidate| things_equal(value, candidate))
        }

        FieldCond::Exists(expected) => {
            let present = !matches!(value, Resolved::Undefined);
            present == *expected
        }

        FieldCond::Regex { pattern, flags } => {
            let Some(Value::String(text)) = value.to_value() else {
                return false; // NeDB: non-strings never match a regex
            };
            compile_regex(pattern, flags)
                .map(|regex| regex.is_match(&text))
                .unwrap_or(false)
        }

        FieldCond::Size(expected) => match value {
            Resolved::Defined(Value::Array(items)) => items.len() as u64 == *expected,
            Resolved::Mapped(items) => items.len() as u64 == *expected,
            _ => false, // NeDB: `$size` on a non-array is false
        },

        FieldCond::ElemMatch(inner) => {
            if !value.is_array_like() {
                return false;
            }
            value.as_elements().iter().any(|element| match element.to_value() {
                Some(element) => matches(&element, inner),
                None => false,
            })
        }

        FieldCond::Mod { divisor, remainder } => match value.to_value() {
            Some(Value::Number(n)) => n
                .as_f64()
                .map(|n| *divisor != 0.0 && (n % divisor) == *remainder)
                .unwrap_or(false),
            _ => false,
        },

        FieldCond::All(conds) => conds.iter().all(|cond| apply(value, cond)),
        FieldCond::Not(inner) => !apply(value, inner),
    }
}

fn ordered(
    value: &Resolved,
    bound: &Value,
    accept: impl Fn(std::cmp::Ordering) -> bool,
) -> bool {
    let Some(actual) = value.to_value() else {
        return false; // undefined is not comparable
    };
    if !comparable(&actual, bound) {
        return false;
    }
    compare(&actual, bound).map(accept).unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Sorting, using NeDB's cross-type ordering.
// ---------------------------------------------------------------------------

/// NeDB's `compareThings` type ranking: undefined < null < numbers < strings <
/// booleans < arrays < objects. (Dates sit between booleans and arrays in
/// NeDB; they are ISO strings here, so they sort as strings.)
fn type_rank(value: Option<&Value>) -> u8 {
    match value {
        None => 0,
        Some(Value::Null) => 1,
        Some(Value::Number(_)) => 2,
        Some(Value::String(_)) => 3,
        Some(Value::Bool(_)) => 4,
        Some(Value::Array(_)) => 5,
        Some(Value::Object(_)) => 6,
    }
}

pub fn compare_things(a: Option<&Value>, b: Option<&Value>) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let (rank_a, rank_b) = (type_rank(a), type_rank(b));
    if rank_a != rank_b {
        return rank_a.cmp(&rank_b);
    }

    match (a, b) {
        (None, None) => Ordering::Equal,
        (Some(Value::Null), Some(Value::Null)) => Ordering::Equal,
        (Some(Value::Number(x)), Some(Value::Number(y))) => x
            .as_f64()
            .partial_cmp(&y.as_f64())
            .unwrap_or(Ordering::Equal),
        (Some(Value::String(x)), Some(Value::String(y))) => x.cmp(y),
        (Some(Value::Bool(x)), Some(Value::Bool(y))) => x.cmp(y),
        (Some(Value::Array(x)), Some(Value::Array(y))) => {
            for (item_a, item_b) in x.iter().zip(y.iter()) {
                let ordering = compare_things(Some(item_a), Some(item_b));
                if ordering != Ordering::Equal {
                    return ordering;
                }
            }
            x.len().cmp(&y.len())
        }
        (Some(Value::Object(x)), Some(Value::Object(y))) => {
            let mut keys_a: Vec<&String> = x.keys().collect();
            let mut keys_b: Vec<&String> = y.keys().collect();
            keys_a.sort();
            keys_b.sort();
            for (key_a, key_b) in keys_a.iter().zip(keys_b.iter()) {
                let ordering = key_a.cmp(key_b);
                if ordering != Ordering::Equal {
                    return ordering;
                }
                let ordering = compare_things(x.get(*key_a), y.get(*key_b));
                if ordering != Ordering::Equal {
                    return ordering;
                }
            }
            keys_a.len().cmp(&keys_b.len())
        }
        _ => Ordering::Equal,
    }
}

/// In-memory sort used when a Mango sort cannot be pushed to CouchDB (no
/// covering index) and by the realtime layer.
pub fn sort_docs(docs: &mut [Map<String, Value>], spec: &SortSpec) {
    if spec.is_empty() {
        return;
    }
    docs.sort_by(|a, b| {
        for (path, direction) in &spec.0 {
            let value_a = resolve(&Value::Object(a.clone()), &path.0).to_value();
            let value_b = resolve(&Value::Object(b.clone()), &path.0).to_value();
            let ordering = compare_things(value_a.as_ref(), value_b.as_ref());
            if ordering != std::cmp::Ordering::Equal {
                return match direction {
                    SortDirection::Asc => ordering,
                    SortDirection::Desc => ordering.reverse(),
                };
            }
        }
        std::cmp::Ordering::Equal
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn m(doc: Value, query: Value) -> bool {
        matches(&doc, &Query::parse(&query).unwrap())
    }

    #[test]
    fn empty_query_matches_anything() {
        assert!(m(json!({ "a": 1 }), json!({})));
    }

    #[test]
    fn simple_equality() {
        assert!(m(json!({ "a": 1 }), json!({ "a": 1 })));
        assert!(!m(json!({ "a": 1 }), json!({ "a": 2 })));
        assert!(!m(json!({ "a": "1" }), json!({ "a": 1 })), "types are strict");
    }

    #[test]
    fn null_does_not_match_a_missing_field() {
        // The single most surprising NeDB behaviour, and one an intuitive
        // implementation gets backwards.
        assert!(!m(json!({ "b": 1 }), json!({ "a": null })));
        assert!(m(json!({ "a": null }), json!({ "a": null })));
    }

    #[test]
    fn ne_matches_a_missing_field() {
        assert!(m(json!({ "b": 1 }), json!({ "a": { "$ne": 5 } })));
        assert!(!m(json!({ "a": 5 }), json!({ "a": { "$ne": 5 } })));
    }

    #[test]
    fn comparisons_require_the_same_type() {
        assert!(m(json!({ "a": 3 }), json!({ "a": { "$lt": 5 } })));
        assert!(!m(json!({ "a": null }), json!({ "a": { "$lt": 5 } })));
        assert!(!m(json!({ "b": 1 }), json!({ "a": { "$lt": 5 } })));
        assert!(!m(json!({ "a": true }), json!({ "a": { "$lt": 5 } })));
        assert!(!m(json!({ "a": "3" }), json!({ "a": { "$lt": 5 } })));
        assert!(m(json!({ "a": "abc" }), json!({ "a": { "$lt": "abd" } })));
    }

    #[test]
    fn conjunctive_operators_on_one_field() {
        assert!(m(json!({ "a": 30 }), json!({ "a": { "$gt": 18, "$lt": 65 } })));
        assert!(!m(json!({ "a": 70 }), json!({ "a": { "$gt": 18, "$lt": 65 } })));
    }

    #[test]
    fn arrays_match_element_wise() {
        assert!(m(json!({ "f": ["apple", "pear"] }), json!({ "f": "apple" })));
        assert!(!m(json!({ "f": ["apple", "pear"] }), json!({ "f": "plum" })));
        assert!(m(json!({ "f": [1, 5] }), json!({ "f": { "$gt": 3 } })));
    }

    #[test]
    fn an_array_query_value_asks_for_whole_array_equality() {
        assert!(m(json!({ "f": [1, 2] }), json!({ "f": [1, 2] })));
        assert!(!m(json!({ "f": [1, 2] }), json!({ "f": [2, 1] })));
        // ...and does not fall back to element matching
        assert!(!m(json!({ "f": [[1], [2]] }), json!({ "f": [1] })));
    }

    #[test]
    fn size_applies_to_the_array_not_its_elements() {
        assert!(m(json!({ "f": [1, 2, 3] }), json!({ "f": { "$size": 3 } })));
        assert!(!m(json!({ "f": [1, 2, 3] }), json!({ "f": { "$size": 2 } })));
        assert!(!m(json!({ "f": "abc" }), json!({ "f": { "$size": 3 } })), "non-array");
    }

    #[test]
    fn elem_match_runs_a_subquery_per_element() {
        let doc = json!({ "items": [{ "n": 1 }, { "n": 9 }] });
        assert!(m(doc.clone(), json!({ "items": { "$elemMatch": { "n": { "$gt": 5 } } } })));
        assert!(!m(doc, json!({ "items": { "$elemMatch": { "n": { "$gt": 20 } } } })));
    }

    #[test]
    fn dotted_paths_navigate_and_map() {
        assert!(m(json!({ "a": { "b": { "c": 7 } } }), json!({ "a.b.c": 7 })));
        // mapping over an array of subdocuments
        assert!(m(
            json!({ "items": [{ "name": "x" }, { "name": "y" }] }),
            json!({ "items.name": "y" })
        ));
        // numeric segment indexes instead
        assert!(m(
            json!({ "items": [{ "name": "x" }, { "name": "y" }] }),
            json!({ "items.1.name": "y" })
        ));
        assert!(!m(
            json!({ "items": [{ "name": "x" }, { "name": "y" }] }),
            json!({ "items.0.name": "y" })
        ));
    }

    #[test]
    fn exists() {
        assert!(m(json!({ "a": null }), json!({ "a": { "$exists": true } })));
        assert!(m(json!({ "b": 1 }), json!({ "a": { "$exists": false } })));
        assert!(!m(json!({ "a": 1 }), json!({ "a": { "$exists": false } })));
    }

    #[test]
    fn in_and_nin() {
        assert!(m(json!({ "a": 2 }), json!({ "a": { "$in": [1, 2, 3] } })));
        assert!(!m(json!({ "a": 9 }), json!({ "a": { "$in": [1, 2, 3] } })));
        assert!(m(json!({ "a": 9 }), json!({ "a": { "$nin": [1, 2, 3] } })));
        // element-wise for arrays
        assert!(m(json!({ "a": [9, 2] }), json!({ "a": { "$in": [1, 2] } })));
    }

    #[test]
    fn logical_operators() {
        let doc = json!({ "a": 1, "b": 2 });
        assert!(m(doc.clone(), json!({ "$or": [{ "a": 1 }, { "a": 99 }] })));
        assert!(m(doc.clone(), json!({ "$and": [{ "a": 1 }, { "b": 2 }] })));
        assert!(!m(doc.clone(), json!({ "$and": [{ "a": 1 }, { "b": 99 }] })));
        assert!(m(doc, json!({ "$not": { "a": 99 } })));
    }

    #[test]
    fn subdocument_equality_is_deep() {
        assert!(m(json!({ "i": { "n": "nedb" } }), json!({ "i": { "n": "nedb" } })));
        assert!(!m(json!({ "i": { "n": "nedb", "x": 1 } }), json!({ "i": { "n": "nedb" } })));
    }

    #[test]
    fn regex_only_matches_strings() {
        assert!(m(json!({ "a": "hello" }), json!({ "a": { "$regex": "^hel" } })));
        assert!(!m(json!({ "a": 123 }), json!({ "a": { "$regex": "1" } })));
        assert!(m(json!({ "a": "HELLO" }), json!({ "a": { "$regex": "hel", "$options": "i" } })));
    }

    #[test]
    fn cross_type_sort_order_follows_nedb() {
        use std::cmp::Ordering;
        assert_eq!(compare_things(None, Some(&json!(null))), Ordering::Less);
        assert_eq!(compare_things(Some(&json!(null)), Some(&json!(1))), Ordering::Less);
        assert_eq!(compare_things(Some(&json!(1)), Some(&json!("a"))), Ordering::Less);
        assert_eq!(compare_things(Some(&json!("a")), Some(&json!(true))), Ordering::Less);
        assert_eq!(compare_things(Some(&json!(true)), Some(&json!([1]))), Ordering::Less);
        assert_eq!(compare_things(Some(&json!([1])), Some(&json!({}))), Ordering::Less);
    }

    #[test]
    fn sorting_is_stable_across_keys() {
        let mut docs: Vec<Map<String, Value>> = vec![
            json!({ "a": 2, "b": 1 }).as_object().unwrap().clone(),
            json!({ "a": 1, "b": 2 }).as_object().unwrap().clone(),
            json!({ "a": 1, "b": 1 }).as_object().unwrap().clone(),
        ];
        let spec = SortSpec::parse(&json!({ "a": 1, "b": -1 })).unwrap();
        sort_docs(&mut docs, &spec);
        assert_eq!(docs[0]["a"], json!(1));
        assert_eq!(docs[0]["b"], json!(2));
        assert_eq!(docs[2]["a"], json!(2));
    }
}
