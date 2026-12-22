//! Runs conformance/schemas-agreement.json, random schemas and values with the answers of the
//! JavaScript package. Point `FEATUREVISOR_SCHEMAS_AGREEMENT` at a longer file, from
//! `scripts/generate-schemas-agreement-conformance.mjs`, to run it instead.

use featurevisor::{
    create_featurevisor, AttributeValue, DatafileInput, FeaturevisorOptions, LogLevel,
};
use featurevisor_schemas::{
    flatten_issues, order_issues, FieldConstraints, PathPart, SchemaIssue, Schemas,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;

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

fn sorted(mut texts: Vec<String>) -> Vec<String> {
    texts.sort();
    texts
}

fn texts(value: &Value) -> Vec<String> {
    serde_json::from_value(value.clone()).unwrap_or_default()
}

/// Each issue as JSON text, in sorted order, since no order is promised.
fn found(issues: &[SchemaIssue]) -> Vec<String> {
    sorted(
        issues
            .iter()
            .map(|issue| canonical(&serde_json::to_value(issue).unwrap()))
            .collect(),
    )
}

fn wanted(issues: &Value) -> Vec<String> {
    sorted(
        issues
            .as_array()
            .into_iter()
            .flatten()
            .map(|issue| {
                let mut issue = issue.clone();
                issue["schema"] = json!("form");
                canonical(&issue)
            })
            .collect(),
    )
}

fn part(step: &Value) -> PathPart {
    match step.as_u64() {
        Some(index) => PathPart::Index(index as usize),
        None => PathPart::Key(step.as_str().unwrap_or_default().to_string()),
    }
}

/// Flattened issues with each list of messages sorted.
fn flat(value: &Value) -> Value {
    let list = |messages: &Value| json!(sorted(texts(messages)));
    let fields: Map<String, Value> = value["fieldErrors"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(field, messages)| (field.clone(), list(messages)))
        .collect();
    json!({ "formErrors": list(&value["formErrors"]), "fieldErrors": fields })
}

/// The places of ordered issues, each once.
fn places(issues: &[SchemaIssue]) -> Value {
    let mut places: Vec<Value> = issues
        .iter()
        .map(|issue| serde_json::to_value(&issue.path).unwrap())
        .collect();
    places.dedup();
    Value::Array(places)
}

/// The value at a dot path, or none where the value holds nothing there.
fn value_at<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(value, |held, step| match held {
        Value::Array(list) => list.get(step.parse::<usize>().ok()?),
        held => held.get(step),
    })
}

/// How many fields' issues were compared, and how many no Rust value can ask for.
#[derive(Default)]
struct Counted {
    fields: usize,
    unsaid: usize,
}

