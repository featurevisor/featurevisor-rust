//! Runs conformance/sdk-events.json: the keys of context_set and the segments of datafile_set.

use featurevisor::{
    create_featurevisor, AttributeValue, Context, DatafileInput, Diagnostic, EventDetails,
    EventName, FeaturevisorOptions, LogLevel, SpawnOptions,
};
use serde_json::Value;
use std::sync::{Arc, Mutex};

fn fixture() -> Value {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/conformance/sdk-events.json"
    ))
    .unwrap();
    let fixture: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(fixture["kind"], "featurevisor.sdk-events");
    assert_eq!(fixture["schemaVersion"], 1);
    fixture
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

/// Event details as JSON, with their lists sorted, since key order differs across platforms.
fn unordered(mut details: Value) -> Value {
    let object = details.as_object_mut().unwrap();
    for field in ["keys", "features", "variables", "segments"] {
        if let Some(Value::Array(values)) = object.get_mut(field) {
            values.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
        }
    }
    if let Some(Value::Object(sections)) = object.get_mut("sections") {
        for entries in sections.values_mut() {
            if let Value::Array(values) = entries {
                values.sort_by(|left, right| left.as_str().cmp(&right.as_str()));
            }
        }
    }
    details
}

fn recorder(events: &Arc<Mutex<Vec<Value>>>) -> featurevisor::EventHandler {
    let events = Arc::clone(events);
    Arc::new(move |details: &EventDetails| {
        let value = match details {
            EventDetails::ContextSet(details) => serde_json::to_value(details).unwrap(),
            EventDetails::DatafileSet(details) => serde_json::to_value(details).unwrap(),
            _ => return,
        };
        events.lock().unwrap().push(unordered(value));
    })
}

#[test]
fn context_set_lists_the_keys_it_changed() {
    for case in fixture()["contextCases"].as_array().unwrap() {
        let root = create_featurevisor(FeaturevisorOptions {
            context: Some(context_of(&case["context"])),
            log_level: Some(LogLevel::Fatal),
            ..Default::default()
        });
        let child = root.spawn(context_of(&case["childContext"]), SpawnOptions::default());
        let events = Arc::new(Mutex::new(Vec::new()));
        let _root = root.on(EventName::ContextSet, recorder(&events));
        let _child = child.on(EventName::ContextSet, recorder(&events));

        for (index, operation) in case["operations"].as_array().unwrap().iter().enumerate() {
            events.lock().unwrap().clear();
            let context = context_of(&operation["context"]);
            let replace = operation["replace"].as_bool().unwrap();
            if operation["target"] == "child" {
                child.set_context(context, replace);
            } else {
                root.set_context(context, replace);
            }
            assert_eq!(
                *events.lock().unwrap(),
                vec![unordered(operation["expect"].clone())],
                "{}: operation {index}",
                case["name"]
            );
        }
    }
}

#[test]
fn datafile_set_lists_the_segments_it_changed() {
    for case in fixture()["datafileCases"].as_array().unwrap() {
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: case["initial"]
                .get("datafile")
                .map(|datafile| DatafileInput::Json(datafile.to_string())),
            log_level: Some(LogLevel::Fatal),
            ..Default::default()
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        let _subscription = f.on(EventName::DatafileSet, recorder(&events));

        for (index, operation) in case["operations"].as_array().unwrap().iter().enumerate() {
            events.lock().unwrap().clear();
            assert!(f.set_datafile(
                DatafileInput::Json(operation["datafile"].to_string()),
                operation["replace"].as_bool().unwrap()
            ));
            assert_eq!(
                *events.lock().unwrap(),
                vec![unordered(operation["expect"].clone())],
                "{}: operation {index}",
                case["name"]
            );
        }
    }
}

#[test]
fn context_set_works_the_keys_out_only_for_someone_who_reads_them() {
    let diagnostics: Arc<Mutex<Vec<Diagnostic>>> = Arc::new(Mutex::new(Vec::new()));
    let received = Arc::clone(&diagnostics);
    let f = create_featurevisor(FeaturevisorOptions {
        log_level: Some(LogLevel::Debug),
        on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
            received.lock().unwrap().push(diagnostic.clone());
        })),
        ..Default::default()
    });
    f.set_context(
        Context::from([(
            "country".to_string(),
            AttributeValue::String("nl".to_string()),
        )]),
        false,
    );
    let diagnostics = diagnostics.lock().unwrap();
    let context_set = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == "context_set")
        .unwrap();
    assert_eq!(
        context_set.details.get("keys"),
        Some(&serde_json::json!(["country"]))
    );
}
