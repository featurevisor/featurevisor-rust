//! Runs conformance/sdk-sections.json: sections change no evaluation, and modules read them by entry.

use featurevisor::{
    create_featurevisor, AttributeValue, Context, DatafileInput, EventDetails, EventName,
    Featurevisor, FeaturevisorModule, FeaturevisorOptions, ModuleApi,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

fn fixture() -> Value {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/conformance/sdk-sections.json"
    ))
    .unwrap();
    let fixture: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(fixture["kind"], "featurevisor.sdk-sections");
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

fn input(datafile: &Value, json: bool) -> DatafileInput {
    match datafile {
        Value::String(text) => DatafileInput::Json(text.clone()),
        value if json => DatafileInput::Json(value.to_string()),
        value => DatafileInput::Content(serde_json::from_value(value.clone()).unwrap()),
    }
}

#[test]
fn sections_change_no_evaluation() {
    for case in fixture()["evaluationCases"].as_array().unwrap() {
        for json in [true, false] {
            let f = create_featurevisor(FeaturevisorOptions {
                datafile: Some(input(&case["datafile"], json)),
                context: Some(context_of(&case["context"])),
                ..Default::default()
            });
            for _ in 0..2 {
                for result in case["results"].as_array().unwrap() {
                    let args: Vec<&str> = result["args"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|arg| arg.as_str().unwrap())
                        .collect();
                    let actual = match result["method"].as_str().unwrap() {
                        "isEnabled" => json!(f.is_enabled(args[0], None)),
                        "getVariation" => json!(f.get_variation(args[0], None, None)),
                        _ if args.len() == 1 => f
                            .get_global_variable(args[0], None, None)
                            .map(|value| value.to_json())
                            .unwrap_or(Value::Null),
                        _ => f
                            .get_variable(args[0], args[1], None, None)
                            .map(|value| value.to_json())
                            .unwrap_or(Value::Null),
                    };
                    assert_eq!(
                        actual, result["value"],
                        "{}: {} {:?}",
                        case["name"], result["method"], args
                    );
                }
            }
        }
    }
}

struct Sections(Arc<Mutex<Option<ModuleApi>>>);

impl FeaturevisorModule for Sections {
    fn name(&self) -> Option<&str> {
        Some("sections")
    }

    fn setup(&self, api: &ModuleApi) {
        *self.0.lock().unwrap() = Some(api.clone());
    }
}

fn sorted(values: &Value) -> Vec<String> {
    let mut values: Vec<String> = values
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap().to_string())
        .collect();
    values.sort();
    values
}

#[test]
fn sections_are_carried_through_merge_and_replace() {
    for case in fixture()["carriageCases"].as_array().unwrap() {
        for json in [true, false] {
            let label = format!(
                "{} ({})",
                case["name"],
                if json { "JSON text" } else { "content" }
            );
            let f: Featurevisor = create_featurevisor(FeaturevisorOptions {
                datafile: Some(input(&case["initial"]["datafile"], json)),
                ..Default::default()
            });
            let api = Arc::new(Mutex::new(None));
            let _remove = f.add_module(Arc::new(Sections(Arc::clone(&api)))).unwrap();
            let api = api.lock().unwrap().clone().unwrap();
            let events = Arc::new(Mutex::new(Vec::new()));
            let observed = Arc::clone(&events);
            let _stop = f.on(
                EventName::DatafileSet,
                Arc::new(move |details: &EventDetails| {
                    if let EventDetails::DatafileSet(details) = details {
                        observed.lock().unwrap().push(details.clone());
                    }
                }),
            );
            let check = |expected: &Value, details: Option<featurevisor::DatafileSetDetails>| {
                if let Some(sections) = expected.get("sections") {
                    let details = details.expect("a datafile_set event");
                    let mut names: Vec<&String> = details.sections.keys().collect();
                    names.sort();
                    let mut wanted: Vec<&String> = sections.as_object().unwrap().keys().collect();
                    wanted.sort();
                    assert_eq!(names, wanted, "{label}: sections");
                    for (name, keys) in sections.as_object().unwrap() {
                        let mut changed = details.sections[name].clone();
                        changed.sort();
                        assert_eq!(changed, sorted(keys), "{label}: changed entries of {name}");
                    }
                }
                for (section, keys) in expected
                    .get("entryKeys")
                    .and_then(Value::as_object)
                    .into_iter()
                    .flatten()
                {
                    assert_eq!(
                        api.get_entry_keys(section),
                        sorted(keys),
                        "{label}: entry keys of {section}"
                    );
                }
                for entry in expected
                    .get("entries")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let actual = api.get_entry(
                        entry["section"].as_str().unwrap(),
                        entry["key"].as_str().unwrap(),
                    );
                    assert_eq!(
                        actual.as_deref().cloned().unwrap_or(Value::Null),
                        entry["value"],
                        "{label}: {entry}"
                    );
                }
            };
            check(&case["expectInitial"], None);
            for operation in case["operations"].as_array().unwrap() {
                assert_eq!(operation["action"], "setDatafile");
                assert!(
                    f.set_datafile(
                        input(&operation["datafile"], json),
                        operation["replace"].as_bool().unwrap()
                    ),
                    "{label}"
                );
                let last = events.lock().unwrap().last().cloned();
                check(&operation["expect"], last);
            }
        }
    }
}

#[test]
fn entries_are_shared_not_copied() {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(r#"{"schemaVersion":"4","revision":"1","segments":{},"features":{},"schemas":{"signUp":{"hash":"s1"}},"note":"carried"}"#.into())),
        ..Default::default()
    });
    let api = Arc::new(Mutex::new(None));
    let _remove = f.add_module(Arc::new(Sections(Arc::clone(&api)))).unwrap();
    let api = api.lock().unwrap().clone().unwrap();
    let first = api.get_entry("schemas", "signUp").unwrap();
    // A merge that leaves an entry alone keeps the same entry.
    f.set_datafile(DatafileInput::Json(r#"{"schemaVersion":"4","revision":"2","segments":{},"features":{},"schemas":{"address":{"hash":"a1"}}}"#.into()), false);
    assert!(Arc::ptr_eq(
        &first,
        &api.get_entry("schemas", "signUp").unwrap()
    ));
    assert_eq!(api.get_entry_keys("schemas"), vec!["address", "signUp"]);
    // A top level value that is not an object is no section.
    assert!(api.get_entry_keys("note").is_empty());
    assert!(api.get_entry("features", "anything").is_none());
}
