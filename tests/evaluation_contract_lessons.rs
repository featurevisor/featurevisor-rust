//! The evaluation contract's later rules, and what the other ports taught, held in Rust: a
//! failure while evaluating, a dependency for each evaluation that reads it, failures in
//! nested evaluations, diagnostics every subscriber gets, the observe phase's membership,
//! evaluations written as JavaScript writes them, and state shared between threads.

use featurevisor::{
    context, create_featurevisor, ConfigureBucketKeyOptions, DatafileInput, Diagnostic,
    DiagnosticHandler, EvaluateOptions, Evaluation, EvaluationReason, Featurevisor,
    FeaturevisorModule, FeaturevisorOptions, LogLevel, ModuleApi, ObserveEvaluationOptions,
    OverrideOptions, PackageAnswer, PackageEvaluationRequest, VariableValue,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Barrier, Mutex};

type Lines = Arc<Mutex<Vec<String>>>;

fn instance(datafile: Value, codes: &Lines) -> Featurevisor {
    let codes = Arc::clone(codes);
    create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        context: Some(context!("userId" => "user-1")),
        log_level: Some(LogLevel::Warn),
        on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
            codes.lock().unwrap().push(diagnostic.code.clone())
        })),
        ..Default::default()
    })
}

/// Records what it observes as `type key reason source`, and what `after_evaluation` gets.
struct Recorder {
    observed: Lines,
    after: Lines,
}

impl FeaturevisorModule for Recorder {
    fn name(&self) -> Option<&str> {
        Some("recorder")
    }

    fn after_evaluation(&self, evaluation: Evaluation, _: &EvaluateOptions) -> Evaluation {
        self.after
            .lock()
            .unwrap()
            .push(format!("{} {}", evaluation.type_name(), evaluation.key));
        evaluation
    }

    fn observe_evaluation(&self, evaluation: &Evaluation, options: &ObserveEvaluationOptions<'_>) {
        self.observed.lock().unwrap().push(format!(
            "{} {} {} {:?}",
            evaluation.type_name(),
            evaluation.key,
            evaluation.reason.as_str(),
            options.source
        ));
    }
}

fn recorder() -> (Arc<Recorder>, Lines, Lines) {
    let (observed, after) = (Lines::default(), Lines::default());
    let module = Arc::new(Recorder {
        observed: Arc::clone(&observed),
        after: Arc::clone(&after),
    });
    (module, observed, after)
}

fn lines(lines: &Lines) -> Vec<String> {
    lines.lock().unwrap().clone()
}

fn count(lines: &Lines, code: &str) -> usize {
    lines
        .lock()
        .unwrap()
        .iter()
        .filter(|line| *line == code)
        .count()
}

/// A module without a name, so a test can add one for each API it needs.
struct Capture(Arc<Mutex<Option<ModuleApi>>>);

impl FeaturevisorModule for Capture {
    fn setup(&self, api: &ModuleApi) {
        *self.0.lock().unwrap() = Some(api.clone());
    }
    fn takes_part_in_evaluations(&self) -> bool {
        false
    }
}

fn api_of(f: &Featurevisor) -> ModuleApi {
    let captured = Arc::new(Mutex::new(None));
    let _added = f.add_module(Arc::new(Capture(Arc::clone(&captured))));
    let api = captured.lock().unwrap().take().unwrap();
    api
}

fn features() -> Value {
    json!({
        "schemaVersion": "4",
        "revision": "1",
        "segments": {},
        "features": {
            "paid": { "hash": "f1", "bucketBy": "userId", "traffic": [{ "key": "everyone", "conditions": "*", "percentage": 100000 }] },
            "plain": {
                "hash": "f2",
                "bucketBy": "userId",
                "variations": [{ "value": "control" }, { "value": "treatment" }],
                "variablesSchema": { "limit": { "type": "integer", "defaultValue": 5 } },
                "traffic": [{
                    "key": "everyone",
                    "conditions": "*",
                    "percentage": 100000,
                    "allocation": [{ "variation": "treatment", "range": [0, 100000] }]
                }]
            },
            "broken": {
                "hash": "f3",
                "bucketBy": 5,
                "variations": [{ "value": "control" }],
                "variablesSchema": { "limit": { "type": "integer", "defaultValue": 5 } },
                "traffic": [{ "key": "everyone", "conditions": "*", "percentage": 100000 }]
            },
            "first": { "hash": "f4", "bucketBy": "userId", "traffic": [{ "key": "x", "conditions": [{ "feature": "paid" }], "percentage": 100000 }] },
            "second": { "hash": "f5", "bucketBy": "userId", "traffic": [{ "key": "x", "conditions": [{ "feature": "paid" }], "percentage": 100000 }] },
            "both": {
                "hash": "f6",
                "bucketBy": "userId",
                "traffic": [{ "key": "x", "conditions": [{ "feature": "first" }, { "feature": "second" }], "percentage": 100000 }]
            },
            "loop": { "hash": "f7", "bucketBy": "userId", "traffic": [{ "key": "self", "conditions": [{ "feature": "loop" }], "percentage": 100000 }] }
        },
        "variables": {
            "theme": { "hash": "v1", "type": "string", "defaultValue": "light" },
            "old": { "hash": "v2", "type": "string", "defaultValue": "x", "deprecated": true }
        }
    })
}

