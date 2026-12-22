//! What a handle's members describe with an input: rules with every matching mutation applied,
//! at every depth, and what a form needs to know about them.

use crate::derived::takes_null;
use crate::engine::{
    child_of, condition_tree, follow_node, is_excluded, reads_outside, reference_of, required_keys,
    sole_branch, Followed, Matcher, MAX_REFERENCE_DEPTH,
};
use crate::keywords::{
    describe_keywords, inputs_of_source, is_default_read, read_keywords, Reader, READ_KEYWORDS,
};
use crate::mutations::{has_mutations, matching_mutations};
use crate::paths::{self, Step};
use crate::store::Edition;
use crate::values;
use crate::variants::{assign, variant_for, variants_of};
use featurevisor::ConditionReader;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

/// A node with the mutations that matched applied, and which they were.
pub(crate) struct Adjusted<'n> {
    pub rules: Followed<'n>,
    /// The matching mutations as an id such as `0,2,`, the same for the same ones.
    pub id: String,
}

/// Applies a node's mutations whose conditions match the value at it and the context.
pub(crate) type Adjust<'a> = &'a (dyn for<'n> Fn(&'n Value, Option<&Value>) -> Adjusted<'n> + 'a);

/// Applies a node's matching mutations. A node whose mutations cannot be applied stays as it is,
/// since a view describes a form and validating reports the failure.
pub(crate) fn adjuster<'a>(
    edition: &'a Edition,
    matcher: Matcher<'a>,
) -> impl for<'n> Fn(&'n Value, Option<&Value>) -> Adjusted<'n> + 'a {
    move |node, value| {
        if !has_mutations(node) {
            return unchanged(node, None);
        }
        let kept = edition.kept(node);
        let kept = kept.as_deref();
        let id = matching_mutations(kept, node, value.unwrap_or(&Value::Null), matcher);
        match edition.applied(kept, node, &id) {
            Ok(made) => Adjusted {
                rules: Followed::Shared(Arc::clone(&made.node)),
                id,
            },
            Err(_) => unchanged(node, None),
        }
    }
}

/// Matches the conditions that always do, for what describes a schema without an input.
pub(crate) fn matches_always(conditions: &Value, _: &ConditionReader) -> bool {
    conditions.as_str() == Some("*")
}

/// A node as it is, where no mutation applies.
pub(crate) fn unchanged<'n>(node: &'n Value, _: Option<&Value>) -> Adjusted<'n> {
    Adjusted {
        rules: Followed::Own(node),
        id: String::new(),
    }
}

/// Whether a schema has mutations that always apply, at any depth, which the build could not apply itself.
pub(crate) fn always_changes(node: &Value, edition: &Edition) -> bool {
    some_node(
        node,
        edition,
        &|each| {
            values::list(each, "mutations").is_some_and(|mutations| {
                mutations.iter().any(|mutation| {
                    values::child(mutation, "conditions").and_then(Value::as_str) == Some("*")
                })
            })
        },
        &mut Vec::new(),
    )
}

/// Whether conditions read the input, which a handle outside a view has none of.
pub(crate) fn reads_input_condition(conditions: &Value) -> bool {
    let mut reads = false;
    inputs_of(conditions, &mut |_| reads = true);
    reads
}

/// Whether a schema has mutations, at any depth, whose conditions read the context alone.
pub(crate) fn context_mutates(node: &Value, edition: &Edition) -> bool {
    some_node(
        node,
        edition,
        &|each| {
            values::list(each, "mutations").is_some_and(|mutations| {
                mutations.iter().any(|mutation| {
                    let conditions = values::child(mutation, "conditions").unwrap_or(&Value::Null);
                    conditions.as_str() != Some("*") && !reads_input_condition(conditions)
                })
            })
        },
        &mut Vec::new(),
    )
}

/// Whether a schema has `issues` entries at any depth, or a mutation that writes them.
pub(crate) fn holds_entries(node: &Value, edition: &Edition) -> bool {
    some_node(
        node,
        edition,
        &|each| {
            values::list(each, "issues").is_some_and(|issues| !issues.is_empty())
                || values::list(each, "mutations").is_some_and(|mutations| {
                    mutations.iter().any(|mutation| {
                        values::list(mutation, "operations")
                            .into_iter()
                            .flatten()
                            .any(|operation| {
                                values::list(operation, "path").is_some_and(|path| {
                                    path.iter().any(|part| part.as_str() == Some("issues"))
                                })
                            })
                    })
                })
        },
        &mut Vec::new(),
    )
}

/// Whether a schema has mutations or variants at any depth, so how its form data reads depends on what was read.
pub(crate) fn holds_mutations(node: &Value, edition: &Edition) -> bool {
    some_node(
        node,
        edition,
        &|each| {
            values::list(each, "mutations").is_some_and(|mutations| !mutations.is_empty())
                || variants_of(each, edition).is_some()
        },
        &mut Vec::new(),
    )
}

/// The children of a node: a property with its key, the items and an open object's values with
/// `[]` and `*`, and a `oneOf` branch with none.
type MapChild<'a> =
    dyn FnMut(&Value, Option<&str>, Option<&'static str>) -> Option<Arc<Value>> + 'a;

type Kid<'a> = (&'a Value, Option<&'a str>, Option<&'static str>);

fn kids(node: &Value) -> Vec<Kid<'_>> {
    let mut found: Vec<Kid<'_>> = Vec::new();
    for (key, property) in values::map(node, "properties").into_iter().flatten() {
        found.push((property, Some(key.as_str()), None));
    }
    if let Some(items) = values::child(node, "items").filter(|items| items.is_object()) {
        found.push((items, None, Some("[]")));
    }
    if let Some(additional) =
        values::child(node, "additionalProperties").filter(|additional| additional.is_object())
    {
        found.push((additional, None, Some("*")));
    }
    for branch in values::list(node, "oneOf").into_iter().flatten() {
        found.push((branch, None, None));
    }
    found
}

