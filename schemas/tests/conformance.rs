//! Runs conformance/schemas-validation.json, the cases every schemas package
//! passes, and the JavaScript package's answers on a datafile the CLI built.

use featurevisor::{
    create_featurevisor, AttributeValue, Context, DatafileInput, FeaturevisorOptions,
};
use featurevisor_schemas::{Constraints, Issue, SchemaOption, Schemas};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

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

fn portable(issue: &Issue, message: bool) -> String {
    let mut fields = Map::new();
    fields.insert("code".into(), Value::from(issue.code.as_str()));
    fields.insert("path".into(), serde_json::to_value(&issue.path).unwrap());
    fields.insert("params".into(), Value::Object(issue.params.clone()));
    if let Some(mutation) = &issue.mutation {
        fields.insert("mutation".into(), Value::from(mutation.as_str()));
    }
    if message {
        fields.insert("message".into(), Value::from(issue.message.as_str()));
        fields.insert("schema".into(), Value::from(issue.schema.as_str()));
    }
    canonical(&Value::Object(fields))
}

fn context_of(value: &Value) -> Context {
    value
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, item)| (key.clone(), AttributeValue::from_json(item.clone())))
        .collect()
}

fn read(path: &str) -> Value {
    let text = std::fs::read_to_string(path).unwrap();
    // The fixture nests a value deeper than serde_json reads by default.
    let mut reader = serde_json::Deserializer::from_str(&text);
    reader.disable_recursion_limit();
    let value = serde::Deserialize::deserialize(&mut reader).unwrap();
    reader.end().unwrap();
    value
}

#[test]
fn validation_conformance() {
    let fixture = read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../conformance/schemas-validation.json"
    ));
    assert_eq!(fixture["kind"], "featurevisor.schemas-validation");
    assert_eq!(fixture["schemaVersion"], 2);
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let datafile = json!({
            "schemaVersion": "4", "revision": "1", "segments": case.get("segments").cloned().unwrap_or(json!({})),
            "features": {}, "variables": {}, "schemas": case["schemas"],
        });
        let diagnostics = Arc::new(Mutex::new(Vec::<String>::new()));
        let reported = diagnostics.clone();
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(datafile.to_string())),
            context: Some(context_of(&case["context"])),
            // Errors reach on_diagnostic only at their own level or below.
            log_level: Some(featurevisor::LogLevel::Error),
            on_diagnostic: Some(Arc::new(move |diagnostic| {
                reported.lock().unwrap().push(diagnostic.code.clone());
            })),
            ..Default::default()
        });
        let schemas = Schemas::new(&f);
        let mut expected: Vec<String> = case["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(|issue| {
                let mut fields = Map::new();
                for key in ["code", "path", "params", "mutation"] {
                    if let Some(item) = issue.get(key) {
                        fields.insert(key.into(), item.clone());
                    }
                }
                canonical(&Value::Object(fields))
            })
            .collect();
        expected.sort();
        // Twice, so a compiled schema answers as a fresh one does.
        for _ in 0..2 {
            let result = schemas.validate(case["schema"].as_str().unwrap(), &case["value"], None);
            let mut actual: Vec<String> = result
                .issues
                .iter()
                .map(|issue| portable(issue, false))
                .collect();
            actual.sort();
            assert_eq!(actual, expected, "{}", case["name"]);
        }
        // The error diagnostics the case reports, each once, when it gives them.
        if let Some(wanted) = case.get("diagnostics").and_then(Value::as_array) {
            let mut wanted: Vec<String> = wanted
                .iter()
                .filter_map(|code| code.as_str().map(String::from))
                .collect();
            wanted.sort();
            let mut actual = diagnostics.lock().unwrap().clone();
            actual.sort();
            assert_eq!(actual, wanted, "{}", case["name"]);
        }
    }
}

fn schemas_for(datafile: &str, context: &Value) -> Schemas {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        context: Some(context_of(context)),
        log_level: Some(featurevisor::LogLevel::Fatal),
        ..Default::default()
    });
    Schemas::new(&f)
}

/// conformance/schemas-datafile.json: a datafile the CLI built, with conditions
/// as JSON text, against what the JavaScript package answers for it, messages
/// and handle members included.
const BUILT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../conformance/schemas-datafile.json"
);

