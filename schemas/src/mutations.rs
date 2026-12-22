//! A node's mutations: which match a value, what they change, and which issue they name.

use crate::engine::{self, Matcher, OVERRIDES};
use crate::nodes::{once, Kept};
use crate::paths::PathPart;
use crate::store::Edition;
use crate::values;
use crate::variants;
use crate::views;
use featurevisor::ConditionReader;
use featurevisor::{apply_variable_operations, VariableMutationOperation, VariableValue};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Stands for a branch of a `oneOf` in a rule's path, since a value says which one it is, and a path does not.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Part {
    Name(String),
    Index(usize),
    AnyBranch,
}

pub(crate) fn has_mutations(node: &Value) -> bool {
    values::list(node, "mutations").is_some_and(|mutations| !mutations.is_empty())
}

/// The fields the conditions of a node's mutations read, as `input` and `valueFrom` name them.
fn inputs_in(kept: Option<&Kept>, node: &Value) -> Arc<Vec<String>> {
    once(
        kept,
        |kept| &kept.inputs,
        || {
            let mut inputs: Vec<String> = Vec::new();
            for mutation in values::list(node, "mutations").into_iter().flatten() {
                let conditions = values::child(mutation, "conditions").unwrap_or(&Value::Null);
                views::inputs_of(conditions, &mut |path| {
                    if !inputs.iter().any(|known| known == path) {
                        inputs.push(path.to_string());
                    }
                });
            }
            Arc::new(inputs)
        },
    )
}

/// Which of a node's mutations match the value at it, as an id such as "0,2,". `input` reads the
/// value at this node, so a mutation in `address` reads the address's own fields.
pub(crate) fn matching_mutations(
    kept: Option<&Kept>,
    node: &Value,
    value: &Value,
    matcher: Matcher<'_>,
) -> String {
    // Conditions read the few fields they name, so only those are copied for them.
    let inputs = inputs_in(kept, node);
    let read: Vec<Option<Value>> = inputs
        .iter()
        .map(|path| engine::read_input(value, path))
        .collect();
    let missed = Arc::new(AtomicBool::new(false));
    let reader: ConditionReader = {
        let missed = Arc::clone(&missed);
        Arc::new(
            move |path: &str| match inputs.iter().position(|known| known == path) {
                Some(at) => read[at].clone(),
                None => {
                    missed.store(true, Ordering::Relaxed);
                    None
                }
            },
        )
    };
    let id = matching_read(node, &reader, matcher);
    if missed.load(Ordering::Relaxed) {
        // A way to name a field this does not know reads the value itself.
        return matching_read(node, &engine::input_reader(value), matcher);
    }
    id
}

fn matching_read(node: &Value, reader: &ConditionReader, matcher: Matcher<'_>) -> String {
    let mut id = String::new();
    for (index, mutation) in values::list(node, "mutations")
        .into_iter()
        .flatten()
        .enumerate()
    {
        let conditions = values::child(mutation, "conditions").unwrap_or(&Value::Null);
        if matcher(conditions, reader) {
            id.push_str(&format!("{index},"));
        }
    }
    id
}

/// The indexes of the mutations an id such as `0,2,` names, in order.
pub(crate) fn matched(id: &str) -> Vec<usize> {
    id.split(',')
        .filter_map(|index| index.parse().ok())
        .collect()
}

/// How much of an operation's path leads to a reference that the rest goes on past, or none.
fn past_reference(rules: &Value, path: &[Value]) -> Option<usize> {
    let mut node = Some(rules);
    let mut index = 0;
    while index < path.len() {
        let part = path[index].as_str();
        if node.is_some_and(|node| values::string(node, "schema").is_some())
            && !matches!(
                part,
                Some("schema" | "messages" | "annotations" | "excluded")
            )
        {
            return Some(index);
        }
        match part {
            Some("properties") => {
                let name = path.get(index + 1).and_then(Value::as_str);
                node = node
                    .and_then(|node| values::child(node, "properties"))
                    .zip(name)
                    .and_then(|(properties, name)| values::child(properties, name));
            }
            Some("items" | "additionalProperties") => {
                node = node.and_then(|node| values::child(node, part.unwrap_or_default()));
            }
            Some("oneOf") => {
                let at = path.get(index + 1).and_then(Value::as_u64);
                node = node
                    .and_then(|node| values::list(node, "oneOf"))
                    .zip(at)
                    .and_then(|(branches, at)| branches.get(at as usize));
            }
            _ => return None,
        }
        index += if matches!(part, Some("properties" | "oneOf")) {
            2
        } else {
            1
        };
    }
    None
}