/// A module whose bucket key hook panics for one feature.
struct BucketKeyFails(&'static str);

impl FeaturevisorModule for BucketKeyFails {
    fn name(&self) -> Option<&str> {
        Some("bucket-key")
    }
    fn bucket_key(&self, options: ConfigureBucketKeyOptions) -> String {
        if options.feature_key == self.0 {
            panic!("bucketKey failed");
        }
        options.bucket_key
    }
}

#[test]
fn a_failure_while_evaluating_skips_after_evaluation_keeps_the_default_and_reports_once() {
    let codes = Lines::default();
    let f = instance(features(), &codes);
    let (module, observed, after) = recorder();
    let _added = f.add_module(module);
    let fallback = OverrideOptions {
        default_variation_value: Some("fallback".into()),
        default_variable_value: Some(VariableValue::Integer(9)),
    };

    // A bucketBy the SDK cannot read fails while evaluating, as a bucket key hook's panic does.
    assert!(!f.is_enabled("broken", None));
    assert_eq!(
        f.get_variation("broken", None, Some(&fallback)).as_deref(),
        Some("fallback")
    );
    let variable = f.evaluate_variable("broken", "limit", None, Some(&fallback));
    assert_eq!(variable.reason, EvaluationReason::Error);
    assert_eq!(variable.variable_value, Some(VariableValue::Integer(9)));

    // A variation and a variable read their flag first, and report its failure once.
    assert_eq!(count(&codes, "evaluation_error"), 3);
    assert_eq!(count(&codes, "invalid_bucket_by"), 3);
    assert!(lines(&after).is_empty());
    assert_eq!(
        lines(&observed),
        [
            "flag broken error Application",
            "variation broken error Application",
            "variable broken error Application"
        ]
    );

    // A bucket key hook that panics, the same way.
    let _hook = f.add_module(Arc::new(BucketKeyFails("plain")));
    assert_eq!(
        f.get_variation("plain", None, Some(&fallback)).as_deref(),
        Some("fallback")
    );
    assert_eq!(
        f.get_variable_integer("plain", "limit", None, Some(&fallback)),
        Some(9)
    );
    assert_eq!(count(&codes, "evaluation_error"), 5);
    assert!(lines(&after).is_empty());
}

#[test]
fn a_dependency_is_observed_once_for_each_evaluation_that_reads_it() {
    let codes = Lines::default();
    let f = instance(features(), &codes);
    let (module, observed, after) = recorder();
    let _added = f.add_module(module);

    assert!(f.is_enabled("both", None));

    // Two evaluations read paid, so it is evaluated and observed for each, as a module may
    // answer each of them differently.
    let expected = [
        "flag paid rule Dependency",
        "flag first rule Dependency",
        "flag paid rule Dependency",
        "flag second rule Dependency",
        "flag both rule Application",
    ];
    assert_eq!(lines(&observed), expected);
    assert_eq!(
        lines(&after),
        [
            "flag paid",
            "flag first",
            "flag paid",
            "flag second",
            "flag both"
        ]
    );
}

#[test]
fn a_dependency_that_cannot_be_evaluated_fails_the_call_once() {
    let codes = Lines::default();
    let datafile = json!({
        "schemaVersion": "4",
        "revision": "1",
        "segments": {},
        "features": {
            "unsafe": { "hash": "f1", "bucketBy": "userId", "traffic": [{ "key": "x", "conditions": [{ "variable": "obj", "path": ["__proto__"], "operator": "equals", "value": 1 }], "percentage": 100000 }] },
            "top": { "hash": "f2", "bucketBy": "userId", "traffic": [{ "key": "x", "conditions": [{ "feature": "unsafe" }], "percentage": 100000 }] }
        },
        "variables": {
            "obj": { "hash": "v1", "type": "object", "defaultValue": { "a": 1 } },
            "base": { "hash": "v2", "type": "string", "defaultValue": "x" },
            "inner": { "hash": "v3", "type": "object", "compose": [{ "key": "__proto__", "variable": "base" }] },
            "outer": { "hash": "v4", "type": "object", "compose": [{ "key": "a", "variable": "inner" }] }
        }
    });
    let f = instance(datafile, &codes);
    let (module, observed, _) = recorder();
    let _added = f.add_module(module);

    // A comparison that cannot read its path fails the whole call, which reports once.
    assert!(!f.is_enabled("top", None));
    assert_eq!(lines(&codes), ["evaluation_error"]);
    assert_eq!(
        lines(&observed),
        [
            "variable obj variable_default Dependency",
            "flag top error Application"
        ]
    );

    // A malformed nested composition is a dependency failure: not observed, seen through
    // the call that read it, with one diagnostic.
    codes.lock().unwrap().clear();
    observed.lock().unwrap().clear();
    let evaluation = f.evaluate_global_variable("outer", None, None);
    assert_eq!(evaluation.reason, EvaluationReason::Error);
    assert_eq!(lines(&codes), ["evaluation_error"]);
    assert_eq!(lines(&observed), ["variable outer error Application"]);
}

#[test]
fn a_modules_panic_in_a_nested_evaluation_fails_that_evaluation_alone() {
    struct Broken;
    impl FeaturevisorModule for Broken {
        fn name(&self) -> Option<&str> {
            Some("broken")
        }
        fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
            if options.feature_key == "paid" && options.dependency_of.is_some() {
                panic!("before failed");
            }
            options
        }
    }
    let codes = Lines::default();
    let f = instance(features(), &codes);
    let _broken = f.add_module(Arc::new(Broken));
    let (module, observed, _) = recorder();
    let _added = f.add_module(module);

    // The dependency failed on its own, so it is observed, and its asker reads it as off.
    assert!(!f.is_enabled("first", None));
    assert_eq!(lines(&codes), ["evaluation_error"]);
    assert_eq!(
        lines(&observed),
        [
            "flag paid error Dependency",
            "flag first no_match Application"
        ]
    );
}

