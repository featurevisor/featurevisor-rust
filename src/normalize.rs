use crate::diagnostics::{Diagnostic, LogLevel};
use crate::types::{DatafileContent, Feature, GlobalVariable, Segment};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

// A private marker, never a false operand that logical NOT can invert.
pub(crate) fn invalid(value: &Value) -> bool {
    value.get("__featurevisor_invalid_conditions").is_some()
}

pub(crate) fn public_conditions(value: &Value) -> Value {
    if invalid(value) {
        json!({"or":[]})
    } else {
        value.clone()
    }
}

pub(crate) fn public_variable(value: &GlobalVariable) -> GlobalVariable {
    let mut value = value.clone();
    if let Some(conditions) = &mut value.conditions {
        *conditions = public_conditions(conditions);
    }
    for item in &mut value.overrides {
        if let Some(conditions) = &mut item.conditions {
            *conditions = public_conditions(conditions);
        }
    }
    for item in value.override_program.iter_mut().flatten() {
        if let Some(conditions) = &mut item.conditions {
            *conditions = public_conditions(conditions);
        }
    }
    value
}

pub(crate) fn public_feature(value: &Feature) -> Feature {
    let mut value = value.clone();
    if let Some(conditions) = &mut value.conditions {
        *conditions = public_conditions(conditions);
    }
    for item in value.force.iter_mut().flatten() {
        if let Some(conditions) = &mut item.conditions {
            *conditions = public_conditions(conditions);
        }
    }
    fn overrides(items: &mut Option<HashMap<String, Vec<crate::types::VariableOverride>>>) {
        for entries in items.iter_mut().flat_map(|v| v.values_mut()) {
            for item in entries {
                if let Some(conditions) = &mut item.conditions {
                    *conditions = public_conditions(conditions);
                }
            }
        }
    }
    for item in &mut value.traffic {
        if let Some(conditions) = &mut item.conditions {
            *conditions = public_conditions(conditions);
        }
        overrides(&mut item.variable_overrides);
    }
    for item in value.variations.iter_mut().flatten() {
        overrides(&mut item.variable_overrides);
    }
    value
}

fn legacy(value: Value, features: bool) -> Value {
    match value {
        Value::String(key) if features => json!({"feature":key}),
        Value::Array(values) => {
            if values.is_empty() {
                json!("*")
            } else {
                Value::Array(values.into_iter().map(|v| legacy(v, features)).collect())
            }
        }
        Value::Object(mut object) => {
            for group in ["and", "or", "not"] {
                if let Some(Value::Array(values)) = object.remove(group) {
                    return if group == "and" && values.is_empty() {
                        json!("*")
                    } else {
                        json!({group: values.into_iter().map(|v| legacy(v, features)).collect::<Vec<_>>()})
                    };
                }
            }
            Value::Object(object)
        }
        value => value,
    }
}

fn parse(value: Value, kind: &str, key: &str, errors: &mut Vec<Diagnostic>) -> Value {
    let Some(raw) = value.as_str() else {
        return value;
    };
    if !matches!(raw.trim_start().chars().next(), Some('{' | '[' | '"')) {
        return value;
    }
    match serde_json::from_str(raw) {
        Ok(value) => value,
        Err(error) => {
            let mut diagnostic = Diagnostic::new(
                LogLevel::Error,
                "conditions_parse_error",
                "Error parsing conditions",
            );
            diagnostic.original_error = Some(error.to_string());
            diagnostic.details.insert("conditions".into(), value);
            diagnostic.details.insert("entityType".into(), json!(kind));
            diagnostic.details.insert("entityKey".into(), json!(key));
            errors.push(diagnostic);
            json!({"__featurevisor_invalid_conditions":true})
        }
    }
}

fn select(value: &mut Value, old: bool, kind: &str, key: &str, errors: &mut Vec<Diagnostic>) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let mut parts = Vec::new();
    if let Some(conditions) = object.remove("conditions") {
        let value = parse(conditions, kind, key, errors);
        parts.push(if old && !invalid(&value) {
            legacy(value, false)
        } else {
            value
        });
    }
    if let Some(segments) = object.remove("segments") {
        if !segments.is_null() {
            let value = parse(segments, kind, key, errors);
            parts.push(if invalid(&value) {
                value
            } else {
                legacy(value, false)
            });
        }
    }
    if let Some(features) = object.remove("requiredFeatures") {
        let features = match features {
            Value::Array(values) => values,
            v => vec![v],
        };
        if !features.is_empty() {
            parts.push(Value::Array(
                features.into_iter().map(|v| legacy(v, true)).collect(),
            ));
        }
    }
    object.remove("requiredVariables");
    object.remove("required");
    let combined = if parts.iter().any(invalid) {
        Some(json!({"__featurevisor_invalid_conditions":true}))
    } else if parts.len() == 1 {
        parts.pop()
    } else if parts.is_empty() {
        None
    } else {
        let mut combined = Vec::new();
        for part in parts {
            match part {
                Value::Array(values) if values.is_empty() => combined.push(json!({"and":[]})),
                Value::Array(values) => combined.extend(values),
                part => combined.push(part),
            }
        }
        Some(Value::Array(combined))
    };
    if let Some(value) = combined {
        object.insert("conditions".into(), value);
    }
}

fn overrides(value: &mut Value, old: bool, kind: &str, key: &str, errors: &mut Vec<Diagnostic>) {
    if let Some(values) = value
        .get_mut("variableOverrides")
        .and_then(Value::as_object_mut)
    {
        for entries in values.values_mut().filter_map(Value::as_array_mut) {
            for entry in entries {
                select(entry, old, kind, key, errors);
            }
        }
    }
}

