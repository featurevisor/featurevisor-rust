use featurevisor::{
    apply_variable_operations, create_featurevisor, DatafileInput, Diagnostic, EvaluateOptions,
    Evaluation, EvaluationReason, EventDetails, EventName, Featurevisor, FeaturevisorModule,
    FeaturevisorOptions, OverrideOptions, SpawnOptions, VariableMutationOperation, VariableValue,
};
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

struct CountModule {
    before: Arc<AtomicUsize>,
    after: Arc<AtomicUsize>,
}

impl FeaturevisorModule for CountModule {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        self.before.fetch_add(1, Ordering::SeqCst);
        options
    }

    fn after_evaluation(&self, evaluation: Evaluation, _: &EvaluateOptions) -> Evaluation {
        self.after.fetch_add(1, Ordering::SeqCst);
        evaluation
    }
}

struct PanicSourceModule;

impl FeaturevisorModule for PanicSourceModule {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        if options.variable_key.as_deref() == Some("source") {
            panic!("source callback failed");
        }
        options
    }
}

struct SourceVisitModule(Arc<AtomicUsize>);

impl FeaturevisorModule for SourceVisitModule {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        if options.variable_key.as_deref() == Some("source") {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        options
    }
}

struct PanicFeatureModule;

impl FeaturevisorModule for PanicFeatureModule {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        if options.feature_key == "source" {
            panic!("source feature callback failed");
        }
        options
    }
}

struct ReentrantModule {
    instance: Arc<Mutex<Option<Featurevisor>>>,
    entered: Arc<AtomicBool>,
    result: Arc<Mutex<Option<VariableValue>>>,
}

impl FeaturevisorModule for ReentrantModule {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        if options.variable_key.as_deref() == Some("subject")
            && !self.entered.swap(true, Ordering::SeqCst)
        {
            let instance = self.instance.lock().unwrap().clone().unwrap();
            let value = instance.get_global_variable("helper", None, None);
            *self.result.lock().unwrap() = value;
        }
        options
    }
}

#[test]
fn mutations_are_immutable_and_accumulation_callbacks_wrap_the_whole_evaluation() {
    let original = VariableValue::from_json(json!({ "items": [], "nested": { "kept": true } }));
    let operations: Vec<VariableMutationOperation> = serde_json::from_value(json!([
        { "op": "append", "path": ["items"], "value": "a" },
        { "op": "set", "path": ["enabled"], "value": true }
    ]))
    .unwrap();
    let result = apply_variable_operations(&original, &operations).unwrap();
    assert_eq!(
        result.to_json(),
        json!({ "items": ["a"], "nested": { "kept": true }, "enabled": true })
    );
    assert_eq!(
        original.to_json(),
        json!({ "items": [], "nested": { "kept": true } })
    );

    let datafile = json!({
        "schemaVersion": "2", "revision": "accumulation", "segments": {}, "features": {},
        "variables": { "subject": {
            "type": "object", "defaultValue": { "items": [] },
            "overrideProgram": [
                { "key": "first", "keyPath": ["root", "first"], "segments": "*",
                  "operations": [{ "op": "set", "path": ["enabled"], "value": true }], "onMatch": 1, "onMiss": 1 },
                { "key": "second", "keyPath": ["root", "second"], "segments": "*",
                  "operations": [{ "op": "append", "path": ["items"], "value": "a" }], "onMatch": 2, "onMiss": 2 }
            ]
        } }
    });
    let before = Arc::new(AtomicUsize::new(0));
    let after = Arc::new(AtomicUsize::new(0));
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        modules: vec![Arc::new(CountModule {
            before: Arc::clone(&before),
            after: Arc::clone(&after),
        })],
        ..Default::default()
    });
    let evaluation = f.evaluate_global_variable("subject", None, None);
    assert_eq!(before.load(Ordering::SeqCst), 1);
    assert_eq!(after.load(Ordering::SeqCst), 1);
    assert_eq!(evaluation.variable_override_index, Some(1));
    assert_eq!(evaluation.variable_override_key.as_deref(), Some("second"));
    assert_eq!(
        evaluation.variable_override_path,
        Some(vec!["root".into(), "second".into()])
    );
    assert_eq!(
        evaluation.variable_override_paths,
        Some(vec![
            vec!["root".into(), "first".into()],
            vec!["root".into(), "second".into()]
        ])
    );
}