/// Subscribes to diagnostics in setup, and keeps the API to read with.
struct Subscriber {
    api: Arc<Mutex<Option<ModuleApi>>>,
    codes: Lines,
}

impl FeaturevisorModule for Subscriber {
    fn name(&self) -> Option<&str> {
        Some("subscriber")
    }
    fn setup(&self, api: &ModuleApi) {
        let codes = Arc::clone(&self.codes);
        let handler: DiagnosticHandler = Arc::new(move |diagnostic: &Diagnostic| {
            codes.lock().unwrap().push(diagnostic.code.clone())
        });
        let _unsubscribe = api.on_diagnostic(handler, Some(LogLevel::Error));
        *self.api.lock().unwrap() = Some(api.clone());
    }
    fn takes_part_in_evaluations(&self) -> bool {
        false
    }
}

#[test]
fn a_package_failure_reaches_every_subscriber_the_calling_modules_own_included() {
    let codes = Lines::default();
    let f = instance(features(), &codes);
    let own = Lines::default();
    let api = Arc::new(Mutex::new(None));
    let _added = f.add_module(Arc::new(Subscriber {
        api: Arc::clone(&api),
        codes: Arc::clone(&own),
    }));
    let api = api.lock().unwrap().clone().unwrap();
    let readers = HashMap::new();
    let request = PackageEvaluationRequest::new("test", "first");
    let cycle = json!([{ "feature": "loop" }]);

    assert!(!api.read(&request, |scope| scope.match_conditions(&cycle, &readers)));
    let evaluation = api.evaluate(&request, |scope| {
        scope.match_conditions(&cycle, &readers);
        PackageAnswer::new("answered")
    });
    assert_eq!(evaluation.reason, EvaluationReason::Error);
    assert!(!api.match_conditions(&cycle, None, &Default::default()));

    // The read, the evaluation and the module API's own match, each once, to everyone.
    assert_eq!(lines(&own), ["evaluation_error"; 3]);
    assert_eq!(lines(&codes), ["evaluation_error"; 3]);
}