pub(crate) fn entity<T: Serialize + DeserializeOwned>(
    value: &T,
    kind: &str,
    key: &str,
    old: bool,
) -> (T, Vec<Diagnostic>) {
    let mut value = serde_json::to_value(value).expect("serializable definition");
    let mut errors = Vec::new();
    if kind == "segment" {
        let conditions = parse(value["conditions"].take(), kind, key, &mut errors);
        value["conditions"] = if old && !invalid(&conditions) {
            legacy(conditions, false)
        } else {
            conditions
        };
    } else {
        select(&mut value, false, kind, key, &mut errors);
        if kind == "feature" {
            if let Some(entries) = value.get_mut("traffic").and_then(Value::as_array_mut) {
                for entry in entries {
                    select(entry, false, kind, key, &mut errors);
                    overrides(entry, old, kind, key, &mut errors);
                }
            }
            if let Some(entries) = value.get_mut("force").and_then(Value::as_array_mut) {
                for entry in entries {
                    select(entry, old, kind, key, &mut errors);
                }
            }
            if let Some(entries) = value.get_mut("variations").and_then(Value::as_array_mut) {
                for entry in entries {
                    overrides(entry, old, kind, key, &mut errors);
                }
            }
        } else {
            for (name, legacy) in [("overrides", old), ("overrideProgram", false)] {
                if let Some(entries) = value.get_mut(name).and_then(Value::as_array_mut) {
                    for entry in entries {
                        select(entry, legacy, kind, key, &mut errors);
                    }
                }
            }
        }
    }
    (
        serde_json::from_value(value).expect("normalized definition"),
        errors,
    )
}

pub(crate) fn datafile(value: &mut DatafileContent) -> Vec<Diagnostic> {
    let mut errors = Vec::new();
    for (key, value) in &mut value.features {
        let (next, diagnostics) = entity(value, "feature", key, true);
        *value = next;
        errors.extend(diagnostics);
    }
    for (key, value) in &mut value.segments {
        let (next, diagnostics) = entity(value, "segment", key, true);
        *value = next;
        errors.extend(diagnostics);
    }
    for (key, value) in &mut value.variables {
        let (next, diagnostics) = entity(value, "variable", key, true);
        *value = next;
        errors.extend(diagnostics);
    }
    errors
}

#[derive(Default, Clone)]
pub(crate) struct EntityCache {
    features: HashMap<String, Arc<OnceLock<Arc<Feature>>>>,
    segments: HashMap<String, Arc<OnceLock<Arc<Segment>>>>,
    variables: HashMap<String, Arc<OnceLock<Arc<GlobalVariable>>>>,
}

impl EntityCache {
    pub(crate) fn seed(&mut self, datafile: &DatafileContent) {
        for key in datafile.features.keys() {
            self.features.entry(key.clone()).or_default();
        }
        for key in datafile.segments.keys() {
            self.segments.entry(key.clone()).or_default();
        }
        for key in datafile.variables.keys() {
            self.variables.entry(key.clone()).or_default();
        }
    }

    pub(crate) fn retain(&mut self, incoming: &DatafileContent) {
        self.features
            .retain(|key, _| !incoming.features.contains_key(key));
        self.segments
            .retain(|key, _| !incoming.segments.contains_key(key));
        self.variables
            .retain(|key, _| !incoming.variables.contains_key(key));
    }
}

macro_rules! getter {
    ($name:ident, $ty:ty, $kind:literal) => {
        pub(crate) fn $name(
            cache: &Mutex<EntityCache>,
            data: &DatafileContent,
            key: &str,
            report: &dyn Fn(Diagnostic),
        ) -> Option<Arc<$ty>> {
            let raw = data.$name.get(key)?;
            let slot = {
                let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
                Arc::clone(cache.$name.entry(key.to_string()).or_default())
            };
            let mut errors = Vec::new();
            let result = Arc::clone(slot.get_or_init(|| {
                let (value, found) = entity(raw, $kind, key, false);
                errors = found;
                Arc::new(value)
            }));
            for error in errors {
                report(error);
            }
            Some(result)
        }
    };
}
getter!(features, Feature, "feature");
getter!(segments, Segment, "segment");
getter!(variables, GlobalVariable, "variable");

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conditions::ConditionCache;

    #[test]
    fn retained_cold_snapshots_share_diagnostics_but_incoming_entities_reset_them() {
        let old: DatafileContent =
            serde_json::from_value(json!({"schemaVersion":"4","revision":"old",
            "segments":{},"features":{"broken":{"bucketBy":"id","conditions":"[","traffic":[]}}}))
            .unwrap();
        let empty: DatafileContent =
            serde_json::from_value(json!({"schemaVersion":"4","revision":"partial",
            "segments":{},"features":{}}))
            .unwrap();
        let original = ConditionCache::default();
        let retained = original.partial(&empty, &old);
        let reports = Mutex::new(Vec::new());
        let report = |diagnostic| reports.lock().unwrap().push(diagnostic);
        assert!(features(&original.entities, &old, "broken", &report).is_some());
        assert!(features(&retained.entities, &old, "broken", &report).is_some());
        assert_eq!(reports.lock().unwrap().len(), 1);
        let replaced = retained.partial(&old, &old);
        assert!(features(&replaced.entities, &old, "broken", &report).is_some());
        assert_eq!(reports.lock().unwrap().len(), 2);
    }
}
