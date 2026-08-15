//! NeDB update operators, applied in-process.
//!
//! CouchDB has no update operators at all -- every write is a whole-document
//! PUT -- so `$set`, `$push`, `$pull` and friends have to be evaluated here
//! and the resulting document written back. The store wraps this in a
//! read-modify-write with bounded retry on `409 Conflict`.
//!
//! This is the one place where the port cannot be behaviour-preserving under
//! concurrency: NeDB executed modifiers under a single-threaded lock, so two
//! concurrent `$push`es to the same document could not interleave. Here the
//! losing writer retries against the winner's document, which yields the same
//! outcome for commutative modifiers ($push, $inc, $addToSet) and last-writer-
//! wins for $set. Callers that need stronger guarantees can pass an explicit
//! `_rev`.

use serde_json::{Map, Value, json};

use super::matcher;
use super::{Query, QueryError, QueryResult};

/// Does this update document use modifiers, or is it a full replacement?
pub fn is_modifier_update(update: &Value) -> bool {
    update
        .as_object()
        .map(|o| o.keys().any(|k| k.starts_with('$')))
        .unwrap_or(false)
}

/// Applies a NeDB update document to `doc`, returning the new document.
pub fn apply(doc: &Map<String, Value>, update: &Value) -> QueryResult<Map<String, Value>> {
    let Some(operations) = update.as_object() else {
        return Err(QueryError::BadOperand("update".into(), "an object".into()));
    };

    if !is_modifier_update(update) {
        // Full replacement. NeDB preserves `_id`; CouchDB additionally needs
        // `_rev` to survive so the write targets the right revision.
        let mut replacement = operations.clone();
        for preserved in ["_id", "_rev"] {
            if let Some(value) = doc.get(preserved) {
                replacement.insert(preserved.to_string(), value.clone());
            }
        }
        return Ok(replacement);
    }

    // NeDB rejects mixing modifiers with plain fields.
    if operations.keys().any(|k| !k.starts_with('$')) {
        return Err(QueryError::BadOperand(
            "update".into(),
            "either all modifiers or no modifiers".into(),
        ));
    }

    let mut result = doc.clone();
    for (operator, operand) in operations {
        let Some(fields) = operand.as_object() else {
            return Err(QueryError::BadOperand(operator.clone(), "an object".into()));
        };
        for (path, argument) in fields {
            let segments: Vec<String> = path.split('.').map(str::to_string).collect();
            match operator.as_str() {
                "$set" => set_path(&mut result, &segments, argument.clone()),
                "$unset" => unset_path(&mut result, &segments),
                "$inc" => inc_path(&mut result, &segments, argument)?,
                "$min" => bound_path(&mut result, &segments, argument, true),
                "$max" => bound_path(&mut result, &segments, argument, false),
                "$push" => push_path(&mut result, &segments, argument)?,
                "$addToSet" => add_to_set_path(&mut result, &segments, argument)?,
                "$pop" => pop_path(&mut result, &segments, argument),
                "$pull" => pull_path(&mut result, &segments, argument)?,
                other => return Err(QueryError::UnsupportedOperator(other.to_string())),
            }
        }
    }

    Ok(result)
}

// ---------------------------------------------------------------------------
// Dotted path helpers
// ---------------------------------------------------------------------------

fn get_path<'a>(doc: &'a Map<String, Value>, path: &[String]) -> Option<&'a Value> {
    let mut current = doc.get(&path[0])?;
    for segment in &path[1..] {
        current = match current {
            Value::Object(map) => map.get(segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

/// Creates intermediate objects as needed, matching NeDB's behaviour of
/// materialising the path on `$set`.
fn path_slot<'a>(doc: &'a mut Map<String, Value>, path: &[String]) -> Option<&'a mut Value> {
    if path.len() == 1 {
        return Some(
            doc.entry(path[0].clone()).or_insert(Value::Null),
        );
    }

    let head = doc.entry(path[0].clone()).or_insert_with(|| json!({}));
    let mut current = head;
    for segment in &path[1..path.len() - 1] {
        if !current.is_object() {
            *current = json!({});
        }
        current = current
            .as_object_mut()
            .expect("just ensured object")
            .entry(segment.clone())
            .or_insert_with(|| json!({}));
    }
    if !current.is_object() {
        *current = json!({});
    }
    Some(
        current
            .as_object_mut()
            .expect("just ensured object")
            .entry(path[path.len() - 1].clone())
            .or_insert(Value::Null),
    )
}

fn set_path(doc: &mut Map<String, Value>, path: &[String], value: Value) {
    if let Some(slot) = path_slot(doc, path) {
        *slot = value;
    }
}

fn unset_path(doc: &mut Map<String, Value>, path: &[String]) {
    if path.len() == 1 {
        doc.remove(&path[0]);
        return;
    }
    let Some(mut current) = doc.get_mut(&path[0]) else { return };
    for segment in &path[1..path.len() - 1] {
        current = match current.as_object_mut().and_then(|m| m.get_mut(segment)) {
            Some(next) => next,
            None => return,
        };
    }
    if let Some(map) = current.as_object_mut() {
        map.remove(&path[path.len() - 1]);
    }
}

fn inc_path(doc: &mut Map<String, Value>, path: &[String], argument: &Value) -> QueryResult<()> {
    let delta = argument
        .as_f64()
        .ok_or_else(|| QueryError::BadOperand("$inc".into(), "a number".into()))?;

    let current = get_path(doc, path).cloned();
    let updated = match current {
        // NeDB creates the field when it is absent.
        None | Some(Value::Null) => delta,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0) + delta,
        Some(_) => {
            return Err(QueryError::BadOperand(
                "$inc".into(),
                "a numeric target field".into(),
            ));
        }
    };
    set_path(doc, path, json!(updated));
    Ok(())
}