#[test]
fn long_accumulation_keeps_ordered_provenance_and_owned_details() {
    let steps: Vec<_> = (0..32)
        .map(|index| {
            json!({
                "key": format!("step{index}"),
                "keyPath": ["root", format!("step{index}")],
                "segments": "*",
                "operations": [{"op": "set", "path": [], "value": index}],
                "onMatch": index + 1,
                "onMiss": index + 1
            })
        })
        .collect();
    let datafile = json!({
        "schemaVersion": "2", "revision": "long-program", "segments": {}, "features": {},
        "variables": {"counter": {"type": "integer", "defaultValue": 0,
            "overrideProgram": steps}}
    });
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        ..Default::default()
    });
    assert_eq!(
        f.get_global_variable("counter", None, None),
        Some(VariableValue::Integer(31))
    );
    let mut detailed = f.evaluate_global_variable("counter", None, None);
    assert_eq!(detailed.variable_override_index, Some(31));
    assert_eq!(detailed.variable_override_key.as_deref(), Some("step31"));
    assert_eq!(
        detailed.variable_override_paths,
        Some(
            (0..32)
                .map(|index| vec!["root".into(), format!("step{index}")])
                .collect()
        )
    );
    detailed.variable_override_paths.as_mut().unwrap()[0][0] = "caller".into();
    assert_eq!(
        f.evaluate_global_variable("counter", None, None)
            .variable_override_paths
            .unwrap()[0][0],
        "root"
    );
}

#[test]
fn only_cycles_propagate_across_required_variable_getters() {
    let ordinary_failure = json!({
        "schemaVersion": "2", "revision": "getter-error", "segments": {}, "features": {},
        "variables": {
            "source": { "type": "string", "defaultValue": "value" },
            "subject": { "type": "string", "defaultValue": "matched", "disabledValue": "disabled",
                "conditions": [{ "variable": "source", "operator": "isNull" }] }
        }
    });
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(ordinary_failure.to_string())),
        modules: vec![Arc::new(PanicSourceModule)],
        ..Default::default()
    });
    let evaluation = f.evaluate_global_variable("subject", None, None);
    assert_eq!(evaluation.reason, EvaluationReason::VariableDefault);
    assert_eq!(
        evaluation.variable_value,
        Some(VariableValue::from("matched"))
    );

    let comparator_error = json!({
        "schemaVersion": "2", "revision": "comparator", "segments": {}, "features": {},
        "variables": {
            "source": { "type": "string", "defaultValue": "value" },
            "subject": { "type": "string", "defaultValue": "incorrect", "disabledValue": "incorrect",
                "conditions": [{ "not": [{ "variable": "source", "operator": "matches", "value": "(" }] }] }
        }
    });
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(comparator_error.to_string())),
        ..Default::default()
    });
    assert_eq!(
        f.evaluate_global_variable("subject", None, None).reason,
        EvaluationReason::Error
    );
}

