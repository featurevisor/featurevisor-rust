use featurevisor::{
    create_featurevisor, Context, DatafileInput, Diagnostic, EvaluateOptions, Evaluation,
    EventName, Featurevisor, FeaturevisorModule, FeaturevisorOptions, LogLevel, ModuleApi,
    OverrideOptions, SpawnOptions,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

fn input(country: &str) -> DatafileInput {
    DatafileInput::Json(json!({
        "schemaVersion": "2", "revision": country,
        "segments": {"audience": {"conditions": json!({"and": [
            {"attribute": "country", "operator": "equals", "value": country},
            {"not": [{"attribute": "device", "operator": "equals", "value": "bot"}]}
        ]}).to_string()}},
        "features": {"flag": {"bucketBy": "userId", "traffic": [
            {"key": "rule", "segments": "audience", "percentage": 100000, "enabled": true}
        ]}},
        "variables": {"settings": {"type": "object", "defaultValue": {"country": "default"},
            "overrides": [{"key": "local", "segments": "audience", "value": {"country": country}}]
        }}
    }).to_string())
}

fn context(country: &str) -> Context {
    [
        ("country".to_string(), country.into()),
        ("device".to_string(), "mobile".into()),
    ]
    .into_iter()
    .collect()
}

#[test]
fn warm_expressions_do_not_cache_results_and_follow_merge_and_replace() {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(input("nl")),
        ..Default::default()
    });
    for replace in [false, true] {
        for country in ["nl", "de", "nl"] {
            f.set_datafile(input(country), replace);
            for _ in 0..10 {
                assert!(f.is_enabled("flag", Some(&context(country))));
                assert!(!f.is_enabled("flag", Some(&context("other"))));
                let result = f.evaluate_global_variable("settings", Some(&context(country)), None);
                assert_eq!(
                    serde_json::to_value(result.variable_value).unwrap(),
                    json!({"country": country})
                );
                assert_eq!(result.variable_override_key.as_deref(), Some("local"));
            }
        }
    }
    f.set_datafile(DatafileInput::Json("invalid".into()), true);
    assert!(f.is_enabled("flag", Some(&context("nl"))));
}

#[test]
fn cached_parse_errors_still_emit_events_and_allow_reentrant_recovery() {
    let f = create_featurevisor(FeaturevisorOptions::default());
    let errors = Arc::new(Mutex::new(0));
    let observed = Arc::clone(&errors);
    let reentrant = f.clone();
    let cleanup = f.on(
        EventName::Error,
        Arc::new(move |_| {
            *observed.lock().unwrap() += 1;
            // A cache lock must never be held while reporting a failure.
            reentrant.set_datafile(input("nl"), true);
        }),
    );
    for _ in 0..3 {
        let mut data: Value = match input("nl") {
            DatafileInput::Json(s) => serde_json::from_str(&s).unwrap(),
            _ => unreachable!(),
        };
        data["schemaVersion"] = json!("4");
        data["segments"]["audience"]["conditions"] = json!("{bad JSON");
        f.set_datafile(DatafileInput::Json(data.to_string()), true);
        assert!(!f.is_enabled("flag", Some(&context("nl"))));
        assert!(f.is_enabled("flag", Some(&context("nl"))));
    }
    assert_eq!(*errors.lock().unwrap(), 3);
    cleanup();
}

#[test]
fn concurrent_warm_caches_use_each_callers_context() {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(input("nl")),
        ..Default::default()
    });
    let workers: Vec<_> = (0..8)
        .map(|index| {
            let f = f.clone();
            std::thread::spawn(move || {
                let country = if index % 2 == 0 { "nl" } else { "de" };
                for _ in 0..100 {
                    assert_eq!(
                        f.is_enabled("flag", Some(&context(country))),
                        country == "nl"
                    );
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
}

struct ChangeDuringEvaluation {
    instance: Featurevisor,
}
impl FeaturevisorModule for ChangeDuringEvaluation {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        self.instance.set_datafile(input("de"), true);
        options
    }
}

#[test]
fn segment_reads_follow_callback_updates_without_changing_retained_definitions() {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(input("nl")),
        ..Default::default()
    });
    assert!(f.is_enabled("flag", Some(&context("nl"))));
    let original = f.get_segment("audience").unwrap();
    let cleanup = f
        .add_module(Arc::new(ChangeDuringEvaluation {
            instance: f.clone(),
        }))
        .unwrap();
    assert!(!f.is_enabled("flag", Some(&context("nl"))));
    assert!(!f.is_enabled("flag", Some(&context("nl"))));
    assert!(f.is_enabled("flag", Some(&context("de"))));
    assert_eq!(original.conditions["and"][0]["value"], "nl");
    assert_eq!(
        f.get_segment("audience").unwrap().conditions["and"][0]["value"],
        "de"
    );
    cleanup();
}

struct EnableDiagnostics {
    instance: Featurevisor,
}
impl FeaturevisorModule for EnableDiagnostics {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        self.instance.set_log_level(LogLevel::Debug);
        options
    }
    fn after_evaluation(&self, mut evaluation: Evaluation, _: &EvaluateOptions) -> Evaluation {
        if evaluation.feature_key.is_empty() {
            evaluation.variable_value = Some("transformed".into());
        }
        evaluation
    }
}

