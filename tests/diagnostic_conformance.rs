use featurevisor::{
    create_featurevisor, DatafileInput, Featurevisor, FeaturevisorOptions, LogLevel,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[test]
fn shared_diagnostics_match_exactly_and_reentrant_reads_do_not_repeat_them() {
    let fixture: Value =
        serde_json::from_str(include_str!("../conformance/sdk-diagnostics.json")).unwrap();
    assert_eq!(fixture["kind"], "featurevisor.sdk-diagnostics");
    assert_eq!(fixture["version"], 1);
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    let mut executed = 0;
    for case in cases.iter().cycle().take(cases.len() * 2) {
        let instance = Arc::new(Mutex::new(None::<Featurevisor>));
        let diagnostics = Arc::new(Mutex::new(Vec::<Value>::new()));
        let reentering = Arc::new(AtomicBool::new(false));
        let reentry_counts = Arc::new(Mutex::new(Vec::new()));
        let f = create_featurevisor(FeaturevisorOptions {
            log_level: Some(LogLevel::Error),
            on_diagnostic: Some(Arc::new({
                let instance = Arc::clone(&instance);
                let diagnostics = Arc::clone(&diagnostics);
                let reentry_counts = Arc::clone(&reentry_counts);
                move |diagnostic| {
                    if diagnostic.code != "conditions_parse_error" {
                        return;
                    }
                    let f = instance.lock().unwrap().as_ref().unwrap().clone();
                    diagnostics.lock().unwrap().push(json!({
                        "code": diagnostic.code,
                        "level": diagnostic.level,
                        "details": diagnostic.details,
                        "revision": f.get_revision(),
                    }));
                    if diagnostic.details.get("entityType") == Some(&json!("feature"))
                        && !reentering.swap(true, Ordering::SeqCst)
                    {
                        let before = diagnostics.lock().unwrap().len();
                        f.is_enabled(diagnostic.details["entityKey"].as_str().unwrap(), None);
                        reentry_counts
                            .lock()
                            .unwrap()
                            .push(diagnostics.lock().unwrap().len() - before);
                        reentering.store(false, Ordering::SeqCst);
                    }
                }
            })),
            ..Default::default()
        });
        *instance.lock().unwrap() = Some(f.clone());
        for (index, operation) in case["operations"].as_array().unwrap().iter().enumerate() {
            let before = diagnostics.lock().unwrap().len();
            let result = match operation["action"].as_str().unwrap() {
                "setDatafile" => f.set_datafile(
                    DatafileInput::Json(operation["datafile"].to_string()),
                    operation["replace"].as_bool().unwrap(),
                ),
                "isEnabled" => f.is_enabled(operation["feature"].as_str().unwrap(), None),
                action => panic!("unsupported diagnostic fixture action: {action}"),
            };
            assert_eq!(
                json!(result),
                operation["expectedResult"],
                "{} operation {index} result",
                case["name"]
            );
            let mut actual = diagnostics.lock().unwrap()[before..].to_vec();
            let mut expected = operation["diagnostics"].as_array().unwrap().clone();
            actual.sort_by_key(Value::to_string);
            expected.sort_by_key(Value::to_string);
            assert_eq!(actual, expected, "{} operation {index}", case["name"]);
        }
        assert!(!reentry_counts.lock().unwrap().is_empty());
        assert!(reentry_counts
            .lock()
            .unwrap()
            .iter()
            .all(|count| *count == 0));
        f.close();
        instance.lock().unwrap().take();
        executed += 1;
    }
    assert_eq!(executed, cases.len() * 2);
}
