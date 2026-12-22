//! Limits and choices a schema reads when it validates, from an attribute, a variable or a table.

use crate::values;
use serde_json::{Map, Value};

/// Reads an attribute, a global variable or a feature's variable in the schema's evaluation, as a
/// condition's `valueFrom` does. Nothing is no value, which a null value is not.
pub(crate) type Reader<'a> = &'a dyn Fn(&Value) -> Option<Value>;

/// The keywords whose value a schema can read when it validates, rather than hold.
pub(crate) const READ_KEYWORDS: [&str; 9] = [
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "minLength",
    "maxLength",
    "minItems",
    "maxItems",
    "enum",
];
/// Those that hold a number and cannot read one, or text, in this release.
const FIXED_KEYWORDS: [&str; 4] = ["multipleOf", "pattern", "uniqueItems", "type"];
const SOURCE_KEYS: [&str; 7] = [
    "attribute",
    "variable",
    "feature",
    "path",
    "lookup",
    "key",
    "ifMissing",
];
/// What a source outside the schema is named by.
const SOURCE_FIELDS: [&str; 4] = ["attribute", "variable", "feature", "path"];

/// Why a read gave no value a keyword can use.
pub(crate) struct ReadProblem {
    pub code: &'static str,
    pub keyword: String,
    pub read: String,
}

/// A node's keywords with every read replaced by its value.
pub(crate) struct Resolved {
    pub rules: Value,
    pub problem: Option<ReadProblem>,
    /// What `ifMissing: skip` left out, by keyword and what it read.
    pub skipped: Vec<(String, String)>,
}

/// The keywords of a node that read their value.
pub(crate) fn read_keywords(node: &Value) -> Vec<&'static str> {
    READ_KEYWORDS
        .iter()
        .copied()
        .filter(|keyword| values::child(node, keyword).is_some_and(Value::is_object))
        .collect()
}

/// Whether an annotation's `default` is a read: a map that names one, on a field that is no object.
pub(crate) fn is_default_read(node: &Value) -> bool {
    let Some(source) = values::child(node, "annotations")
        .and_then(|annotations| values::map(annotations, "default"))
    else {
        return false;
    };
    values::string(node, "type") != Some("object")
        && source.keys().all(|key| SOURCE_KEYS.contains(&key.as_str()))
        && ["attribute", "variable", "lookup"]
            .iter()
            .any(|key| source.contains_key(*key))
}

/// What a lookup's table or key holds that this release does not know, or none: a source, or the
/// one thing only it can be, a `table` or an `input`.
fn unsupported_part(part: Option<&Value>, own: &str) -> Option<String> {
    let Some(part) = part.and_then(Value::as_object) else {
        return Some(String::new());
    };
    if let Some(unknown) = part
        .keys()
        .find(|key| key.as_str() != own && !SOURCE_FIELDS.contains(&key.as_str()))
    {
        return Some(format!(".{unknown}"));
    }
    let named = ["attribute", "variable", own]
        .iter()
        .any(|key| part.contains_key(*key));
    (!named).then(String::new)
}

/// The part of a node's reads this release does not know, as a keyword's path such as
/// `maximum.sum`, or none. A source, or a way to treat a missing one, from a newer release fails
/// closed, as a newer keyword does.
pub(crate) fn unsupported_read(node: &Value) -> Option<String> {
    for keyword in FIXED_KEYWORDS {
        if values::child(node, keyword).is_some_and(Value::is_object) {
            return Some(keyword.to_string());
        }
    }
    for keyword in read_keywords(node) {
        let source = values::map(node, keyword)?;
        if let Some(unknown) = source
            .keys()
            .find(|key| !SOURCE_KEYS.contains(&key.as_str()))
        {
            return Some(format!("{keyword}.{unknown}"));
        }
        if source.contains_key("lookup") {
            if let Some(table) = unsupported_part(source.get("lookup"), "table") {
                return Some(format!("{keyword}.lookup{table}"));
            }
            if let Some(key) = unsupported_part(source.get("key"), "input") {
                return Some(format!("{keyword}.key{key}"));
            }
        } else if !source.contains_key("attribute") && !source.contains_key("variable") {
            return Some(keyword.to_string());
        }
        match source.get("ifMissing") {
            None => {}
            Some(Value::String(text)) if text == "fail" || text == "skip" => {}
            Some(Value::Object(missing)) if missing.contains_key("value") => {}
            _ => return Some(format!("{keyword}.ifMissing")),
        }
    }
    None
}

