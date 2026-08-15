//! The NeDB query subset, parsed once into an AST that is then used for two
//! different jobs:
//!
//!   1. [`mango`] translates it into a CouchDB Mango selector for index-backed
//!      pruning on the server.
//!   2. [`matcher`] evaluates it in-process with exact NeDB semantics, which
//!      is what `sift` did for realtime subscriptions in the Bun server.
//!
//! Sharing one AST between the two is deliberate. In the original, the query
//! path (NeDB) and the realtime filter path (`sift`) were separate
//! implementations of "the same" language, which is precisely the kind of
//! thing that silently drifts. Here a subscription filter and a `find` filter
//! cannot disagree, because they are the same parsed value.

pub mod mango;
pub mod matcher;
pub mod update;

use serde_json::{Map, Value};

#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    #[error("unsupported query operator `{0}`")]
    UnsupportedOperator(String),

    #[error("operator `{0}` expects {1}")]
    BadOperand(String, String),

    #[error("query must be a JSON object")]
    NotAnObject,

    #[error("invalid regular expression `{0}`: {1}")]
    BadRegex(String, String),
}

pub type QueryResult<T> = Result<T, QueryError>;

/// A dotted field reference such as `user.address.city`.
///
/// NeDB resolves numeric segments against arrays as indices *and* maps a
/// non-numeric segment over an array of subdocuments, so the path is kept as
/// segments rather than a flat string.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FieldPath(pub Vec<String>);

impl FieldPath {
    pub fn parse(raw: &str) -> Self {
        FieldPath(raw.split('.').map(str::to_string).collect())
    }

    pub fn dotted(&self) -> String {
        self.0.join(".")
    }
}

#[derive(Debug, Clone)]
pub enum Query {
    /// The empty query `{}` -- matches everything.
    All,
    And(Vec<Query>),
    Or(Vec<Query>),
    Not(Box<Query>),
    Field { path: FieldPath, cond: FieldCond },
}

#[derive(Debug, Clone)]
pub enum FieldCond {
    Eq(Value),
    Ne(Value),
    Lt(Value),
    Lte(Value),
    Gt(Value),
    Gte(Value),
    In(Vec<Value>),
    Nin(Vec<Value>),
    Exists(bool),
    Regex { pattern: String, flags: String },
    Size(u64),
    ElemMatch(Box<Query>),
    Mod { divisor: f64, remainder: f64 },
    /// Every condition must hold, as in `{ age: { $gt: 18, $lt: 65 } }`.
    All(Vec<FieldCond>),
    Not(Box<FieldCond>),
}

impl Query {
    /// Parses a NeDB query document.
    pub fn parse(value: &Value) -> QueryResult<Query> {
        let object = value.as_object().ok_or(QueryError::NotAnObject)?;
        Self::parse_object(object)
    }

    pub fn parse_object(object: &Map<String, Value>) -> QueryResult<Query> {
        if object.is_empty() {
            return Ok(Query::All);
        }

        let mut clauses = Vec::new();

        for (key, value) in object {
            match key.as_str() {
                "$and" => clauses.push(Query::And(Self::parse_branch_list("$and", value)?)),
                "$or" => clauses.push(Query::Or(Self::parse_branch_list("$or", value)?)),
                "$nor" => {
                    let branches = Self::parse_branch_list("$nor", value)?;
                    clauses.push(Query::Not(Box::new(Query::Or(branches))));
                }
                "$not" => clauses.push(Query::Not(Box::new(Query::parse(value)?))),
                // NeDB supports `$where` with a JavaScript predicate. There is
                // no faithful equivalent without shipping a JS engine, and
                // nothing in the codebase or SDK uses it, so it is rejected
                // loudly rather than silently ignored.
                "$where" => return Err(QueryError::UnsupportedOperator("$where".into())),
                other if other.starts_with('$') => {
                    return Err(QueryError::UnsupportedOperator(other.to_string()));
                }
                field => {
                    let path = FieldPath::parse(field);
                    let cond = FieldCond::parse(value)?;
                    clauses.push(Query::Field { path, cond });
                }
            }
        }

        Ok(if clauses.len() == 1 {
            clauses.pop().expect("length checked")
        } else {
            Query::And(clauses)
        })
    }

