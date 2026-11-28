//! A package's conditions, such as a schema mutation's, as Core writes them.
//! Groups, JSON text and leaves only the package knows, such as `input`, are
//! answered here, and every other leaf by the instance's engine.

use crate::conditions::condition_is_matched;
use crate::diagnostics::{Diagnostic, LogLevel};
use crate::evaluate::{unified_conditions, EvaluateOptions, EvaluationError};
use crate::modules::ConditionReader;
use crate::types::{AttributeValue, Context, PlainCondition};
use serde_json::{Map, Value as JsonValue};
use std::collections::HashMap;
use std::sync::Arc;

const OWN_LEAVES: [&str; 3] = ["attribute", "variable", "feature"];

type Readers = HashMap<String, ConditionReader>;

/// JSON text parsed once per text for the current datafile. Text that does not
/// parse is reported on every call, as JavaScript does, and never kept.
fn parsed(text: &str, trimmed: &str, options: &EvaluateOptions) -> Option<Arc<JsonValue>> {
    let cache = &options.data.condition_cache.package;
    if let Some(parsed) = cache
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .get(text)
    {
        return Some(Arc::clone(parsed));
    }
    match serde_json::from_str::<JsonValue>(trimmed) {
        Ok(parsed) => {
            let parsed = Arc::new(parsed);
            let mut cache = cache.write().unwrap_or_else(|error| error.into_inner());
            // Text a package makes up at run time cannot grow the cache without bound.
            if cache.len() >= 1000 {
                cache.clear();
            }
            cache.insert(text.to_string(), Arc::clone(&parsed));
            Some(parsed)
        }
        Err(error) => {
            let mut diagnostic = Diagnostic::new(
                LogLevel::Error,
                "conditions_parse_error",
                "Error parsing conditions",
            );
            diagnostic.original_error = Some(error.to_string());
            diagnostic
                .details
                .insert("conditions".into(), JsonValue::String(text.to_string()));
            (options.report)(diagnostic);
            None
        }
    }
}

pub(crate) fn matches(
    conditions: &JsonValue,
    options: &EvaluateOptions,
    readers: &Readers,
) -> Result<bool, EvaluationError> {
    match conditions {
        JsonValue::String(text) => {
            if text == "*" {
                return Ok(true);
            }
            // Conditions written as JSON text, as Core writes them by default. A bare segment key stays a key.
            let trimmed = text.trim_start();
            if trimmed.starts_with(['{', '[', '"']) {
                return match parsed(text, trimmed, options) {
                    Some(parsed) => matches(&parsed, options, readers),
                    None => Ok(false),
                };
            }
            unified_conditions(conditions, options)
        }
        JsonValue::Array(children) => {
            if children.is_empty() {
                return Ok(false);
            }
            for child in children {
                if !matches(child, options, readers)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        JsonValue::Object(leaf) => {
            if OWN_LEAVES.iter().any(|name| leaf.contains_key(*name)) {
                return unified_conditions(conditions, options);
            }
            // A leaf only a package knows, such as input, is read through the package's reader.
            if let Some(kind) = leaf.keys().find(|name| readers.contains_key(*name)) {
                return reader_leaf(leaf, kind, options, readers);
            }
            for group in ["and", "or", "not"] {
                let Some(children) = leaf.get(group) else {
                    continue;
                };
                let Some(children) = children.as_array().filter(|children| !children.is_empty())
                else {
                    return Ok(false);
                };
                if group == "or" {
                    for child in children {
                        if matches(child, options, readers)? {
                            return Ok(true);
                        }
                    }
                    return Ok(false);
                }
                let mut result = true;
                for child in children {
                    if !matches(child, options, readers)? {
                        result = false;
                        break;
                    }
                }
                return Ok(if group == "not" { !result } else { result });
            }
            Ok(false)
        }
        _ => Ok(false),
    }
}

fn path_of(value: &JsonValue) -> String {
    match value {
        JsonValue::String(text) => text.clone(),
        JsonValue::Number(number) => number.to_string(),
        JsonValue::Bool(value) => value.to_string(),
        _ => String::new(),
    }
}

fn reader_leaf(
    leaf: &Map<String, JsonValue>,
    kind: &str,
    options: &EvaluateOptions,
    readers: &Readers,
) -> Result<bool, EvaluationError> {
    let Some(operator) = leaf.get("operator").and_then(JsonValue::as_str) else {
        return Ok(false);
    };
    // value is always a value. valueFrom reads the other side, such as another input.
    let mut compared = leaf.get("value").cloned();
    if let Some(source) = leaf.get("valueFrom") {
        let other = source
            .as_object()
            .and_then(|source| source.keys().find(|name| readers.contains_key(*name)));
        // A source no reader answers matches nothing, and a pattern read from a value is one nobody reviewed, so it never runs.
        let Some(other) = other.filter(|_| !operator.ends_with("atches")) else {
            return Ok(false);
        };
        compared = readers[other](&path_of(&source[other]));
    }
    let read = readers[kind](&path_of(&leaf[kind]));
    if compared.is_none() {
        // Without a value to compare, JavaScript compares with undefined, which only an absent read equals.
        match operator {
            "equals" => return Ok(read.is_none()),
            "notEquals" => return Ok(read.is_some()),
            _ => {}
        }
    }
    let mut condition = Map::new();
    condition.insert("attribute".into(), JsonValue::String("value".into()));
    condition.insert("operator".into(), JsonValue::String(operator.into()));
    if let Some(compared) = compared {
        condition.insert("value".into(), compared);
    }
    if let Some(flags) = leaf.get("regexFlags").filter(|flags| flags.is_string()) {
        condition.insert("regexFlags".into(), flags.clone());
    }
    let Ok(condition) = serde_json::from_value::<PlainCondition>(JsonValue::Object(condition))
    else {
        return Ok(false);
    };
    let mut context = Context::new();
    if let Some(read) = read {
        context.insert("value".into(), AttributeValue::from_json(read));
    }
    condition_is_matched(&condition, &context, &|pattern, flags| {
        options.data.regex(pattern, flags)
    })
    .map_err(EvaluationError::Input)
}
