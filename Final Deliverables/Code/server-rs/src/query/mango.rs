//! NeDB query AST -> CouchDB Mango selector.
//!
//! The two languages are both Mongo subsets, but they are not the same subset
//! and they disagree on edge cases. Rather than pretend otherwise, every
//! translation is deliberately a **sound over-approximation**: the selector
//! sent to CouchDB is guaranteed to match at least every document NeDB would
//! match, and possibly more. [`Translated::exact`] says whether "possibly
//! more" is actually possible; when it is false the store re-filters the
//! returned page through [`super::matcher`], which has exact NeDB semantics.
//!
//! The result is that CouchDB does index-backed pruning where it safely can,
//! and correctness never depends on the two languages agreeing.
//!
//! Known divergences, all handled by falling back to post-filtering:
//!
//!   * Mango's implicit equality does not match array elements, so equality is
//!     emitted as `$eq OR $elemMatch/$eq`.
//!   * A dotted path never maps over an array in Mango, whereas it does in
//!     NeDB. Multi-segment paths therefore prune only on the existence of the
//!     root segment.
//!   * `$ne`/`$nin` are true for absent fields in NeDB; they are not pushed
//!     down at all.
//!   * Regular expressions differ between JavaScript, Erlang and Rust, so
//!     `$regex` prunes on existence only.
//!
//! One divergence is *not* fully handled, and is opt-out rather than
//! automatic: string range comparisons. CouchDB orders strings by ICU
//! collation ("a" < "B") while JavaScript orders by code unit ("B" < "a"), so
//! a pushed-down string range can in principle miss a document that NeDB would
//! have returned. It is pushed down anyway because the overwhelmingly common
//! case is ISO-8601 timestamps, where the two orders agree. Set
//! `EZBASE_STRICT_STRING_RANGE=1` to disable the pushdown and scan instead.

use serde_json::{Value, json};

use super::{FieldCond, FieldPath, Query, SortDirection, SortSpec};

#[derive(Debug, Clone)]
pub struct Translated {
    pub selector: Value,
    /// `true` when the selector matches exactly NeDB's result set, so the
    /// caller may trust `limit`/`skip` pushdown and skip post-filtering.
    pub exact: bool,
}

impl Translated {
    fn exact(selector: Value) -> Self {
        Self { selector, exact: true }
    }

    fn loose(selector: Value) -> Self {
        Self { selector, exact: false }
    }

    /// No pruning at all: every document must be examined.
    fn scan() -> Self {
        Self { selector: json!({}), exact: false }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Policy {
    /// Push string range comparisons down to CouchDB despite the collation
    /// difference. Defaults to true; see the module docs.
    pub string_range_pushdown: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            string_range_pushdown: std::env::var("EZBASE_STRICT_STRING_RANGE")
                .map(|v| v != "1")
                .unwrap_or(true),
        }
    }
}

/// A selector that matches nothing. Every CouchDB document has an `_id`, so
/// requiring its absence is reliably empty.
fn never() -> Value {
    json!({ "_id": { "$exists": false } })
}

pub fn translate(query: &Query, policy: Policy) -> Translated {
    match query {
        Query::All => Translated::exact(json!({})),

        Query::And(branches) => {
            let parts: Vec<Translated> =
                branches.iter().map(|b| translate(b, policy)).collect();
            let exact = parts.iter().all(|p| p.exact);
            let selectors: Vec<Value> = parts
                .into_iter()
                .map(|p| p.selector)
                .filter(|s| !is_empty_selector(s))
                .collect();
            match selectors.len() {
                0 => Translated { selector: json!({}), exact },
                1 => Translated { selector: selectors.into_iter().next().unwrap(), exact },
                _ => Translated { selector: json!({ "$and": selectors }), exact },
            }
        }

        Query::Or(branches) => {
            let parts: Vec<Translated> =
                branches.iter().map(|b| translate(b, policy)).collect();
            let exact = parts.iter().all(|p| p.exact);
            // A disjunction is only as narrow as its widest branch: if any
            // branch is an unrestricted scan, the whole thing is.
            if parts.iter().any(|p| is_empty_selector(&p.selector)) {
                return Translated::scan();
            }
            let selectors: Vec<Value> = parts.into_iter().map(|p| p.selector).collect();
            Translated { selector: json!({ "$or": selectors }), exact }
        }

        // Negating an over-approximation is unsound in general, and Mango's
        // `$not` treats absent fields differently from NeDB, so negation is
        // never pushed down.
        Query::Not(_) => Translated::scan(),

        Query::Field { path, cond } => translate_field(path, cond, policy),
    }
}