    fn parse_branch_list(op: &str, value: &Value) -> QueryResult<Vec<Query>> {
        let array = value
            .as_array()
            .ok_or_else(|| QueryError::BadOperand(op.into(), "an array of queries".into()))?;
        array.iter().map(Query::parse).collect()
    }
}

impl FieldCond {
    /// A field's value in a query is either a literal (equality) or a document
    /// of operators. NeDB distinguishes the two by looking for a leading `$`
    /// on the first key.
    pub fn parse(value: &Value) -> QueryResult<FieldCond> {
        let Some(object) = value.as_object() else {
            return Ok(FieldCond::Eq(value.clone()));
        };

        let is_operator_doc = object.keys().any(|k| k.starts_with('$'));
        if !is_operator_doc {
            return Ok(FieldCond::Eq(value.clone()));
        }

        let mut conds = Vec::new();
        for (key, operand) in object {
            let cond = match key.as_str() {
                "$eq" => FieldCond::Eq(operand.clone()),
                "$ne" => FieldCond::Ne(operand.clone()),
                "$lt" => FieldCond::Lt(operand.clone()),
                "$lte" => FieldCond::Lte(operand.clone()),
                "$gt" => FieldCond::Gt(operand.clone()),
                "$gte" => FieldCond::Gte(operand.clone()),
                "$in" => FieldCond::In(Self::operand_array("$in", operand)?),
                "$nin" => FieldCond::Nin(Self::operand_array("$nin", operand)?),
                "$exists" => FieldCond::Exists(truthy(operand)),
                "$size" => FieldCond::Size(operand.as_u64().ok_or_else(|| {
                    QueryError::BadOperand("$size".into(), "a non-negative integer".into())
                })?),
                "$elemMatch" => FieldCond::ElemMatch(Box::new(Query::parse(operand)?)),
                "$not" => FieldCond::Not(Box::new(FieldCond::parse(operand)?)),
                "$regex" => Self::parse_regex(operand)?,
                "$mod" => {
                    let pair = operand.as_array().filter(|a| a.len() == 2).ok_or_else(|| {
                        QueryError::BadOperand("$mod".into(), "a [divisor, remainder] pair".into())
                    })?;
                    FieldCond::Mod {
                        divisor: pair[0].as_f64().unwrap_or(0.0),
                        remainder: pair[1].as_f64().unwrap_or(0.0),
                    }
                }
                // `$options` is consumed by `$regex`; skip it here.
                "$options" => continue,
                other => return Err(QueryError::UnsupportedOperator(other.to_string())),
            };
            conds.push(cond);
        }

        // Re-attach `$options` to a sibling `$regex`, matching Mongo/NeDB.
        if let Some(Value::String(flags)) = object.get("$options") {
            for cond in &mut conds {
                if let FieldCond::Regex { flags: existing, .. } = cond
                    && existing.is_empty()
                {
                    *existing = flags.clone();
                }
            }
        }

        Ok(if conds.len() == 1 {
            conds.pop().expect("length checked")
        } else {
            FieldCond::All(conds)
        })
    }