/// A node with each child mapped, or none where every child maps to itself, so what nothing
/// changes is never copied. A map answers none for a child that stays as it is.
fn map_children(node: &Value, map: &mut MapChild<'_>) -> Option<Value> {
    /// What a child came to, taken where nothing else holds it, so each level of a tree is copied
    /// once rather than once for every level above it.
    fn taken(child: &Value, found: Option<Arc<Value>>) -> Value {
        found.map_or_else(
            || child.clone(),
            |found| Arc::try_unwrap(found).unwrap_or_else(|found| (*found).clone()),
        )
    }
    let own = node.as_object()?;
    let mut changed: Vec<(&str, Value)> = Vec::new();
    if let Some(properties) = values::map(node, "properties") {
        let found: Vec<_> = properties
            .iter()
            .map(|(key, child)| map(child, Some(key), None))
            .collect();
        if found.iter().any(Option::is_some) {
            let mapped = properties.iter().zip(found);
            let mapped = mapped.map(|((key, child), found)| (key.clone(), taken(child, found)));
            changed.push(("properties", Value::Object(mapped.collect())));
        }
    }
    for (key, many) in [("items", "[]"), ("additionalProperties", "*")] {
        // A child that is no schema, such as `additionalProperties: true`, stays as it is.
        if let Some(child) = values::child(node, key).filter(|child| child.is_object()) {
            if let Some(found) = map(child, None, Some(many)) {
                changed.push((key, taken(child, Some(found))));
            }
        }
    }
    if let Some(branches) = values::list(node, "oneOf") {
        let found: Vec<_> = branches
            .iter()
            .map(|branch| map(branch, None, None))
            .collect();
        if found.iter().any(Option::is_some) {
            let mapped = branches.iter().zip(found);
            let mapped = mapped.map(|(branch, found)| taken(branch, found));
            changed.push(("oneOf", Value::Array(mapped.collect())));
        }
    }
    if changed.is_empty() {
        return None;
    }
    let mut copy: Map<String, Value> = own
        .iter()
        .filter(|(key, _)| !changed.iter().any(|(name, _)| name == key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    for (key, value) in changed {
        copy.insert(key.to_string(), value);
    }
    Some(Value::Object(copy))
}

/// How far past the end of a list a field's value is placed in a view's input.
const MAX_PLACE_GAP: usize = 1024;

/// Where a node of a view keeps the schemas it came through, whose references `resolve_tree` put it in place of.
const INLINED: &str = "\u{0}inlined";

/// The keys of the schemas a node references, one through another and through a nullable one's branch.
pub(crate) fn references_of(node: &Value, edition: &Edition) -> Vec<String> {
    if !node.is_object() {
        return Vec::new();
    }
    if let Some(branches) = values::list(node, "oneOf") {
        let others: Vec<&Value> = branches
            .iter()
            .filter(|branch| values::child(branch, "const") != Some(&Value::Null))
            .collect();
        return if others.len() == 1 {
            references_of(others[0], edition)
        } else {
            Vec::new()
        };
    }
    let mut keys: Vec<String> = values::list(node, INLINED)
        .into_iter()
        .flatten()
        .filter_map(|key| key.as_str().map(str::to_string))
        .collect();
    let mut current = Some(Followed::Own(node));
    while let Some(each) = current {
        let Some(key) = values::string(&each, "schema") else {
            break;
        };
        if keys.iter().any(|known| known == key) {
            break;
        }
        keys.push(key.to_string());
        current = reference_of(&each, edition).map(Followed::Shared);
    }
    keys
}

/// A node's subtree for a value, with the matching mutations applied at every node for the value
/// there, and what its keywords read in their place. References are inlined, so each use of a
/// schema, such as a billing and a shipping address, resolves for its own value. Items and the
/// values of an open object resolve for no value, since each is its own, and keep every variant
/// to choose from, as a node does outside a view. None for a node that resolves to itself.
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_tree(
    node: &Value,
    value: Option<&Value>,
    adjust: Adjust<'_>,
    edition: &Edition,
    // What its keywords read, or none for a schema that reads nothing, whose nodes hold their values.
    read: Option<Reader<'_>>,
    // The object the node's value sits in, whose fields a lookup's key can read.
    around: Option<&Value>,
    // Whether the node stands for no one value.
    open: bool,
    seen: &[String],
    // How many variants of itself the walk has passed through at this value.
    hops: usize,
) -> Option<Arc<Value>> {
    let adjusted = adjust(node, value).rules;
    if !adjusted.is_object() {
        return adjusted.changed();
    }
    let mut current: Followed<'_> = match read {
        Some(read) if !read_keywords(&adjusted).is_empty() || is_default_read(&adjusted) => {
            Followed::Shared(Arc::new(describe_keywords(&adjusted, read, around)))
        }
        _ => adjusted,
    };
    let key = values::string(&current, "schema").map(str::to_string);
    if !open && key.is_none() && hops < MAX_REFERENCE_DEPTH {
        if let Some(variant) = variant_for(&current, value, edition) {
            let found = resolve_tree(
                &variant,
                value,
                adjust,
                edition,
                read,
                around,
                open,
                seen,
                hops + 1,
            );
            return Some(found.unwrap_or(variant));
        }
    }
    let Some(key) = key else {
        // What the value's own keys bring is required of it as any key is.
        if values::child(&current, "dependentRequired").is_some_and(Value::is_object) {
            let required: Vec<Value> = required_keys(&current, value.unwrap_or(&Value::Null))
                .into_iter()
                .map(|(key, _)| Value::String(key))
                .collect();
            let mut changed = (*current).clone();
            if let Some(map) = changed.as_object_mut() {
                map.insert("required".into(), Value::Array(required));
            }
            current = Followed::Shared(Arc::new(changed));
        }
        let mapped = map_children(&current, &mut |child, name, many| {
            let child_value = if many.is_some() {
                None
            } else if let Some(name) = name {
                value.and_then(|value| child_of(value, name))
            } else {
                value
            };
            resolve_tree(
                child,
                child_value,
                adjust,
                edition,
                read,
                // A field's and an open value's is this object. An item's is the one around its list.
                if name.is_some() || many == Some("*") {
                    value
                } else {
                    around
                },
                open || many.is_some(),
                seen,
                0,
            )
        });
        return mapped.map(Arc::new).or_else(|| current.changed());
    };
    let target = (!seen.contains(&key))
        .then(|| reference_of(&current, edition))
        .flatten();
    let Some(target) = target else {
        return current.changed();
    };
    let mut nested = seen.to_vec();
    nested.push(key.clone());
    let inner = resolve_tree(
        &target, value, adjust, edition, read, around, open, &nested, hops,
    )
    .unwrap_or(target);
    // The reference's own annotations win over the referenced schema's, as they do outside a view.
    let annotations = assign(&[
        values::child(&inner, "annotations"),
        values::child(&current, "annotations"),
    ]);
    let mut came: Vec<Value> = vec![Value::String(key)];
    came.extend(values::list(&inner, INLINED).cloned().unwrap_or_default());
    let mut found = Arc::try_unwrap(inner).unwrap_or_else(|inner| (*inner).clone());
    if let Some(map) = found.as_object_mut() {
        map.insert("annotations".into(), Value::Object(annotations));
        map.insert(INLINED.into(), Value::Array(came));
    }
    Some(Arc::new(found))
}

/// Whether a test holds for a node or any under it, at any depth and through references.
pub(crate) fn some_node(
    node: &Value,
    edition: &Edition,
    test: &dyn Fn(&Value) -> bool,
    seen: &mut Vec<String>,
) -> bool {
    if !node.is_object() {
        return false;
    }
    if test(node) {
        return true;
    }
    if let Some(key) = values::string(node, "schema") {
        if !seen.iter().any(|known| known == key) {
            seen.push(key.to_string());
            if let Some(target) = reference_of(node, edition) {
                if some_node(&target, edition, test, seen) {
                    return true;
                }
            }
        }
    }
    kids(node)
        .into_iter()
        .any(|(child, _, _)| some_node(child, edition, test, seen))
}

/// Whether a field holds an object: its own, a schema's it references, or a nullable one's.
pub(crate) fn holds_object(field: &Value, edition: &Edition) -> bool {
    let Some(node) = crate::engine::resolve_node(field, edition, None) else {
        return false;
    };
    crate::derived::is_object_node(&node)
        || crate::derived::non_null_branch(&node, edition)
            .is_some_and(|branch| crate::derived::is_object_node(&branch))
}

/// Whether a value is one of a field's choices now, or the field has none. A list of choices is,
/// while one of its items still is.
fn is_choice(field: Option<&Value>, value: &Value, edition: &Edition) -> bool {
    let options = crate::derived::options(field, edition);
    if options.is_empty() {
        return true;
    }
    let offered = |item: &Value| {
        options
            .iter()
            .any(|option| values::same(&option.value, item))
    };
    match value {
        Value::Array(items) => items.iter().any(offered),
        other => offered(other),
    }
}

/// Whether a node has a field that holds an object, which is absent when it is left with no values.
fn has_object_field(node: &Value, edition: &Edition) -> bool {
    values::map(node, "properties").is_some_and(|properties| {
        properties
            .values()
            .any(|field| holds_object(field, edition))
    })
}

/// Whether a value a mutation writes holds a keyword that reads, at any depth.
fn writes_reads(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(writes_reads),
        Value::Object(map) => {
            !read_keywords(value).is_empty()
                || is_default_read(value)
                || map.values().any(writes_reads)
        }
        _ => false,
    }
}

