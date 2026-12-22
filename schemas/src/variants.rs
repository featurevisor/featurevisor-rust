//! A `oneOf` whose branches one field tells apart, as one object for a value.

use crate::engine::{annotations_of, follow_node, Followed};
use crate::nodes::{once, Kept, Made};
use crate::store::Edition;
use crate::values;
use serde_json::{Map, Value};
use std::sync::{Arc, OnceLock};

/// A `oneOf` whose branches are objects told apart by one field, which holds another constant in each.
pub(crate) struct Variants {
    /// The field that tells the branches apart, such as `method`.
    pub key: String,
    pub branches: Vec<Branch>,
    /// The node as one object with no branch, then with each, once a value asks for it.
    settled: Vec<OnceLock<Made>>,
    /// Whether these are kept for the node, so what is made of them is kept too.
    kept: bool,
}

pub(crate) struct Branch {
    pub node: Arc<Value>,
    /// The constant the field holds in this branch.
    pub value: Value,
}

fn has_field(node: &Value, key: &str) -> bool {
    values::map(node, "properties").is_some_and(|properties| properties.contains_key(key))
}

/// The constant a branch's field holds, or none for a field that holds no one text, number or boolean.
fn constant_at(branch: &Value, key: &str, edition: &Edition) -> Option<Value> {
    let field = values::child(values::child(branch, "properties")?, key)?;
    let constant = follow_node(field, edition)?.get("const").cloned()?;
    (!constant.is_null() && !constant.is_array() && !constant.is_object()).then_some(constant)
}

/// Where the node of variants no value has chosen yet says so, which takes any key only until one is chosen.
pub(crate) const UNCHOSEN: &str = "\u{0}unchosen";

/// The variants a node has, or none for one that has none, kept for a node of the edition.
pub(crate) fn variants_of(node: &Value, edition: &Edition) -> Option<Arc<Variants>> {
    values::list(node, "oneOf")?;
    variants_in(edition.kept(node).as_deref(), node, edition)
}

/// The same with what is kept of the node, where that is known.
pub(crate) fn variants_in(
    kept: Option<&Kept>,
    node: &Value,
    edition: &Edition,
) -> Option<Arc<Variants>> {
    once(
        kept,
        |kept| &kept.variants,
        || found_in(node, edition, kept.is_some()).map(Arc::new),
    )
}

fn found_in(node: &Value, edition: &Edition, kept: bool) -> Option<Variants> {
    let list = values::list(node, "oneOf")?;
    let mut nodes: Vec<Arc<Value>> = Vec::new();
    for branch in list {
        let followed = follow_node(branch, edition)?;
        // A branch that is the node itself would be a variant of itself without end, which lint refuses.
        if let Followed::Shared(shared) = &followed {
            if **shared == *node {
                return None;
            }
        }
        nodes.push(edition.shared(followed));
    }
    let objects = nodes.iter().all(|branch| {
        values::map(branch, "properties").is_some()
            && values::child(branch, "type").map_or(true, |kind| kind.as_str() == Some("object"))
    });
    if nodes.len() < 2 || !objects {
        return None;
    }
    // In name order, so every SDK finds the same one. Lint refuses a second.
    let mut names: Vec<&String> = values::map(&nodes[0], "properties")?.keys().collect();
    names.sort();
    let found = names.into_iter().find_map(|key| {
        let constants: Vec<Option<Value>> = nodes
            .iter()
            .map(|branch| constant_at(branch, key, edition))
            .collect();
        let distinct = constants.iter().enumerate().all(|(index, value)| {
            value.as_ref().is_some_and(|value| {
                constants[..index]
                    .iter()
                    .flatten()
                    .all(|earlier| !values::same(earlier, value))
            })
        });
        distinct.then(|| (key.clone(), constants))
    });
    let (key, constants) = found?;
    Some(Variants {
        key,
        settled: std::iter::repeat_with(OnceLock::new)
            .take(nodes.len() + 1)
            .collect(),
        branches: nodes
            .into_iter()
            .zip(constants)
            .map(|(node, value)| Branch {
                node,
                value: value.unwrap_or(Value::Null),
            })
            .collect(),
        kept,
    })
}

impl Variants {
    /// The branch a value says it is, or -1 while its field is missing or holds no branch's constant.
    pub(crate) fn chosen(&self, value: &Value) -> isize {
        let Some(given) = values::child(value, &self.key) else {
            return -1;
        };
        self.branches
            .iter()
            .position(|branch| values::same(&branch.value, given))
            .map_or(-1, |index| index as isize)
    }

    /// The node these are of as one object, with one of its branches or, for -1, with none.
    pub(crate) fn settled(&self, node: &Value, index: isize, edition: &Edition) -> &Made {
        let slot = &self.settled[(index + 1) as usize];
        if let Some(made) = slot.get() {
            return made;
        }
        let made = Made::of(Arc::new(settle(node, self, index, edition)));
        let made = slot.get_or_init(|| made);
        if self.kept {
            edition.hold(&made.node);
        }
        made
    }