#[test]
fn a_package_failure_names_no_module_as_the_javascript_sdk_does() {
    let modules: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&modules);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(features().to_string())),
        context: Some(context!("userId" => "user-1")),
        log_level: Some(LogLevel::Warn),
        on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
            if diagnostic.code == "evaluation_error" {
                recorded.lock().unwrap().push(diagnostic.module.clone());
            }
        })),
        ..Default::default()
    });
    let api = Arc::new(Mutex::new(None));
    let _added = f.add_module(Arc::new(Subscriber {
        api: Arc::clone(&api),
        codes: Lines::default(),
    }));
    let api = api.lock().unwrap().clone().unwrap();
    let readers = HashMap::new();
    let request = PackageEvaluationRequest::new("test", "first");
    let cycle = json!([{ "feature": "loop" }]);

    assert!(!api.read(&request, |scope| scope.match_conditions(&cycle, &readers)));
    let evaluation = api.evaluate(&request, |scope| {
        scope.match_conditions(&cycle, &readers);
        PackageAnswer::new("answered")
    });
    assert_eq!(evaluation.reason, EvaluationReason::Error);
    assert!(!api.match_conditions(&cycle, None, &Default::default()));

    // Every package failure is the SDK's report, so none names the calling module.
    assert_eq!(*modules.lock().unwrap(), vec![None; 3]);
}

/// Adds an observer the first time a diagnostic with its code arrives.
fn add_observer_on(f: &Featurevisor, code: &'static str, observed: &Lines) -> Arc<Mutex<bool>> {
    let added = Arc::new(Mutex::new(false));
    let (instance, done) = (f.clone(), Arc::clone(&added));
    let module = Arc::new(Recorder {
        observed: Arc::clone(observed),
        after: Lines::default(),
    });
    let api = api_of(f);
    let handler: DiagnosticHandler = Arc::new(move |diagnostic: &Diagnostic| {
        let mut done = done.lock().unwrap();
        if diagnostic.code == code && !*done {
            *done = true;
            let _added = instance.add_module(Arc::clone(&module) as Arc<dyn FeaturevisorModule>);
        }
    });
    let _unsubscribe = api.on_diagnostic(handler, Some(LogLevel::Warn));
    added
}

#[test]
fn the_observe_phase_reads_the_membership_when_it_starts_whatever_ran_before() {
    // A module added by a diagnostic reported after the after phase, which had no module.
    let f = instance(features(), &Lines::default());
    let observed = Lines::default();
    let added = add_observer_on(&f, "deprecated_variable", &observed);
    assert_eq!(
        f.get_global_variable_string("old", None, None).as_deref(),
        Some("x")
    );
    assert!(*added.lock().unwrap());
    assert_eq!(
        lines(&observed),
        ["variable old variable_default Application"]
    );

    // A module added by a package's failure, which is reported before it is observed.
    let f = instance(features(), &Lines::default());
    let observed = Lines::default();
    let added = add_observer_on(&f, "evaluation_error", &observed);
    let api = api_of(&f);
    let readers = HashMap::new();
    api.evaluate(&PackageEvaluationRequest::new("test", "first"), |scope| {
        scope.match_conditions(&json!([{ "feature": "loop" }]), &readers);
        PackageAnswer::new("answered")
    });
    assert!(*added.lock().unwrap());
    assert_eq!(lines(&observed), ["test first error Application"]);
}

