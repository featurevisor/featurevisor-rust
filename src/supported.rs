//! Conditions this SDK can read. A comparison of a kind, with an operator, or
//! with a key it does not know was written for a newer release. Matching it
//! anyway would answer without that part, and `not` around such an answer would
//! match everyone, so its whole conditions block does not match instead, as
//! conditions that fail to parse do.
//!
//! Only shapes a newer release could write count. Segment keys, `*` and values
//! that are not objects keep the answers they have always had.

use crate::diagnostics::{Diagnostic, LogLevel};
use crate::modules::ConditionReader;
use crate::types::Operator;
use serde_json::{Map, Value as JsonValue};
use std::collections::HashMap;

/// A package's readers by the leaf key each answers, such as `input`.
pub(crate) type Readers = HashMap<String, ConditionReader>;

const GROUPS: [&str; 3] = ["and", "or", "not"];

/// The keys each kind of comparison may have.
fn attribute_key(key: &str) -> bool {
    matches!(
        key,
        "attribute" | "operator" | "value" | "valueFrom" | "regexFlags"
    )
}

fn variable_key(key: &str) -> bool {
    matches!(
        key,
        "variable" | "feature" | "path" | "operator" | "value" | "valueFrom" | "regexFlags"
    )
}

fn feature_key(key: &str) -> bool {
    matches!(key, "feature" | "enabled" | "variation")
}

/// A package's reads, such as `input`, take these beside their own key.
fn reader_key(key: &str) -> bool {
    matches!(key, "operator" | "value" | "valueFrom" | "regexFlags")
}

/// The first key of a record a kind does not list, besides `own`.
fn unknown_key<'a>(
    record: &'a Map<String, JsonValue>,
    known: fn(&str) -> bool,
    own: Option<&str>,
) -> Option<&'a str> {
    // In order of code points, whatever order the map keeps, so every SDK names the same key.
    let mut keys: Vec<&str> = record.keys().map(String::as_str).collect();
    keys.sort_unstable();
    keys.into_iter()
        .find(|key| Some(*key) != own && !known(key))
}

/// The first key of a record a package's reader answers.
fn reader_of<'a>(record: &'a Map<String, JsonValue>, readers: Option<&Readers>) -> Option<&'a str> {
    let readers = readers?;
    record
        .keys()
        .map(String::as_str)
        .find(|key| readers.contains_key(*key))
}

fn keys(record: &Map<String, JsonValue>) -> String {
    let mut keys: Vec<&str> = record.keys().map(String::as_str).collect();
    keys.sort_unstable();
    keys.join(",")
}

/// The first construct in `conditions` this SDK does not know, described for a
/// diagnostic, or `None` when it knows them all. `readers` are the package reads
/// a caller answers.
pub(crate) fn find_unsupported(
    conditions: &JsonValue,
    readers: Option<&Readers>,
) -> Option<String> {
    match conditions {
        JsonValue::Array(items) => items
            .iter()
            .find_map(|item| find_unsupported(item, readers)),
        JsonValue::Object(record) => unsupported_object(record, readers),
        _ => None,
    }
}

fn unsupported_object(
    record: &Map<String, JsonValue>,
    readers: Option<&Readers>,
) -> Option<String> {
    if let Some((group, children)) = GROUPS.iter().find_map(|group| record.get_key_value(*group)) {
        // A group lists only its own key.
        if let Some(other) = unknown_key(record, |_| false, Some(group)) {
            return Some(format!("key {other}"));
        }
        return find_unsupported(children, readers);
    }
    // `{ feature, variable }` is a variable comparison, so `variable` decides first.
    let (known, own): (fn(&str) -> bool, Option<&str>) = if record.contains_key("attribute") {
        (attribute_key, None)
    } else if record.contains_key("variable") {
        (variable_key, None)
    } else if record.contains_key("feature") {
        (feature_key, None)
    } else if let Some(reader) = reader_of(record, readers) {
        (reader_key, Some(reader))
    } else {
        return Some(format!("comparison {}", keys(record)));
    };
    if let Some(other) = unknown_key(record, known, own) {
        return Some(format!("key {other}"));
    }
    if let Some(operator) = record.get("operator").and_then(JsonValue::as_str) {
        if Operator::known(operator).is_none() {
            return Some(format!("operator {operator}"));
        }
    }
    let from = record.get("valueFrom")?;
    let empty = Map::new();
    let read = from.as_object().unwrap_or(&empty);
    // A source names what it reads in text, and a feature's source always names
    // its variable. `{ feature, variable }` reads a feature's variable, so
    // `feature` decides first.
    let text = |key: &str| read.get(key).is_some_and(JsonValue::is_string);
    let fits = if read.contains_key("feature") {
        text("feature")
            && text("variable")
            && unknown_key(
                read,
                |key| matches!(key, "feature" | "variable" | "path"),
                None,
            )
            .is_none()
    } else if read.contains_key("attribute") {
        text("attribute") && read.len() == 1
    } else if read.contains_key("variable") {
        text("variable")
            && unknown_key(read, |key| matches!(key, "variable" | "path"), None).is_none()
    } else if let Some(reader) = reader_of(read, readers) {
        text(reader) && read.len() == 1
    } else {
        false
    };
    if fits {
        None
    } else {
        Some(format!("valueFrom {}", keys(read)))
    }
}

