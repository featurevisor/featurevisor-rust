//! Runs conformance/conditions-value-from.json: comparisons whose other side is
//! read through `valueFrom`, and conditions this SDK does not know failing closed.

use featurevisor::{
    create_featurevisor, AttributeValue, Context, DatafileInput, Diagnostic, FeaturevisorOptions,
    LogLevel,
};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

fn context_of(value: &Value) -> Context {
    value
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, value)| (key.clone(), AttributeValue::from_json(value.clone())))
        .collect()
}

#[test]
fn every_case_answers_as_the_fixture_says() {
    let fixture: Value =
        serde_json::from_str(include_str!("../conformance/conditions-value-from.json")).unwrap();
    assert_eq!(fixture["version"], 1);
    let cases = fixture["cases"].as_array().unwrap();
    let names: HashSet<_> = cases.iter().map(|case| case["name"].as_str()).collect();
    assert_eq!(names.len(), cases.len(), "every case is named once");
    let groups: HashSet<_> = cases
        .iter()
        .filter_map(|case| case["group"].as_str())
        .collect();
    assert_eq!(
        groups,
        HashSet::from(["unsupported", "attribute", "variable", "feature", "known"])
    );
    let mut executed = 0;
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let expects_error = case["expected"]["reason"] == "error";
        let unsupported = Arc::new(Mutex::new(Vec::<Diagnostic>::new()));
        let others = Arc::new(Mutex::new(Vec::<String>::new()));
        let (seen, other) = (Arc::clone(&unsupported), Arc::clone(&others));
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(case["datafile"].to_string())),
            log_level: Some(LogLevel::Warn),
            on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
                if diagnostic.code == "condition_unsupported" {
                    seen.lock().unwrap().push(diagnostic.clone());
                } else if !(expects_error && diagnostic.level == LogLevel::Error) {
                    // Anything else failed the case for another reason.
                    other.lock().unwrap().push(diagnostic.code.clone());
                }
            })),
            ..Default::default()
        });
        assert_eq!(f.get_revision(), "conditions-value-from", "{name}: loaded");
        let context = context_of(&case["context"]);
        for pass in 1..=2 {
            let evaluation = match case["type"].as_str().unwrap() {
                "flag" => f.evaluate_flag("subject", Some(&context)),
                "variable" => f.evaluate_global_variable("subject", Some(&context), None),
                other => panic!("{name}: unknown type {other}"),
            };
            let detail = serde_json::to_value(evaluation).unwrap();
            for (key, expected) in case["expected"].as_object().unwrap() {
                assert_eq!(
                    detail.get(key).unwrap_or(&Value::Null),
                    expected,
                    "{name} pass {pass}: {key}"
                );
            }
        }
        let expected = case["diagnostics"].as_array().unwrap();
        let listed: Vec<&String> = expected
            .first()
            .and_then(|first| first["details"].as_object())
            .map(|details| details.keys().collect())
            .unwrap_or_default();
        let observed: Vec<Value> = unsupported
            .lock()
            .unwrap()
            .iter()
            .map(|diagnostic| {
                let details: Map<String, Value> = listed
                    .iter()
                    .filter_map(|key| {
                        diagnostic
                            .details
                            .get(*key)
                            .map(|value| ((*key).clone(), value.clone()))
                    })
                    .collect();
                json!({
                    "code": diagnostic.code,
                    "level": diagnostic.level,
                    "details": details,
                })
            })
            .collect();
        assert_eq!(&observed, expected, "{name}: condition_unsupported");
        for diagnostic in unsupported.lock().unwrap().iter() {
            assert!(
                diagnostic.details["construct"].is_string(),
                "{name}: construct"
            );
        }
        assert_eq!(*others.lock().unwrap(), Vec::<String>::new(), "{name}");
        f.close();
        executed += 1;
    }
    assert_eq!(executed, cases.len());
}
