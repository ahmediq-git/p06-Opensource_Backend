//! The permission rules DSL, ported from `utils/rules/constructRulesMemoryObject.ts`.
//!
//! A rule specification has two halves, both stored in the single document in
//! the `rules` collection:
//!
//! ```text
//! userRules:         { <collection>: { <ruleNumber>: [ <condition>..., <permissions> ] } }
//! defaultRuleObject: { <collection>: <permissions> }
//! ```
//!
//! A condition is a 4-tuple `[key, operator, value, logic]`, and the last
//! element of a rule is the permission map it grants. Rules are evaluated in
//! order against a user's `user_metadata`; the first rule that evaluates true
//! wins, and if none do, the collection's default permissions apply.
//!
//! The evaluation order is idiosyncratic and is reproduced exactly, quirks
//! included:
//!
//! * `ruleResult` starts `false`, and the first condition is combined with it
//!   using `||` regardless of the declared logic operator.
//! * The logic operator (`and`/`or`) attached to condition *i* governs how
//!   condition *i+1* is combined -- it points forwards, not backwards.
//! * If any condition references a key absent from the metadata, the entire
//!   rule is skipped (not failed), and evaluation moves to the next rule.
//! * `in`/`not in` read backwards -- `[key, 'in', value]` asks whether
//!   `metadata[value]` contains `key` -- and *overwrite* the accumulated
//!   result with `false` when the target is missing or is not an array,
//!   rather than combining with it.
//! * Comparisons use JavaScript's `===` and relational operators, so arrays
//!   and objects are never `===` equal, and `>`/`<` coerce mixed operands
//!   through `ToNumber`.
//!
//! One deliberate deviation: the original throws a `TypeError` when a user has
//! no `user_metadata` at all (`'' in undefined`), which surfaces as a 401 from
//! `/api/auth/user/create` once any collection exists. Absent metadata is
//! treated as `{}` here, which makes the rule skip and fall through to the
//! defaults. No successful path changes.

pub mod cache;

use serde_json::{Map, Value, json};

/// The six permissions a rule can grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    CreateCollection,
    DeleteCollection,
    CreateRecord,
    ReadRecord,
    UpdateRecord,
    DeleteRecord,
}