/// Whether a mutation's operation can leave a keyword that reads: one it writes, or one in a node it writes.
fn operation_reads(operation: &Value) -> bool {
    let last = values::list(operation, "path").and_then(|path| path.last());
    let value = values::child(operation, "value");
    value.is_some_and(writes_reads)
        || (value.is_some_and(Value::is_object)
            && last
                .and_then(Value::as_str)
                .is_some_and(|last| READ_KEYWORDS.contains(&last) || last == "default"))
        || (last.and_then(Value::as_str) == Some("annotations")
            && value.is_some_and(|value| {
                is_default_read(&Value::Object(Map::from_iter([(
                    "annotations".to_string(),
                    value.clone(),
                )])))
            }))
}

/// Whether a node's own keywords or `default` are read, or can be once one of its mutations matches.
fn holds_reads(node: &Value) -> bool {
    !read_keywords(node).is_empty()
        || is_default_read(node)
        || values::list(node, "mutations").is_some_and(|mutations| {
            mutations.iter().any(|mutation| {
                values::list(mutation, "operations")
                    .is_some_and(|operations| operations.iter().any(operation_reads))
            })
        })
}

/// Whether any keyword of a node, at any depth and through references, or any `default` beside
/// them, is read rather than written, or can be once a mutation matches, so what describes the
/// node depends on the context.
pub(crate) fn reads_values(node: &Value, edition: &Edition) -> bool {
    some_node(node, edition, &holds_reads, &mut Vec::new())
}

/// Whether a node's answers follow the context, at any depth and through references: through
/// what its keywords read, or through a condition of its mutations or issues that reads more than
/// the value validated.
pub(crate) fn follows_context(node: &Value, edition: &Edition) -> bool {
    some_node(
        node,
        edition,
        &|each| {
            holds_reads(each)
                || ["mutations", "issues"].iter().any(|list| {
                    values::list(each, list).is_some_and(|entries| {
                        entries.iter().any(|entry| {
                            entry.is_object()
                                && reads_outside(
                                    values::child(entry, "conditions").unwrap_or(&Value::Null),
                                )
                        })
                    })
                })
        },
        &mut Vec::new(),
    )
}

/// Whether a node's own keywords change how a value is read.
fn reads_differently(node: &Value) -> bool {
    values::has(node, "excluded")
        || values::string(node, "blank") == Some("absent")
        || node.get("trim") == Some(&Value::Bool(true))
}

/// Whether a value a mutation writes holds a keyword that changes how a value is read.
fn holds_reading(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(holds_reading),
        Value::Object(map) => reads_differently(value) || map.values().any(holds_reading),
        _ => false,
    }
}

/// Whether a value is read otherwise than as given anywhere under a node, or can be once a
/// mutation matches, so a schema that never does costs nothing more.
pub(crate) fn reads_input(node: &Value, edition: &Edition) -> bool {
    some_node(
        node,
        edition,
        &|each| {
            reads_differently(each)
                || has_object_field(each, edition)
                || variants_of(each, edition).is_some()
                || writes_of(each, edition)
                    .iter()
                    .any(|write| holds_reading(&write.written.part))
        },
        &mut Vec::new(),
    )
}

/// A copy of values with a value at a path, so the fields around it read as they will. `[]` and
/// `*` name no one place. None for a row too far past the end of its list, or a path longer than a
/// form can have, where nothing is placed.
pub(crate) fn place(values: Option<&Value>, steps: &[Step], value: Value) -> Option<Value> {
    if steps.len() > paths::MAX_PATH_STEPS {
        return None;
    }
    let Some((step, rest)) = steps.split_first() else {
        return Some(value);
    };
    match step {
        Step::Key(key) => {
            let mut copy = values
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let placed = place(copy.get(key), rest, value)?;
            copy.insert(key.clone(), placed);
            Some(Value::Object(copy))
        }
        Step::Index(index) => {
            let mut list = values
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            // A row far past the end is a request's to name, so nothing is placed there and its
            // value is judged on its own, rather than growing a list as long as the index.
            if *index > list.len() + MAX_PLACE_GAP {
                return None;
            }
            if list.len() <= *index {
                list.resize(*index + 1, Value::Null);
            }
            let placed = place(Some(&list[*index]), rest, value)?;
            list[*index] = placed;
            Some(Value::Array(list))
        }
        _ => Some(values.cloned().unwrap_or(Value::Null)),
    }
}

/// The values with a value at a path, shared as they are where they hold it already. None where
/// `place` places nothing.
pub(crate) fn placed(values: &Arc<Value>, steps: &[Step], value: &Value) -> Option<Arc<Value>> {
    if steps.len() > paths::MAX_PATH_STEPS {
        return None;
    }
    if value_at(values, steps) == Some(value) {
        return Some(Arc::clone(values));
    }
    place(Some(values), steps, value.clone()).map(Arc::new)
}

