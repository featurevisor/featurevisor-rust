//! Reads what a browser posts, the names and texts of a form, by the types of the fields they name.

use crate::derived::{is_object_node, non_null_branch, takes_null};
use crate::engine::resolve_node;
use crate::paths::{self, Step};
use crate::store::{locate, Store};
use crate::values;
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::OnceLock;

fn number_text() -> &'static Regex {
    static NUMBER: OnceLock<Regex> = OnceLock::new();
    NUMBER.get_or_init(|| {
        Regex::new(r"^[+-]?(\d+\.?\d*|\.\d+)([eE][+-]?\d+)?$").expect("valid number pattern")
    })
}

/// The most steps a name can have, past which it names no field.
const MAX_STEPS: usize = 256;

/// What a list that is not there yet leaves in its place until the gaps are closed.
fn hole() -> Value {
    Value::Object(Map::from_iter([("\u{0}hole".to_string(), Value::Null)]))
}

fn is_hole(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|map| map.contains_key("\u{0}hole"))
}

/// The one kind every listed value has, so `enum: [1, 2]` reads as a number, or none.
fn listed_type(listed: &[Value]) -> Option<&'static str> {
    let kinds: Vec<&'static str> = listed
        .iter()
        .filter(|value| !value.is_null())
        .map(values::kind_of)
        .collect();
    let first = *kinds.first()?;
    if kinds.iter().any(|kind| *kind != first) {
        return None;
    }
    matches!(first, "number" | "boolean").then_some(first)
}

/// The rules a field's text is read by: a nullable field's are its other branch's.
fn field_type(node: &Value, store: &Store) -> Option<String> {
    let resolved = resolve_node(node, store, None)?;
    if let Some(kind) = values::string(&resolved, "type") {
        return Some(kind.to_string());
    }
    if let Some(options) = values::list(&resolved, "enum") {
        return listed_type(options).map(str::to_string);
    }
    if let Some(constant) = values::child(&resolved, "const") {
        return listed_type(std::slice::from_ref(constant)).map(str::to_string);
    }
    if values::list(&resolved, "oneOf").is_some() {
        let branch = non_null_branch(&resolved, store)?;
        return values::string(&branch, "type").map(str::to_string);
    }
    None
}

/// Text from a form, read by the type it fills.
fn read_text(raw: &str, kind: Option<&str>) -> Value {
    if matches!(kind, Some("integer" | "number")) {
        let trimmed = values::trim(raw);
        if !number_text().is_match(trimmed) {
            return Value::from(raw);
        }
        let Ok(number) = trimmed.parse::<f64>() else {
            return Value::from(raw);
        };
        // One a number cannot hold stays the text it was, which its rules refuse, rather than another number.
        let held = if kind == Some("integer") && number.fract() == 0.0 {
            number.abs() <= 9_007_199_254_740_991.0
        } else {
            number.is_finite()
        };
        if held {
            if number.fract() == 0.0 && number.abs() <= 9_007_199_254_740_991.0 {
                return Value::from(number as i64);
            }
            if let Some(number) = serde_json::Number::from_f64(number) {
                return Value::Number(number);
            }
        }
        return Value::from(raw);
    }
    if kind == Some("boolean") {
        match raw {
            "on" | "true" => return Value::Bool(true),
            "false" => return Value::Bool(false),
            _ => {}
        }
    }
    Value::from(raw)
}

fn is_container(value: &Value) -> bool {
    matches!(value, Value::Object(_) | Value::Array(_)) && !is_hole(value)
}

/// The value a step names in the object or list it is read from.
fn at_step<'a>(from: &'a Value, step: &Step) -> Option<&'a Value> {
    match (from, step) {
        (Value::Array(list), Step::Index(index)) => list.get(*index),
        (Value::Object(map), step) if !matches!(step, Step::Items) => map.get(&step.part()),
        _ => None,
    }
}

/// The place a step names in the object or list it is read from, made when it is not there yet.
fn slot_of<'a>(container: &'a mut Value, step: &Step) -> Option<&'a mut Value> {
    match (container, step) {
        (Value::Array(list), Step::Index(at)) => {
            if list.len() <= *at {
                list.resize(*at + 1, hole());
            }
            list.get_mut(*at)
        }
        (Value::Object(map), step) if !matches!(step, Step::Items) => {
            Some(map.entry(step.part()).or_insert_with(hole))
        }
        _ => None,
    }
}

