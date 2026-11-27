//! Runs conformance/sdk-package-conditions.json: match_conditions with readers, as packages call it.

use featurevisor::{
    create_featurevisor, AttributeValue, ConditionReader, Context, DatafileInput,
    FeaturevisorModule, FeaturevisorOptions, MatchConditionsOptions, ModuleApi,
};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

struct Capture(Arc<Mutex<Option<ModuleApi>>>);

impl FeaturevisorModule for Capture {
    fn name(&self) -> Option<&str> {
        Some("package")
    }

    fn setup(&self, api: &ModuleApi) {
        *self.0.lock().unwrap() = Some(api.clone());
    }
}

fn context_of(value: &Value) -> Context {
    value
        .as_object()
        .map(|object| {
            object
                .iter()
                .map(|(key, item)| (key.clone(), AttributeValue::from_json(item.clone())))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn package_conditions_conformance() {
    let fixture: Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/conformance/sdk-package-conditions.json"
        ))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(fixture["kind"], "featurevisor.sdk-package-conditions");
    assert_eq!(fixture["schemaVersion"], 1);
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(fixture["datafile"].to_string())),
            context: Some(context_of(&fixture["context"])),
            log_level: Some(featurevisor::LogLevel::Fatal),
            ..Default::default()
        });
        let api = Arc::new(Mutex::new(None));
        let _remove = f.add_module(Arc::new(Capture(Arc::clone(&api)))).unwrap();
        let api = api.lock().unwrap().clone().unwrap();
        let options = match case.get("input") {
            Some(input) => {
                let input = input.clone();
                // An absent key reads as nothing, which differs from null.
                let read: ConditionReader = Arc::new(move |path: &str| input.get(path).cloned());
                MatchConditionsOptions {
                    readers: HashMap::from([("input".to_string(), read)]),
                    ..Default::default()
                }
            }
            None => MatchConditionsOptions::default(),
        };
        let context = case.get("context").map(context_of);
        // Twice, so a cached answer is the answer.
        for _ in 0..2 {
            let matched = api.match_conditions(&case["conditions"], context.as_ref(), &options);
            assert_eq!(
                Some(matched),
                case["expected"].as_bool(),
                "{}",
                case["name"]
            );
        }
        drop(f);
    }
}