/// The value a path of keys and indexes leads to in a node's rules.
fn value_at<'a>(rules: &'a Value, path: &[Value]) -> Option<&'a Value> {
    let mut current = rules;
    for part in path {
        current = match (current, part) {
            (Value::Array(list), Value::Number(at)) => list.get(at.as_u64()? as usize)?,
            (Value::Object(map), Value::String(key)) => map.get(key)?,
            _ => return None,
        };
    }
    Some(current)
}

/// A value as the SDK's interpreter holds it, converted directly, which reading it through serde's
/// untagged form costs far more than the operations do.
fn variable_of(value: &Value) -> VariableValue {
    match value {
        Value::Null => VariableValue::Null,
        Value::Bool(flag) => VariableValue::Boolean(*flag),
        Value::Number(number) => number
            .as_i64()
            .map(VariableValue::Integer)
            .or_else(|| number.as_f64().map(VariableValue::Double))
            .unwrap_or(VariableValue::Null),
        Value::String(text) => VariableValue::String(text.clone()),
        Value::Array(items) => VariableValue::Array(items.iter().map(variable_of).collect()),
        Value::Object(map) => VariableValue::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), variable_of(item)))
                .collect(),
        ),
    }
}

/// Keys the SDK refuses in a path.
const UNSAFE_KEYS: [&str; 3] = ["__proto__", "prototype", "constructor"];

/// Runs an operation as the SDK does, on the part of the rules its path leads to, since the SDK
/// takes and gives a copy of all it is handed.
fn apply(rules: &mut Value, operation: &Value) -> Result<(), String> {
    let mut path = values::list(operation, "path").map_or(&[][..], Vec::as_slice);
    let mut current = rules;
    while let [Value::String(key), _, ..] = path {
        let held = values::child(current, key).is_some_and(|next| !next.is_null());
        if !held || UNSAFE_KEYS.contains(&key.as_str()) {
            break;
        }
        path = &path[1..];
        current = &mut current[key.as_str()];
    }
    // The last step into an object is about one key, whatever the others hold.
    if let ([Value::String(key)], Value::Object(map)) = (path, &mut *current) {
        let held = map.get_mut(key).map(std::mem::take);
        let part = Value::Object(held.map(|held| (key.clone(), held)).into_iter().collect());
        let mut applied = run(&part, operation, path)?;
        match applied.as_object_mut().and_then(|part| part.remove(key)) {
            Some(value) => map.insert(key.clone(), value),
            None => map.remove(key),
        };
        return Ok(());
    }
    *current = run(current, operation, path)?;
    Ok(())
}

/// Runs one operation at a path in the SDK. The attribution's own list is not the SDK's to read.
fn run(rules: &Value, operation: &Value, path: &[Value]) -> Result<Value, String> {
    let mut operation = operation.clone();
    if let Some(operation) = operation.as_object_mut() {
        operation.remove("own");
        if operation.get("path").is_some_and(Value::is_array) {
            operation.insert("path".into(), Value::Array(path.to_vec()));
        }
    }
    let operation: VariableMutationOperation =
        serde_json::from_value(operation).map_err(|error| error.to_string())?;
    Ok(apply_variable_operations(&variable_of(rules), &[operation])?.to_json())
}

/// Applies one mutation's operations, as the SDK does. A change past a reference stays with the
/// reference instead, since the schema it leads to belongs to every other use too, and can change
/// on its own.
fn apply_mutation(mut rules: Value, mutation: &Value) -> Result<Value, String> {
    let operations = values::list(mutation, "operations")
        .cloned()
        .unwrap_or_default();
    let key = values::string(mutation, "key")
        .unwrap_or_default()
        .to_string();
    for operation in &operations {
        let path: &[Value] = values::list(operation, "path").map_or(&[][..], Vec::as_slice);
        let owner = past_reference(&rules, path);
        // An operation the SDK refuses, or one with no list for a path, says why when the SDK applies it.
        let checked = values::string(operation, "op").is_some_and(|op| OPERATIONS.contains(&op))
            && values::list(operation, "path").is_some();
        if owner.is_none() && checked && !operation_reaches(&rules, operation, path) {
            return Err(format!(
                "Mutation \"{key}\" cannot apply {} at {}, which reaches nothing",
                values::string(operation, "op").unwrap_or_default(),
                Value::Array(path.to_vec())
            ));
        }
        let mut applied = operation.clone();
        if let Some(owner) = owner {
            let reference = value_at(&rules, &path[..owner])
                .cloned()
                .unwrap_or(Value::Null);
            let mut change = operation.clone();
            if let Some(change) = change.as_object_mut() {
                change.insert("path".into(), Value::Array(path[owner..].to_vec()));
            }
            let mut before = values::list(&reference, OVERRIDES)
                .cloned()
                .unwrap_or_default();
            before.push(json!({
                "key": mutation.get("key").cloned().unwrap_or(Value::Null),
                "conditions": "*",
                "operations": [change],
            }));
            let mut value = reference;
            if let Some(map) = value.as_object_mut() {
                map.insert(OVERRIDES.into(), Value::Array(before));
            }
            if owner == 0 {
                rules = value;
                continue;
            }
            applied = json!({ "op": "set", "path": &path[..owner], "value": value });
        }
        apply(&mut rules, &applied)?;
    }
    Ok(rules)
}