/// Sets a value at a path, making the objects and lists on the way. With `keep`, an existing
/// value stays. A path that would leave more gaps in the lists on its way than `room` has left
/// sets nothing, so a few names never fill millions of rows.
fn set_at(root: &mut Value, steps: &[Step], value: Value, room: &mut usize, keep: bool) {
    // The gaps the path leaves in the lists it passes and those it makes, before anything is set.
    let mut gaps = 0usize;
    let mut at: Option<&Value> = Some(root);
    for step in steps {
        let length = at.and_then(Value::as_array).map_or(0, Vec::len);
        if let Step::Index(index) = step {
            if *index > length {
                gaps += index - length;
            }
        }
        at = at.and_then(|at| at_step(at, step));
    }
    if gaps > *room {
        return;
    }
    *room -= gaps;
    let mut container = root;
    for (index, step) in steps.iter().enumerate() {
        let last = index + 1 == steps.len();
        let child = || {
            if matches!(steps.get(index + 1), Some(Step::Index(_) | Step::Items)) {
                Value::Array(Vec::new())
            } else {
                Value::Object(Map::new())
            }
        };
        if matches!(step, Step::Items) {
            let Value::Array(list) = container else {
                return;
            };
            list.push(if last { value.clone() } else { child() });
            if last {
                return;
            }
            container = list.last_mut().expect("just pushed");
            continue;
        }
        let Some(slot) = slot_of(container, step) else {
            return;
        };
        if last {
            if !keep || is_hole(slot) {
                *slot = value.clone();
            }
            return;
        }
        if !is_container(slot) {
            *slot = child();
        }
        container = slot;
    }
}

/// Keeps the row an empty input sits in, so the rows after it keep their indices.
fn keep_row(root: &mut Value, steps: &[Step], node: &Value, store: &Store, room: &mut usize) {
    for end in (0..steps.len()).rev() {
        if !matches!(steps[end], Step::Index(_)) {
            continue;
        }
        let row = &steps[..=end];
        if let Some(located) = locate(store, node, row, None, None) {
            if resolve_node(&located.node, store, None)
                .is_some_and(|resolved| is_object_node(&resolved))
            {
                set_at(root, row, Value::Object(Map::new()), room, true);
                return;
            }
        }
    }
}

/// Settles a value read from a form by its schema. A row of objects no input named reads as `{}`,
/// so every row keeps its index, while other lists close their gaps. An unchecked box reads as
/// `false`, and a required list with nothing chosen as `[]`, since neither sends anything. That
/// holds at every depth, so an object nothing was sent for holds them too, unless it is one of
/// the objects around it, as in a schema that references itself. An optional one is filled only
/// when that is all it requires, so one that needs a text field stays absent. `above` names those
/// objects: a schema by its hash, which a view's copies keep, and any other object by itself.
fn settle(
    node: Option<&Value>,
    value: Value,
    store: &Store,
    above: &[String],
    absent: bool,
) -> Value {
    let resolved = node.and_then(|node| resolve_node(node, store, Some(&value)));
    let rules = resolved
        .as_ref()
        .and_then(|resolved| non_null_branch(resolved, store));
    if let Value::Array(list) = value {
        let items = rules
            .as_ref()
            .filter(|rules| values::string(rules, "type") == Some("array"))
            .and_then(|rules| values::child(rules, "items"));
        let rows = items
            .and_then(|items| resolve_node(items, store, None))
            .is_some_and(|resolved| is_object_node(&resolved));
        let settled: Vec<Value> = list
            .into_iter()
            .filter(|item| rows || !is_hole(item))
            .map(|item| {
                let item = if is_hole(&item) {
                    Value::Object(Map::new())
                } else {
                    item
                };
                settle(items, item, store, above, false)
            })
            .collect();
        return Value::Array(settled);
    }
    let self_id = rules.as_ref().map(|rules| {
        values::string(rules, "hash")
            .map_or_else(|| values::fingerprint(rules).to_string(), str::to_string)
    });
    let (Some(rules), Some(self_id)) = (rules, self_id) else {
        return value;
    };
    let mut object = match value {
        Value::Object(object) => object,
        other => return other,
    };
    if absent && above.contains(&self_id) {
        return Value::Object(object);
    }
    let mut inside = above.to_vec();
    inside.push(self_id);
    let properties = values::map(&rules, "properties");
    let required: Vec<String> = values::list(&rules, "required")
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let keys: Vec<String> = object.keys().cloned().collect();
    for key in keys {
        let child = properties
            .and_then(|properties| properties.get(&key))
            .or_else(|| values::child(&rules, "additionalProperties"));
        let held = object.remove(&key).unwrap_or(Value::Null);
        object.insert(key, settle(child, held, store, &inside, false));
    }
    for (key, property) in properties.into_iter().flatten() {
        if object.contains_key(key) {
            continue;
        }
        match field_type(property, store).as_deref() {
            Some("boolean") => {
                object.insert(key.clone(), Value::Bool(false));
            }
            Some("array") if required.contains(key) => {
                object.insert(key.clone(), Value::Array(Vec::new()));
            }
            Some("object") => {
                let filled = settle(
                    Some(property),
                    Value::Object(Map::new()),
                    store,
                    &inside,
                    true,
                );
                let Value::Object(filled) = filled else {
                    continue;
                };
                // An optional object is filled only when what it fills in is all it needs, so one with a
                // required text field nobody sent stays absent rather than failing.
                let needs = resolve_node(property, store, None)
                    .and_then(|node| non_null_branch(&node, store))
                    .and_then(|node| values::list(&node, "required").cloned());
                let complete = needs.as_ref().map_or(true, |needs| {
                    needs
                        .iter()
                        .all(|name| name.as_str().is_some_and(|name| filled.contains_key(name)))
                });
                if !filled.is_empty() && (required.contains(key) || complete) {
                    object.insert(key.clone(), Value::Object(filled));
                }
            }
            _ => {}
        }
    }
    Value::Object(object)
}