#[test]
fn lazy_diagnostics_honour_level_changes_and_complete_metadata() {
    let observed = Arc::new(Mutex::new(Vec::<Diagnostic>::new()));
    let received = Arc::clone(&observed);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(input("nl")),
        log_level: Some(LogLevel::Error),
        on_diagnostic: Some(Arc::new(move |d| received.lock().unwrap().push(d.clone()))),
        ..Default::default()
    });
    f.is_enabled("flag", Some(&context("nl")));
    assert!(observed.lock().unwrap().is_empty());
    let cleanup = f
        .add_module(Arc::new(EnableDiagnostics {
            instance: f.clone(),
        }))
        .unwrap();
    let evaluation = f.evaluate_flag("flag", Some(&context("nl")));
    let diagnostics = observed.lock().unwrap().clone();
    let diagnostic = diagnostics
        .iter()
        .find(|d| d.level == LogLevel::Debug)
        .unwrap();
    assert_eq!(
        diagnostic.details["evaluation"],
        serde_json::to_value(&evaluation).unwrap()
    );
    let global = f.evaluate_global_variable("settings", Some(&context("nl")), None);
    let diagnostics = observed.lock().unwrap().clone();
    let diagnostic = diagnostics
        .iter()
        .find(|d| d.message == "Global variable evaluated")
        .unwrap();
    assert_eq!(
        serde_json::to_value(&diagnostic.details).unwrap(),
        serde_json::to_value(&global).unwrap()
    );
    assert_eq!(diagnostic.details["variableValue"], "transformed");
    cleanup();
}

#[test]
fn plain_global_debug_materializes_snapshot_after_diagnostic_changes_level() {
    let owner = Arc::new(Mutex::new(None::<Featurevisor>));
    let owner_for_callback = Arc::clone(&owner);
    let received = Arc::new(Mutex::new(Vec::<Diagnostic>::new()));
    let received_for_callback = Arc::clone(&received);
    let datafile = json!({
        "schemaVersion": "4", "revision": "lazy-global", "segments": {}, "features": {},
        "variables": {"choice": {"type": "string", "defaultValue": "default",
            "overrides": [{"key": "bad", "conditions": "{not JSON", "value": "bad"}]}}
    });
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        log_level: Some(LogLevel::Error),
        on_diagnostic: Some(Arc::new(move |diagnostic| {
            if diagnostic.level == LogLevel::Error {
                if let Some(instance) = owner_for_callback.lock().unwrap().as_ref() {
                    instance.set_log_level(LogLevel::Debug);
                }
            }
            received_for_callback
                .lock()
                .unwrap()
                .push(diagnostic.clone());
        })),
        ..Default::default()
    });
    *owner.lock().unwrap() = Some(f.clone());
    assert_eq!(
        f.get_global_variable("choice", None, None)
            .unwrap()
            .to_json(),
        json!("default")
    );
    let diagnostics = received.lock().unwrap();
    let debug = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.message == "Global variable evaluated")
        .unwrap();
    assert_eq!(debug.details["variable"]["type"], json!("string"));
    drop(diagnostics);
    owner.lock().unwrap().take();
    f.close();
}