/// The value at a path of keys and indexes, or none where it names no one place or nothing is there.
pub(crate) fn value_at<'v>(values: &'v Value, steps: &[Step]) -> Option<&'v Value> {
    steps.iter().try_fold(values, |at, step| match step {
        Step::Key(key) => at.as_object()?.get(key),
        Step::Index(index) => at.as_array()?.get(*index),
        _ => None,
    })
}

/// Calls back with the input paths conditions read, in input and valueFrom, through every group.
pub(crate) fn inputs_of(conditions: &Value, found: &mut dyn FnMut(&str)) {
    let Some(conditions) = condition_tree(conditions) else {
        return;
    };
    match &*conditions {
        Value::Array(items) => {
            for item in items {
                inputs_of(item, found);
            }
        }
        Value::Object(map) => {
            if let Some(Value::String(input)) = map.get("input") {
                found(input);
            }
            if let Some(Value::String(input)) =
                map.get("valueFrom").and_then(|from| from.get("input"))
            {
                found(input);
            }
            for group in ["and", "or", "not"] {
                if let Some(children) = map.get(group) {
                    inputs_of(children, found);
                }
            }
        }
        _ => {}
    }
}

/// A dot path, as conditions and entries write the fields they read, from a node's path, written as
/// `field` takes paths, a key quoted where a path would read it otherwise.
fn join_dots(at: &str, path: &str) -> String {
    if path.is_empty() {
        return at.to_string();
    }
    path.split('.')
        .fold(at.to_string(), |joined, key| join_key(&joined, key))
}

/// A path relative to a node joined to the node's, as `reads_of` writes them: dots between keys, and
/// none before `[]` or a key quoted in brackets. An empty path is the node's own.
fn join_read(at: &str, path: &str) -> String {
    if at.is_empty() || path.is_empty() || path.starts_with('[') {
        format!("{at}{path}")
    } else {
        format!("{at}.{path}")
    }
}

/// A path with a key after it, quoted where a path would read the key otherwise.
fn join_key(at: &str, key: &str) -> String {
    crate::paths::join_key(at, key)
}

/// The part of a node that a mutation's operation writes.
pub(crate) struct Written {
    /// The field it writes into, relative to the mutation's node, or an empty path for that node.
    pub at: String,
    /// The object that field sits in, when it is not the mutation's node itself.
    pub owner: Option<String>,
    /// What the field's node holds where nothing matches.
    pub before: Option<Value>,
    /// The path left inside the field's node: empty when the whole node is written.
    pub rest: Vec<Value>,
    /// The field's node as the operation writes it, with nothing but what it writes.
    pub part: Value,
    /// The schemas its path goes past, each with the field that references it.
    pub past: Vec<(String, Arc<Value>)>,
}

/// Follows an operation's path through `properties`, `items` and references to the field it writes into.
fn written_by(operation: &Value, node: &Value, edition: &Edition) -> Written {
    let path: &[Value] = values::list(operation, "path").map_or(&[], Vec::as_slice);
    let mut at = String::new();
    let mut owner: Option<String> = None;
    let mut before: Option<Followed<'_>> = Some(Followed::Own(node));
    let mut index = 0;
    let mut past: Vec<(String, Arc<Value>)> = Vec::new();
    while index < path.len() {
        let next = path.get(index + 1);
        let mut passed: Vec<String> = Vec::new();
        let mut each: Option<Followed<'_>> = before.clone();
        while let Some(key) = each
            .as_ref()
            .and_then(|each| values::string(each, "schema").map(str::to_string))
        {
            let target = each.as_ref().and_then(|each| reference_of(each, edition));
            let Some(target) = target.filter(|target| target.is_object() && !passed.contains(&key))
            else {
                break;
            };
            passed.push(key);
            past.push((at.clone(), Arc::clone(&target)));
            each = Some(Followed::Shared(target));
        }
        before = before.and_then(|before| match before {
            Followed::Own(own) => follow_node(own, edition),
            Followed::Shared(shared) => {
                let followed = follow_node(&shared, edition)?.changed();
                Some(Followed::Shared(followed.unwrap_or(shared)))
            }
        });
        match (path[index].as_str(), next) {
            (Some("properties"), Some(Value::String(name))) => {
                owner = Some(at.clone());
                at = join_key(&at, name);
                before = before.and_then(|before| {
                    edition.inside(&before, |node| {
                        values::child(values::child(node, "properties")?, name)
                    })
                });
                index += 2;
            }
            (Some("items"), _) => {
                at = format!("{at}[]");
                before = before.and_then(|before| {
                    edition.inside(&before, |node| values::child(node, "items"))
                });
                index += 1;
            }
            (Some("oneOf"), Some(Value::Number(number))) => {
                // A branch's fields sit where the node's do.
                let branch = number.as_u64().unwrap_or(u64::MAX) as usize;
                before = before.and_then(|before| {
                    edition.inside(&before, |node| values::list(node, "oneOf")?.get(branch))
                });
                index += 2;
            }
            _ => break,
        }
    }
    // What the field holds of the list a change to what is required reaches, which is all it is asked for.
    let before = path
        .get(index)
        .and_then(Value::as_str)
        .filter(|keyword| matches!(*keyword, "required" | "dependentRequired"))
        .and_then(|keyword| {
            let held = values::child(before.as_ref()?, keyword)?;
            Some(Value::Object(Map::from_iter([(
                keyword.to_string(),
                held.clone(),
            )])))
        });
    let rest: Vec<Value> = path[index..].to_vec();
    let mut part = values::child(operation, "value")
        .cloned()
        .unwrap_or(Value::Null);
    for step in rest.iter().rev() {
        part = match step {
            Value::String(key) => Value::Object(Map::from_iter([(key.clone(), part)])),
            _ => Value::Array(vec![part]),
        };
    }
    Written {
        at,
        owner,
        before,
        rest,
        part,
        past,
    }
}

/// An operation of a node's mutations, with its mutation and what it writes.
pub(crate) struct Write<'n> {
    pub mutation: &'n Value,
    pub operation: &'n Value,
    pub written: Written,
}

/// Every operation of a node's mutations, with its mutation and what it writes.
pub(crate) fn writes_of<'n>(node: &'n Value, edition: &Edition) -> Vec<Write<'n>> {
    let mut writes = Vec::new();
    for mutation in values::list(node, "mutations").into_iter().flatten() {
        for operation in values::list(mutation, "operations").into_iter().flatten() {
            if values::list(operation, "path").is_some() {
                writes.push(Write {
                    mutation,
                    operation,
                    written: written_by(operation, node, edition),
                });
            }
        }
    }
    writes
}

/// The object around the field an operation writes into, whose fields a lookup there reads.
fn owner_of(at: &str, written: &Written, owner: Option<&str>) -> Option<String> {
    match &written.owner {
        Some(own) => Some(join_read(at, own)),
        None => owner.map(str::to_string),
    }
}

