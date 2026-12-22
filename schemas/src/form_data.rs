//! Reads what a browser posts, the names and texts of a form, by the types of the fields they name.

use crate::derived::{is_object_node, non_null_branch, takes_null};
use crate::engine::resolve_node;
use crate::paths::{self, Step};
use crate::store::{locate, Store};
use crate::values;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// What an `integer` field reads: a sign and digits, so `55.000` or `1e3` stay text its type refuses.
fn integer_text() -> &'static Regex {
    static INTEGER: OnceLock<Regex> = OnceLock::new();
    INTEGER.get_or_init(|| Regex::new(r"^[+-]?[0-9]+$").expect("valid integer pattern"))
}

/// What a `number` field reads: a decimal with a point and an exponent, as number inputs post them.
fn number_text() -> &'static Regex {
    static NUMBER: OnceLock<Regex> = OnceLock::new();
    NUMBER.get_or_init(|| {
        Regex::new(r"^[+-]?(\d+\.?\d*|\.\d+)([eE][+-]?\d+)?$").expect("valid number pattern")
    })
}

/// The most steps a name can have, past which it names no field.
const MAX_STEPS: usize = 256;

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
        let text = if kind == Some("integer") {
            integer_text()
        } else {
            number_text()
        };
        if !text.is_match(trimmed) {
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

/// A list as it is read: its rows by index, then those `[]` or a repeated name add, in the order
/// they were posted. Its rows are numbered from 0 in that order once everything is read, so a form
/// that removed a row reads the rest.
#[derive(Default)]
struct Rows {
    by_index: BTreeMap<usize, Slot>,
    added: Vec<Slot>,
}

/// A value as it is being read from a form.
enum Slot {
    Value(Value),
    Object(BTreeMap<String, Slot>),
    Rows(Rows),
}

impl Slot {
    fn is_holder(&self) -> bool {
        !matches!(self, Self::Value(_))
    }

    fn finish(self) -> Value {
        match self {
            Self::Value(value) => value,
            Self::Object(map) => Value::Object(
                map.into_iter()
                    .map(|(key, slot)| (key, slot.finish()))
                    .collect(),
            ),
            Self::Rows(rows) => Value::Array(
                rows.by_index
                    .into_values()
                    .chain(rows.added)
                    .map(Slot::finish)
                    .collect(),
            ),
        }
    }
}

/// Keys that lead to an object's prototype, which no name a form posts may reach.
const UNSAFE_KEYS: [&str; 3] = ["__proto__", "prototype", "constructor"];

/// Sets a value at a path, making the objects and lists on the way. With `keep`, an existing
/// value stays. A path whose steps do not fit what is there, such as an index into an object,
/// sets nothing.
fn set_at(slot: &mut Slot, steps: &[Step], value: Value, keep: bool) {
    let Some((step, rest)) = steps.split_first() else {
        return;
    };
    let last = rest.is_empty();
    let make = || match rest.first() {
        Some(Step::Index(_) | Step::Items) => Slot::Rows(Rows::default()),
        _ => Slot::Object(BTreeMap::new()),
    };
    match (slot, step) {
        (Slot::Rows(rows), Step::Items) => {
            if last {
                rows.added.push(Slot::Value(value));
            } else {
                rows.added.push(make());
                if let Some(child) = rows.added.last_mut() {
                    set_at(child, rest, value, keep);
                }
            }
        }
        (Slot::Rows(rows), Step::Index(index)) => {
            if last {
                if !keep || !rows.by_index.contains_key(index) {
                    rows.by_index.insert(*index, Slot::Value(value));
                }
                return;
            }
            let child = rows.by_index.entry(*index).or_insert_with(make);
            if !child.is_holder() {
                *child = make();
            }
            set_at(child, rest, value, keep);
        }
        (Slot::Object(map), Step::Key(key)) => {
            if last {
                if !keep || !map.contains_key(key) {
                    map.insert(key.clone(), Slot::Value(value));
                }
                return;
            }
            let child = map.entry(key.clone()).or_insert_with(make);
            if !child.is_holder() {
                *child = make();
            }
            set_at(child, rest, value, keep);
        }
        _ => {}
    }
}

/// Keeps the row of objects an empty input sits in, so a row whose inputs were all empty is still posted.
fn keep_row(root: &mut Slot, steps: &[Step], node: &Value, store: &Store) {
    for end in (0..steps.len()).rev() {
        if !matches!(steps[end], Step::Index(_)) {
            continue;
        }
        let row = &steps[..=end];
        if let Some(located) = locate(store, node, row, None, None) {
            if resolve_node(&located.node, store, None)
                .is_some_and(|resolved| is_object_node(&resolved))
            {
                set_at(root, row, Value::Object(Map::new()), true);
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
        let settled: Vec<Value> = list
            .into_iter()
            .map(|item| settle(items, item, store, above, false))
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
/// and names the schema does not describe are left out. A list's rows come in index order, numbered from 0, and every row
/// posted stays: a row whose inputs were all empty is an empty object, and an empty text named by
/// its index in a list of values is an empty string. No name may reach an object's prototype.
pub(crate) fn read_form_data(node: &Value, entries: &[(String, String)], store: &Store) -> Value {
    let mut result = Slot::Object(BTreeMap::new());
    for (name, raw) in entries {
        let mut steps = paths::parse(name);
        // No form is as deep as this, and a name is a request's to make as long as it likes. No
        // name may reach an object's prototype.
        if steps.is_empty()
            || steps.len() > MAX_STEPS
            || steps
                .iter()
                .any(|step| matches!(step, Step::Key(key) if UNSAFE_KEYS.contains(&key.as_str())))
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
                set_at(&mut result, &steps, Value::Null, false);
            } else if matches!(steps.last(), Some(Step::Index(_)))
                && !resolve_node(&field.node, store, None)
                    .is_some_and(|resolved| is_object_node(&resolved))
            {
                // A list's item is a value, so an empty one keeps its place.
                set_at(&mut result, &steps, Value::from(""), false);
            } else {
                keep_row(&mut result, &steps, node, store);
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
        set_at(&mut result, &steps, read_text(raw, kind.as_deref()), false);
    }
    settle(Some(node), result.finish(), store, &[], false)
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