/// What a source gives: an input of the object around the field, an entry of a table by a key of
/// any kind, or what the SDK reads. Nothing is no value.
pub(crate) fn read_source(
    source: &Map<String, Value>,
    read: Reader<'_>,
    around: Option<&Value>,
) -> Option<Value> {
    if let Some(Value::String(input)) = source.get("input") {
        return crate::engine::read_input(around?, input);
    }
    let Some(Value::Object(lookup)) = source.get("lookup") else {
        return read(&Value::Object(source.clone()));
    };
    let key = match source.get("key") {
        Some(Value::Object(key)) => read_source(key, read, around)?,
        _ => return None,
    };
    let name = match &key {
        Value::String(text) => text.clone(),
        Value::Number(number) => values::number_text(number),
        Value::Bool(flag) => flag.to_string(),
        _ => return None,
    };
    let table = match lookup.get("table") {
        Some(Value::Object(_)) => lookup.get("table").cloned(),
        _ => read(&Value::Object(lookup.clone())),
    };
    table?.as_object()?.get(&name).cloned()
}

/// Whether a source is a lookup keyed by a field of the object around, which has no value yet.
fn waits_for_key(source: &Map<String, Value>, around: Option<&Value>) -> bool {
    let (Some(Value::Object(_)), Some(Value::Object(key))) =
        (source.get("lookup"), source.get("key"))
    else {
        return false;
    };
    let Some(Value::String(input)) = key.get("input") else {
        return false;
    };
    around
        .and_then(|around| crate::engine::read_input(around, input))
        .map_or(true, |value| value.is_null())
}

/// The fields of the object around a field that a source reads, through a lookup's key.
pub(crate) fn inputs_of_source(source: &Value, found: &mut dyn FnMut(&str)) {
    let Some(source) = source.as_object() else {
        return;
    };
    if let Some(Value::String(input)) = source.get("input") {
        found(input);
    }
    if let Some(key) = source.get("key") {
        inputs_of_source(key, found);
    }
}

/// A source in words, for a diagnostic.
fn describe_source(source: &Map<String, Value>) -> String {
    let name = |key: &str| source.get(key).map_or_else(String::new, values::stringify);
    if let Some(Value::Object(lookup)) = source.get("lookup") {
        let table = if matches!(lookup.get("table"), Some(Value::Object(_))) {
            "a table".to_string()
        } else {
            describe_source(lookup)
        };
        let key = match source.get("key") {
            Some(Value::Object(key)) => describe_source(key),
            _ => "no key".to_string(),
        };
        return format!("the entry of {table} for {key}");
    }
    if source.contains_key("input") {
        return format!("input {}", name("input"));
    }
    if source.contains_key("attribute") {
        return format!("attribute {}", name("attribute"));
    }
    if source.contains_key("feature") {
        format!(
            "variable {} of feature {}",
            name("variable"),
            name("feature")
        )
    } else {
        format!("variable {}", name("variable"))
    }
}

/// Whether a value that was read can be a keyword's: a finite bound, a whole length or count, or a list.
fn fits(keyword: &str, value: &Value) -> bool {
    if keyword == "enum" {
        return value.is_array();
    }
    let Value::Number(number) = value else {
        return false;
    };
    keyword.ends_with("imum")
        || (values::is_integer(number) && number.as_f64().unwrap_or(-1.0) >= 0.0)
}

