//! Runs conformance/schemas-agreement.json, random schemas and values with the answers of the
//! JavaScript package. Point `FEATUREVISOR_SCHEMAS_AGREEMENT` at a longer file, from
//! `scripts/generate-schemas-agreement-conformance.mjs`, to run it instead.

use featurevisor::{create_featurevisor, DatafileInput, FeaturevisorOptions, LogLevel};
use featurevisor_schemas::{FieldConstraints, SchemaOption, Schemas};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

/// JSON text with keys sorted and numbers by value, so values compare by what they mean.
fn canonical(value: &Value) -> String {
    match value {
        Value::Number(number) => format!("{:?}", number.as_f64().unwrap_or(0.0)),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        Value::Object(entries) => {
            let sorted: BTreeMap<&String, &Value> = entries.iter().collect();
            let parts: Vec<String> = sorted
                .into_iter()
                .map(|(key, item)| format!("{}:{}", Value::from(key.as_str()), canonical(item)))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        other => other.to_string(),
    }
}

fn constraints_json(value: &FieldConstraints) -> Value {
    let mut fields = Map::new();
    if value.required {
        fields.insert("required".into(), json!(true));
    }
    for (name, item) in [
        ("minLength", value.min_length.map(|v| v as f64)),
        ("maxLength", value.max_length.map(|v| v as f64)),
        ("min", value.min),
        ("max", value.max),
        ("step", value.step),
        ("minItems", value.min_items.map(|v| v as f64)),
        ("maxItems", value.max_items.map(|v| v as f64)),
    ] {
        if let Some(item) = item {
            fields.insert(name.into(), json!(item));
        }
    }
    if value.multiple {
        fields.insert("multiple".into(), json!(true));
    }
    Value::Object(fields)
}

fn options_json(options: &[SchemaOption]) -> Value {
    Value::Array(
        options
            .iter()
            .map(|option| Value::Object(option.fields.clone()))
            .collect(),
    )
}

fn sorted(mut texts: Vec<String>) -> Vec<String> {
    texts.sort();
    texts
}

fn texts(value: &Value) -> Vec<String> {
    serde_json::from_value(value.clone()).unwrap_or_default()
}

/// What a case answers, or what it found different from JavaScript's answer.
fn check(case: &Value) -> Result<(), String> {
    let datafile = json!({
        "schemaVersion": "4", "revision": "1", "segments": {}, "features": {}, "variables": {},
        "schemas": case["schemas"],
    });
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    let handle = Schemas::new(&f).get("form");
    let reads = sorted(handle.reads());
    let wanted_reads = sorted(texts(&case["reads"]));
    if reads != wanted_reads {
        return Err(format!("reads {reads:?}, expected {wanted_reads:?}"));
    }
    for (position, expected) in case["values"].as_array().unwrap().iter().enumerate() {
        let fail = |what: &str, actual: String, wanted: String| {
            format!(
                "value {position}: {what}\n  actual:   {actual}\n  expected: {wanted}\n  value: {}",
                expected["value"]
            )
        };
        let before = expected["value"].clone();
        let result = handle.validate(&expected["value"], None);
        if expected["value"] != before {
            return Err(fail("value changed", "changed".into(), "unchanged".into()));
        }
        let actual: Vec<String> = result
            .issues
            .iter()
            .map(|issue| {
                canonical(&json!({
                    "message": issue.message, "path": issue.path, "code": issue.code,
                    "params": issue.params, "mutation": issue.mutation, "schema": issue.schema,
                }))
            })
            .collect();
        let wanted: Vec<String> = expected["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|issue| {
                let mut issue = issue.clone();
                issue["schema"] = json!("form");
                if issue.get("mutation").is_none() {
                    issue["mutation"] = Value::Null;
                }
                canonical(&issue)
            })
            .collect();
        if sorted(actual.clone()) != sorted(wanted.clone()) {
            return Err(fail(
                "issues",
                format!("{:?}", sorted(actual)),
                format!("{:?}", sorted(wanted)),
            ));
        }
        if result.issues.is_empty() {
            let found = result
                .value(&expected["value"])
                .cloned()
                .unwrap_or(Value::Null);
            if canonical(&found) != canonical(&expected["validated"]) {
                return Err(fail(
                    "validated",
                    canonical(&found),
                    canonical(&expected["validated"]),
                ));
            }
        }
        let view = handle.with_input(&expected["value"], None);
        let payload = view.payload().unwrap_or(Value::Null);
        if canonical(&payload) != canonical(&expected["payload"]) {
            return Err(fail(
                "payload",
                canonical(&payload),
                canonical(&expected["payload"]),
            ));
        }
        let progress = view.progress();
        let found = json!({ "required": progress.required, "missing": progress.missing });
        if canonical(&found) != canonical(&expected["progress"]) {
            return Err(fail(
                "progress",
                canonical(&found),
                canonical(&expected["progress"]),
            ));
        }
        let saved = Some(&expected["value"]).filter(|value| !value.is_null());
        let starting = handle.starting_values(saved, None);
        if canonical(&starting) != canonical(&expected["startingValues"]) {
            return Err(fail(
                "starting values",
                canonical(&starting),
                canonical(&expected["startingValues"]),
            ));
        }
        for (path, wanted) in expected["fields"].as_object().into_iter().flatten() {
            let field = view.field(path);
            let (constraints, options) = if field.render_as() == Some("object") {
                (
                    Value::Object(
                        field
                            .field_constraints()
                            .iter()
                            .map(|(name, value)| (name.clone(), constraints_json(value)))
                            .collect(),
                    ),
                    Value::Object(
                        field
                            .field_options()
                            .iter()
                            .map(|(name, list)| (name.clone(), options_json(list)))
                            .collect(),
                    ),
                )
            } else {
                (
                    constraints_json(&field.constraints()),
                    options_json(&field.options()),
                )
            };
            let got = json!({
                "constraints": constraints, "options": options,
                "renderAs": field.render_as(), "excluded": field.excluded(),
            });
            for name in ["constraints", "options", "renderAs", "excluded"] {
                if canonical(&got[name]) != canonical(&wanted[name]) {
                    return Err(fail(
                        &format!("field {path} {name}"),
                        canonical(&got[name]),
                        canonical(&wanted[name]),
                    ));
                }
            }
            let found = sorted(view.dependents(path));
            let wanted_dependents = sorted(texts(&wanted["dependents"]));
            if found != wanted_dependents {
                return Err(fail(
                    &format!("field {path} dependents"),
                    format!("{found:?}"),
                    format!("{wanted_dependents:?}"),
                ));
            }
        }
    }
    Ok(())
}