/// The fields, relative to a node, that the conditions of its mutations and issues read, at any
/// depth and through references, and those a keyword looks up its value by, as `field` takes paths.
pub(crate) fn reads_of(node: Option<&Value>, edition: &Edition) -> Vec<String> {
    #[allow(clippy::too_many_arguments)]
    fn visit(
        current: &Value,
        at: &str,
        seen: &[String],
        owner: Option<&str>,
        edition: &Edition,
        reads: &mut Vec<String>,
    ) {
        if !current.is_object() {
            return;
        }
        let add = |read: String, reads: &mut Vec<String>| {
            if !reads.contains(&read) {
                reads.push(read);
            }
        };
        // A lookup's key is a field beside this one, which nothing names from the field itself.
        if let Some(owner) = owner {
            for keyword in read_keywords(current) {
                let mut found = Vec::new();
                inputs_of_source(&current[keyword], &mut |path| {
                    found.push(join_dots(owner, path))
                });
                for read in found {
                    add(read, reads);
                }
            }
        }
        for list in ["mutations", "issues"] {
            for entry in values::list(current, list).into_iter().flatten() {
                let mut found = Vec::new();
                inputs_of(
                    entry
                        .get("conditions")
                        .filter(|_| entry.is_object())
                        .unwrap_or(&Value::Null),
                    &mut |path| found.push(join_dots(at, path)),
                );
                for read in found {
                    add(read, reads);
                }
            }
        }
        // What a mutation writes reads once it matches, as what the node holds does.
        for write in writes_of(current, edition) {
            let written = &write.written;
            visit(
                &written.part,
                &join_read(at, &written.at),
                seen,
                owner_of(at, written, owner).as_deref(),
                edition,
                reads,
            );
        }
        // What tells variants apart is read, to know which fields there are.
        if let Some(variants) = variants_of(current, edition) {
            add(join_key(at, &variants.key), reads);
        }
        // A key that brings others is read, to know whether they are required.
        for trigger in values::map(current, "dependentRequired")
            .into_iter()
            .flat_map(Map::keys)
        {
            add(join_key(at, trigger), reads);
        }
        if let Some(key) = values::string(current, "schema") {
            if !seen.iter().any(|known| known == key) {
                if let Some(target) = reference_of(current, edition) {
                    let mut nested = seen.to_vec();
                    nested.push(key.to_string());
                    visit(&target, at, &nested, owner, edition, reads);
                }
            }
        }
        for (child, name, many) in kids(current) {
            let child_at = match (name, many) {
                (Some(name), _) => join_key(at, name),
                (None, Some("[]")) => format!("{at}[]"),
                (None, Some(many)) => join_read(at, many),
                (None, None) => at.to_string(),
            };
            let child_owner = if name.is_some() || many == Some("*") {
                Some(at)
            } else {
                owner
            };
            visit(child, &child_at, seen, child_owner, edition, reads);
        }
    }
    let mut reads = Vec::new();
    if let Some(node) = node {
        visit(node, "", &[], None, edition, &mut reads);
    }
    reads
}

/// The names a value lists, a string, strings, or the lists of a map, for a change to what is required.
fn names_in(value: &Value, into: &mut Vec<String>) {
    match value {
        Value::String(name) => {
            if !into.contains(name) {
                into.push(name.clone());
            }
        }
        Value::Array(items) => items.iter().for_each(|item| names_in(item, into)),
        Value::Object(map) => map.values().for_each(|item| names_in(item, into)),
        _ => {}
    }
}

/// What `dependents_of` gathers: what each field read changes, the entries that report, and the
/// fields whose exclusion another decides.
/// Names once each, in the order first added.
#[derive(Clone, Default)]
struct OrderedSet {
    list: Vec<String>,
    held: HashSet<String>,
}

impl OrderedSet {
    fn add(&mut self, name: &str) {
        if !self.held.contains(name) {
            self.held.insert(name.to_string());
            self.list.push(name.to_string());
        }
    }
}

struct Dependents {
    index: BTreeMap<String, OrderedSet>,
    entries: Vec<(Vec<String>, String)>,
    hides: Vec<(String, String)>,
    /// The places whose `required` a mutation writes, and those it writes whole, which can change
    /// what an object always requires.
    rewritten: Vec<String>,
}

impl Dependents {
    fn add(&mut self, read: &str, target: &str) {
        if target.is_empty() || target == read {
            return;
        }
        self.index.entry(read.to_string()).or_default().add(target);
    }

    fn size(&self) -> usize {
        self.index.values().map(|set| set.list.len()).sum()
    }
}

/// The fields, relative to a node, that one of its mutation's operations changes: the field it
/// writes into, or for a change to what that object requires, every field it names. One that sets
/// or removes a whole list changes every field the list can hold too, whether the node, another
/// mutation or a schema it reaches into put it there.
fn changed_fields(
    operation: &Value,
    written: &Written,
    listed: &dyn Fn(&str, &str) -> Vec<Value>,
    edition: &Edition,
) -> Vec<String> {
    let at = &written.at;
    let keyword = written.rest.first().and_then(Value::as_str);
    if let Some(keyword @ ("required" | "dependentRequired")) = keyword {
        let mut names = Vec::new();
        if let Some(value) = values::child(operation, "value") {
            names_in(value, &mut names);
        }
        if matches!(values::string(operation, "op"), Some("set" | "remove")) {
            if let Some(held) = written
                .before
                .as_ref()
                .and_then(|before| values::child(before, keyword))
            {
                names_in(held, &mut names);
            }
            for other in listed(at, keyword) {
                names_in(&other, &mut names);
            }
            // A change to one use of a schema comes after the schema's own, so it undoes those too.
            for (from, node) in &written.past {
                for write in writes_of(node, edition) {
                    if &join_read(from, &write.written.at) == at
                        && write.written.rest.first().and_then(Value::as_str) == Some(keyword)
                    {
                        if let Some(value) = values::child(write.operation, "value") {
                            names_in(value, &mut names);
                        }
                    }
                }
            }
        }
        return names.iter().map(|name| join_key(at, name)).collect();
    }
    if at.is_empty() {
        Vec::new()
    } else {
        vec![at.clone()]
    }
}

/// Whether a field holds an object: its own, a schema's it references, or one with branches.
fn holds_object_node(field: &Value, edition: &Edition) -> bool {
    let target = if values::string(field, "schema").is_some() {
        reference_of(field, edition)
    } else {
        Some(Arc::new(field.clone()))
    };
    target.is_some_and(|target| {
        values::string(&target, "type") == Some("object")
            || values::map(&target, "properties").is_some()
            || values::list(&target, "oneOf").is_some()
    })
}