fn is_empty_selector(selector: &Value) -> bool {
    selector.as_object().map(|o| o.is_empty()).unwrap_or(false)
}

/// Conditions that can be satisfied by a document where the field is absent.
/// These cannot be pruned by anything that requires the field to exist.
fn tolerates_absence(cond: &FieldCond) -> bool {
    match cond {
        FieldCond::Ne(_) | FieldCond::Nin(_) => true,
        FieldCond::Exists(expected) => !*expected,
        FieldCond::Not(_) => true,
        FieldCond::All(conds) => conds.iter().any(tolerates_absence),
        _ => false,
    }
}

fn translate_field(path: &FieldPath, cond: &FieldCond, policy: Policy) -> Translated {
    // A dotted path in Mango addresses nested objects only; in NeDB it also
    // maps over arrays of subdocuments. We cannot tell statically whether the
    // path crosses an array, so multi-segment paths get a weak selector.
    if path.0.len() > 1 {
        return if tolerates_absence(cond) {
            Translated::scan()
        } else {
            Translated::loose(json!({ &path.0[0]: { "$exists": true } }))
        };
    }

    let field = &path.0[0];
    translate_cond(field, cond, policy)
}

fn translate_cond(field: &str, cond: &FieldCond, policy: Policy) -> Translated {
    match cond {
        // NeDB matches a scalar against an array's elements as well as against
        // the field itself, so both forms are offered to Mango.
        FieldCond::Eq(Value::Array(_)) => {
            // An array query value asks for whole-array equality only.
            Translated::exact(json!({ field: { "$eq": cond_value(cond) } }))
        }
        FieldCond::Eq(value) => Translated::exact(json!({
            "$or": [
                { field: { "$eq": value } },
                { field: { "$elemMatch": { "$eq": value } } },
            ]
        })),

        FieldCond::In(values) => Translated::exact(json!({
            "$or": [
                { field: { "$in": values } },
                { field: { "$elemMatch": { "$in": values } } },
            ]
        })),

        // True for absent fields; no safe pushdown.
        FieldCond::Ne(_) | FieldCond::Nin(_) => Translated::scan(),

        FieldCond::Lt(bound) => range(field, "$lt", bound, policy),
        FieldCond::Lte(bound) => range(field, "$lte", bound, policy),
        FieldCond::Gt(bound) => range(field, "$gt", bound, policy),
        FieldCond::Gte(bound) => range(field, "$gte", bound, policy),

        FieldCond::Exists(expected) => {
            Translated::exact(json!({ field: { "$exists": expected } }))
        }

        FieldCond::Size(n) => Translated::exact(json!({ field: { "$size": n } })),

        FieldCond::ElemMatch(inner) => {
            let inner = translate(inner, policy);
            if inner.exact && !is_empty_selector(&inner.selector) {
                Translated::exact(json!({ field: { "$elemMatch": inner.selector } }))
            } else {
                Translated::loose(json!({ field: { "$exists": true } }))
            }
        }

        // JavaScript, Erlang and Rust regular expressions are three different
        // languages; only existence is pushed down.
        FieldCond::Regex { .. } | FieldCond::Mod { .. } => {
            Translated::loose(json!({ field: { "$exists": true } }))
        }

        FieldCond::All(conds) => {
            let parts: Vec<Translated> =
                conds.iter().map(|c| translate_cond(field, c, policy)).collect();
            let exact = parts.iter().all(|p| p.exact);
            let selectors: Vec<Value> = parts
                .into_iter()
                .map(|p| p.selector)
                .filter(|s| !is_empty_selector(s))
                .collect();
            match selectors.len() {
                0 => Translated { selector: json!({}), exact },
                1 => Translated { selector: selectors.into_iter().next().unwrap(), exact },
                _ => Translated { selector: json!({ "$and": selectors }), exact },
            }
        }

        FieldCond::Not(_) => Translated::scan(),
    }
}

fn cond_value(cond: &FieldCond) -> Value {
    match cond {
        FieldCond::Eq(value) => value.clone(),
        _ => Value::Null,
    }
}

