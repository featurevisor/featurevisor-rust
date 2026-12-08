//! Runs conformance/conditions-today.json: every operator compared with a
//! literal value, with the attribute matching, not matching, of another type,
//! missing and null. Comparisons with a literal keep these answers.

use featurevisor::{
    create_featurevisor, AttributeValue, Context, DatafileInput, Diagnostic, FeaturevisorOptions,
    LogLevel,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

fn context_of(value: &Value) -> Context {
    value
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, value)| (key.clone(), AttributeValue::from_json(value.clone())))
        .collect()
}

/// A datafile whose flag `subject` matches when `condition` does, written as a
/// schema "2" segment, as sdk-v3.json's conditionCases run, or as a schema "4"
/// rule's own conditions.
fn datafile(schema: &str, condition: &Value) -> String {
    if schema == "2" {
        json!({
            "schemaVersion": "2",
            "revision": "conditions-today",
            "segments": {"segment": {"conditions": condition}},
            "features": {"subject": {"bucketBy": "userId", "traffic": [
                {"key": "rule", "segments": "segment", "percentage": 100000, "enabled": true}
            ]}}
        })
    } else {
        json!({
            "schemaVersion": "4",
            "revision": "conditions-today",
            "segments": {},
            "features": {"subject": {"bucketBy": "userId", "traffic": [
                {"key": "rule", "conditions": condition, "percentage": 100000}
            ]}}
        })
    }
    .to_string()
}

#[test]
fn every_literal_comparison_keeps_todays_answer() {
    let fixture: Value =
        serde_json::from_str(include_str!("../conformance/conditions-today.json")).unwrap();
    assert_eq!(fixture["version"], 1);
    let cases = fixture["cases"].as_array().unwrap();
    assert!(cases.len() > 150);
    let mut failures = Vec::new();
    let mut executed = 0;
    for case in cases {
        let context = context_of(&case["context"]);
        for schema in ["2", "4"] {
            let others = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&others);
            let f = create_featurevisor(FeaturevisorOptions {
                datafile: Some(DatafileInput::Json(datafile(schema, &case["condition"]))),
                log_level: Some(LogLevel::Warn),
                on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
                    seen.lock().unwrap().push(diagnostic.code.clone());
                })),
                ..Default::default()
            });
            let actual = f.is_enabled("subject", Some(&context));
            if Some(actual) != case["expected"].as_bool() {
                failures.push(format!("schema {schema}: {}", case["name"]));
            }
            let others = others.lock().unwrap();
            if !others.is_empty() {
                failures.push(format!(
                    "schema {schema}: {} reported {others:?}",
                    case["name"]
                ));
            }
            executed += 1;
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
    assert_eq!(executed, cases.len() * 2);
}