/// Reads names and texts, in the order a browser posts them, by a schema's types: names such as
/// `address.city` or `items[0].name` nest, a name given several times fills a list field, an empty
/// text is absent, or `null` for a nullable field, numbers and booleans are read from their text,
/// and names the schema does not describe are left out. So is a name with an index no smaller than
/// the number of entries, and one that would leave the lists more gaps than that number, since no
/// form sends either.
pub(crate) fn read_form_data(node: &Value, entries: &[(String, String)], store: &Store) -> Value {
    let mut result = Value::Object(Map::new());
    let mut room = entries.len();
    for (name, raw) in entries {
        let mut steps = paths::parse(name);
        // No form is as deep as this, and a name is a request's to make as long as it likes.
        if steps.is_empty()
            || steps.len() > MAX_STEPS
            || steps
                .iter()
                .any(|step| matches!(step, Step::Index(index) if *index >= entries.len()))
        {
            continue;
        }
        let Some(mut field) = locate(store, node, &steps, None, None) else {
            continue;
        };
        if raw.is_empty() {
            // Clearing a nullable field is how a form sets it to null.
            if takes_null(&field.node, store, 0)
                && field_type(&field.node, store).as_deref() != Some("array")
            {
                set_at(&mut result, &steps, Value::Null, &mut room, false);
            } else {
                keep_row(&mut result, &steps, node, store, &mut room);
            }
            continue;
        }
        // A name given several times, or written `tags[]`, fills a list field.
        let is_list = resolve_node(&field.node, store, None)
            .is_some_and(|resolved| values::string(&resolved, "type") == Some("array"));
        if is_list && !matches!(steps.last(), Some(Step::Items)) {
            steps.push(Step::Items);
            match locate(store, node, &steps, None, None) {
                Some(located) => field = located,
                None => continue,
            }
        }
        let kind = field_type(&field.node, store);
        set_at(
            &mut result,
            &steps,
            read_text(raw, kind.as_deref()),
            &mut room,
            false,
        );
    }
    settle(Some(node), result, store, &[], false)
}

/// The names and texts of a raw `application/x-www-form-urlencoded` body, in the order posted, as
/// `URLSearchParams` reads it: a plus is a space, a bad escape stays as written, bytes that are not
/// UTF-8 read as U+FFFD, and an empty pair names no field.
pub(crate) fn parse_body(body: &str) -> Vec<(String, String)> {
    fn decode(text: &str) -> String {
        let bytes = text.as_bytes();
        let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
        let mut at = 0;
        while at < bytes.len() {
            match bytes[at] {
                b'+' => out.push(b' '),
                b'%' => {
                    let pair = bytes.get(at + 1..at + 3).and_then(|pair| {
                        let high = (pair[0] as char).to_digit(16)?;
                        let low = (pair[1] as char).to_digit(16)?;
                        Some((high * 16 + low) as u8)
                    });
                    if let Some(byte) = pair {
                        out.push(byte);
                        at += 3;
                        continue;
                    }
                    out.push(b'%');
                }
                byte => out.push(byte),
            }
            at += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }
    body.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((name, text)) => (decode(name), decode(text)),
            None => (decode(pair), String::new()),
        })
        .collect()
}
