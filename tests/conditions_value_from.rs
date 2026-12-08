//! Runs conformance/conditions-value-from.json: comparisons whose other side is
//! read through `valueFrom`, conditions this SDK does not know failing closed, and
//! malformed comparisons that do not match.

use featurevisor::{
    create_featurevisor, AttributeValue, Context, DatafileInput, Diagnostic, FeaturevisorOptions,
    LogLevel,
};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

fn context_of(value: &Value) -> Context {
    value
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, value)| (key.clone(), AttributeValue::from_json(value.clone())))
        .collect()
}

/// The `condition_unsupported` diagnostics a step reported, as `code`, `level` and the
/// details its first expected diagnostic lists. Message and `construct` are free text.
fn observed(diagnostics: &[Diagnostic], expected: &[Value], name: &str) -> Vec<Value> {
    let listed: Vec<&String> = expected
        .first()
        .and_then(|first| first["details"].as_object())
        .map(|details| details.keys().collect())
        .unwrap_or_default();
    diagnostics
        .iter()
        .map(|diagnostic| {
            assert!(
                diagnostic.details["construct"].is_string(),
                "{name}: construct"
            );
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
        .collect()
}

#[test]
fn every_case_answers_as_the_fixture_says() {
    let fixture: Value =
        serde_json::from_str(include_str!("../conformance/conditions-value-from.json")).unwrap();
    assert_eq!(fixture["version"], 3, "a fixture version this runner knows");
    let cases = fixture["cases"].as_array().unwrap();
    let names: HashSet<_> = cases.iter().map(|case| case["name"].as_str()).collect();
    assert_eq!(names.len(), cases.len(), "every case is named once");
    let groups: HashSet<_> = cases
        .iter()
        .filter_map(|case| case["group"].as_str())
        .collect();
    assert_eq!(
        groups,
        HashSet::from([
            "unsupported",
            "attribute",
            "variable",
            "feature",
            "known",
            "update",
            "malformed"
        ])
    );
    let (mut executed, mut updates) = (0, 0);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        // Diagnostics go to the step running now: the case itself, then each of its updates.
        let expects_error = Arc::new(AtomicBool::new(case["expected"]["reason"] == "error"));
        let unsupported = Arc::new(Mutex::new(Vec::<Diagnostic>::new()));
        let others = Arc::new(Mutex::new(Vec::<String>::new()));
        // Warn diagnostics the case allows, any number of times or not at all.
        let tolerated: HashSet<String> = case["tolerated"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|code| code.as_str().unwrap().to_string())
            .collect();
        let (seen, other, error) = (
            Arc::clone(&unsupported),
            Arc::clone(&others),
            Arc::clone(&expects_error),
        );
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(case["datafile"].to_string())),
            log_level: Some(LogLevel::Warn),
            on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
                let allowed = match diagnostic.level {
                    LogLevel::Warn => tolerated.contains(&diagnostic.code),
                    LogLevel::Error => error.load(Ordering::SeqCst),
                    _ => false,
                };
                if diagnostic.code == "condition_unsupported" {
                    seen.lock().unwrap().push(diagnostic.clone());
                } else if !allowed {
                    // Anything else failed the case for another reason.
                    other.lock().unwrap().push(diagnostic.code.clone());
                }
            })),
            ..Default::default()
        });
        assert_eq!(f.get_revision(), "conditions-value-from", "{name}: loaded");
        let context = context_of(&case["context"]);
        let check = |step: &Value, label: &str| {
            for pass in 1..=2 {
                let evaluation = match case["type"].as_str().unwrap() {
                    "flag" => f.evaluate_flag("subject", Some(&context)),
                    "variable" => f.evaluate_global_variable("subject", Some(&context), None),
                    other => panic!("{name}: unknown type {other}"),
                };
                let detail = serde_json::to_value(evaluation).unwrap();
                for (key, expected) in step["expected"].as_object().unwrap() {
                    assert_eq!(
                        detail.get(key).unwrap_or(&Value::Null),
                        expected,
                        "{name} {label} pass {pass}: {key}"
                    );
                }
            }
            let expected = step["diagnostics"].as_array().unwrap();
            let reported = std::mem::take(&mut *unsupported.lock().unwrap());
            assert_eq!(
                &observed(&reported, expected, name),
                expected,
                "{name} {label}: condition_unsupported"
            );
        };
        check(case, "initially");
        for (index, update) in case["updates"].as_array().into_iter().flatten().enumerate() {
            let label = format!("update {}", index + 1);
            expects_error.store(update["expected"]["reason"] == "error", Ordering::SeqCst);
            let replace = update["replace"].as_bool().unwrap();
            assert!(
                f.set_datafile(DatafileInput::Json(update["datafile"].to_string()), replace),
                "{name} {label}: accepted"
            );
            assert_eq!(
                Some(f.get_revision().as_str()),
                update["datafile"]["revision"].as_str(),
                "{name} {label}: loaded"
            );
            check(update, &label);
            updates += 1;
        }
        assert_eq!(*others.lock().unwrap(), Vec::<String>::new(), "{name}");
        f.close();
        executed += 1;
    }
    assert_eq!(executed, cases.len());
    assert!(updates > 0, "the update group applies its datafiles");
}