/// The operations the SDK knows, whose paths must reach what they change.
const OPERATIONS: [&str; 8] = [
    "set",
    "append",
    "appendUnique",
    "removeValue",
    "prepend",
    "before",
    "after",
    "remove",
];

/// What one part of an operation's path reaches in a node's rules, or none when it reaches nothing.
fn reached_by<'a>(current: &'a Value, part: &Value) -> Option<&'a Value> {
    match current {
        Value::Array(list) => match part {
            Value::Number(index) => list.get(index.as_u64()? as usize),
            Value::Object(selector) => {
                let select = selector.get("select")?.as_object()?;
                let property = select.get("property")?.as_str()?;
                let wanted = select.get("values")?.as_array()?;
                // An item a selector picks, as the SDK picks it.
                list.iter().find(|item| {
                    item.get(property)
                        .is_some_and(|found| wanted.iter().any(|want| want == found))
                })
            }
            _ => None,
        },
        Value::Object(map) => map.get(part.as_str()?),
        _ => None,
    }
}

/// Whether an operation's path reaches what it changes, as lint requires: every part must be
/// there, but for a `set` that adds a key to an object, or an item at a list's end.
fn operation_reaches(rules: &Value, operation: &Value, path: &[Value]) -> bool {
    let is_set = values::string(operation, "op") == Some("set");
    let mut current = rules;
    for (index, part) in path.iter().enumerate() {
        match reached_by(current, part) {
            Some(next) => current = next,
            None => {
                if index + 1 != path.len() || !is_set {
                    return false;
                }
                return match current {
                    Value::Array(list) => part.as_u64() == Some(list.len() as u64),
                    Value::Object(_) => part.is_string(),
                    _ => false,
                };
            }
        }
    }
    true
}

/// A node's rules with the mutations an id names applied in order, without `mutations`.
pub(crate) fn mutated_rules(node: &Value, id: &str) -> Result<Value, String> {
    let own = node.as_object().into_iter().flatten();
    let mut rules = Value::Object(
        own.filter(|(key, _)| *key != "mutations")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    );
    let mutations = values::list(node, "mutations").cloned().unwrap_or_default();
    for index in matched(id) {
        rules = apply_mutation(rules, &mutations[index])?;
    }
    if !rules.is_object() {
        return Err("Mutations of a schema node must keep it an object".into());
    }
    Ok(rules)
}

/// The first branch of a node's `oneOf` written in place that passes a test.
fn branch_with(node: &Value, test: impl Fn(&Value) -> bool) -> Option<&Value> {
    values::list(node, "oneOf")?
        .iter()
        .find(|branch| test(branch))
}