impl Action {
    pub fn as_key(&self) -> &'static str {
        match self {
            Action::CreateCollection => "createCollection",
            Action::DeleteCollection => "deleteCollection",
            Action::CreateRecord => "createRecord",
            Action::ReadRecord => "readRecord",
            Action::UpdateRecord => "updateRecord",
            Action::DeleteRecord => "deleteRecord",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RulesSpec {
    pub user_rules: Map<String, Value>,
    pub default_rule_object: Map<String, Value>,
}

impl RulesSpec {
    pub fn from_document(document: &Map<String, Value>) -> Self {
        let object = |key: &str| {
            document
                .get(key)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default()
        };
        Self {
            user_rules: object("userRules"),
            default_rule_object: object("defaultRuleObject"),
        }
    }

    pub fn to_document(&self) -> Map<String, Value> {
        let mut document = Map::new();
        document.insert("userRules".into(), Value::Object(self.user_rules.clone()));
        document.insert(
            "defaultRuleObject".into(),
            Value::Object(self.default_rule_object.clone()),
        );
        document
    }

    /// The permission block a newly created collection gets, from
    /// `collections.post("/create")`.
    pub fn default_permissions_for_new_collection() -> Value {
        json!({
            "createCollection": true,
            "deleteCollection": true,
            "createRecord": true,
            "readRecord": true,
            "updateRecord": true,
            "deleteRecord": true,
        })
    }

    /// The seed user rule written alongside it.
    pub fn seed_user_rule() -> Value {
        json!({
            "1": [
                ["", "eq", "", "None"],
                Self::default_permissions_for_new_collection(),
            ]
        })
    }
}

/// `constructRulesMemoryObject` -- the per-user permission matrix.
pub fn construct_rules_memory_object(
    auth_metadata: &Value,
    spec: &RulesSpec,
) -> Map<String, Value> {
    if spec.user_rules.is_empty() {
        return Map::new();
    }

    // See the module docs: absent metadata is `{}` rather than a TypeError.
    let metadata = auth_metadata.as_object().cloned().unwrap_or_default();

    let mut memory = Map::new();
    for collection in spec.user_rules.keys() {
        memory.insert(
            collection.clone(),
            collection_permissions(&metadata, collection, spec),
        );
    }
    memory
}

fn collection_permissions(
    metadata: &Map<String, Value>,
    collection: &str,
    spec: &RulesSpec,
) -> Value {
    let Some(rules_for_collection) = spec.user_rules.get(collection).and_then(Value::as_object)
    else {
        // The collection has no rules at all.
        return json!({});
    };

    // `for (const ruleNumber in rulesForCollection)` iterates in JavaScript's
    // property order: integer-like keys ascending, then insertion order. Rule
    // numbers are integer-like strings in practice, so they are sorted
    // numerically here to match.
    let mut rule_numbers: Vec<&String> = rules_for_collection.keys().collect();
    rule_numbers.sort_by_key(|key| key.parse::<i64>().unwrap_or(i64::MAX));

    for rule_number in rule_numbers {
        let Some(rule) = rules_for_collection.get(rule_number).and_then(Value::as_array) else {
            continue;
        };
        if rule.is_empty() {
            continue;
        }

        let mut skip_rule = false;
        let mut rule_result = false;
        let mut logic_to_next = String::from("none");

        // The final element is the permission map, not a condition.
        for (index, condition) in rule[..rule.len() - 1].iter().enumerate() {
            let Some(parts) = condition.as_array() else {
                skip_rule = true;
                break;
            };

            let key = parts.first().cloned().unwrap_or(Value::Null);
            let operator = parts.get(1).and_then(Value::as_str).unwrap_or("");
            let value = parts.get(2).cloned().unwrap_or(Value::Null);
            let logic = parts.get(3).and_then(Value::as_str).unwrap_or("none");

            let key_name = as_property_name(&key);
            let value_name = as_property_name(&value);

            // The guard: either the key is a metadata property, or -- for the
            // reversed `in`/`not in` operators -- the value is.
            let key_present = metadata.contains_key(&key_name);
            let value_present_for_in =
                metadata.contains_key(&value_name) && (operator == "in" || operator == "not in");

            if !(key_present || value_present_for_in) {
                skip_rule = true;
                break;
            }

            let left = metadata.get(&key_name).cloned().unwrap_or(Value::Null);

            match operator {
                "eq" => {
                    let outcome = strict_equals(&left, &value);
                    rule_result = combine(index, rule_result, outcome, &logic_to_next);
                }
                "neq" => {
                    let outcome = !strict_equals(&left, &value);
                    rule_result = combine(index, rule_result, outcome, &logic_to_next);
                }
                "in" | "not in" => {
                    // Reversed: does metadata[value] contain key?
                    match metadata.get(&value_name) {
                        Some(Value::Array(items)) => {
                            let contains = items.iter().any(|item| same_value_zero(item, &key));
                            let outcome = if operator == "in" { contains } else { !contains };
                            rule_result = combine(index, rule_result, outcome, &logic_to_next);
                        }
                        // Overwrites rather than combines -- faithful to the
                        // original's `ruleResult = false`.
                        _ => rule_result = false,
                    }
                }
                ">" | "<" | ">=" | "<=" => {
                    let outcome = js_relational(&left, &value, operator);
                    rule_result = combine(index, rule_result, outcome, &logic_to_next);
                }
                // Unknown operators fall through without touching the result,
                // exactly as the original's `default: break`.
                _ => {}
            }

            logic_to_next = logic.to_string();
        }

        if skip_rule {
            continue;
        }
        if rule_result {
            return rule.last().cloned().unwrap_or_else(|| json!({}));
        }
    }

    // No rule matched: the collection's default permissions, or `undefined`
    // (rendered as null) if the collection has no defaults.
    spec.default_rule_object
        .get(collection)
        .cloned()
        .unwrap_or(Value::Null)
}

/// The first condition is OR-ed with the initial `false`; later conditions use
/// the logic operator carried forward from the previous condition.
fn combine(index: usize, accumulated: bool, outcome: bool, logic_to_next: &str) -> bool {
    if index == 0 {
        accumulated || outcome
    } else if logic_to_next == "and" {
        accumulated && outcome
    } else {
        accumulated || outcome
    }
}

/// A property name as JavaScript would coerce it for the `in` operator.
fn as_property_name(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// JavaScript `===`. Arrays and objects compare by reference, so two distinct
/// structures are never equal -- a JSON round trip guarantees they are
/// distinct, so this is always false for them.
fn strict_equals(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::String(x), Value::String(y)) => x == y,
        _ => false,
    }
}

/// `Array.prototype.includes` uses SameValueZero, which differs from `===`
/// only for NaN -- not representable in JSON, so this matches `strict_equals`.
fn same_value_zero(a: &Value, b: &Value) -> bool {
    strict_equals(a, b)
}

/// JavaScript relational operators: string-string comparisons are
/// lexicographic, everything else goes through `ToNumber`, and any `NaN`
/// operand makes the comparison false.
fn js_relational(left: &Value, right: &Value, operator: &str) -> bool {
    if let (Value::String(a), Value::String(b)) = (left, right) {
        return match operator {
            ">" => a > b,
            "<" => a < b,
            ">=" => a >= b,
            _ => a <= b,
        };
    }

    let (Some(a), Some(b)) = (to_number(left), to_number(right)) else {
        return false; // NaN makes every relational comparison false
    };

    match operator {
        ">" => a > b,
        "<" => a < b,
        ">=" => a >= b,
        _ => a <= b,
    }
}

/// JavaScript `ToNumber`, returning `None` for `NaN`.
fn to_number(value: &Value) -> Option<f64> {
    match value {
        Value::Null => Some(0.0),
        Value::Bool(true) => Some(1.0),
        Value::Bool(false) => Some(0.0),
        Value::Number(n) => n.as_f64(),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Some(0.0)
            } else {
                trimmed.parse::<f64>().ok()
            }
        }
        // `[] -> 0`, `[5] -> 5`, anything longer -> NaN
        Value::Array(items) => match items.len() {
            0 => Some(0.0),
            1 => to_number(&items[0]),
            _ => None,
        },
        Value::Object(_) => None,
    }
}

