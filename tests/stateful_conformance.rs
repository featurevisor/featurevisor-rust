use featurevisor::{
    create_featurevisor, Context, DatafileInput, Diagnostic, EventDetails, EventName, Featurevisor,
    FeaturevisorChild, FeaturevisorOptions, LogLevel, SpawnOptions, StickyFeatures,
    StickyVariables, Unsubscribe,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::sync::{Arc, Mutex};

#[derive(Deserialize)]
struct Fixture {
    kind: String,
    #[serde(rename = "schemaVersion")]
    schema_version: u64,
    cases: Vec<FixtureCase>,
}

#[derive(Deserialize)]
struct FixtureCase {
    name: String,
    initial: InitialState,
    operations: Vec<Operation>,
}

#[derive(Deserialize)]
struct InitialState {
    datafile: Value,
    #[serde(default)]
    context: Context,
    #[serde(rename = "stickyFeatures")]
    sticky_features: Option<StickyFeatures>,
    #[serde(rename = "stickyVariables")]
    sticky_variables: Option<StickyVariables>,
}

#[derive(Default, Deserialize)]
struct FixtureSpawnOptions {
    #[serde(rename = "stickyFeatures")]
    sticky_features: Option<StickyFeatures>,
    #[serde(rename = "stickyVariables")]
    sticky_variables: Option<StickyVariables>,
}

#[derive(Deserialize)]
struct Operation {
    action: String,
    #[serde(default)]
    target: String,
    parent: Option<String>,
    context: Option<Context>,
    #[serde(default)]
    options: FixtureSpawnOptions,
    datafile: Option<Value>,
    #[serde(rename = "stickyFeatures")]
    sticky_features: Option<StickyFeatures>,
    #[serde(rename = "stickyVariables")]
    sticky_variables: Option<StickyVariables>,
    #[serde(default)]
    replace: bool,
    expect: Expectation,
}

#[derive(Deserialize)]
struct Expectation {
    error: Option<ExpectedError>,
    events: Vec<RecordedEvent>,
    results: Vec<ExpectedResult>,
}

#[derive(Deserialize)]
struct ExpectedError {
    code: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
struct RecordedEvent {
    target: String,
    name: String,
    details: Value,
}

#[derive(Deserialize)]
struct ExpectedResult {
    target: String,
    method: String,
    args: Vec<Value>,
    value: Value,
}

#[derive(Clone)]
enum Target {
    Root(Featurevisor),
    Child(FeaturevisorChild),
}

fn datafile_input(value: &Value) -> DatafileInput {
    DatafileInput::Json(match value {
        Value::String(value) => value.clone(),
        value => value.to_string(),
    })
}

fn normalize_details(mut details: Value) -> Value {
    let Some(object) = details.as_object_mut() else {
        return details;
    };
    // The historical stateful cases predate segments and sections in datafile_set,
    // which the events and sections conformance fixtures pin instead.
    object.remove("sections");
    object.remove("segments");
    for key in ["features", "variables"] {
        let Some(Value::Array(values)) = object.get_mut(key) else {
            continue;
        };
        values.sort_by(|left, right| {
            left.as_str()
                .unwrap_or_default()
                .cmp(right.as_str().unwrap_or_default())
        });
    }
    details
}

fn event_payload(details: &EventDetails) -> Option<(&'static str, Value)> {
    match details {
        EventDetails::DatafileSet(details) => Some((
            "datafile_set",
            serde_json::to_value(details).expect("serializable datafile event"),
        )),
        EventDetails::ContextSet(details) => Some((
            "context_set",
            serde_json::to_value(details).expect("serializable context event"),
        )),
        EventDetails::StickyFeaturesSet(details) => Some((
            "sticky_features_set",
            serde_json::to_value(details).expect("serializable sticky feature event"),
        )),
        EventDetails::StickyVariablesSet(details) => Some((
            "sticky_variables_set",
            serde_json::to_value(details).expect("serializable sticky variable event"),
        )),
        EventDetails::Error { .. } => None,
        _ => None,
    }
}

fn subscribe(
    target_name: &str,
    target: &Target,
    events: &Arc<Mutex<Vec<RecordedEvent>>>,
    subscriptions: &mut Vec<Unsubscribe>,
) {
    for event_name in [
        EventName::DatafileSet,
        EventName::ContextSet,
        EventName::StickyFeaturesSet,
        EventName::StickyVariablesSet,
    ] {
        let target_name = target_name.to_string();
        let events = Arc::clone(events);
        let handler = Arc::new(move |details: &EventDetails| {
            let Some((name, details)) = event_payload(details) else {
                return;
            };
            events.lock().expect("event lock").push(RecordedEvent {
                target: target_name.clone(),
                name: name.to_string(),
                details: normalize_details(details),
            });
        });
        let unsubscribe = match target {
            Target::Root(root) => root.on(event_name, handler),
            Target::Child(child) => child.on(event_name, handler),
        };
        subscriptions.push(unsubscribe);
    }
}

fn string_arg(result: &ExpectedResult, index: usize) -> &str {
    result
        .args
        .get(index)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{} argument {index} must be a string", result.method))
}

fn evaluate(target: &Target, result: &ExpectedResult) -> Value {
    match result.method.as_str() {
        "getRevision" => match target {
            Target::Root(root) => Value::String(root.get_revision()),
            Target::Child(_) => panic!("getRevision requires a root target"),
        },
        "isEnabled" => {
            let feature_key = string_arg(result, 0);
            let context = context_arg(result, 1);
            let enabled = match target {
                Target::Root(root) => root.is_enabled(feature_key, context.as_ref()),
                Target::Child(child) => child.is_enabled(feature_key, context.as_ref()),
            };
            Value::Bool(enabled)
        }
        "getVariable" if !result.args.get(1).is_some_and(Value::is_string) => {
            let variable_key = string_arg(result, 0);
            let context = context_arg(result, 1);
            let value = match target {
                Target::Root(root) => {
                    root.get_global_variable(variable_key, context.as_ref(), None)
                }
                Target::Child(child) => {
                    child.get_global_variable(variable_key, context.as_ref(), None)
                }
            };
            value.map_or(Value::Null, |value| value.to_json())
        }
        "getVariable" => {
            let feature_key = string_arg(result, 0);
            let variable_key = string_arg(result, 1);
            let context = context_arg(result, 2);
            let value = match target {
                Target::Root(root) => {
                    root.get_variable(feature_key, variable_key, context.as_ref(), None)
                }
                Target::Child(child) => {
                    child.get_variable(feature_key, variable_key, context.as_ref(), None)
                }
            };
            value.map_or(Value::Null, |value| value.to_json())
        }
        method => panic!("unknown stateful result method {method:?}"),
    }
}

fn context_arg(result: &ExpectedResult, index: usize) -> Option<Context> {
    let value = result.args.get(index)?;
    assert_eq!(
        result.args.len(),
        index + 1,
        "unexpected extra arguments for {}",
        result.method
    );
    if value.is_null() {
        return None;
    }
    assert!(
        value.is_object(),
        "{} argument {index} must be a context object",
        result.method
    );
    Some(serde_json::from_value(value.clone()).expect("valid context"))
}

#[test]
fn stateful_sdk_conformance() {
    let fixture: Fixture = serde_json::from_str(
        &fs::read_to_string("conformance/sdk-stateful.json").expect("stateful fixture"),
    )
    .expect("valid stateful fixture");
    assert_eq!(fixture.kind, "featurevisor.sdk-stateful");
    assert_eq!(fixture.schema_version, 1);
    assert!(!fixture.cases.is_empty());
    let case_count = fixture.cases.len();
    let mut executed = 0;

    for case in fixture.cases {
        let diagnostic_codes = Arc::new(Mutex::new(Vec::<String>::new()));
        let diagnostic_codes_for_handler = Arc::clone(&diagnostic_codes);
        let root = create_featurevisor(FeaturevisorOptions {
            datafile: Some(datafile_input(&case.initial.datafile)),
            context: Some(case.initial.context),
            sticky_features: case.initial.sticky_features,
            sticky_variables: case.initial.sticky_variables,
            on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
                if diagnostic.level == LogLevel::Error {
                    diagnostic_codes_for_handler
                        .lock()
                        .expect("diagnostic lock")
                        .push(diagnostic.code.clone());
                }
            })),
            ..Default::default()
        });
        let mut targets = HashMap::from([("root".to_string(), Target::Root(root.clone()))]);
        let events = Arc::new(Mutex::new(Vec::<RecordedEvent>::new()));
        let mut subscriptions = Vec::new();
        subscribe(
            "root",
            targets.get("root").expect("root target"),
            &events,
            &mut subscriptions,
        );

        for operation in case.operations {
            match operation.action.as_str() {
                "spawn" => {
                    let parent_name = operation.parent.as_deref().unwrap_or("root");
                    let Target::Root(parent) = targets
                        .get(parent_name)
                        .unwrap_or_else(|| panic!("unknown spawn parent {parent_name:?}"))
                    else {
                        panic!("spawn parent {parent_name:?} is not a root");
                    };
                    let child = parent.spawn(
                        operation.context.unwrap_or_default(),
                        SpawnOptions {
                            sticky_features: operation.options.sticky_features,
                            sticky_variables: operation.options.sticky_variables,
                        },
                    );
                    let target = Target::Child(child);
                    subscribe(&operation.target, &target, &events, &mut subscriptions);
                    targets.insert(operation.target.clone(), target);
                }
                "setDatafile" => {
                    let Target::Root(target) =
                        targets.get(&operation.target).unwrap_or_else(|| {
                            panic!("unknown datafile target {:?}", operation.target)
                        })
                    else {
                        panic!("setDatafile target {:?} is not a root", operation.target);
                    };
                    let accepted = target.set_datafile(
                        datafile_input(operation.datafile.as_ref().expect("operation datafile")),
                        operation.replace,
                    );
                    assert_eq!(accepted, operation.expect.error.is_none(), "{}", case.name);
                }
                "setStickyFeatures" => {
                    let sticky = operation.sticky_features.expect("operation stickyFeatures");
                    match targets
                        .get(&operation.target)
                        .unwrap_or_else(|| panic!("unknown sticky target {:?}", operation.target))
                    {
                        Target::Root(target) => {
                            target.set_sticky_features(sticky, operation.replace)
                        }
                        Target::Child(target) => {
                            target.set_sticky_features(sticky, operation.replace)
                        }
                    }
                }
                "setStickyVariables" => {
                    let sticky = operation
                        .sticky_variables
                        .expect("operation stickyVariables");
                    match targets
                        .get(&operation.target)
                        .unwrap_or_else(|| panic!("unknown sticky target {:?}", operation.target))
                    {
                        Target::Root(target) => {
                            target.set_sticky_variables(sticky, operation.replace)
                        }
                        Target::Child(target) => {
                            target.set_sticky_variables(sticky, operation.replace)
                        }
                    }
                }
                action => panic!("unknown stateful action {action:?}"),
            }

            let mut actual_events = std::mem::take(&mut *events.lock().expect("event lock"));
            let mut expected_events = operation.expect.events;
            for event in &mut actual_events {
                event.details = normalize_details(std::mem::take(&mut event.details));
            }
            for event in &mut expected_events {
                event.details = normalize_details(std::mem::take(&mut event.details));
            }
            assert_eq!(
                actual_events, expected_events,
                "{}: {} events",
                case.name, operation.action
            );

            let actual_codes =
                std::mem::take(&mut *diagnostic_codes.lock().expect("diagnostic lock"));
            let expected_codes = operation
                .expect
                .error
                .map(|error| vec![error.code])
                .unwrap_or_default();
            assert_eq!(
                actual_codes, expected_codes,
                "{}: {} diagnostics",
                case.name, operation.action
            );

            for result in operation.expect.results {
                let target = targets
                    .get(&result.target)
                    .unwrap_or_else(|| panic!("unknown result target {:?}", result.target));
                assert_eq!(
                    evaluate(target, &result),
                    result.value,
                    "{}: {} {:?}",
                    case.name,
                    operation.action,
                    result.method
                );
            }
        }

        for target in targets.values() {
            if let Target::Child(child) = target {
                child.close();
            }
        }
        root.close();
        drop(subscriptions);
        executed += 1;
    }
    assert_eq!(executed, case_count);
}