#[test]
fn malformed_json_getters_report_diagnostics_and_still_satisfy_is_null() {
    let datafile = json!({
        "schemaVersion": "2", "revision": "malformed-json", "segments": {},
        "features": { "feature": {
            "bucketBy": "userId",
            "variablesSchema": { "config": { "type": "json", "defaultValue": "{" } },
            "traffic": [{ "key": "all", "segments": "*", "percentage": 100000 }]
        } },
        "variables": {
            "source": { "type": "json", "defaultValue": "{" },
            "subject": { "type": "boolean", "defaultValue": true, "disabledValue": false,
                "conditions": [{ "variable": "source", "operator": "isNull" }] }
        }
    });
    let diagnostics = Arc::new(Mutex::new(Vec::<Diagnostic>::new()));
    let observed = Arc::clone(&diagnostics);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        on_diagnostic: Some(Arc::new(move |diagnostic| {
            observed.lock().unwrap().push(diagnostic.clone());
        })),
        ..Default::default()
    });
    let child = f.spawn(Default::default(), SpawnOptions::default());

    assert_eq!(f.get_global_variable("source", None, None), None);
    assert_eq!(f.get_variable("feature", "config", None, None), None);
    assert_eq!(child.get_global_variable("source", None, None), None);
    assert_eq!(child.get_variable("feature", "config", None, None), None);

    let getter_errors = || {
        diagnostics
            .lock()
            .unwrap()
            .iter()
            .filter(|diagnostic| {
                diagnostic.code == "evaluation_error"
                    && diagnostic.message == "getVariable failed"
                    && diagnostic.original_error.is_some()
            })
            .count()
    };
    assert_eq!(getter_errors(), 4);

    let evaluation = f.evaluate_global_variable("subject", None, None);
    assert_eq!(evaluation.reason, EvaluationReason::VariableDefault);
    assert_eq!(
        evaluation.variable_value,
        Some(VariableValue::Boolean(true))
    );
    assert_eq!(
        f.get_global_variable("subject", None, None),
        Some(true.into())
    );
    assert_eq!(getter_errors(), 6);
}

#[test]
fn malformed_global_selectors_are_local_misses_not_datafile_failures() {
    let datafile = json!({
        "schemaVersion": "2", "revision": "malformed-selectors", "segments": {}, "features": {},
        "variables": {
            "segments": { "type": "string", "defaultValue": "default", "overrideProgram": [
                { "key": "broken", "segments": "{", "operations": [{ "op": "set", "path": [], "value": "wrong" }], "onMatch": 1, "onMiss": 1 }
            ] },
            "conditions": { "type": "string", "defaultValue": "default", "overrideProgram": [
                { "key": "broken", "conditions": "{", "operations": [{ "op": "set", "path": [], "value": "wrong" }], "onMatch": 1, "onMiss": 1 }
            ] }
        }
    });
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        ..Default::default()
    });
    let segments = f.evaluate_global_variable("segments", None, None);
    assert_eq!(segments.reason, EvaluationReason::VariableDefault);
    assert!(segments.error.is_none());
    let conditions = f.evaluate_global_variable("conditions", None, None);
    assert_eq!(conditions.reason, EvaluationReason::VariableDefault);
    assert!(conditions.error.is_none());
}

#[test]
fn variable_requirement_state_is_reentrant_and_chain_local_under_concurrency() {
    let datafile = json!({
        "schemaVersion": "2", "revision": "cycles", "segments": {}, "features": {},
        "variables": {
            "a": { "type": "boolean", "defaultValue": true,
                "conditions": [{ "not": [{ "variable": "b", "operator": "equals", "value": true }] }] },
            "b": { "type": "boolean", "defaultValue": true,
                "conditions": [{ "variable": "a", "operator": "equals", "value": true }] },
            "safe": { "type": "object", "defaultValue": {} },
            "helper": { "type": "string", "defaultValue": "ready" },
            "subject": { "type": "string", "defaultValue": "matched", "disabledValue": "disabled",
                "conditions": [{ "variable": "missing", "operator": "equals", "value": "caller" }] }
        }
    });
    let holder = Arc::new(Mutex::new(None));
    let entered = Arc::new(AtomicBool::new(false));
    let result = Arc::new(Mutex::new(None));
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        modules: vec![Arc::new(ReentrantModule {
            instance: Arc::clone(&holder),
            entered: Arc::clone(&entered),
            result: Arc::clone(&result),
        })],
        ..Default::default()
    });
    *holder.lock().unwrap() = Some(f.clone());
    let evaluation = f.evaluate_global_variable(
        "subject",
        None,
        Some(&OverrideOptions {
            default_variable_value: Some("caller".into()),
            ..Default::default()
        }),
    );
    assert_eq!(evaluation.reason, EvaluationReason::ConditionsUnmet);
    assert_eq!(*result.lock().unwrap(), Some(VariableValue::from("ready")));

    let mut workers = Vec::new();
    for _ in 0..24 {
        let cycle = f.clone();
        workers.push(thread::spawn(move || {
            assert_eq!(
                cycle.evaluate_global_variable("a", None, None).reason,
                EvaluationReason::Error
            );
        }));
        let safe = f.clone();
        workers.push(thread::spawn(move || {
            assert_eq!(
                safe.get_global_variable("safe", None, None)
                    .map(|value| value.to_json()),
                Some(json!({}))
            );
        }));
    }
    for worker in workers {
        worker.join().unwrap();
    }
}