/// The warning for conditions with a construct this SDK does not know.
pub(crate) fn unsupported_diagnostic(
    entity_type: &str,
    entity_key: Option<&str>,
    construct: &str,
    featurevisor_version: Option<&str>,
) -> Diagnostic {
    let mut diagnostic = Diagnostic::new(
        LogLevel::Warn,
        "condition_unsupported",
        format!("Conditions with {construct} are newer than this SDK, so they do not match"),
    );
    let details = &mut diagnostic.details;
    details.insert("entityType".into(), JsonValue::String(entity_type.into()));
    if let Some(key) = entity_key {
        details.insert("entityKey".into(), JsonValue::String(key.into()));
    }
    details.insert("construct".into(), JsonValue::String(construct.into()));
    if let Some(version) = featurevisor_version {
        details.insert(
            "featurevisorVersion".into(),
            JsonValue::String(version.into()),
        );
    }
    diagnostic
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    fn found(value: JsonValue) -> Option<String> {
        find_unsupported(&value, None)
    }

    #[test]
    fn every_shape_a_released_sdk_reads_is_known() {
        for known in [
            json!("*"),
            json!("segment"),
            json!(null),
            json!(5),
            json!([]),
            json!({"and": []}),
            json!({"or": "not a list"}),
            json!({"attribute": "a", "operator": "equals", "value": 1, "regexFlags": "i"}),
            json!({"attribute": "a", "operator": 5}),
            json!({"attribute": "a", "operator": "equals", "valueFrom": {"attribute": "b"}}),
            json!({"attribute": "a", "operator": "equals", "valueFrom": {"variable": "v", "path": ["x"]}}),
            json!({"attribute": "a", "operator": "equals", "valueFrom": {"variable": "v", "path": "x.y"}}),
            json!({"attribute": "a", "operator": "equals", "valueFrom": {"feature": "f", "variable": "v"}}),
            json!({"feature": "f", "variable": "v", "path": [], "operator": "equals", "value": 1}),
            json!({"feature": "f", "enabled": false, "variation": "b"}),
            json!({"not": [{"or": ["a", {"attribute": "a", "operator": "exists"}]}]}),
        ] {
            assert_eq!(found(known.clone()), None, "{known}");
        }
    }

    #[test]
    fn a_newer_construct_is_named() {
        for (unknown, construct) in [
            (json!({}), "comparison "),
            (
                json!({"session": "a", "operator": "equals"}),
                "comparison operator,session",
            ),
            (json!({"and": [], "or": []}), "key or"),
            (
                json!([{"attribute": "a", "operator": "equals", "item": 1}]),
                "key item",
            ),
            (
                json!({"attribute": "a", "operator": "equalsIgnoringCase"}),
                "operator equalsIgnoringCase",
            ),
            (
                json!({"feature": "f", "operator": "equals"}),
                "key operator",
            ),
            (
                json!({"attribute": "a", "operator": "equals", "valueFrom": null}),
                "valueFrom ",
            ),
            (
                json!({"attribute": "a", "operator": "equals", "valueFrom": {}}),
                "valueFrom ",
            ),
            (
                json!({"attribute": "a", "operator": "equals", "valueFrom": {"session": "b"}}),
                "valueFrom session",
            ),
            (
                json!({"attribute": "a", "operator": "equals", "valueFrom": {"attribute": 5}}),
                "valueFrom attribute",
            ),
            (
                json!({"attribute": "a", "operator": "equals", "valueFrom": {"attribute": "b", "path": ["c"]}}),
                "valueFrom attribute,path",
            ),
            (
                json!({"attribute": "a", "operator": "equals", "valueFrom": {"feature": "f"}}),
                "valueFrom feature",
            ),
            (
                json!({"attribute": "a", "operator": "equals", "valueFrom": {"feature": "f", "variable": "v", "attribute": "b"}}),
                "valueFrom attribute,feature,variable",
            ),
            (
                json!({"attribute": "a", "operator": "equals", "valueFrom": {"input": "b"}}),
                "valueFrom input",
            ),
        ] {
            assert_eq!(
                found(unknown.clone()).as_deref(),
                Some(construct),
                "{unknown}"
            );
        }
    }

    #[test]
    fn a_package_reader_makes_its_leaves_known() {
        let reader: ConditionReader = Arc::new(|_| None);
        let readers = Readers::from([("input".to_string(), reader)]);
        for known in [
            json!({"input": "a", "operator": "equals", "value": {"input": "b"}}),
            json!({"input": "a", "operator": "equals", "valueFrom": {"input": "b"}}),
            json!({"input": "a", "operator": "equals", "valueFrom": {"attribute": "b"}}),
            json!({"attribute": "a", "operator": "lessThan", "valueFrom": {"input": "b"}}),
        ] {
            assert_eq!(find_unsupported(&known, Some(&readers)), None, "{known}");
        }
        for (unknown, construct) in [
            (
                json!({"input": "a", "operator": "equals", "path": "b"}),
                "key path",
            ),
            (
                json!({"input": "a", "operator": "equals", "valueFrom": {"input": "b", "path": "c"}}),
                "valueFrom input,path",
            ),
            (
                json!({"input": "a", "operator": "equals", "valueFrom": {"session": "b"}}),
                "valueFrom session",
            ),
        ] {
            assert_eq!(
                find_unsupported(&unknown, Some(&readers)).as_deref(),
                Some(construct),
                "{unknown}"
            );
        }
    }
}