#[test]
fn schemas_agreement_conformance() {
    let file = std::env::var("FEATUREVISOR_SCHEMAS_AGREEMENT").unwrap_or_else(|_| {
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../conformance/schemas-agreement.json"
        )
        .to_string()
    });
    let text = std::fs::read_to_string(&file).unwrap();
    // The fixture nests values deeper than serde_json reads by default.
    let mut reader = serde_json::Deserializer::from_str(&text);
    reader.disable_recursion_limit();
    let fixture: Value = serde::Deserialize::deserialize(&mut reader).unwrap();
    assert_eq!(fixture["kind"], "featurevisor.schemas-agreement");
    assert_eq!(fixture["schemaVersion"], 1);
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    let mut failures: Vec<String> = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        match std::panic::catch_unwind(|| check(case)) {
            Ok(Ok(())) => {}
            Ok(Err(message)) => failures.push(format!(
                "case {index}: {message}\n  schemas: {}",
                case["schemas"]
            )),
            Err(_) => failures.push(format!(
                "case {index}: panicked\n  schemas: {}",
                case["schemas"]
            )),
        }
    }
    eprintln!("{} cases, {} differ", cases.len(), failures.len());
    assert!(
        failures.is_empty(),
        "{} of {} cases differ, the first of them:\n{}",
        failures.len(),
        cases.len(),
        failures
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