#[test]
fn feature_variable_prerequisites_skip_false_rule_and_variation_selectors() {
    let datafile = json!({
        "schemaVersion": "2", "revision": "ordering", "segments": {},
        "features": {
            "rule": {
                "bucketBy": "userId", "variablesSchema": { "message": { "type": "string", "defaultValue": "default" } },
                "traffic": [{ "key": "all", "segments": "*", "percentage": 100000,
                    "variableOverrides": { "message": [{ "key": "blocked",
                        "conditions": [{ "attribute": "country", "operator": "equals", "value": "nl" }, { "variable": "source", "operator": "equals", "value": true }], "value": "incorrect" }] } }]
            },
            "variation": {
                "bucketBy": "userId", "variablesSchema": { "message": { "type": "string", "defaultValue": "default" } },
                "variations": [{ "value": "control", "variableOverrides": { "message": [{ "key": "blocked",
                    "conditions": [{ "attribute": "country", "operator": "equals", "value": "nl" }, { "variable": "source", "operator": "equals", "value": true }], "value": "incorrect" }] } }],
                "force": [{ "segments": "*", "enabled": true, "variation": "control" }], "traffic": []
            }
        },
        "variables": { "source": { "type": "boolean", "defaultValue": true } }
    });
    let visits = Arc::new(AtomicUsize::new(0));
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        modules: vec![Arc::new(SourceVisitModule(Arc::clone(&visits)))],
        ..Default::default()
    });
    for feature in ["rule", "variation"] {
        let before = visits.load(Ordering::SeqCst);
        assert_eq!(
            f.get_variable_string(feature, "message", None, None)
                .as_deref(),
            Some("default")
        );
        assert_eq!(visits.load(Ordering::SeqCst), before, "{feature}");
    }
}

#[test]
fn required_feature_errors_match_disabled_leaves_but_mixed_cycles_still_propagate() {
    let datafile = json!({
        "schemaVersion": "2", "revision": "required-feature-errors", "segments": {},
        "features": {
            "source": { "bucketBy": "userId", "traffic": [{ "key": "all", "segments": "*", "percentage": 100000 }] },
            "expectedDisabled": { "bucketBy": "userId",
                "requiredFeatures": [{ "feature": "source", "enabled": false }],
                "traffic": [{ "key": "all", "segments": "*", "percentage": 100000 }] },
            "notSource": { "bucketBy": "userId", "requiredFeatures": [{ "not": ["source"] }],
                "traffic": [{ "key": "all", "segments": "*", "percentage": 100000 }] },
            "mixed": { "bucketBy": "userId",
                "conditions": [{ "variable": "a", "operator": "equals", "value": true }],
                "variablesSchema": { "value": { "type": "boolean", "defaultValue": true } },
                "traffic": [{ "key": "all", "segments": "*", "percentage": 100000 }] }
        },
        "variables": {
            "a": { "type": "boolean", "defaultValue": true,
                "conditions": [{ "feature": "mixed", "variable": "value", "operator": "equals", "value": true }] }
        }
    });
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        modules: vec![Arc::new(PanicFeatureModule)],
        ..Default::default()
    });
    assert!(f.is_enabled("expectedDisabled", None));
    assert!(f.is_enabled("notSource", None));
    let evaluation = f.evaluate_global_variable("a", None, None);
    assert_eq!(evaluation.reason, EvaluationReason::Error);
    assert_eq!(
        evaluation.error.as_deref(),
        Some("Circular variable requirement")
    );
}