struct SubscribeDuringEvaluation {
    instance: Featurevisor,
    subscribed: Mutex<bool>,
    observed: Arc<Mutex<Vec<Diagnostic>>>,
}
struct Observer(Arc<Mutex<Vec<Diagnostic>>>);
impl FeaturevisorModule for Observer {
    fn name(&self) -> Option<&str> {
        Some("observer")
    }
    fn setup(&self, api: &ModuleApi) {
        let observed = Arc::clone(&self.0);
        let _ = api.on_diagnostic(
            Arc::new(move |d| observed.lock().unwrap().push(d.clone())),
            Some(LogLevel::Debug),
        );
    }
}
impl FeaturevisorModule for SubscribeDuringEvaluation {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        let mut subscribed = self.subscribed.lock().unwrap();
        if !*subscribed {
            let _ = self
                .instance
                .add_module(Arc::new(Observer(Arc::clone(&self.observed))));
            *subscribed = true;
        }
        options
    }
}

#[test]
fn module_diagnostic_subscriptions_added_during_evaluation_are_not_skipped() {
    let observed = Arc::new(Mutex::new(Vec::<Diagnostic>::new()));
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(input("nl")),
        log_level: Some(LogLevel::Error),
        ..Default::default()
    });
    let cleanup = f
        .add_module(Arc::new(SubscribeDuringEvaluation {
            instance: f.clone(),
            subscribed: Mutex::new(false),
            observed: Arc::clone(&observed),
        }))
        .unwrap();
    f.is_enabled("flag", Some(&context("nl")));
    assert!(observed
        .lock()
        .unwrap()
        .iter()
        .any(|d| d.level == LogLevel::Debug));
    cleanup();
    f.remove_module("observer");
    let count = observed.lock().unwrap().len();
    f.is_enabled("flag", Some(&context("nl")));
    assert_eq!(observed.lock().unwrap().len(), count);
}

struct InspectDetails(Arc<Mutex<Vec<(bool, bool)>>>);

impl FeaturevisorModule for InspectDetails {
    fn after_evaluation(&self, mut evaluation: Evaluation, _: &EvaluateOptions) -> Evaluation {
        if evaluation.evaluation_type == featurevisor::EvaluationType::Variation {
            self.0
                .lock()
                .unwrap()
                .push((evaluation.traffic.is_some(), evaluation.variation.is_some()));
            evaluation.traffic.as_mut().unwrap().key = "module rule".to_string();
            evaluation.variation.as_mut().unwrap().value = "module variation".to_string();
        }
        evaluation
    }
}

#[test]
fn plain_getters_keep_full_details_for_modules_and_diagnostics() {
    let observed = Arc::new(Mutex::new(Vec::<Diagnostic>::new()));
    let received = Arc::clone(&observed);
    let datafile = DatafileInput::Json(json!({
        "schemaVersion": "2", "revision": "details", "segments": {},
        "features": {"rich": {
            "bucketBy": "userId", "variations": [{"value": "A", "variables": {"large": [1, 2, 3]}}],
            "traffic": [{"key": "rule", "segments": "*", "percentage": 100000,
                "variation": "A", "variables": {"large": [1, 2, 3]}}]
        }}
    }).to_string());
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile),
        log_level: Some(LogLevel::Debug),
        on_diagnostic: Some(Arc::new(move |d| received.lock().unwrap().push(d.clone()))),
        ..Default::default()
    });
    let context = featurevisor::context!("userId" => "one");
    assert!(f.is_enabled("rich", Some(&context)));
    let flag_diagnostic = observed
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|d| {
            d.level == LogLevel::Debug
                && d.details
                    .get("evaluation")
                    .is_some_and(|e| e["type"] == "flag")
        })
        .cloned()
        .unwrap();
    assert_eq!(
        flag_diagnostic.details["evaluation"],
        serde_json::to_value(f.evaluate_flag("rich", Some(&context))).unwrap()
    );
    assert_eq!(
        f.get_variation("rich", Some(&context), None).as_deref(),
        Some("A")
    );
    let diagnostic = observed
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|d| {
            d.level == LogLevel::Debug
                && d.details
                    .get("evaluation")
                    .is_some_and(|e| e["type"] == "variation")
        })
        .cloned()
        .unwrap();
    let expected =
        serde_json::to_value(f.evaluate_variation("rich", Some(&context), None)).unwrap();
    assert_eq!(diagnostic.details["evaluation"], expected);
    assert!(diagnostic.details["evaluation"]
        .get("deferredTrafficIndex")
        .is_none());
    assert!(diagnostic.details["evaluation"]
        .get("deferredVariationIndex")
        .is_none());

    let child = f.spawn(context.clone(), SpawnOptions::default());
    assert_eq!(
        child.get_variation("rich", None, None).as_deref(),
        Some("A")
    );
    let child_diagnostic = observed
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|d| {
            d.level == LogLevel::Debug
                && d.details
                    .get("evaluation")
                    .is_some_and(|e| e["type"] == "variation")
        })
        .cloned()
        .unwrap();
    assert_eq!(
        child_diagnostic.details["evaluation"],
        serde_json::to_value(child.evaluate_variation("rich", None, None)).unwrap()
    );
    assert!(child.is_enabled("rich", None));
    assert_eq!(
        child
            .get_variation(
                "missing",
                None,
                Some(&OverrideOptions {
                    default_variation_value: Some("fallback".to_string()),
                    ..Default::default()
                })
            )
            .as_deref(),
        Some("fallback")
    );
    assert_eq!(
        child.get_variable(
            "rich",
            "missing",
            None,
            Some(&OverrideOptions {
                default_variable_value: Some("fallback".into()),
                ..Default::default()
            })
        ),
        Some("fallback".into())
    );

    let module_details = Arc::new(Mutex::new(Vec::new()));
    let cleanup = f
        .add_module(Arc::new(InspectDetails(Arc::clone(&module_details))))
        .unwrap();
    assert_eq!(
        f.get_variation("rich", Some(&context), None).as_deref(),
        Some("module variation")
    );
    assert_eq!(module_details.lock().unwrap().as_slice(), &[(true, true)]);
    let detailed = f.evaluate_variation("rich", Some(&context), None);
    assert_eq!(detailed.traffic.unwrap().key, "module rule");
    assert_eq!(detailed.variation.unwrap().value, "module variation");
    cleanup();
}

