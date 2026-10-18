use featurevisor::{
    create_featurevisor, DatafileContent, DatafileInput, EventDetails, EventName,
    FeaturevisorModule, FeaturevisorOptions, LogLevel, ModuleApi,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

fn datafile(revision: &str, key: &str) -> Value {
    json!({
        "schemaVersion": "2", "revision": revision,
        "features": {key: {"hash": key, "bucketBy": "id", "traffic": []}},
        "segments": {key: {"conditions": "*"}},
        "variables": {key: {"hash": key, "type": "string", "defaultValue": key}}
    })
}

fn input(value: &Value, encoded: bool) -> DatafileInput {
    if encoded {
        DatafileInput::Json(value.to_string())
    } else {
        DatafileInput::Content(serde_json::from_value(value.clone()).unwrap())
    }
}

#[test]
fn accepted_means_success_for_both_inputs_and_modes_including_unchanged() {
    for encoded in [false, true] {
        for replace in [false, true] {
            let events = Arc::new(Mutex::new(Vec::new()));
            let diagnostics = Arc::new(Mutex::new(Vec::new()));
            let observed = Arc::clone(&diagnostics);
            let f = create_featurevisor(FeaturevisorOptions {
                on_diagnostic: Some(Arc::new(move |d| {
                    observed.lock().unwrap().push(d.clone());
                })),
                log_level: Some(LogLevel::Info),
                ..Default::default()
            });
            let observed = Arc::clone(&events);
            let _unsubscribe = f.on(
                EventName::DatafileSet,
                Arc::new(move |event| {
                    if let EventDetails::DatafileSet(details) = event {
                        observed.lock().unwrap().push(details.clone());
                    }
                }),
            );

            let first = datafile("one", "original");
            assert!(f.set_datafile(input(&first, encoded), replace));
            assert_eq!(f.get_revision(), "one");
            assert!(f.set_datafile(input(&first, encoded), replace));
            let unchanged = events.lock().unwrap()[1].clone();
            assert_eq!(unchanged.previous_revision, "one");
            assert_eq!(unchanged.revision, "one");
            assert!(!unchanged.revision_changed);
            assert!(unchanged.features.is_empty());
            assert!(unchanged.variables.is_empty());
            assert_eq!(unchanged.replaced, replace);

            // The same revision can still introduce different definitions.
            assert!(f.set_datafile(input(&datafile("one", "next"), encoded), replace));
            assert_eq!(f.get_feature("original").is_some(), !replace);
            assert_eq!(f.get_segment("original").is_some(), !replace);
            assert_eq!(
                f.get_global_variable_keys().contains(&"original".into()),
                !replace
            );
            assert!(f.get_feature("next").is_some());
            assert!(f.get_segment("next").is_some());
            assert!(f.get_global_variable_keys().contains(&"next".into()));

            let mut updated = datafile("two", "next");
            updated["features"]["next"]["hash"] = json!("changed");
            assert!(f.set_datafile(input(&updated, encoded), replace));
            assert_eq!(f.get_revision(), "two");
            let events = events.lock().unwrap();
            assert_eq!(events.len(), 4);
            assert!(events[3].revision_changed);
            assert_eq!(events[3].previous_revision, "one");
            assert_eq!(events[3].features, ["next"]);
            assert_eq!(
                diagnostics
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|d| d.code == "datafile_set")
                    .count(),
                4
            );
            f.close();
        }
    }
}

#[test]
fn rejected_inputs_preserve_state_and_only_emit_existing_errors() {
    for replace in [false, true] {
        let diagnostics = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&diagnostics);
        let original = datafile("valid", "original");
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(input(&original, false)),
            on_diagnostic: Some(Arc::new(move |d| observed.lock().unwrap().push(d.clone()))),
            ..Default::default()
        });
        diagnostics.lock().unwrap().clear();
        let events = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&events);
        let _error = f.on(
            EventName::Error,
            Arc::new(move |e| observed.lock().unwrap().push(e.clone())),
        );
        let sets = Arc::new(Mutex::new(0));
        let observed = Arc::clone(&sets);
        let _count = f.on(
            EventName::DatafileSet,
            Arc::new(move |_| *observed.lock().unwrap() += 1),
        );
        let mut invalid = vec!["{", "null", "[]", "true", "7", "\"text\"", "{}"]
            .into_iter()
            .map(|s| DatafileInput::Json(s.into()))
            .collect::<Vec<_>>();
        for field in [
            "schemaVersion",
            "revision",
            "features",
            "segments",
            "variables",
        ] {
            let mut malformed = original.clone();
            malformed[field] = json!(17);
            invalid.push(input(&malformed, true));
        }
        let mut empty_revision: DatafileContent = serde_json::from_value(original.clone()).unwrap();
        empty_revision.revision.clear();
        invalid.push(DatafileInput::Content(empty_revision));
        invalid.push(input(&datafile("", "ignored"), true));
        for (index, rejected) in invalid.into_iter().enumerate() {
            assert!(!f.set_datafile(rejected, replace));
            assert_eq!(f.get_revision(), "valid");
            assert!(f.get_feature("original").is_some());
            assert!(f.get_segment("original").is_some());
            assert_eq!(f.get_global_variable_keys(), ["original"]);
            assert_eq!(*sets.lock().unwrap(), 0);
            assert_eq!(events.lock().unwrap().len(), index + 1);
            let diagnostics = diagnostics.lock().unwrap();
            assert_eq!(diagnostics.len(), index + 1);
            assert_eq!(diagnostics[index].code, "invalid_datafile");
            assert_eq!(diagnostics[index].message, "Could not parse datafile");
        }
        assert!(f.set_datafile(input(&original, true), replace));
        assert_eq!(*sets.lock().unwrap(), 1);
        f.close();
    }
}

