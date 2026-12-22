//! Reads what a browser posts, the names and texts of a form, by the types of the fields they name.

use crate::derived::nullable_of;
use crate::derived::{is_object_node, non_null_branch, takes_null};
use crate::engine::{reference_of, resolve_keyed, resolve_node, MAX_REFERENCE_DEPTH};
use crate::keywords::Reader;
use crate::paths::{self, Step};
use crate::store::{locate, Edition, Location, Walk};
use crate::values;
use crate::variants::variant_for;
use crate::views::Adjust;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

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

/// The kind several branches' texts are read as: the one kind they all have, or none where they differ.
fn agreed_kind(kinds: &[Option<String>]) -> Option<String> {
    if kinds.iter().all(|kind| *kind == kinds[0]) {
        return kinds[0]
            .clone()
            .filter(|kind| kind != "object" && kind != "array");
    }
    kinds
        .iter()
        .all(|kind| matches!(kind.as_deref(), Some("integer" | "number")))
        .then(|| "number".to_string())
}

/// The kind of value a field's text fills. A nullable field's is its other branch's, and that of
/// a `oneOf` of several, such as choices written as constants, is the kind they all have.
fn field_type(node: &Value, edition: &Edition) -> Option<String> {
    field_type_on_the_way(node, edition, &[])
}

/// `ancestors` holds the schemas on the way, so a schema that comes back to itself stops.
fn field_type_on_the_way(node: &Value, edition: &Edition, ancestors: &[String]) -> Option<String> {
    let (resolved, schema) = resolve_keyed(node, edition)?;
    let mut on_the_way = ancestors.to_vec();
    if let Some(schema) = schema {
        if ancestors.contains(&schema) {
            return None;
        }
        on_the_way.push(schema);
    }
    if let Some(kind) = values::string(&resolved, "type") {
        return Some(kind.to_string());
    }
    if let Some(options) = values::list(&resolved, "enum") {
        return listed_type(options).map(str::to_string);
    }
    if let Some(constant) = values::child(&resolved, "const") {
        return listed_type(std::slice::from_ref(constant)).map(str::to_string);
    }
    let branches = values::list(&resolved, "oneOf")?;
    let kinds: Vec<Option<String>> = branches
        .iter()
        .filter(|branch| {
            resolve_node(branch, edition, None)
                .is_some_and(|each| values::child(&each, "const") != Some(&Value::Null))
        })
        .map(|branch| field_type_on_the_way(branch, edition, &on_the_way))
        .collect();
    match kinds.len() {
        0 => None,
        1 => kinds.into_iter().next().flatten(),
        _ => agreed_kind(&kinds),
    }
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

/// Where each row a reading kept sits once its list is numbered from 0, by the index it was posted
/// under, so the next reading finds each row's value.
#[derive(Clone, Debug, Default)]
pub(crate) struct RowPlaces {
    keys: BTreeMap<String, RowPlaces>,
    rows: Option<(Vec<usize>, BTreeMap<usize, RowPlaces>)>,
}

/// The places of a reading's rows, before its lists are numbered from 0.
fn places_of(slot: &Slot) -> Option<RowPlaces> {
    match slot {
        Slot::Rows(rows) => {
            let mut order = Vec::new();
            let mut at = BTreeMap::new();
            for (index, row) in &rows.by_index {
                order.push(*index);
                if let Some(inner) = places_of(row) {
                    at.insert(*index, inner);
                }
            }
            Some(RowPlaces {
                keys: BTreeMap::new(),
                rows: Some((order, at)),
            })
        }
        Slot::Object(map) => {
            let keys: BTreeMap<String, RowPlaces> = map
                .iter()
                .filter_map(|(key, slot)| places_of(slot).map(|inner| (key.clone(), inner)))
                .collect();
            (!keys.is_empty()).then_some(RowPlaces { keys, rows: None })
        }
        Slot::Value(_) => None,
    }
}

/// A name's steps with each index as the place its row has in the last reading, whose rows are
/// numbered from 0, so the row's value is found. A row the last reading did not keep has no value.
fn placed_steps(steps: &[Step], places: Option<&RowPlaces>) -> Vec<Step> {
    let mut at = places;
    steps
        .iter()
        .map(|step| match step {
            Step::Key(key) => {
                at = at.and_then(|at| at.keys.get(key));
                step.clone()
            }
            Step::Index(index) => {
                let rows = at.and_then(|at| at.rows.as_ref());
                // The indexes are sorted, so a body of many rows is never searched through for each name.
                let position = rows.and_then(|(order, _)| order.binary_search(index).ok());
                at = rows.and_then(|(_, places)| places.get(index));
                match position {
                    None => Step::Items,
                    Some(position) if position == *index => step.clone(),
                    Some(position) => Step::Index(position),
                }
            }
            _ => {
                at = None;
                step.clone()
            }
        })
        .collect()
}

/// How a reading finds each name's field: by the last reading's value, the mutations it matches and
/// what keywords read.
pub(crate) struct FormWalk<'a> {
    /// The last reading, as the rules read it, or none for the first.
    pub value: Option<Value>,
    pub adjust: Adjust<'a>,
    /// Where the last reading's rows sit.
    pub rows: Option<RowPlaces>,
    pub read: Option<Reader<'a>>,
}