fn range(field: &str, op: &str, bound: &Value, policy: Policy) -> Translated {
    match bound {
        // NeDB only compares like with like, and only strings, numbers and
        // dates. A bound of any other type matches nothing at all.
        Value::Bool(_) | Value::Null | Value::Array(_) | Value::Object(_) => {
            Translated::exact(never())
        }

        Value::Number(_) => Translated::loose(json!({
            "$or": [
                { field: { op: bound } },
                { field: { "$elemMatch": { op: bound } } },
            ]
        })),

        Value::String(_) => {
            if policy.string_range_pushdown {
                Translated::loose(json!({
                    "$or": [
                        { field: { op: bound } },
                        { field: { "$elemMatch": { op: bound } } },
                    ]
                }))
            } else {
                Translated::loose(json!({ field: { "$exists": true } }))
            }
        }
    }
}

/// NeDB `{ field: 1 | -1 }` -> Mango `[{ "field": "asc" }]`.
pub fn sort_to_mango(spec: &SortSpec) -> Option<Value> {
    if spec.is_empty() {
        return None;
    }
    let keys: Vec<Value> = spec
        .0
        .iter()
        .map(|(path, direction)| {
            let direction = match direction {
                SortDirection::Asc => "asc",
                SortDirection::Desc => "desc",
            };
            json!({ path.dotted(): direction })
        })
        .collect();
    Some(Value::Array(keys))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::matcher;
    use serde_json::json;

    fn translate_json(query: Value) -> Translated {
        translate(&Query::parse(&query).unwrap(), Policy { string_range_pushdown: true })
    }

    #[test]
    fn empty_query_translates_to_empty_selector() {
        let translated = translate_json(json!({}));
        assert_eq!(translated.selector, json!({}));
        assert!(translated.exact);
    }

    #[test]
    fn equality_also_offers_element_matching() {
        let translated = translate_json(json!({ "a": 1 }));
        assert!(translated.exact);
        let branches = translated.selector["$or"].as_array().unwrap();
        assert_eq!(branches.len(), 2);
        assert_eq!(branches[0], json!({ "a": { "$eq": 1 } }));
        assert_eq!(branches[1], json!({ "a": { "$elemMatch": { "$eq": 1 } } }));
    }

    #[test]
    fn ne_is_never_pushed_down() {
        let translated = translate_json(json!({ "a": { "$ne": 1 } }));
        assert_eq!(translated.selector, json!({}));
        assert!(!translated.exact, "must be post-filtered");
    }

    #[test]
    fn incomparable_bounds_match_nothing() {
        // NeDB's `areComparable` rejects booleans outright, so this is exact.
        let translated = translate_json(json!({ "a": { "$lt": true } }));
        assert!(translated.exact);
        assert_eq!(translated.selector, never());
    }

    #[test]
    fn numeric_ranges_are_pushed_but_re_checked() {
        let translated = translate_json(json!({ "a": { "$gt": 5 } }));
        assert!(!translated.exact, "couchdb collation admits nulls and booleans");
        assert!(translated.selector["$or"].is_array());
    }

    #[test]
    fn strict_string_policy_falls_back_to_existence() {
        let query = Query::parse(&json!({ "a": { "$gt": "m" } })).unwrap();
        let strict = translate(&query, Policy { string_range_pushdown: false });
        assert_eq!(strict.selector, json!({ "a": { "$exists": true } }));
        assert!(!strict.exact);
    }

    #[test]
    fn dotted_paths_prune_only_on_the_root() {
        let translated = translate_json(json!({ "a.b.c": 1 }));
        assert_eq!(translated.selector, json!({ "a": { "$exists": true } }));
        assert!(!translated.exact);
    }

    #[test]
    fn dotted_paths_with_absence_tolerant_conditions_cannot_prune() {
        let translated = translate_json(json!({ "a.b": { "$ne": 1 } }));
        assert_eq!(translated.selector, json!({}));
        assert!(!translated.exact);
    }

    #[test]
    fn negation_is_never_pushed_down() {
        let translated = translate_json(json!({ "$not": { "a": 1 } }));
        assert_eq!(translated.selector, json!({}));
        assert!(!translated.exact);
    }

    #[test]
    fn disjunction_is_as_wide_as_its_widest_branch() {
        let translated = translate_json(json!({ "$or": [{ "a": 1 }, { "b": { "$ne": 2 } }] }));
        assert_eq!(translated.selector, json!({}), "a scanning branch widens the whole $or");
        assert!(!translated.exact);
    }

    #[test]
    fn conjunction_keeps_the_narrow_branch() {
        let translated = translate_json(json!({ "a": 1, "b": { "$ne": 2 } }));
        // The `$ne` contributes nothing, but the equality still prunes.
        assert!(translated.selector["$or"].is_array() || translated.selector["$and"].is_array());
        assert!(!translated.exact);
    }

    #[test]
    fn sort_translation() {
        let spec = SortSpec::parse(&json!({ "createdAt": -1 })).unwrap();
        assert_eq!(sort_to_mango(&spec).unwrap(), json!([{ "createdAt": "desc" }]));
        assert!(sort_to_mango(&SortSpec::default()).is_none());
    }

    /// The property that makes the whole design safe: anything the exact
    /// matcher accepts, the translated selector must also accept. Checked here
    /// against a hand-built model of Mango's semantics for the cases where the
    /// two are supposed to agree.
    #[test]
    fn translation_never_excludes_a_matching_document() {
        let docs = vec![
            json!({ "_id": "1", "a": 1 }),
            json!({ "_id": "2", "a": [1, 5] }),
            json!({ "_id": "3", "a": null }),
            json!({ "_id": "4", "b": 2 }),
            json!({ "_id": "5", "a": "text" }),
            json!({ "_id": "6", "a": { "b": 1 } }),
        ];
        let queries = vec![
            json!({ "a": 1 }),
            json!({ "a": { "$gt": 0 } }),
            json!({ "a": { "$ne": 1 } }),
            json!({ "a": { "$exists": true } }),
            json!({ "a": { "$in": [1, "text"] } }),
        ];

        for raw in queries {
            let query = Query::parse(&raw).unwrap();
            let translated = translate(&query, Policy { string_range_pushdown: true });
            for doc in &docs {
                if matcher::matches(doc, &query) {
                    assert!(
                        selector_admits(&translated.selector, doc),
                        "selector {} wrongly excluded {} for query {}",
                        translated.selector,
                        doc,
                        raw
                    );
                }
            }
        }
    }

    /// A conservative model of Mango selector evaluation, used only by the
    /// soundness test above. It deliberately does *not* do array-element
    /// matching for implicit equality, mirroring CouchDB.
    fn selector_admits(selector: &Value, doc: &Value) -> bool {
        let Some(object) = selector.as_object() else { return true };
        if object.is_empty() {
            return true;
        }
        object.iter().all(|(key, condition)| match key.as_str() {
            "$and" => condition
                .as_array()
                .map(|b| b.iter().all(|s| selector_admits(s, doc)))
                .unwrap_or(true),
            "$or" => condition
                .as_array()
                .map(|b| b.iter().any(|s| selector_admits(s, doc)))
                .unwrap_or(true),
            field => {
                let value = doc.get(field);
                let Some(ops) = condition.as_object() else {
                    return value == Some(condition);
                };
                ops.iter().all(|(op, operand)| match op.as_str() {
                    "$eq" => value == Some(operand),
                    "$exists" => value.is_some() == operand.as_bool().unwrap_or(true),
                    "$in" => operand
                        .as_array()
                        .map(|items| value.is_some_and(|v| items.contains(v)))
                        .unwrap_or(false),
                    "$elemMatch" => value
                        .and_then(Value::as_array)
                        .map(|items| {
                            items.iter().any(|item| {
                                selector_admits(&json!({ "_v": operand }), &json!({ "_v": item }))
                            })
                        })
                        .unwrap_or(false),
                    "$lt" | "$lte" | "$gt" | "$gte" => {
                        // CouchDB collation: null and booleans sort below
                        // numbers, which sort below strings.
                        let Some(value) = value else { return false };
                        let rank = |v: &Value| match v {
                            Value::Null => 0,
                            Value::Bool(_) => 1,
                            Value::Number(_) => 2,
                            Value::String(_) => 3,
                            Value::Array(_) => 4,
                            Value::Object(_) => 5,
                        };
                        let ordering = if rank(value) != rank(operand) {
                            rank(value).cmp(&rank(operand))
                        } else {
                            match (value, operand) {
                                (Value::Number(x), Value::Number(y)) => x
                                    .as_f64()
                                    .partial_cmp(&y.as_f64())
                                    .unwrap_or(std::cmp::Ordering::Equal),
                                (Value::String(x), Value::String(y)) => x.cmp(y),
                                _ => std::cmp::Ordering::Equal,
                            }
                        };
                        match op.as_str() {
                            "$lt" => ordering.is_lt(),
                            "$lte" => ordering.is_le(),
                            "$gt" => ordering.is_gt(),
                            _ => ordering.is_ge(),
                        }
                    }
                    _ => true,
                })
            }
        })
    }
}