struct FailingDiagnosticModule;

impl FeaturevisorModule for FailingDiagnosticModule {
    fn setup(&self, api: &ModuleApi) {
        let _ = api.on_diagnostic(
            Arc::new(|_| panic!("module diagnostic")),
            Some(LogLevel::Debug),
        );
    }
}

#[test]
fn callback_failures_do_not_change_acceptance_or_stop_other_listeners() {
    for replace in [false, true] {
        let diagnostics = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&diagnostics);
        let f = create_featurevisor(FeaturevisorOptions {
            modules: vec![Arc::new(FailingDiagnosticModule)],
            log_level: Some(LogLevel::Debug),
            on_diagnostic: Some(Arc::new(move |d| {
                observed.lock().unwrap().push(d.code.clone());
                panic!("application diagnostic");
            })),
            ..Default::default()
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        for event in [EventName::DatafileSet, EventName::Error] {
            let _ = f.on(event, Arc::new(|_| panic!("listener")));
            let observed = Arc::clone(&events);
            let current = f.clone();
            let _ = f.on(
                event,
                Arc::new(move |_| {
                    observed
                        .lock()
                        .unwrap()
                        .push((event, current.get_revision()));
                }),
            );
        }
        assert!(f.set_datafile(input(&datafile("accepted", "flag"), true), replace));
        assert!(!f.set_datafile(DatafileInput::Json("bad".into()), replace));
        assert_eq!(
            events.lock().unwrap().as_slice(),
            [
                (EventName::DatafileSet, "accepted".into()),
                (EventName::Error, "accepted".into())
            ]
        );
        assert!(diagnostics
            .lock()
            .unwrap()
            .contains(&"invalid_datafile".into()));
        f.close();
    }
}

#[test]
fn accepted_update_stays_true_when_listener_closes_the_instance() {
    let f = create_featurevisor(FeaturevisorOptions::default());
    let current = f.clone();
    let _unsubscribe = f.on(EventName::DatafileSet, Arc::new(move |_| current.close()));
    assert!(f.set_datafile(input(&datafile("accepted", "flag"), false), true));
    assert!(!f.set_datafile(input(&datafile("late", "flag"), false), true));
}

#[test]
fn rejected_update_stays_false_when_an_error_listener_recovers() {
    let f = create_featurevisor(FeaturevisorOptions::default());
    let current = f.clone();
    let results = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&results);
    let _unsubscribe = f.on(
        EventName::Error,
        Arc::new(move |_| {
            let accepted = current.set_datafile(input(&datafile("recovered", "flag"), false), true);
            observed.lock().unwrap().push(accepted);
        }),
    );
    assert!(!f.set_datafile(DatafileInput::Json("bad".into()), true));
    assert_eq!(results.lock().unwrap().as_slice(), [true]);
    assert_eq!(f.get_revision(), "recovered");
    f.close();
}

#[test]
fn closed_instances_reject_every_input_and_mode_without_callbacks() {
    let calls = Arc::new(Mutex::new(0));
    let observed = Arc::clone(&calls);
    let f = create_featurevisor(FeaturevisorOptions {
        on_diagnostic: Some(Arc::new(move |_| *observed.lock().unwrap() += 1)),
        ..Default::default()
    });
    for event in [EventName::DatafileSet, EventName::Error] {
        let observed = Arc::clone(&calls);
        let _ = f.on(event, Arc::new(move |_| *observed.lock().unwrap() += 1));
    }
    f.close();
    let before = *calls.lock().unwrap();
    for replace in [false, true] {
        for encoded in [false, true] {
            assert!(!f.set_datafile(input(&datafile("closed", "flag"), encoded), replace));
        }
        assert!(!f.set_datafile(DatafileInput::Json("bad".into()), replace));
        assert!(!f.set_datafile(input(&datafile("", "flag"), false), replace));
    }
    assert_eq!(*calls.lock().unwrap(), before);
    assert!(f.get_feature_keys().is_empty());
}