/// What a case answers, or what it found different from JavaScript's answer.
fn check(fixture: &Value, case: &Value, counted: &mut Counted) -> Result<(), String> {
    let datafile = json!({
        "schemaVersion": "4", "revision": "1", "features": {},
        "segments": fixture["segments"], "variables": fixture["variables"],
        "schemas": case["schemas"],
    });
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        context: Some(
            case["context"]
                .as_object()
                .into_iter()
                .flatten()
                .map(|(key, item)| (key.clone(), AttributeValue::from_json(item.clone())))
                .collect(),
        ),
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
        let value = &expected["value"];
        let same = |what: &str, actual: &Value, wanted: &Value| {
            if canonical(actual) == canonical(wanted) {
                return Ok(());
            }
            Err(format!(
                "value {position}: {what}\n  actual:   {}\n  expected: {}\n  value: {value}",
                canonical(actual),
                canonical(wanted)
            ))
        };
        let result = handle.validate(value, None);
        same(
            "issues",
            &json!(found(&result.issues)),
            &json!(wanted(&expected["issues"])),
        )?;
        let view = handle.with_input(value, None);
        if result.issues.is_empty() {
            let checked = result.value(value).cloned().unwrap_or(Value::Null);
            same("validated", &checked, &expected["validated"])?;
        } else {
            let flattened = serde_json::to_value(flatten_issues(&result.issues)).unwrap();
            same("flat", &flat(&flattened), &flat(&expected["flat"]))?;
            // Issues at one place, such as keys the schema does not list, keep the order they came
            // in, so JavaScript's order goes in: a serde_json map keeps none of the value's own.
            let theirs: Vec<SchemaIssue> = expected["issues"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|issue| {
                    SchemaIssue::new(
                        issue["path"].as_array().unwrap().iter().map(part),
                        "custom",
                        "",
                    )
                })
                .collect();
            let ordered = order_issues(&theirs, &view);
            same("ordered", &places(&ordered), &expected["ordered"])?;
        }
        let payload = view.payload().unwrap_or(Value::Null);
        same("payload", &payload, &expected["payload"])?;
        let progress = view.progress();
        same(
            "progress",
            &json!({ "required": progress.required, "missing": progress.missing }),
            &expected["progress"],
        )?;
        let saved = Some(value).filter(|value| !value.is_null());
        let starting = handle.starting_values(saved, None);
        same("startingValues", &starting, &expected["startingValues"])?;
        let post: Vec<(String, String)> =
            serde_json::from_value(expected["post"].clone()).unwrap_or_default();
        let posted = handle.from_form_data(post, None);
        same("posted", &posted, &expected["posted"])?;
        for (path, wanted_field) in expected["fields"].as_object().into_iter().flatten() {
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
                    json!(field.field_options()),
                )
            } else {
                (
                    constraints_json(&field.constraints()),
                    json!(field.options()),
                )
            };
            // The fixture leaves out what is empty or false.
            let told = |name: &str, empty: Value| wanted_field.get(name).cloned().unwrap_or(empty);
            let at = |name: &str| format!("field {path} {name}");
            same(
                &at("annotations"),
                &Value::Object(field.annotations()),
                &told("annotations", json!({})),
            )?;
            same(
                &at("constraints"),
                &constraints,
                &told("constraints", json!({})),
            )?;
            same(&at("options"), &options, &told("options", json!([])))?;
            same(
                &at("renderAs"),
                &json!(field.render_as()),
                &told("renderAs", Value::Null),
            )?;
            same(
                &at("excluded"),
                &json!(field.excluded()),
                &told("excluded", json!(false)),
            )?;
            same(
                &at("dependents"),
                &json!(sorted(handle.dependents(path))),
                &json!(sorted(texts(&wanted_field["dependents"]))),
            )?;
            counted.fields += 1;
            // A field's handle takes a value, so a field the value lacks is asked with null. Where
            // the field keeps null as a value, as under `blank: value`, no Rust call says "nothing".
            let held = value_at(value, path);
            let null = Value::Null;
            if held.is_none() && field.with_input(&null, None).payload() == Some(Value::Null) {
                counted.unsaid += 1;
                continue;
            }
            let issues = field.validate(held.unwrap_or(&null), None).issues;
            same(
                &at("issues"),
                &json!(found(&issues)),
                &json!(wanted(&told("issues", json!([])))),
            )?;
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
    assert_eq!(fixture["schemaVersion"], 2);
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    let mut failures: Vec<String> = Vec::new();
    let mut counted = Counted::default();
    for (index, case) in cases.iter().enumerate() {
        let about = case["about"].as_str().unwrap_or_default();
        match std::panic::catch_unwind(AssertUnwindSafe(|| check(&fixture, case, &mut counted))) {
            Ok(Ok(())) => {}
            Ok(Err(message)) => failures.push(format!(
                "case {index} {about}: {message}\n  schemas: {}",
                case["schemas"]
            )),
            Err(_) => failures.push(format!(
                "case {index} {about}: panicked\n  schemas: {}",
                case["schemas"]
            )),
        }
    }
    eprintln!(
        "{} cases, {} differ, {} of {} fields' issues cannot be asked",
        cases.len(),
        failures.len(),
        counted.unsaid,
        counted.fields
    );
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