    /// Whether a field belongs to one of the branches, rather than to them all.
    fn has(&self, key: &str) -> bool {
        self.branches
            .iter()
            .any(|branch| has_field(&branch.node, key))
    }

    /// The fields a value holds that belong only to variants it is not, such as a card's on a bank
    /// transfer. `own` is the node as the variant it is.
    pub(crate) fn strays(&self, own: &Value, value: &Value) -> Vec<String> {
        value
            .as_object()
            .into_iter()
            .flatten()
            .map(|(key, _)| key)
            .filter(|key| !has_field(own, key) && self.has(key))
            .cloned()
            .collect()
    }
}

/// Merges maps, a later one over an earlier, as the contract's own keys do. What is no map is left out.
pub(crate) fn assign(parts: &[Option<&Value>]) -> Map<String, Value> {
    let mut merged = Map::new();
    for part in parts.iter().flatten() {
        if let Some(map) = part.as_object() {
            merged.extend(map.iter().map(|(key, value)| (key.clone(), value.clone())));
        }
    }
    merged
}

/// Two lists as one, where what is no list is none.
fn listed(first: Option<&Value>, second: Option<&Value>) -> Vec<Value> {
    let mut list: Vec<Value> = first.and_then(Value::as_array).cloned().unwrap_or_default();
    list.extend(
        second
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
    );
    list
}

/// The field that tells the variants apart, as a form offers it: a choice of every variant, with
/// what each branch's annotations say about it, under what the node itself says of the field
/// beside its `oneOf`.
fn choice_of(node: &Value, variants: &Variants, edition: &Edition) -> Value {
    let shared = values::child(node, "properties")
        .and_then(|properties| values::child(properties, &variants.key));
    if let Some(shared) = shared.filter(|shared| shared.is_object()) {
        if values::has(shared, "schema") || values::has(shared, "enum") {
            return shared.clone();
        }
    }
    let mut options = Map::new();
    let members = values::list(node, "oneOf").cloned().unwrap_or_default();
    for (member, branch) in members.iter().zip(&variants.branches) {
        let mut said = annotations_of(member, edition, &mut Vec::new()).unwrap_or_default();
        said.remove("order");
        if !said.is_empty() {
            let name = branch
                .value
                .as_str()
                .map_or_else(|| values::stringify(&branch.value), str::to_string);
            options.insert(name, Value::Object(said));
        }
    }
    let own = shared.filter(|shared| shared.is_object());
    // Followed, since a reference left in would lead to the first branch's constant for every branch.
    let first = values::child(&variants.branches[0].node, "properties")
        .and_then(|properties| values::child(properties, &variants.key));
    let rules = first.and_then(|first| follow_node(first, edition));
    let rules = rules.as_deref();
    let messages = assign(&[
        rules.and_then(|rules| values::child(rules, "messages")),
        first.and_then(|first| values::child(first, "messages")),
    ]);
    let annotations = assign(&[
        Some(&Value::Object(Map::from_iter([(
            "options".to_string(),
            Value::Object(options),
        )]))),
        own.and_then(|own| values::child(own, "annotations")),
    ]);
    let mut choice = assign(&[
        rules,
        Some(&Value::Object(Map::from_iter([(
            "messages".to_string(),
            Value::Object(messages),
        )]))),
        own,
        Some(&Value::Object(Map::from_iter([
            (
                "enum".to_string(),
                Value::Array(
                    variants
                        .branches
                        .iter()
                        .map(|branch| branch.value.clone())
                        .collect(),
                ),
            ),
            ("annotations".to_string(), Value::Object(annotations)),
        ]))),
    ]);
    choice.remove("const");
    Value::Object(choice)
}

/// A branch's operation on the variant it is part of. One that sets or removes a whole list or
/// map of the branch's, such as its `required`, leaves what the node shares in place, and says
/// which keys are its own.
fn beside(operation: &Value, node: &Value, required: &[Value]) -> Value {
    let path = values::list(operation, "path");
    let op = values::string(operation, "op");
    let (Some([keyword]), Some("set" | "remove")) = (path.map(Vec::as_slice), op) else {
        return operation.clone();
    };
    let value = values::child(operation, "value");
    let path_value = Value::Array(vec![keyword.clone()]);
    match keyword.as_str() {
        Some("required") => {
            let mut all = required.to_vec();
            let own = value.and_then(Value::as_array).cloned().unwrap_or_default();
            all.extend(own.iter().cloned());
            serde_json::json!({ "op": "set", "path": path_value, "value": all, "own": own })
        }
        Some(name @ ("properties" | "dependentRequired")) => {
            let merged = assign(&[values::child(node, name), value]);
            let own: Vec<Value> = value
                .and_then(Value::as_object)
                .map(|map| map.keys().cloned().map(Value::String).collect())
                .unwrap_or_default();
            serde_json::json!({ "op": "set", "path": path_value, "value": Value::Object(merged), "own": own })
        }
        _ => operation.clone(),
    }
}