/// A node's keywords with each read answered. It stops at the first read with no value the
/// keyword can use, unless the read says to skip the keyword or what to use instead. `null`
/// counts as no value, since no keyword takes it.
pub(crate) fn resolve_keywords(
    node: &Value,
    names: &[&str],
    read: Reader<'_>,
    around: Option<&Value>,
) -> Resolved {
    let mut rules = node.clone();
    let mut resolved = Resolved {
        rules: Value::Null,
        problem: None,
        skipped: Vec::new(),
    };
    for keyword in names {
        let Some(source) = values::map(node, keyword) else {
            continue;
        };
        let mut value = read_source(source, read, around).filter(|value| !value.is_null());
        if value.is_none() {
            // A form not filled in yet has no value for a field a lookup is keyed by, which is no
            // fault of the schema's, so the limit waits for it, as an entry waits, and says nothing.
            // A value `ifMissing` gives is what the author said to use without one.
            if !matches!(source.get("ifMissing"), Some(Value::Object(_)))
                && waits_for_key(source, around)
            {
                if let Some(rules) = rules.as_object_mut() {
                    rules.remove(*keyword);
                }
                continue;
            }
            match source.get("ifMissing") {
                Some(Value::String(text)) if text == "skip" => {
                    resolved
                        .skipped
                        .push((keyword.to_string(), describe_source(source)));
                    if let Some(rules) = rules.as_object_mut() {
                        rules.remove(*keyword);
                    }
                    continue;
                }
                Some(Value::Object(missing)) => value = missing.get("value").cloned(),
                _ => {
                    resolved.problem = Some(ReadProblem {
                        code: "schema_read_missing",
                        keyword: keyword.to_string(),
                        read: describe_source(source),
                    });
                    resolved.rules = rules;
                    return resolved;
                }
            }
        }
        match value.filter(|value| fits(keyword, value)) {
            Some(value) => {
                if let Some(rules) = rules.as_object_mut() {
                    rules.insert(keyword.to_string(), value);
                }
            }
            None => {
                resolved.problem = Some(ReadProblem {
                    code: "schema_read_invalid",
                    keyword: keyword.to_string(),
                    read: describe_source(source),
                });
                resolved.rules = rules;
                return resolved;
            }
        }
    }
    resolved.rules = rules;
    resolved
}

/// A node as a form reads it: each keyword with its value, and without the ones whose value is
/// missing or does not fit, which validating reports. An annotation's `default` that is read is
/// answered too, or left out.
pub(crate) fn describe_keywords(node: &Value, read: Reader<'_>, around: Option<&Value>) -> Value {
    let mut described = node.clone();
    for keyword in read_keywords(node) {
        let found = resolve_keywords(node, &[keyword], read, around);
        let value = found.rules.get(keyword).cloned();
        if let Some(described) = described.as_object_mut() {
            match value {
                Some(value) if found.problem.is_none() => {
                    described.insert(keyword.to_string(), value)
                }
                _ => described.remove(keyword),
            };
        }
    }
    if is_default_read(node) {
        let source = values::child(node, "annotations")
            .and_then(|annotations| values::map(annotations, "default"))
            .cloned()
            .unwrap_or_default();
        let mut value = read_source(&source, read, around).filter(|value| !value.is_null());
        if value.is_none() {
            value = source
                .get("ifMissing")
                .and_then(Value::as_object)
                .and_then(|missing| missing.get("value"))
                .filter(|value| !value.is_null())
                .cloned();
        }
        let mut annotations = values::map(node, "annotations")
            .cloned()
            .unwrap_or_default();
        match value {
            Some(value) => annotations.insert("default".into(), value),
            None => annotations.remove("default"),
        };
        if let Some(described) = described.as_object_mut() {
            described.insert("annotations".into(), Value::Object(annotations));
        }
    }
    described
}