#[test]
fn dependency_notifications_follow_mixed_graphs_and_ignore_inactive_ordinary_overrides() {
    let make = |revision: &str, base_hash: &str, country: &str, enabled: bool| {
        json!({
            "schemaVersion": "2", "revision": revision,
            "segments": { "legacy": { "conditions": { "attribute": "country", "operator": "equals", "value": country } } },
            "features": {
                "base": { "hash": base_hash, "bucketBy": "userId", "traffic": if enabled { json!([{ "key": "all", "segments": "*", "percentage": 100000 }]) } else { json!([]) } },
                "leaf": { "hash": "leaf", "bucketBy": "userId",
                    "conditions": [{ "variable": "bridge", "operator": "equals", "value": true }], "traffic": [] }
            },
            "variables": {
                "bridge": { "hash": "bridge", "type": "boolean", "defaultValue": true, "requiredFeatures": ["base"] },
                "subject": { "hash": "subject", "type": "string", "defaultValue": "default",
                    "overrides": [{ "segments": "legacy", "value": "legacy" }], "overrideProgram": [] }
            }
        })
    };
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(
            make("old", "base-old", "us", false).to_string(),
        )),
        ..Default::default()
    });
    let observed = Arc::new(Mutex::new(None));
    let copy = Arc::clone(&observed);
    let _unsubscribe = f.on(
        EventName::DatafileSet,
        Arc::new(move |event| {
            if let EventDetails::DatafileSet(details) = event {
                *copy.lock().unwrap() = Some(details.clone());
            }
        }),
    );
    f.set_datafile(
        DatafileInput::Json(make("new", "base-new", "nl", true).to_string()),
        true,
    );
    let details = observed.lock().unwrap().clone().unwrap();
    assert!(details.features.contains(&"base".to_string()));
    assert!(details.features.contains(&"leaf".to_string()));
    assert!(details.variables.contains(&"bridge".to_string()));
    assert!(!details.variables.contains(&"subject".to_string()));

    let hashless = json!({
        "schemaVersion": "2", "revision": "hashless", "segments": {},
        "features": {
            "source": { "bucketBy": "userId", "traffic": [] },
            "dependent": { "hash": "dependent", "bucketBy": "userId", "requiredFeatures": ["source"], "traffic": [] }
        },
        "variables": {
            "sourceVariable": { "hash": "", "type": "boolean", "defaultValue": true },
            "dependentVariable": { "hash": "dependent-variable", "type": "boolean", "defaultValue": true,
                "conditions": [{ "variable": "sourceVariable", "operator": "equals", "value": true }] }
        }
    });
    let partial = json!({
        "schemaVersion": "2", "revision": "hashless-partial", "segments": {},
        "features": { "source": { "bucketBy": "userId", "traffic": [] } },
        "variables": { "sourceVariable": { "hash": "", "type": "boolean", "defaultValue": true } }
    });
    for replace in [false, true] {
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(hashless.to_string())),
            ..Default::default()
        });
        let observed = Arc::new(Mutex::new(None));
        let copy = Arc::clone(&observed);
        let _unsubscribe = f.on(
            EventName::DatafileSet,
            Arc::new(move |event| {
                if let EventDetails::DatafileSet(details) = event {
                    *copy.lock().unwrap() = Some(details.clone());
                }
            }),
        );
        let incoming = if replace { &hashless } else { &partial };
        f.set_datafile(DatafileInput::Json(incoming.to_string()), replace);
        let details = observed.lock().unwrap().clone().unwrap();
        for key in ["source", "dependent"] {
            assert!(details.features.contains(&key.to_string()), "{key}");
        }
        for key in ["sourceVariable", "dependentVariable"] {
            assert!(details.variables.contains(&key.to_string()), "{key}");
        }
    }
}