/// The names of the fields an object node holds, through references and branches.
fn own_fields(current: &Value, seen: &[String], edition: &Edition, found: &mut OrderedSet) {
    if !current.is_object() {
        return;
    }
    if let Some(key) = values::string(current, "schema") {
        if !seen.iter().any(|known| known == key) {
            if let Some(target) = reference_of(current, edition) {
                let mut nested = seen.to_vec();
                nested.push(key.to_string());
                own_fields(&target, &nested, edition, found);
            }
        }
        return;
    }
    for name in values::map(current, "properties")
        .into_iter()
        .flat_map(Map::keys)
    {
        found.add(name);
    }
    // A key an open object requires without listing decides whether it is there, too.
    for name in values::list(current, "required").into_iter().flatten() {
        if let Some(name) = name.as_str() {
            found.add(name);
        }
    }
    for branch in values::list(current, "oneOf").into_iter().flatten() {
        own_fields(branch, seen, edition, found);
    }
}

/// The paths of everything inside a node, at every depth.
fn inside(current: &Value, at: &str, seen: &[String], edition: &Edition, found: &mut OrderedSet) {
    if !current.is_object() {
        return;
    }
    if let Some(key) = values::string(current, "schema") {
        if !seen.iter().any(|known| known == key) {
            if let Some(target) = reference_of(current, edition) {
                let mut nested = seen.to_vec();
                nested.push(key.to_string());
                inside(&target, at, &nested, edition, found);
            }
        }
        return;
    }
    for (child, name, many) in kids(current) {
        let path = child_path(at, name, many);
        if name.is_some() || many.is_some() {
            found.add(&path);
        }
        inside(child, &path, seen, edition, found);
    }
}

fn child_path(at: &str, name: Option<&str>, many: Option<&'static str>) -> String {
    match (name, many) {
        (Some(name), _) => join_key(at, name),
        (None, Some("[]")) => format!("{at}[]"),
        (None, Some(many)) => join_read(at, many),
        (None, None) => at.to_string(),
    }
}

fn optionals(
    current: &Value,
    at: &str,
    seen: &[String],
    edition: &Edition,
    state: &mut Dependents,
) {
    if !current.is_object() {
        return;
    }
    if let Some(key) = values::string(current, "schema") {
        if !seen.iter().any(|known| known == key) {
            if let Some(target) = reference_of(current, edition) {
                let mut nested = seen.to_vec();
                nested.push(key.to_string());
                optionals(&target, at, &nested, edition, state);
            }
        }
        return;
    }
    for (child, name, many) in kids(current) {
        let path = child_path(at, name, many);
        // An object the parent always requires is there whatever its fields hold, so they decide
        // nothing about it, unless a mutation can change what the parent requires.
        let always = name.is_some_and(|name| {
            values::list(current, "required")
                .is_some_and(|required| required.iter().any(|item| item.as_str() == Some(name)))
                && !state.rewritten.iter().any(|place| place == at)
                && !takes_null(child, edition, 0)
        });
        if name.is_some() && !always && holds_object_node(child, edition) {
            let mut fields = OrderedSet::default();
            own_fields(child, seen, edition, &mut fields);
            let fields: Vec<String> = fields
                .list
                .iter()
                .map(|field| join_key(&path, field))
                .collect();
            let mut reads = OrderedSet::default();
            inside(child, &path, seen, edition, &mut reads);
            for read in &reads.list {
                for field in &fields {
                    state.add(read, field);
                }
            }
        }
        optionals(child, &path, seen, edition, state);
    }
}

/// Which fields, relative to a node, to validate again when another changes: for each field the
/// conditions of a mutation or an issue entry read, at any depth and through references, the
/// fields that mutation changes and the field that entry reports at, whether its conditions match
/// now or not, as `reads_of` writes paths.
pub(crate) fn dependents_of(
    node: Option<&Value>,
    edition: &Edition,
) -> BTreeMap<String, Vec<String>> {
    fn visit(
        current: &Value,
        at: &str,
        seen: &[String],
        owner: Option<&str>,
        edition: &Edition,
        state: &mut Dependents,
    ) {
        if !current.is_object() {
            return;
        }
        if let Some(owner) = owner {
            for keyword in read_keywords(current) {
                let mut found = Vec::new();
                inputs_of_source(&current[keyword], &mut |path| {
                    found.push(join_dots(owner, path))
                });
                for read in found {
                    state.add(&read, at);
                }
            }
        }
        let writes = writes_of(current, edition);
        let listed = |field: &str, keyword: &str| -> Vec<Value> {
            writes
                .iter()
                .filter(|write| {
                    write.written.at == field
                        && write.written.rest.first().and_then(Value::as_str) == Some(keyword)
                })
                .filter_map(|write| values::child(write.operation, "value").cloned())
                .collect()
        };
        for write in &writes {
            let written = &write.written;
            let fields = changed_fields(write.operation, written, &listed, edition);
            // A field written whole is excluded, or not, as what is written says.
            let excludes = written.rest.is_empty() || child_of(&written.part, "excluded").is_some();
            if written.rest.is_empty() || written.rest[0].as_str() == Some("required") {
                state.rewritten.push(join_read(at, &written.at));
            }
            let mut paths = Vec::new();
            inputs_of(
                values::child(write.mutation, "conditions").unwrap_or(&Value::Null),
                &mut |path| paths.push(join_dots(at, path)),
            );
            for path in paths {
                for field in &fields {
                    let target = join_read(at, field);
                    state.add(&path, &target);
                    if excludes {
                        state.hides.push((path.clone(), target));
                    }
                }
            }
            // What it writes reads once the mutation matches, as what the node holds does.
            visit(
                &written.part,
                &join_read(at, &written.at),
                seen,
                owner_of(at, written, owner).as_deref(),
                edition,
                state,
            );
        }
        for entry in values::list(current, "issues").into_iter().flatten() {
            if !entry.is_object() {
                continue;
            }
            let target = match values::string(entry, "path") {
                Some(path) => join_dots(at, path),
                None => at.to_string(),
            };
            let mut reads = Vec::new();
            inputs_of(
                values::child(entry, "conditions").unwrap_or(&Value::Null),
                &mut |path| reads.push(join_dots(at, path)),
            );
            for param in values::map(entry, "params")
                .into_iter()
                .flat_map(Map::values)
            {
                inputs_of_source(param, &mut |path| reads.push(join_dots(at, path)));
            }
            state.entries.push((reads, target));
        }
        // Choosing another variant takes away the fields of the one before.
        if let Some(variants) = variants_of(current, edition) {
            let by = join_key(at, &variants.key);
            for branch in &variants.branches {
                for name in values::map(&branch.node, "properties")
                    .into_iter()
                    .flat_map(Map::keys)
                {
                    state.add(&by, &join_key(at, name));
                    if *name != variants.key {
                        state.hides.push((by.clone(), join_key(at, name)));
                    }
                }
            }
        }
        for (trigger, brings) in values::map(current, "dependentRequired")
            .into_iter()
            .flatten()
        {
            let mut names = Vec::new();
            names_in(brings, &mut names);
            for name in names {
                state.add(&join_key(at, trigger), &join_key(at, &name));
            }
        }
        if let Some(key) = values::string(current, "schema") {
            if !seen.iter().any(|known| known == key) {
                if let Some(target) = reference_of(current, edition) {
                    let mut nested = seen.to_vec();
                    nested.push(key.to_string());
                    visit(&target, at, &nested, owner, edition, state);
                }
            }
        }
        for (child, name, many) in kids(current) {
            let child_at = match (name, many) {
                (Some(name), _) => join_key(at, name),
                (None, Some("[]")) => format!("{at}[]"),
                (None, Some(many)) => join_read(at, many),
                (None, None) => at.to_string(),
            };
            let child_owner = if name.is_some() || many == Some("*") {
                Some(at)
            } else {
                owner
            };
            visit(child, &child_at, seen, child_owner, edition, state);
        }
    }
    let mut state = Dependents {
        index: BTreeMap::new(),
        entries: Vec::new(),
        hides: Vec::new(),
        rewritten: Vec::new(),
    };
    if let Some(node) = node {
        visit(node, "", &[], None, edition, &mut state);
        // An optional object left with no values once read is not there, so each field inside one
        // decides whether its own fields are asked for, at every depth.
        optionals(node, "", &[], edition, &mut state);
    }
    // Entries judge no shape themselves, so one pass over what the rest can change is enough.
    let shaped: Vec<(String, Vec<String>)> = state
        .index
        .iter()
        .map(|(read, fields)| (read.clone(), fields.list.clone()))
        .collect();
    for (reads, target) in std::mem::take(&mut state.entries) {
        for read in &reads {
            state.add(read, &target);
        }
        for (changed, fields) in &shaped {
            if fields.iter().any(|field| reads.contains(field)) {
                state.add(changed, &target);
            }
        }
    }
    // Rules read an excluded field as absent, so what decides that decides what they answer too,
    // through as many fields as exclude one another in turn.
    let hides = std::mem::take(&mut state.hides);
    let mut before = usize::MAX;
    while !hides.is_empty() && before != state.size() {
        before = state.size();
        for (by, field) in &hides {
            let snapshot: Vec<(String, Vec<String>)> = state
                .index
                .iter()
                .map(|(read, fields)| (read.clone(), fields.list.clone()))
                .collect();
            for (read, fields) in snapshot {
                if read == *field
                    || read.starts_with(&format!("{field}."))
                    || read.starts_with(&format!("{field}[]"))
                {
                    for target in fields {
                        state.add(by, &target);
                    }
                }
            }
        }
    }
    state
        .index
        .into_iter()
        .map(|(read, fields)| (read, fields.list))
        .collect()
}