    fn parse_regex(operand: &Value) -> QueryResult<FieldCond> {
        match operand {
            Value::String(pattern) => Ok(FieldCond::Regex {
                pattern: pattern.clone(),
                flags: String::new(),
            }),
            // `{$regex: {source, flags}}` is how a JavaScript RegExp survives
            // a JSON round trip through the SDK.
            Value::Object(map) => {
                let pattern = map
                    .get("source")
                    .or_else(|| map.get("$regex"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        QueryError::BadOperand("$regex".into(), "a pattern string".into())
                    })?;
                let flags = map
                    .get("flags")
                    .or_else(|| map.get("$options"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                Ok(FieldCond::Regex {
                    pattern: pattern.to_string(),
                    flags: flags.to_string(),
                })
            }
            _ => Err(QueryError::BadOperand("$regex".into(), "a pattern string".into())),
        }
    }

    fn operand_array(op: &str, operand: &Value) -> QueryResult<Vec<Value>> {
        operand
            .as_array()
            .cloned()
            .ok_or_else(|| QueryError::BadOperand(op.into(), "an array".into()))
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Bool(b) => *b,
        Value::Null => false,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

// ---------------------------------------------------------------------------
// Sorting
// ---------------------------------------------------------------------------

/// NeDB sort documents are `{ field: 1 | -1 }`. Insertion order matters for
/// multi-key sorts, which `serde_json`'s map preserves only with the
/// `preserve_order` feature -- so the spec is captured as an ordered vector at
/// parse time instead of relying on that.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SortSpec(pub Vec<(FieldPath, SortDirection)>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDirection {
    Asc,
    Desc,
}

impl SortSpec {
    pub fn parse(value: &Value) -> QueryResult<SortSpec> {
        let Some(object) = value.as_object() else {
            return Ok(SortSpec::default());
        };
        let mut keys = Vec::new();
        for (field, direction) in object {
            let direction = match direction.as_i64().unwrap_or(1) {
                d if d < 0 => SortDirection::Desc,
                _ => SortDirection::Asc,
            };
            keys.push((FieldPath::parse(field), direction));
        }
        Ok(SortSpec(keys))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn empty_query_is_all() {
        assert!(matches!(Query::parse(&json!({})).unwrap(), Query::All));
    }

    #[test]
    fn bare_value_is_equality() {
        let query = Query::parse(&json!({ "name": "ada" })).unwrap();
        match query {
            Query::Field { path, cond: FieldCond::Eq(v) } => {
                assert_eq!(path.dotted(), "name");
                assert_eq!(v, json!("ada"));
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn nested_object_without_dollar_keys_is_equality() {
        // `{ infos: { name: "nedb" } }` compares the whole subdocument rather
        // than being read as an operator document.
        let query = Query::parse(&json!({ "infos": { "name": "nedb" } })).unwrap();
        assert!(matches!(query, Query::Field { cond: FieldCond::Eq(_), .. }));
    }

    #[test]
    fn multiple_operators_on_one_field_are_conjunctive() {
        let query = Query::parse(&json!({ "age": { "$gt": 18, "$lt": 65 } })).unwrap();
        match query {
            Query::Field { cond: FieldCond::All(conds), .. } => assert_eq!(conds.len(), 2),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn multiple_fields_become_a_conjunction() {
        let query = Query::parse(&json!({ "a": 1, "b": 2 })).unwrap();
        match query {
            Query::And(branches) => assert_eq!(branches.len(), 2),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn dotted_paths_split_into_segments() {
        let query = Query::parse(&json!({ "a.b.c": 1 })).unwrap();
        match query {
            Query::Field { path, .. } => assert_eq!(path.0, vec!["a", "b", "c"]),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn where_is_rejected_rather_than_ignored() {
        let err = Query::parse(&json!({ "$where": "this.a === 1" })).unwrap_err();
        assert!(matches!(err, QueryError::UnsupportedOperator(op) if op == "$where"));
    }

    #[test]
    fn regex_options_attach_to_sibling_regex() {
        let query = Query::parse(&json!({ "n": { "$regex": "ab", "$options": "i" } })).unwrap();
        match query {
            Query::Field { cond: FieldCond::Regex { flags, .. }, .. } => assert_eq!(flags, "i"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn sort_preserves_key_order() {
        let spec = SortSpec::parse(&json!({ "a": 1, "b": -1 })).unwrap();
        assert_eq!(spec.0.len(), 2);
        assert_eq!(spec.0[0].1, SortDirection::Asc);
        assert_eq!(spec.0[1].1, SortDirection::Desc);
    }
}