#[test]
fn diagnostic_reentrancy_materializes_the_original_datafile_snapshot() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let old_traffic = json!({
        "key": "old rule", "segments": "*", "percentage": 100000.0,
        "variation": "A", "variables": {"payload": [1, 2, 3]}
    });
    let old_variation = json!({"value": "A", "variables": {"payload": [1, 2, 3]}});
    let input = |rule: Value, variation: Value| {
        DatafileInput::Json(
            json!({
                "schemaVersion": "2", "revision": "snapshot", "segments": {},
                "features": {"rich": {"bucketBy": "userId",
                    "variations": [variation], "traffic": [rule]}}
            })
            .to_string(),
        )
    };
    let old = input(old_traffic.clone(), old_variation.clone());
    let next = input(
        json!({"key": "new rule", "segments": "*", "percentage": 100000,
            "variation": "B", "variables": {"payload": [9]}}),
        json!({"value": "B", "variables": {"payload": [9]}}),
    );
    let instance = Arc::new(Mutex::new(None::<Featurevisor>));
    let callback_instance = Arc::clone(&instance);
    let changed = Arc::new(AtomicBool::new(false));
    let callback_changed = Arc::clone(&changed);
    let observed = Arc::new(Mutex::new(Vec::<Diagnostic>::new()));
    let callback_observed = Arc::clone(&observed);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(old),
        log_level: Some(LogLevel::Debug),
        on_diagnostic: Some(Arc::new(move |diagnostic| {
            callback_observed.lock().unwrap().push(diagnostic.clone());
            if diagnostic
                .details
                .get("evaluation")
                .is_some_and(|e| e["type"] == "flag")
                && !callback_changed.swap(true, Ordering::SeqCst)
            {
                let current = callback_instance.lock().unwrap().as_ref().unwrap().clone();
                current.set_datafile(next.clone(), true);
            }
        })),
        ..Default::default()
    });
    *instance.lock().unwrap() = Some(f.clone());
    let context = featurevisor::context!("userId" => "one");
    assert_eq!(
        f.get_variation("rich", Some(&context), None).as_deref(),
        Some("A")
    );
    assert!(changed.load(Ordering::SeqCst));
    let diagnostic = observed
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|d| {
            d.details
                .get("evaluation")
                .is_some_and(|e| e["type"] == "variation")
        })
        .cloned()
        .unwrap();
    let mut normalized_traffic = old_traffic;
    normalized_traffic["conditions"] = normalized_traffic
        .as_object_mut()
        .unwrap()
        .remove("segments")
        .unwrap();
    assert_eq!(
        diagnostic.details["evaluation"]["traffic"],
        normalized_traffic
    );
    assert_eq!(diagnostic.details["evaluation"]["variation"], old_variation);
    assert_eq!(
        f.get_variation("rich", Some(&context), None).as_deref(),
        Some("B")
    );
    instance.lock().unwrap().take();
}