/// The fixture's datafile as JSON text, and the fixture.
fn built() -> (String, Value) {
    let expected = read(BUILT);
    assert_eq!(expected["kind"], "featurevisor.schemas-datafile");
    assert_eq!(expected["schemaVersion"], 1);
    (expected["datafile"].to_string(), expected)
}

#[test]
fn a_built_datafile_validates_as_javascript_does() {
    let (datafile, expected) = built();
    for case in expected["cases"].as_array().unwrap() {
        let result = schemas_for(&datafile, &case["context"]).validate(
            case["schema"].as_str().unwrap(),
            &case["value"],
            None,
        );
        let mut actual: Vec<String> = result
            .issues
            .iter()
            .map(|issue| portable(issue, true))
            .collect();
        let mut wanted: Vec<String> = case["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(canonical)
            .collect();
        actual.sort();
        wanted.sort();
        assert_eq!(actual, wanted, "{} {}", case["schema"], case["value"]);
    }
}

fn constraints_json(value: &Constraints) -> Value {
    let mut fields = Map::new();
    if value.required {
        fields.insert("required".into(), json!(true));
    }
    for (name, item) in [
        ("minLength", value.min_length.map(|v| v as f64)),
        ("maxLength", value.max_length.map(|v| v as f64)),
        ("min", value.min),
        ("max", value.max),
        ("step", value.step.map(|v| v as f64)),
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

#[test]
fn a_built_datafile_describes_fields_as_javascript_does() {
    let (datafile, expected) = built();
    let schemas = schemas_for(&datafile, &json!({}));
    let sign_up = schemas.get("signUp");
    let business = sign_up.with_input(&json!({ "accountType": "business" }), None);
    let handles = [
        ("signUp", sign_up.clone()),
        ("accountType", sign_up.field("accountType")),
        ("displayName", sign_up.field("displayName")),
        ("taxId", sign_up.field("taxId")),
        ("businessTaxId", business.field("taxId")),
        ("newsletter", sign_up.field("newsletter")),
        ("businessNewsletter", business.field("newsletter")),
        ("business", business.clone()),
        ("checkout", schemas.get("checkout")),
        ("register", schemas.get("register")),
        ("profile", schemas.get("profile")),
    ];
    for (name, handle) in handles {
        let wanted = &expected["members"][name];
        assert_eq!(handle.path(), wanted["path"].as_str().unwrap(), "{name}");
        let field_keys: Vec<String> = handle.fields().iter().map(|field| field.name()).collect();
        let wanted_keys: Vec<String> = serde_json::from_value(wanted["fieldKeys"].clone()).unwrap();
        // Fields an order leaves out come in name order by code point, in every SDK.
        assert_eq!(field_keys, wanted_keys, "{name}");
        assert_eq!(
            handle.render_as().map(Value::from).unwrap_or(Value::Null),
            wanted["renderAs"],
            "{name}"
        );
        let mut reads = handle.reads();
        let mut wanted_reads: Vec<String> =
            serde_json::from_value(wanted["reads"].clone()).unwrap();
        reads.sort();
        wanted_reads.sort();
        assert_eq!(reads, wanted_reads, "{name}");
        assert_eq!(
            canonical(&Value::Object(handle.annotations())),
            canonical(&wanted["annotations"]),
            "{name}"
        );
        let (constraints, options) = if handle.render_as().as_deref() == Some("object") {
            (
                Value::Object(
                    handle
                        .field_constraints()
                        .iter()
                        .map(|(path, value)| (path.clone(), constraints_json(value)))
                        .collect(),
                ),
                Value::Object(
                    handle
                        .field_options()
                        .iter()
                        .map(|(path, options)| (path.clone(), options_json(options)))
                        .collect(),
                ),
            )
        } else {
            (
                constraints_json(&handle.constraints()),
                options_json(&handle.options()),
            )
        };
        assert_eq!(
            canonical(&constraints),
            canonical(&wanted["constraints"]),
            "{name}"
        );
        assert_eq!(canonical(&options), canonical(&wanted["options"]), "{name}");
    }
}