/// A path as `reads_of` writes it, with `[]` for every index.
pub(crate) fn canonical_read(steps: &[Step]) -> String {
    let general: Vec<Step> = steps
        .iter()
        .map(|step| match step {
            Step::Index(_) => Step::Items,
            step => step.clone(),
        })
        .collect();
    crate::paths::format(&general)
}

/// A dependent's path for a form library, by the row and the key of the field that changed where
/// the two share a list or an open object, so a row's dependents are that row's: `items[].price`
/// for `items.2.room` is `items.2.price`, and `labels.*.note` for `labels.nl.text` is
/// `labels.nl.note`. What they do not share keeps `[]` and `*`. `read` is what the change was
/// found by, as `reads_of` writes it.
pub(crate) fn place_dependent(dependent: &str, read: &str, changed: &[Step]) -> String {
    let mut placed = crate::paths::parse(dependent);
    let shared = placed
        .iter_mut()
        .zip(crate::paths::parse(read))
        .zip(changed);
    for ((step, read), changed) in shared {
        if *step != read {
            break;
        }
        *step = changed.clone();
    }
    crate::paths::format(&placed)
}

/// What a form has yet to fill: every field required now, and those of them without a value.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[non_exhaustive]
pub struct SchemaProgress {
    /// Every field required now, by dots with each row's index, in the order the rules list them.
    pub required: Vec<String>,
    /// Those of them without a value.
    pub missing: Vec<String>,
}

/// The fields required now in a value, by dots with each row's index, with each node's matching
/// mutations applied for the value at it, inside the objects and rows the value holds, and those
/// of them without a value.
pub(crate) fn progress_of(
    node: &Value,
    value: &Value,
    adjust: Adjust<'_>,
    edition: &Edition,
    // What keywords read, so a list of choices a lookup gives is the field's choices now.
    read: Reader<'_>,
) -> SchemaProgress {
    #[allow(clippy::too_many_arguments)]
    fn visit(
        current: &Value,
        at: &str,
        value: &Value,
        // The schemas followed at this place in the value, which going deeper into it starts
        // again, so a schema that holds itself counts at every depth, as far as validating
        // follows one.
        seen: &[String],
        hops: usize,
        depth: usize,
        adjust: Adjust<'_>,
        edition: &Edition,
        read: Reader<'_>,
        result: &mut SchemaProgress,
    ) {
        if depth > MAX_REFERENCE_DEPTH {
            return;
        }
        let mut resolved = adjust(current, Some(value)).rules;
        let mut followed: Vec<String> = seen.to_vec();
        while let Some(key) = values::string(&resolved, "schema").map(str::to_string) {
            if followed.contains(&key) {
                return;
            }
            followed.push(key);
            let Some(target) = reference_of(&resolved, edition) else {
                return;
            };
            let changed = adjust(&target, Some(value)).rules.changed();
            resolved = Followed::Shared(changed.unwrap_or(target));
        }
        // The variant the value says it is, or the branch that takes it, such as a nullable object's.
        let branch = variant_for(&resolved, Some(value), edition)
            .or_else(|| sole_branch(&resolved, value, edition).map(|branch| edition.alone(branch)));
        if let Some(branch) = branch.filter(|_| hops < MAX_REFERENCE_DEPTH) {
            return visit(
                &branch,
                at,
                value,
                &followed,
                hops + 1,
                depth,
                adjust,
                edition,
                read,
                result,
            );
        }
        if !resolved.is_object() {
            return;
        }
        if let Value::Array(list) = value {
            let Some(items) = values::child(&resolved, "items") else {
                return;
            };
            for (index, item) in list.iter().enumerate() {
                visit(
                    items,
                    &join_read(at, &index.to_string()),
                    item,
                    &[],
                    0,
                    depth + 1,
                    adjust,
                    edition,
                    read,
                    result,
                );
            }
            return;
        }
        let Some(object) = value.as_object() else {
            return;
        };
        let properties = values::map(&resolved, "properties");
        let keys = required_keys(&resolved, value);
        for (name, _) in &keys {
            let field = properties.and_then(|properties| properties.get(name));
            // An object is no field to fill: its own required fields are, below.
            if field.is_some_and(is_excluded)
                || field.is_some_and(|field| holds_object(field, edition))
            {
                continue;
            }
            let path = join_key(at, name);
            result.required.push(path.clone());
            let given = object.get(name);
            let missing = match given {
                None => true,
                Some(Value::Array(list)) if list.is_empty() => true,
                Some(given) => {
                    // The choices it has now, such as those a lookup by another field gives.
                    let choices = field.map(|field| {
                        if read_keywords(field).is_empty() {
                            field.clone()
                        } else {
                            describe_keywords(field, read, Some(value))
                        }
                    });
                    !is_choice(choices.as_ref(), given, edition)
                }
            };
            if missing {
                result.missing.push(path);
            }
        }
        let mut deeper = |node: &Value, name: &str, value: &Value, seen: &[String]| {
            let at = join_key(at, name);
            // A value can nest further than a small thread's stack holds.
            values::deeper(|| {
                visit(
                    node,
                    &at,
                    value,
                    seen,
                    0,
                    depth + 1,
                    adjust,
                    edition,
                    read,
                    result,
                )
            })
        };
        if let Some(properties) = properties {
            // In name order, which every SDK can follow whatever its maps keep.
            let mut names: Vec<&String> = properties.keys().collect();
            names.sort();
            for name in names {
                let field = &properties[name];
                if let Some(child) = object.get(name) {
                    deeper(field, name, child, &[]);
                } else if keys.iter().any(|(key, _)| key == name)
                    && !is_excluded(field)
                    && holds_object(field, edition)
                {
                    // A required object nothing was entered for counts what it asks for.
                    deeper(field, name, &Value::Object(Map::new()), &followed);
                }
            }
        }
        let Some(additional) =
            values::child(&resolved, "additionalProperties").filter(|node| node.is_object())
        else {
            return;
        };
        let mut others: Vec<&String> = object
            .keys()
            .filter(|name| properties.map_or(true, |properties| !properties.contains_key(*name)))
            .collect();
        others.sort();
        for name in others {
            deeper(additional, name, &object[name], &[]);
        }
    }
    let mut result = SchemaProgress::default();
    visit(
        node,
        "",
        value,
        &[],
        0,
        0,
        adjust,
        edition,
        read,
        &mut result,
    );
    result
}