/// A node with one of its branches, or none, as one object: the shared fields, then the branch's own.
fn settle(node: &Value, variants: &Variants, index: isize, edition: &Edition) -> Value {
    let empty = Value::Object(Map::new());
    let branch = if index < 0 {
        &empty
    } else {
        &variants.branches[index as usize].node
    };
    let key = Value::String(variants.key.clone());
    let order = listed(
        values::child(node, "annotations")
            .and_then(|annotations| values::child(annotations, "order")),
        values::child(branch, "annotations")
            .and_then(|annotations| values::child(annotations, "order")),
    );
    let mut required = listed(
        Some(&Value::Array(vec![key.clone()])),
        Some(&Value::Array(listed(
            values::child(node, "required"),
            values::child(branch, "required"),
        ))),
    );
    let mut seen: Vec<Value> = Vec::new();
    required.retain(|item| {
        let first = !seen.contains(item);
        seen.push(item.clone());
        first
    });
    let shared_choice = Value::Object(Map::from_iter([(
        variants.key.clone(),
        choice_of(node, variants, edition),
    )]));
    let properties = assign(&[
        values::child(node, "properties"),
        values::child(branch, "properties"),
        Some(&shared_choice),
    ]);
    let order_annotation = Value::Object(Map::from_iter(
        (!order.is_empty()).then(|| ("order".to_string(), Value::Array(order))),
    ));
    let annotations = assign(&[values::child(node, "annotations"), Some(&order_annotation)]);
    let mut settled = Map::new();
    settled.insert("type".into(), Value::from("object"));
    settled.insert("properties".into(), Value::Object(properties));
    settled.insert("required".into(), Value::Array(required));
    settled.insert("annotations".into(), Value::Object(annotations));
    // Nobody can say which keys are extra before a variant is chosen.
    let additional = if index < 0 {
        Some(Value::Bool(true))
    } else {
        values::child(branch, "additionalProperties")
            .filter(|value| !value.is_null())
            .or_else(|| {
                values::child(node, "additionalProperties").filter(|value| !value.is_null())
            })
            .cloned()
    };
    if let Some(additional) = additional {
        settled.insert("additionalProperties".into(), additional);
    }
    if index < 0 {
        settled.insert(UNCHOSEN.into(), Value::Bool(true));
    }
    if values::child(node, "dependentRequired").is_some_and(truthy)
        || values::child(branch, "dependentRequired").is_some_and(truthy)
    {
        settled.insert(
            "dependentRequired".into(),
            Value::Object(assign(&[
                values::child(node, "dependentRequired"),
                values::child(branch, "dependentRequired"),
            ])),
        );
    }
    // The node's own messages, mutations and issues apply around its variants, and a branch's inside it.
    for keyword in ["oneOf", "messages", "issues"] {
        if let Some(value) = values::child(branch, keyword) {
            settled.insert(keyword.into(), value.clone());
        }
    }
    if let Some(mutations) = values::list(branch, "mutations") {
        let shared = listed(
            Some(&Value::Array(vec![key])),
            values::child(node, "required"),
        );
        let mapped: Vec<Value> = mutations
            .iter()
            .map(|mutation| {
                let mut mutation = mutation.clone();
                let operations: Vec<Value> = values::list(&mutation, "operations")
                    .into_iter()
                    .flatten()
                    .map(|operation| beside(operation, node, &shared))
                    .collect();
                if let Some(map) = mutation.as_object_mut() {
                    map.insert("operations".into(), Value::Array(operations));
                }
                mutation
            })
            .collect();
        settled.insert("mutations".into(), Value::Array(mapped));
    }
    Value::Object(settled)
}

/// Whether a value is truthy as JavaScript has it, for what only exists or not.
fn truthy(value: &Value) -> bool {
    !matches!(value, Value::Null | Value::Bool(false)) && value.as_str() != Some("")
}

/// A node with variants as one object for a value: its shared fields with those of the variant
/// the value says it is, and with none of any variant before it says. None for a node without variants.
pub(crate) fn variant_for(
    node: &Value,
    value: Option<&Value>,
    edition: &Edition,
) -> Option<Arc<Value>> {
    let variants = variants_of(node, edition)?;
    let index = value.map_or(-1, |value| variants.chosen(value));
    Some(Arc::clone(&variants.settled(node, index, edition).node))
}

/// The first variant that has a field the variants do not share, for a path no value has chosen one for.
pub(crate) fn variant_with(node: &Value, key: &str, edition: &Edition) -> Option<Arc<Value>> {
    let variants = variants_of(node, edition)?;
    let index = variants
        .branches
        .iter()
        .position(|branch| has_field(&branch.node, key))
        .map_or(-1, |index| index as isize);
    Some(Arc::clone(&variants.settled(node, index, edition).node))
}

/// Whether a field belongs to one of a node's variants, rather than to them all.
pub(crate) fn of_variant(node: &Value, key: &str, edition: &Edition) -> bool {
    variants_of(node, edition).is_some_and(|variants| variants.has(key))
}