#[test]
fn evaluations_are_written_as_javascript_writes_them() {
    struct Broken;
    impl FeaturevisorModule for Broken {
        fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
            if options.feature_key == "plain" {
                panic!("before failed");
            }
            options
        }
    }
    let f = instance(features(), &Lines::default());

    // A feature evaluation's fields at the top level, as JavaScript writes them.
    let flag = serde_json::to_value(f.evaluate_flag("paid", None)).unwrap();
    assert_eq!(flag["type"], "flag");
    assert_eq!(flag["key"], "paid");
    assert_eq!(flag["featureKey"], "paid");
    assert_eq!(flag["reason"], "rule");
    assert_eq!(flag["enabled"], true);
    assert_eq!(flag["ruleKey"], "everyone");
    assert!(flag["bucketValue"].is_u64());
    assert!(flag.get("details").is_none());
    let variable = serde_json::to_value(f.evaluate_variable("plain", "limit", None, None)).unwrap();
    assert_eq!(
        (&variable["variableKey"], &variable["variableValue"]),
        (&json!("limit"), &json!(5))
    );

    // An error as its message, with nothing of the language before it.
    let _added = f.add_module(Arc::new(Broken));
    let failed = serde_json::to_value(f.evaluate_variation("plain", None, None)).unwrap();
    assert_eq!(failed["type"], "variation");
    assert_eq!(failed["reason"], "error");
    assert_eq!(failed["error"], "before failed");
}

#[test]
fn a_context_of_nothing_still_remembers_a_dependency_read_twice() {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(features().to_string())),
        ..Default::default()
    });
    let (module, observed, _) = recorder();
    let _added = f.add_module(module);
    let api = api_of(&f);
    let readers = HashMap::new();
    api.evaluate(&PackageEvaluationRequest::new("test", "first"), |scope| {
        assert!(scope.context().is_empty());
        scope.match_conditions(&json!([{ "feature": "paid" }]), &readers);
        scope.match_conditions(&json!([{ "feature": "paid" }]), &readers);
        PackageAnswer::new("answered")
    });
    assert_eq!(
        lines(&observed),
        [
            "flag paid rule Dependency",
            "test first answered Application"
        ]
    );
}

#[test]
fn context_merges_from_threads_lose_no_update() {
    let f = instance(features(), &Lines::default());
    let child = f.spawn(context!("country" => "nl"), Default::default());
    let barrier = Barrier::new(8);
    std::thread::scope(|scope| {
        for thread in 0..8 {
            let (f, child, barrier) = (&f, &child, &barrier);
            scope.spawn(move || {
                barrier.wait();
                for index in 0..50 {
                    let key = format!("t{thread}-{index}");
                    f.set_context(context!(key.clone() => index), false);
                    child.set_context(context!(key => index), false);
                    f.set_sticky_features(
                        [(
                            format!("s{thread}-{index}"),
                            featurevisor::EvaluatedFeature {
                                enabled: true,
                                variation: None,
                                variables: None,
                            },
                        )]
                        .into_iter()
                        .collect(),
                        false,
                    );
                }
            });
        }
    });
    let stored = f.get_context(None);
    let own = child.get_context(None);
    for thread in 0..8 {
        for index in 0..50 {
            let key = format!("t{thread}-{index}");
            assert!(stored.contains_key(&key), "{key} in the instance");
            assert!(own.contains_key(&key), "{key} in the child");
            assert!(f.is_enabled(&format!("s{thread}-{index}"), None));
        }
    }
}

#[test]
fn modules_added_at_once_under_one_name_keep_the_name_unique() {
    struct Slow(Arc<Mutex<usize>>);
    impl FeaturevisorModule for Slow {
        fn name(&self) -> Option<&str> {
            Some("same")
        }
        fn setup(&self, _: &ModuleApi) {
            *self.0.lock().unwrap() += 1;
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
    let codes = Lines::default();
    let f = instance(features(), &codes);
    let setups = Arc::new(Mutex::new(0));
    let barrier = Barrier::new(8);
    let added: Vec<bool> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (f, barrier, setups) = (&f, &barrier, Arc::clone(&setups));
                scope.spawn(move || {
                    barrier.wait();
                    // Kept, so a module added stays until the instance closes.
                    let unsubscribe = f.add_module(Arc::new(Slow(setups)));
                    let added = unsubscribe.is_some();
                    std::mem::forget(unsubscribe);
                    added
                })
            })
            .collect();
        threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect()
    });
    assert_eq!(added.iter().filter(|added| **added).count(), 1);
    assert_eq!(*setups.lock().unwrap(), 1, "only the module added sets up");
    assert_eq!(count(&codes, "duplicate_module"), 7);
    assert!(f.has_module("same"));
}