fn bound_path(doc: &mut Map<String, Value>, path: &[String], argument: &Value, min: bool) {
    let current = get_path(doc, path).cloned();
    let replace = match &current {
        None => true,
        Some(existing) => {
            let ordering = matcher::compare_things(Some(existing), Some(argument));
            if min { ordering.is_gt() } else { ordering.is_lt() }
        }
    };
    if replace {
        set_path(doc, path, argument.clone());
    }
}

/// `$each` unwrapping shared by `$push` and `$addToSet`.
fn each_values(argument: &Value) -> (Vec<Value>, Option<i64>) {
    if let Some(object) = argument.as_object()
        && let Some(Value::Array(items)) = object.get("$each")
    {
        let slice = object.get("$slice").and_then(Value::as_i64);
        return (items.clone(), slice);
    }
    (vec![argument.clone()], None)
}

fn push_path(doc: &mut Map<String, Value>, path: &[String], argument: &Value) -> QueryResult<()> {
    let (values, slice) = each_values(argument);

    let mut array = match get_path(doc, path) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => {
            return Err(QueryError::BadOperand(
                "$push".into(),
                "an array target field".into(),
            ));
        }
    };
    array.extend(values);

    if let Some(slice) = slice {
        array = apply_slice(array, slice);
    }

    set_path(doc, path, Value::Array(array));
    Ok(())
}

fn apply_slice(mut array: Vec<Value>, slice: i64) -> Vec<Value> {
    if slice == 0 {
        return Vec::new();
    }
    if slice > 0 {
        array.truncate(slice as usize);
        array
    } else {
        let keep = (-slice) as usize;
        if array.len() > keep {
            array.split_off(array.len() - keep)
        } else {
            array
        }
    }
}

fn add_to_set_path(
    doc: &mut Map<String, Value>,
    path: &[String],
    argument: &Value,
) -> QueryResult<()> {
    let (values, _) = each_values(argument);

    let mut array = match get_path(doc, path) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => {
            return Err(QueryError::BadOperand(
                "$addToSet".into(),
                "an array target field".into(),
            ));
        }
    };

    for value in values {
        if !array.contains(&value) {
            array.push(value);
        }
    }

    set_path(doc, path, Value::Array(array));
    Ok(())
}

fn pop_path(doc: &mut Map<String, Value>, path: &[String], argument: &Value) {
    let Some(Value::Array(items)) = get_path(doc, path) else { return };
    let mut items = items.clone();
    if items.is_empty() {
        return;
    }
    // NeDB: 1 removes the last element, -1 the first.
    if argument.as_i64().unwrap_or(1) >= 0 {
        items.pop();
    } else {
        items.remove(0);
    }
    set_path(doc, path, Value::Array(items));
}

