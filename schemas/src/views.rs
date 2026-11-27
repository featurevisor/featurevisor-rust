//! What a handle's members describe with an input: rules with every matching mutation applied, at every depth.

use crate::engine;
use crate::paths::Step;
use crate::store::{Adjust, Store};
use crate::values;
use featurevisor::Context;
use serde_json::{Map, Value};
use std::sync::{Arc, Weak};

/// Applies a node's mutations whose conditions match the value at it and the context.
pub(crate) fn adjuster(store: &Arc<Store>, context: Context, schema: &str) -> Adjust {
    let store: Weak<Store> = Arc::downgrade(store);
    let schema = schema.to_string();
    Arc::new(move |node, value| {
        let Some(store) = store.upgrade().filter(|_| engine::has_mutations(node)) else {
            return node.clone();
        };
        let id = engine::matching_mutations(
            node,
            value.unwrap_or(&Value::Null),
            &context,
            &store,
            &schema,
        );
        engine::mutated_rules(node, &id).unwrap_or_else(|_| node.clone())
    })
}

fn map_children(node: &Value, map: &dyn Fn(&Value, Option<&str>, bool) -> Value) -> Value {
    let mut copy = node.clone();
    let Some(object) = copy.as_object_mut() else {
        return copy;
    };
    if let Some(properties) = values::map(node, "properties") {
        let mapped: Map<String, Value> = properties
            .iter()
            .map(|(key, child)| (key.clone(), map(child, Some(key), false)))
            .collect();
        object.insert("properties".into(), Value::Object(mapped));
    }
    if let Some(items) = values::child(node, "items").filter(|items| items.is_object()) {
        object.insert("items".into(), map(items, None, true));
    }
    if let Some(additional) =
        values::child(node, "additionalProperties").filter(|additional| additional.is_object())
    {
        object.insert("additionalProperties".into(), map(additional, None, true));
    }
    if let Some(branches) = values::list(node, "oneOf") {
        object.insert(
            "oneOf".into(),
            Value::Array(
                branches
                    .iter()
                    .map(|branch| map(branch, None, false))
                    .collect(),
            ),
        );
    }
    copy
}

/// A node's subtree for a value, with the matching mutations applied at every
/// node for the value there. References are inlined, so each use of a schema
/// resolves for its own value. Items and an open object's values resolve for
/// no value, since each is its own.
pub(crate) fn resolve_tree(
    node: &Value,
    value: Option<&Value>,
    adjust: &Adjust,
    store: &Store,
    seen: &[String],
) -> Value {
    let current = adjust(node, value);
    if !current.is_object() {
        return current;
    }
    let Some(key) = values::string(&current, "schema").map(str::to_string) else {
        return map_children(&current, &|child, name, many| {
            let child_value = if many {
                None
            } else if let Some(name) = name {
                value.and_then(|value| values::child(value, name))
            } else {
                value
            };
            resolve_tree(child, child_value, adjust, store, seen)
        });
    };
    let target = (!seen.contains(&key)).then(|| store.node(&key)).flatten();
    let Some(target) = target else {
        return current;
    };
    let mut nested = seen.to_vec();
    nested.push(key);
    let mut inner = resolve_tree(&target, value, adjust, store, &nested);
    // The reference's own annotations win over the referenced schema's, as they do outside a view.
    let mut annotations = values::map(&inner, "annotations")
        .cloned()
        .unwrap_or_default();
    annotations.extend(
        values::map(&current, "annotations")
            .cloned()
            .unwrap_or_default(),
    );
    if let Some(inner) = inner.as_object_mut() {
        inner.insert("annotations".into(), Value::Object(annotations));
    }
    inner
}

/// A copy of values with a value at a path, so the fields around it read as they will.
pub(crate) fn place(values: Option<&Value>, steps: &[Step], value: Value) -> Value {
    let Some((step, rest)) = steps.split_first() else {
        return value;
    };
    match step {
        Step::Key(key) => {
            let mut copy = values
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let placed = place(copy.get(key), rest, value);
            copy.insert(key.clone(), placed);
            Value::Object(copy)
        }
        Step::Index(index) => {
            let mut list = values
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if list.len() <= *index {
                list.resize(*index + 1, Value::Null);
            }
            let placed = place(Some(&list[*index]), rest, value);
            list[*index] = placed;
            Value::Array(list)
        }
        _ => values.cloned().unwrap_or(Value::Null),
    }
}

/// Calls back with the input paths conditions read, in input and valueFrom, through every group.
fn inputs_of(conditions: &Value, found: &mut dyn FnMut(&Value)) {
    if let Value::String(text) = conditions {
        let text = text.trim();
        if text.starts_with(['{', '[', '"']) {
            if let Ok(parsed) = serde_json::from_str::<Value>(text) {
                inputs_of(&parsed, found);
            }
        }
        return;
    }
    if let Value::Array(items) = conditions {
        for item in items {
            inputs_of(item, found);
        }
        return;
    }
    if !conditions.is_object() {
        return;
    }
    if let Some(input) = values::child(conditions, "input") {
        found(input);
    }
    if let Some(input) =
        values::child(conditions, "valueFrom").and_then(|source| values::child(source, "input"))
    {
        found(input);
    }
    for group in ["and", "or", "not"] {
        if let Some(children) = values::child(conditions, group) {
            inputs_of(children, found);
        }
    }
}

/// The fields, relative to a node, that the conditions of its mutations and
/// issues read, at any depth and through references, as at takes paths.
pub(crate) fn reads_of(node: Option<&Value>, store: &Store) -> Vec<String> {
    fn join(at: &str, path: &str) -> String {
        if at.is_empty() {
            path.to_string()
        } else {
            format!("{at}.{path}")
        }
    }
    fn visit(current: &Value, at: &str, seen: &[String], store: &Store, reads: &mut Vec<String>) {
        if !current.is_object() {
            return;
        }
        for list in ["mutations", "issues"] {
            for entry in values::list(current, list).into_iter().flatten() {
                inputs_of(
                    values::child(entry, "conditions").unwrap_or(&Value::Null),
                    &mut |path| {
                        if let Some(path) = path.as_str() {
                            let joined = join(at, path);
                            if !reads.contains(&joined) {
                                reads.push(joined);
                            }
                        }
                    },
                );
            }
        }
        if let Some(key) = values::string(current, "schema") {
            if !seen.iter().any(|item| item == key) {
                if let Some(target) = store.node(key) {
                    let mut nested = seen.to_vec();
                    nested.push(key.to_string());
                    visit(&target, at, &nested, store, reads);
                }
            }
        }
        for (name, child) in values::map(current, "properties").into_iter().flatten() {
            visit(child, &join(at, name), seen, store, reads);
        }
        if let Some(items) = values::child(current, "items") {
            visit(items, &format!("{at}[]"), seen, store, reads);
        }
        if let Some(additional) = values::child(current, "additionalProperties") {
            visit(additional, &join(at, "*"), seen, store, reads);
        }
        for branch in values::list(current, "oneOf").into_iter().flatten() {
            visit(branch, at, seen, store, reads);
        }
    }
    let mut reads = Vec::new();
    if let Some(node) = node {
        visit(node, "", &[], store, &mut reads);
    }
    reads
}