/// What a reading gives: the value, and where its rows sit, for reading again.
pub(crate) struct FormReading {
    pub value: Value,
    pub rows: Option<RowPlaces>,
}

/// The rules a node has for a value: with the mutations that match it applied, through references,
/// the variant the value chooses and a nullable one's other branch, as validating walks them.
fn rules_for(
    node: &Value,
    value: &Value,
    edition: &Edition,
    adjust: Adjust<'_>,
) -> Option<Arc<Value>> {
    let mut current = edition.shared(adjust(node, Some(value)).rules);
    for _ in 0..=MAX_REFERENCE_DEPTH {
        if !current.is_object() {
            return None;
        }
        let next = if values::string(&current, "schema").is_some() {
            reference_of(&current, edition)
        } else {
            variant_for(&current, Some(value), edition)
                .or_else(|| nullable_of(&current, edition).map(|branch| edition.shared(branch)))
        };
        let Some(next) = next else {
            return Some(current);
        };
        let changed = adjust(&next, Some(value)).rules.changed();
        current = changed.unwrap_or(next);
    }
    None
}

/// Keeps the row of objects an empty input sits in, so a row whose inputs were all empty is still posted.
fn keep_row<'f>(
    root: &mut Slot,
    steps: &[Step],
    find: &dyn Fn(&[Step]) -> Option<Location<'f>>,
    edition: &Edition,
) {
    for end in (0..steps.len()).rev() {
        if !matches!(steps[end], Step::Index(_)) {
            continue;
        }
        let row = &steps[..=end];
        if let Some(located) = find(row) {
            // A row that can be null is the object of its other branch.
            if resolve_node(&located.node, edition, None).is_some_and(|resolved| {
                non_null_branch(&resolved, edition).is_some_and(|branch| is_object_node(&branch))
            }) {
                set_at(root, row, Value::Object(Map::new()), true);
                return;
            }
        }
    }
}