/// `$pull` removes every element matching a value or a query document. This is
/// what `deleteAdmin.ts` relied on to drop an admin out of `config.admins`.
fn pull_path(doc: &mut Map<String, Value>, path: &[String], argument: &Value) -> QueryResult<()> {
    let Some(Value::Array(items)) = get_path(doc, path) else { return Ok(()) };
    let items = items.clone();

    let predicate: Box<dyn Fn(&Value) -> bool> = if argument.is_object() {
        let query = Query::parse(argument)?;
        Box::new(move |item: &Value| matcher::matches(item, &query))
    } else {
        let expected = argument.clone();
        Box::new(move |item: &Value| *item == expected)
    };

    let retained: Vec<Value> = items.into_iter().filter(|item| !predicate(item)).collect();
    set_path(doc, path, Value::Array(retained));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn doc(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn full_replacement_preserves_id_and_rev() {
        let original = doc(json!({ "_id": "x", "_rev": "1-abc", "a": 1, "b": 2 }));
        let updated = apply(&original, &json!({ "c": 3 })).unwrap();
        assert_eq!(updated["_id"], json!("x"));
        assert_eq!(updated["_rev"], json!("1-abc"));
        assert_eq!(updated["c"], json!(3));
        assert!(!updated.contains_key("a"), "replacement drops old fields");
    }

    #[test]
    fn set_creates_nested_paths() {
        let updated = apply(&doc(json!({})), &json!({ "$set": { "a.b.c": 7 } })).unwrap();
        assert_eq!(updated["a"]["b"]["c"], json!(7));
    }

    #[test]
    fn unset_removes_nested_paths() {
        let original = doc(json!({ "a": { "b": 1, "c": 2 } }));
        let updated = apply(&original, &json!({ "$unset": { "a.b": true } })).unwrap();
        assert!(updated["a"].get("b").is_none());
        assert_eq!(updated["a"]["c"], json!(2));
    }

    #[test]
    fn inc_creates_missing_fields() {
        let updated = apply(&doc(json!({})), &json!({ "$inc": { "n": 5 } })).unwrap();
        assert_eq!(updated["n"], json!(5.0));
        let updated = apply(&updated, &json!({ "$inc": { "n": -2 } })).unwrap();
        assert_eq!(updated["n"], json!(3.0));
    }

    #[test]
    fn inc_rejects_non_numeric_targets() {
        let original = doc(json!({ "n": "text" }));
        assert!(apply(&original, &json!({ "$inc": { "n": 1 } })).is_err());
    }

    #[test]
    fn push_appends_and_creates() {
        // This is exactly what createCollection.ts did to config.collections.
        let updated = apply(&doc(json!({})), &json!({ "$push": { "xs": 1 } })).unwrap();
        assert_eq!(updated["xs"], json!([1]));
        let updated = apply(&updated, &json!({ "$push": { "xs": 2 } })).unwrap();
        assert_eq!(updated["xs"], json!([1, 2]));
    }

    #[test]
    fn push_each_and_slice() {
        let original = doc(json!({ "xs": [1, 2, 3] }));
        let updated = apply(
            &original,
            &json!({ "$push": { "xs": { "$each": [4, 5], "$slice": -3 } } }),
        )
        .unwrap();
        assert_eq!(updated["xs"], json!([3, 4, 5]));
    }

    #[test]
    fn add_to_set_is_idempotent() {
        let original = doc(json!({ "xs": [1, 2] }));
        let updated = apply(&original, &json!({ "$addToSet": { "xs": 2 } })).unwrap();
        assert_eq!(updated["xs"], json!([1, 2]));
        let updated = apply(&updated, &json!({ "$addToSet": { "xs": 3 } })).unwrap();
        assert_eq!(updated["xs"], json!([1, 2, 3]));
    }

    #[test]
    fn pop_from_either_end() {
        let original = doc(json!({ "xs": [1, 2, 3] }));
        assert_eq!(apply(&original, &json!({ "$pop": { "xs": 1 } })).unwrap()["xs"], json!([1, 2]));
        assert_eq!(apply(&original, &json!({ "$pop": { "xs": -1 } })).unwrap()["xs"], json!([2, 3]));
    }

    #[test]
    fn pull_by_query_document() {
        // deleteAdmin.ts: { $pull: { admins: { email: "a@b.c" } } }
        let original = doc(json!({
            "admins": [
                { "email": "a@b.c", "password": "x" },
                { "email": "d@e.f", "password": "y" },
            ]
        }));
        let updated =
            apply(&original, &json!({ "$pull": { "admins": { "email": "a@b.c" } } })).unwrap();
        let admins = updated["admins"].as_array().unwrap();
        assert_eq!(admins.len(), 1);
        assert_eq!(admins[0]["email"], json!("d@e.f"));
    }

    #[test]
    fn pull_by_literal_value() {
        let original = doc(json!({ "xs": [1, 2, 1] }));
        let updated = apply(&original, &json!({ "$pull": { "xs": 1 } })).unwrap();
        assert_eq!(updated["xs"], json!([2]));
    }

    #[test]
    fn min_and_max() {
        let original = doc(json!({ "n": 5 }));
        assert_eq!(apply(&original, &json!({ "$min": { "n": 3 } })).unwrap()["n"], json!(3));
        assert_eq!(apply(&original, &json!({ "$min": { "n": 9 } })).unwrap()["n"], json!(5));
        assert_eq!(apply(&original, &json!({ "$max": { "n": 9 } })).unwrap()["n"], json!(9));
        assert_eq!(apply(&original, &json!({ "$max": { "n": 1 } })).unwrap()["n"], json!(5));
    }

    #[test]
    fn mixing_modifiers_and_plain_fields_is_rejected() {
        let original = doc(json!({ "a": 1 }));
        assert!(apply(&original, &json!({ "$set": { "a": 2 }, "b": 3 })).is_err());
    }

    #[test]
    fn modifier_detection() {
        assert!(is_modifier_update(&json!({ "$set": { "a": 1 } })));
        assert!(!is_modifier_update(&json!({ "a": 1 })));
        assert!(!is_modifier_update(&json!({})));
    }
}