/// Where the rule an issue reports sits in a node's rules, such as `properties.taxId.pattern`,
/// and whether the walk reached it, which it does not through a reference or a `oneOf`.
pub(crate) fn rule_of(
    rules: &Value,
    path: &[PathPart],
    code: &str,
    params: &Map<String, Value>,
    edition: &Edition,
) -> (Vec<Part>, bool) {
    // A missing or an extra key is a rule of the object around it.
    let parent = matches!(code, "required" | "additionalProperties");
    let steps = if parent {
        &path[..path.len().saturating_sub(1)]
    } else {
        path
    };
    let mut at: Vec<Part> = Vec::new();
    let mut current = rules;
    for step in steps {
        let property = match step {
            PathPart::Key(key) => values::map(current, "properties")
                .and_then(|properties| properties.get(key))
                .map(|property| (key, property)),
            PathPart::Index(_) => None,
        };
        if let Some((key, property)) = property {
            at.push(Part::Name("properties".into()));
            at.push(Part::Name(key.clone()));
            current = property;
        } else if let (PathPart::Index(_), Some(items)) = (
            step,
            values::child(current, "items").filter(|items| items.is_object()),
        ) {
            at.push(Part::Name("items".into()));
            current = items;
        } else if let Some(additional) = values::child(current, "additionalProperties")
            .filter(|additional| additional.is_object())
        {
            at.push(Part::Name("additionalProperties".into()));
            current = additional;
        } else {
            let name = step.to_string();
            let Some(branch) = branch_with(current, |each| {
                values::child(each, "properties")
                    .and_then(|properties| values::child(properties, &name))
                    .is_some()
            }) else {
                return (at, false);
            };
            at.push(Part::Name("oneOf".into()));
            at.push(Part::AnyBranch);
            at.push(Part::Name("properties".into()));
            at.push(match step {
                PathPart::Key(key) => Part::Name(key.clone()),
                PathPart::Index(index) => Part::Index(*index),
            });
            match values::child(branch, "properties")
                .and_then(|properties| values::child(properties, &name))
            {
                Some(next) => current = next,
                None => return (at, false),
            }
        }
    }
    // A reference's rules are the schema's it leads to, where a change to this use names itself.
    if values::string(current, "schema").is_some() {
        return (at, false);
    }
    if code == "required" {
        let key = params
            .get("key")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let list: Vec<String> = match params.get("dependentOn").and_then(Value::as_str) {
            None => vec!["required".into()],
            Some(trigger) => vec!["dependentRequired".into(), trigger.into()],
        };
        let asks = |node: &Value| {
            let mut found = Some(node);
            for name in &list {
                found = found.and_then(|found| values::child(found, name));
            }
            found
                .and_then(Value::as_array)
                .is_some_and(|keys| keys.iter().any(|item| item.as_str() == Some(key)))
        };
        let empty = Value::Object(Map::new());
        let node = if current.is_object() { current } else { &empty };
        // Which variant it is, is always asked for while there are variants, so only a change to
        // which branches there are is about it, never one inside a branch.
        if variants::variants_of(node, edition).is_some_and(|found| found.key == key) {
            at.push(Part::Name("oneOf".into()));
            at.push(Part::AnyBranch);
            return (at, false);
        } else if !asks(node) && branch_with(node, asks).is_some() {
            at.push(Part::Name("oneOf".into()));
            at.push(Part::AnyBranch);
            at.extend(list.into_iter().map(Part::Name));
        } else {
            at.extend(list.into_iter().map(Part::Name));
        }
    } else if code == "additionalProperties" {
        at.push(Part::Name("properties".into()));
        at.push(Part::Name(
            path.last().map(PathPart::to_string).unwrap_or_default(),
        ));
    } else if code == "enum" && current.is_object() && engine::is_const_list(current, edition) {
        // A list of consts reports `enum` for itself, so its rule is its `oneOf`, branches and all.
        at.push(Part::Name("oneOf".into()));
    } else {
        at.push(Part::Name(code.to_string()));
    }
    (at, true)
}

/// Whether an operation that reaches what an object requires has to do with the key an issue is
/// about: one that adds a key to the list, or takes one out, is about that key alone, while one
/// that sets the list is about all of it.
pub(crate) fn asks_for(
    operation: &Value,
    rule: &[Part],
    code: &str,
    params: &Map<String, Value>,
) -> bool {
    if code != "required" {
        return true;
    }
    // A change to which branches there are is about the field that tells them apart, whatever it does.
    if rule.last() == Some(&Part::AnyBranch) {
        return true;
    }
    let path_length = values::list(operation, "path").map_or(0, Vec::len);
    if let Some(own) = values::list(operation, "own") {
        let wanted = params.get("dependentOn").or_else(|| params.get("key"));
        return own.iter().any(|item| Some(item) == wanted);
    }
    path_length < rule.len()
        || values::string(operation, "op") == Some("set")
        || values::child(operation, "value") == params.get("key")
}

/// Whether an operation's path reaches a rule, as a prefix of it or, when the rule was reached, beyond it.
pub(crate) fn reaches(operation: &[Value], rule: &[Part], whole: bool) -> bool {
    for (part, step) in operation.iter().zip(rule) {
        // A selector picks an item by its fields, as any item can.
        if part.is_object() || *step == Part::AnyBranch {
            continue;
        }
        let same = match (part, step) {
            (Value::String(text), Part::Name(name)) => text == name,
            (Value::Number(number), Part::Index(index)) => number.as_u64() == Some(*index as u64),
            _ => false,
        };
        if !same {
            return false;
        }
    }
    operation.len() <= rule.len() || whole
}