/// Settles a value read from a form by its schema. An unchecked box reads as `false`, and a
/// required list with nothing chosen as `[]`, since neither sends anything. That holds at every
/// depth of an object that is required, unless it is one of the objects around it, as in a schema
/// that references itself. An optional object nothing was posted for stays absent.
fn settle(
    node: Option<&Value>,
    value: Value,
    edition: &Edition,
    adjust: Adjust<'_>,
    above: &[String],
    absent: bool,
) -> Value {
    let rules = node.and_then(|node| rules_for(node, &value, edition, adjust));
    if let Value::Array(list) = value {
        let items = rules
            .as_ref()
            .filter(|rules| values::string(rules, "type") == Some("array"))
            .and_then(|rules| values::child(rules, "items"));
        let settled: Vec<Value> = list
            .into_iter()
            .map(|item| settle(items, item, edition, adjust, above, false))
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
        object.insert(key, settle(child, held, edition, adjust, &inside, false));
    }
    for (key, property) in properties.into_iter().flatten() {
        if object.contains_key(key) {
            continue;
        }
        // Only a box reads unticked as false. A yes or no question nobody answered is missing.
        if crate::derived::render_as(Some(property), edition, 0, &[]).as_deref() == Some("boolean")
        {
            object.insert(key.clone(), Value::Bool(false));
            continue;
        }
        match field_type(property, edition).as_deref() {
            Some("array") if required.contains(key) => {
                object.insert(key.clone(), Value::Array(Vec::new()));
            }
            Some("object") if required.contains(key) => {
                let filled = settle(
                    Some(property),
                    Value::Object(Map::new()),
                    edition,
                    adjust,
                    &inside,
                    true,
                );
                if let Value::Object(filled) = filled {
                    if !filled.is_empty() {
                        object.insert(key.clone(), Value::Object(filled));
                    }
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
/// and names the schema does not describe are left out. Each name is found as validating walks to
/// it: every row and open value under the mutations its own value brings, and a variant's field by
/// the variant the value chooses. A list's rows come in index order, numbered from 0, and every row
/// posted stays: a row whose inputs were all empty is an empty object, and an empty text named by
/// its index in a list of values is an empty string. No name may reach an object's prototype.
pub(crate) fn read_form_data<'f>(
    node: &Value,
    entries: &[(String, String)],
    edition: &Edition,
    form: &'f FormWalk<'f>,
) -> FormReading {
    let mut result = Slot::Object(BTreeMap::new());
    let walk = Walk {
        value: form.value.as_ref(),
        start: 0,
        adjust: form.adjust,
        open: false,
    };
    let find = |steps: &[Step]| -> Option<Location<'f>> {
        let steps = placed_steps(steps, form.rows.as_ref());
        let mut found = locate(edition, node, &steps, None, Some(&walk))?;
        // A node as a form reads its text: with what its keywords read answered, such as a list of choices.
        if let Some(read) = form.read {
            if !crate::keywords::read_keywords(&found.node).is_empty() {
                let around = found
                    .around
                    .zip(form.value.as_ref())
                    .and_then(|(end, value)| crate::views::value_at(value, &steps[..end]));
                found.node = Arc::new(crate::keywords::describe_keywords(
                    &found.node,
                    read,
                    around,
                ));
            }
        }
        Some(found)
    };
    for (name, raw) in entries {
        let mut steps = paths::parse(name);
        // No form is as deep as this, and a name is a request's to make as long as it likes. No
        // name may reach an object's prototype.
        if steps.is_empty()
            || steps.len() > paths::MAX_PATH_STEPS
            || steps
                .iter()
                .any(|step| matches!(step, Step::Key(key) if UNSAFE_KEYS.contains(&key.as_str())))
        {
            continue;
        }
        let Some(mut field) = find(&steps) else {
            continue;
        };
        if raw.is_empty() {
            // Clearing a nullable field is how a form sets it to null.
            if takes_null(&field.node, edition, 0)
                && field_type(&field.node, edition).as_deref() != Some("array")
            {
                set_at(&mut result, &steps, Value::Null, false);
            } else if matches!(steps.last(), Some(Step::Index(_)))
                && !resolve_node(&field.node, edition, None)
                    .is_some_and(|resolved| is_object_node(&resolved))
            {
                // A list's item is a value, so an empty one keeps its place.
                set_at(&mut result, &steps, Value::from(""), false);
            } else {
                keep_row(&mut result, &steps, &find, edition);
            }
            continue;
        }
        // A name given several times, or written `tags[]`, fills a list field.
        let mut kind = field_type(&field.node, edition);
        if kind.as_deref() == Some("array") && !matches!(steps.last(), Some(Step::Items)) {
            steps.push(Step::Items);
            match find(&steps) {
                Some(located) => field = located,
                None => continue,
            }
            kind = field_type(&field.node, edition);
        }
        set_at(&mut result, &steps, read_text(raw, kind.as_deref()), false);
    }
    let rows = places_of(&result);
    FormReading {
        value: settle(
            Some(node),
            result.finish(),
            edition,
            form.adjust,
            &[],
            false,
        ),
        rows,
    }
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