/// `checkPermissions` -- absent permissions deny.
pub fn check_permission(memory: &Map<String, Value>, collection: &str, action: Action) -> bool {
    memory
        .get(collection)
        .and_then(|permissions| permissions.get(action.as_key()))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(user_rules: Value, defaults: Value) -> RulesSpec {
        RulesSpec {
            user_rules: user_rules.as_object().unwrap().clone(),
            default_rule_object: defaults.as_object().unwrap().clone(),
        }
    }

    fn all_true() -> Value {
        RulesSpec::default_permissions_for_new_collection()
    }

    fn none_true() -> Value {
        json!({
            "createCollection": false, "deleteCollection": false,
            "createRecord": false, "readRecord": false,
            "updateRecord": false, "deleteRecord": false,
        })
    }

    #[test]
    fn empty_rules_produce_an_empty_matrix() {
        let spec = RulesSpec::default();
        let memory = construct_rules_memory_object(&json!({ "role": "admin" }), &spec);
        assert!(memory.is_empty());
    }

    #[test]
    fn a_matching_rule_grants_its_permissions() {
        let spec = spec(
            json!({ "posts": { "1": [["role", "eq", "editor", "None"], all_true()] } }),
            json!({ "posts": none_true() }),
        );
        let memory = construct_rules_memory_object(&json!({ "role": "editor" }), &spec);
        assert!(check_permission(&memory, "posts", Action::CreateRecord));
    }

    #[test]
    fn a_non_matching_rule_falls_through_to_defaults() {
        let spec = spec(
            json!({ "posts": { "1": [["role", "eq", "editor", "None"], all_true()] } }),
            json!({ "posts": none_true() }),
        );
        let memory = construct_rules_memory_object(&json!({ "role": "reader" }), &spec);
        assert!(!check_permission(&memory, "posts", Action::CreateRecord));
    }

    #[test]
    fn a_rule_referencing_an_unknown_key_is_skipped_not_failed() {
        // Two rules: the first mentions a key the user does not have and must
        // be skipped entirely; the second must still be evaluated.
        let spec = spec(
            json!({ "posts": {
                "1": [["department", "eq", "eng", "None"], none_true()],
                "2": [["role", "eq", "editor", "None"], all_true()],
            }}),
            json!({ "posts": none_true() }),
        );
        let memory = construct_rules_memory_object(&json!({ "role": "editor" }), &spec);
        assert!(check_permission(&memory, "posts", Action::CreateRecord));
    }

    #[test]
    fn the_seed_rule_from_collection_creation_is_skipped() {
        // `createCollection` writes [["", "eq", "", "None"], perms]. The empty
        // key is not a metadata property, so the rule is skipped and the
        // defaults apply -- which is why new collections behave as their
        // defaults say rather than always granting everything.
        let spec = spec(
            json!({ "posts": RulesSpec::seed_user_rule() }),
            json!({ "posts": none_true() }),
        );
        let memory = construct_rules_memory_object(&json!({ "role": "editor" }), &spec);
        assert!(!check_permission(&memory, "posts", Action::ReadRecord));
    }

    #[test]
    fn logic_operator_points_forwards() {
        // [role eq editor AND] [level > 5] -- the `and` on the *first*
        // condition governs how the second is combined.
        let rules = json!({ "posts": { "1": [
            ["role", "eq", "editor", "and"],
            ["level", ">", 5, "None"],
            all_true(),
        ]}});
        let spec = spec(rules, json!({ "posts": none_true() }));

        let granted = construct_rules_memory_object(&json!({ "role": "editor", "level": 9 }), &spec);
        assert!(check_permission(&granted, "posts", Action::CreateRecord));

        let denied = construct_rules_memory_object(&json!({ "role": "editor", "level": 1 }), &spec);
        assert!(!check_permission(&denied, "posts", Action::CreateRecord));
    }

    #[test]
    fn or_logic_between_conditions() {
        let rules = json!({ "posts": { "1": [
            ["role", "eq", "editor", "or"],
            ["level", ">", 5, "None"],
            all_true(),
        ]}});
        let spec = spec(rules, json!({ "posts": none_true() }));
        let memory = construct_rules_memory_object(&json!({ "role": "reader", "level": 9 }), &spec);
        assert!(check_permission(&memory, "posts", Action::CreateRecord));
    }

    #[test]
    fn in_operator_reads_backwards() {
        // ["admin", "in", "groups"] asks whether metadata.groups contains
        // "admin" -- key and value are swapped relative to every other operator.
        let rules = json!({ "posts": { "1": [["admin", "in", "groups", "None"], all_true()] } });
        let spec = spec(rules, json!({ "posts": none_true() }));

        let granted = construct_rules_memory_object(
            &json!({ "groups": ["admin", "staff"] }),
            &spec,
        );
        assert!(check_permission(&granted, "posts", Action::DeleteRecord));

        let denied = construct_rules_memory_object(&json!({ "groups": ["staff"] }), &spec);
        assert!(!check_permission(&denied, "posts", Action::DeleteRecord));
    }

    #[test]
    fn not_in_operator() {
        let rules = json!({ "posts": { "1": [["banned", "not in", "groups", "None"], all_true()] } });
        let spec = spec(rules, json!({ "posts": none_true() }));
        let memory = construct_rules_memory_object(&json!({ "groups": ["staff"] }), &spec);
        assert!(check_permission(&memory, "posts", Action::ReadRecord));
    }

    #[test]
    fn in_against_a_non_array_overwrites_the_result() {
        // The quirk: a preceding true condition is discarded rather than
        // combined when the `in` target is not an array.
        let rules = json!({ "posts": { "1": [
            ["role", "eq", "editor", "or"],
            ["admin", "in", "groups", "None"],
            all_true(),
        ]}});
        let spec = spec(rules, json!({ "posts": none_true() }));
        let memory = construct_rules_memory_object(
            &json!({ "role": "editor", "groups": "not-an-array" }),
            &spec,
        );
        assert!(
            !check_permission(&memory, "posts", Action::CreateRecord),
            "the `or` should have saved it, but the original overwrites with false"
        );
    }

    #[test]
    fn rules_are_evaluated_in_numeric_order() {
        let rules = json!({ "posts": {
            "2": [["role", "eq", "editor", "None"], none_true()],
            "10": [["role", "eq", "editor", "None"], all_true()],
            "1": [["role", "eq", "reader", "None"], all_true()],
        }});
        let spec = spec(rules, json!({ "posts": none_true() }));
        let memory = construct_rules_memory_object(&json!({ "role": "editor" }), &spec);
        // Rule 1 does not match; rule 2 does and wins over rule 10.
        assert!(!check_permission(&memory, "posts", Action::CreateRecord));
    }

    #[test]
    fn strict_equality_never_matches_arrays_or_objects() {
        let rules = json!({ "posts": { "1": [["tags", "eq", ["a"], "None"], all_true()] } });
        let spec = spec(rules, json!({ "posts": none_true() }));
        let memory = construct_rules_memory_object(&json!({ "tags": ["a"] }), &spec);
        assert!(
            !check_permission(&memory, "posts", Action::ReadRecord),
            "JavaScript compares arrays by reference"
        );
    }

    #[test]
    fn relational_operators_coerce_like_javascript() {
        assert!(js_relational(&json!("5"), &json!(3), ">"));
        assert!(js_relational(&json!(true), &json!(0), ">"));
        assert!(!js_relational(&json!("abc"), &json!(3), ">"), "NaN comparison");
        // both strings -> lexicographic, so "10" < "9"
        assert!(js_relational(&json!("10"), &json!("9"), "<"));
        // mixed -> numeric, so 10 > 9
        assert!(js_relational(&json!("10"), &json!(9), ">"));
    }

    #[test]
    fn missing_metadata_falls_through_instead_of_throwing() {
        // The documented deviation: the original raises a TypeError here.
        let spec = spec(
            json!({ "posts": RulesSpec::seed_user_rule() }),
            json!({ "posts": all_true() }),
        );
        let memory = construct_rules_memory_object(&Value::Null, &spec);
        assert!(check_permission(&memory, "posts", Action::ReadRecord));
    }

    #[test]
    fn a_collection_without_defaults_denies_everything() {
        let spec = spec(
            json!({ "posts": { "1": [["role", "eq", "nobody", "None"], all_true()] } }),
            json!({}),
        );
        let memory = construct_rules_memory_object(&json!({ "role": "editor" }), &spec);
        assert!(!check_permission(&memory, "posts", Action::ReadRecord));
    }

    #[test]
    fn unknown_collections_are_denied() {
        let memory = Map::new();
        assert!(!check_permission(&memory, "anything", Action::ReadRecord));
    }
}