/// What a schema reads from outside its value: conditions to answer, and sources to read.
#[derive(Default)]
pub(crate) struct OutsideReads {
    pub conditions: Vec<Value>,
    pub sources: Vec<Value>,
}

/// The parts of a source that read outside the value: an attribute or a variable, and a lookup's table and key.
fn outside_sources(source: &Value, into: &mut Vec<Value>) {
    let Some(map) = source.as_object() else {
        return;
    };
    if matches!(map.get("input"), Some(Value::String(_))) {
        return;
    }
    if let Some(lookup) = map.get("lookup").and_then(Value::as_object) {
        if !matches!(lookup.get("table"), Some(Value::Object(_))) {
            outside_sources(&Value::Object(lookup.clone()), into);
        }
        if let Some(key) = map.get("key") {
            outside_sources(key, into);
        }
        return;
    }
    into.push(source.clone());
}

/// The leaves of conditions that read outside the value, each alone, and the sources compared with it.
fn outside_leaves(conditions: &Value, reads: &mut OutsideReads) {
    let Some(tree) = condition_tree(conditions) else {
        return;
    };
    match &*tree {
        Value::Array(items) => {
            for item in items {
                outside_leaves(item, reads);
            }
        }
        Value::String(text) => {
            if text != "*" {
                reads.conditions.push(Value::String(text.clone()));
            }
        }
        Value::Object(map) => {
            let groups = ["and", "or", "not"];
            for group in groups {
                if let Some(children) = map.get(group) {
                    outside_leaves(children, reads);
                }
            }
            if groups.iter().any(|group| map.contains_key(*group)) {
                return;
            }
            let from = map.get("valueFrom");
            if matches!(map.get("input"), Some(Value::String(_))) {
                // The value's own side is the input, so only the other side reads outside.
                if let Some(from) = from {
                    outside_sources(from, &mut reads.sources);
                }
                return;
            }
            if from
                .and_then(Value::as_object)
                .is_some_and(|from| matches!(from.get("input"), Some(Value::String(_))))
            {
                // Compared with a field, so what the leaf's own side reads is what can change.
                if let Some(attribute) = map.get("attribute").filter(|each| each.is_string()) {
                    reads
                        .sources
                        .push(serde_json::json!({ "attribute": attribute }));
                } else if let Some(variable) = map.get("variable").filter(|each| each.is_string()) {
                    let mut source = Map::new();
                    if let Some(feature) = map.get("feature") {
                        source.insert("feature".into(), feature.clone());
                    }
                    source.insert("variable".into(), variable.clone());
                    if let Some(path) = map.get("path") {
                        source.insert("path".into(), path.clone());
                    }
                    reads.sources.push(Value::Object(source));
                }
                return;
            }
            reads.conditions.push(Value::Object(map.clone()));
        }
        _ => {}
    }
}

/// What a schema reads from outside its value, at any depth, through references and what its
/// mutations write: the leaves of its mutations' and issue entries' conditions, each alone, and
/// every attribute, variable or table its keywords, defaults and entries' params read. Answering
/// them tells whether the same value could validate otherwise, without the context itself.
pub(crate) fn outside_reads_of(node: &Value, edition: &Edition) -> OutsideReads {
    let reads = std::cell::RefCell::new(OutsideReads::default());
    fn collect(each: &Value, edition: &Edition, reads: &std::cell::RefCell<OutsideReads>) {
        let mut found = reads.borrow_mut();
        for keyword in read_keywords(each) {
            outside_sources(&each[keyword], &mut found.sources);
        }
        if is_default_read(each) {
            if let Some(default) = values::child(each, "annotations")
                .and_then(|annotations| values::child(annotations, "default"))
            {
                outside_sources(default, &mut found.sources);
            }
        }
        for keyword in ["mutations", "issues"] {
            for entry in values::list(each, keyword).into_iter().flatten() {
                if !entry.is_object() {
                    continue;
                }
                outside_leaves(
                    values::child(entry, "conditions").unwrap_or(&Value::Null),
                    &mut found,
                );
                for param in values::map(entry, "params")
                    .into_iter()
                    .flat_map(Map::values)
                {
                    outside_sources(param, &mut found.sources);
                }
            }
        }
        drop(found);
        for write in writes_of(each, edition) {
            if write.written.part.is_object() {
                some_node(
                    &write.written.part,
                    edition,
                    &|written| {
                        collect(written, edition, reads);
                        false
                    },
                    &mut Vec::new(),
                );
            }
        }
    }
    some_node(
        node,
        edition,
        &|each| {
            collect(each, edition, &reads);
            false
        },
        &mut Vec::new(),
    );
    reads.into_inner()
}