#[test]
fn diagnostic_subscriptions_change_safely_while_other_threads_report() {
    let f = instance(features(), &Lines::default());
    let api = api_of(&f);
    let received = Arc::new(Mutex::new(0usize));
    let barrier = Barrier::new(4);
    std::thread::scope(|scope| {
        for _ in 0..2 {
            let (api, received, barrier) = (&api, Arc::clone(&received), &barrier);
            scope.spawn(move || {
                barrier.wait();
                for _ in 0..200 {
                    let received = Arc::clone(&received);
                    let handler: DiagnosticHandler = Arc::new(move |_: &Diagnostic| {
                        *received.lock().unwrap() += 1;
                    });
                    let unsubscribe = api.on_diagnostic(handler, Some(LogLevel::Warn));
                    unsubscribe();
                }
            });
        }
        for _ in 0..2 {
            let (f, barrier) = (&f, &barrier);
            scope.spawn(move || {
                barrier.wait();
                for _ in 0..200 {
                    assert!(!f.is_enabled("missing", None));
                }
            });
        }
    });
    // Every subscription was removed: reports reach no handler now.
    let before = *received.lock().unwrap();
    assert!(!f.is_enabled("missing", None));
    assert_eq!(*received.lock().unwrap(), before);
}

#[test]
fn a_modules_change_to_one_evaluations_context_stays_with_that_evaluation() {
    // Marks the context of each evaluation with its feature, and records what each saw.
    struct Marks(Lines);
    impl FeaturevisorModule for Marks {
        fn before_evaluation(&self, mut options: EvaluateOptions) -> EvaluateOptions {
            let marks: Vec<&String> = options
                .context
                .keys()
                .filter(|key| key.starts_with("seen-"))
                .collect();
            self.0
                .lock()
                .unwrap()
                .push(format!("{} {marks:?}", options.feature_key));
            options
                .context
                .insert(format!("seen-{}", options.feature_key), true.into());
            options
        }
    }
    let marks = Lines::default();
    let f = instance(features(), &Lines::default());
    let _added = f.add_module(Arc::new(Marks(Arc::clone(&marks))));

    // One call's evaluations begin from the same context, never one a module changed.
    f.get_feature_evaluations(None, &["paid".to_string(), "plain".to_string()], None);
    assert!(f.is_enabled("paid", None));
    for line in lines(&marks) {
        assert!(line.ends_with("[]"), "{line}");
    }
    assert!(f
        .get_context(None)
        .keys()
        .all(|key| !key.starts_with("seen-")));
}

#[test]
fn a_closed_instances_evaluate_fails_an_answered_error_too() {
    let f = instance(features(), &Lines::default());
    let api = api_of(&f);
    f.close();
    drop(f);
    let evaluation = api.evaluate(&PackageEvaluationRequest::new("test", "first"), |_| {
        PackageAnswer::new("error")
    });
    assert_eq!(evaluation.reason, EvaluationReason::Error);
    assert!(evaluation.error.unwrap().contains("PackageAnswer::failed"));
}

#[test]
fn a_new_evaluation_a_module_returns_without_a_key_keeps_its_key_before_anyone_sees_it() {
    // Returns every evaluation anew, built from JSON without a key, and records the keys
    // the modules after it and the observers see.
    struct Fresh;
    impl FeaturevisorModule for Fresh {
        fn after_evaluation(&self, evaluation: Evaluation, _: &EvaluateOptions) -> Evaluation {
            let mut written = serde_json::to_value(&evaluation).unwrap();
            written.as_object_mut().unwrap().remove("key");
            serde_json::from_value(written).unwrap()
        }
    }
    let f = instance(features(), &Lines::default());
    let _fresh = f.add_module(Arc::new(Fresh));
    let (module, observed, after) = recorder();
    let _added = f.add_module(module);
    let api = api_of(&f);

    let flag = f.evaluate_flag("paid", None);
    let global = f.evaluate_global_variable("theme", None, None);
    let package = api.evaluate(&PackageEvaluationRequest::new("test", "first"), |_| {
        PackageAnswer::new("answered")
    });
    assert!(f.is_enabled("paid", None));

    assert_eq!(
        (flag.key.as_str(), global.key.as_str(), package.key.as_str()),
        ("paid", "theme", "first")
    );
    assert_eq!(
        lines(&after),
        ["flag paid", "variable theme", "test first", "flag paid"]
    );
    assert_eq!(
        lines(&observed),
        [
            "flag paid rule Application",
            "variable theme variable_default Application",
            "test first answered Application",
            "flag paid rule Application"
        ]
    );
}
