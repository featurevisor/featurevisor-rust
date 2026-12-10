//! The evaluation contract beyond what conformance/sdk-observations.json pins: `key` on
//! detailed evaluations, the module API's `evaluate` and `read` in every phase, failures as
//! values and panics, observers that evaluate, and sources passed down the call across threads.

use featurevisor::{
    context, create_featurevisor, Context, DatafileInput, Diagnostic, EvaluateOptions, Evaluation,
    EvaluationReason, EvaluationSource, EvaluationType, Featurevisor, FeaturevisorModule,
    FeaturevisorOptions, LogLevel, ModuleApi, ObserveEvaluationOptions, OverrideOptions,
    PackageAnswer, PackageEvaluationRequest, SpawnOptions, VariableValue,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

fn datafile(revision: &str) -> String {
    json!({
        "schemaVersion": "4",
        "revision": revision,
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
            "loop": { "hash": "f5", "bucketBy": "userId", "traffic": [{ "key": "self", "conditions": [{ "feature": "loop" }], "percentage": 100000 }] }
        },
        "variables": {
            "theme": { "type": "string", "defaultValue": "light" },
            "old": { "type": "string", "defaultValue": "x", "deprecated": true }
        },
        "tests": { "first": { "value": revision } }
    })
    .to_string()
}

/// What an observer saw: type, key, reason and source.
type Seen = Arc<Mutex<Vec<(String, String, Value, EvaluationSource)>>>;

type Before = Box<dyn Fn(EvaluateOptions) -> EvaluateOptions + Send + Sync>;
type After = Box<dyn Fn(Evaluation) -> Evaluation + Send + Sync>;
type Observe = Box<dyn Fn(&Evaluation, &ObserveEvaluationOptions<'_>) + Send + Sync>;

/// A module made of closures, for the phases each test needs.
#[derive(Default)]
struct Hooks {
    name: &'static str,
    before: Option<Before>,
    after: Option<After>,
    observe: Option<Observe>,
}

impl FeaturevisorModule for Hooks {
    fn name(&self) -> Option<&str> {
        Some(self.name)
    }

    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        match &self.before {
            Some(before) => before(options),
            None => options,
        }
    }

    fn after_evaluation(&self, evaluation: Evaluation, _: &EvaluateOptions) -> Evaluation {
        match &self.after {
            Some(after) => after(evaluation),
            None => evaluation,
        }
    }

    fn observe_evaluation(&self, evaluation: &Evaluation, options: &ObserveEvaluationOptions<'_>) {
        if let Some(observe) = &self.observe {
            observe(evaluation, options);
        }
    }
}

fn recorder(seen: &Seen) -> Hooks {
    let seen = Arc::clone(seen);
    Hooks {
        name: "recorder",
        observe: Some(Box::new(move |evaluation, options| {
            seen.lock().unwrap().push((
                evaluation.type_name().to_string(),
                evaluation.key.clone(),
                serde_json::to_value(&evaluation.reason).unwrap(),
                options.source,
            ))
        })),
        ..Default::default()
    }
}

struct Capture(Arc<Mutex<Option<ModuleApi>>>);

impl FeaturevisorModule for Capture {
    fn name(&self) -> Option<&str> {
        Some("package")
    }
    fn setup(&self, api: &ModuleApi) {
        *self.0.lock().unwrap() = Some(api.clone());
    }
    fn takes_part_in_evaluations(&self) -> bool {
        false
    }
}

fn setup(modules: Vec<Hooks>) -> (Featurevisor, ModuleApi, Arc<Mutex<Vec<String>>>) {
    let diagnostics = Arc::new(Mutex::new(Vec::new()));
    let reported = Arc::clone(&diagnostics);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile("1"))),
        context: Some(context!("userId" => "user-1")),
        log_level: Some(LogLevel::Error),
        on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
            reported.lock().unwrap().push(diagnostic.code.clone())
        })),
        ..Default::default()
    });
    for module in modules {
        let _added = f.add_module(Arc::new(module)).unwrap();
    }
    let captured = Arc::new(Mutex::new(None));
    let _added = f
        .add_module(Arc::new(Capture(Arc::clone(&captured))))
        .unwrap();
    let api = captured.lock().unwrap().clone().unwrap();
    (f, api, diagnostics)
}

fn count(diagnostics: &Arc<Mutex<Vec<String>>>, code: &str) -> usize {
    diagnostics
        .lock()
        .unwrap()
        .iter()
        .filter(|seen| *seen == code)
        .count()
}

fn request() -> PackageEvaluationRequest {
    PackageEvaluationRequest::new("test", "first")
}

#[test]
fn key_names_the_entry_read_on_every_detailed_evaluation() {
    let (f, _, _) = setup(vec![Hooks {
        name: "redirect",
        before: Some(Box::new(|mut options| {
            if options.evaluation_type == EvaluationType::Flag && options.feature_key == "old" {
                options.feature_key = "paid".into();
            }
            options
        })),
        ..Default::default()
    }]);

    assert_eq!(f.evaluate_flag("paid", None).key, "paid");
    // The feature a module redirected to, as the evaluation's feature key is.
    assert_eq!(f.evaluate_flag("old", None).key, "paid");
    assert_eq!(f.evaluate_variation("plain", None, None).key, "plain");
    assert_eq!(
        f.evaluate_variable("plain", "limit", None, None).key,
        "plain"
    );
    let global = f.evaluate_global_variable("theme", None, None);
    assert_eq!(global.key, "theme");
    assert!(global.feature_key.is_empty());
    let missing = f.evaluate_flag("missing", None);
    assert_eq!(
        (missing.key.as_str(), missing.reason),
        ("missing", EvaluationReason::FeatureNotFound)
    );
    // A child's too, and a detailed evaluation on an instance without modules.
    let child = f.spawn(context!("userId" => "user-2"), Default::default());
    assert_eq!(child.evaluate_flag("paid", None).key, "paid");
    let plain = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile("1"))),
        ..Default::default()
    });
    assert_eq!(
        plain.evaluate_global_variable("theme", None, None).key,
        "theme"
    );
    assert_eq!(
        serde_json::to_value(plain.evaluate_flag("paid", None)).unwrap()["key"],
        "paid"
    );
}

#[test]
fn value_getters_hand_after_evaluation_and_observers_their_key_and_context() {
    let seen: Seen = Arc::default();
    let after = Arc::new(Mutex::new(Vec::new()));
    let contexts = Arc::new(Mutex::new(Vec::new()));
    let (after_seen, context_seen, observed) =
        (Arc::clone(&after), Arc::clone(&contexts), Arc::clone(&seen));
    let (f, _, _) = setup(vec![Hooks {
        name: "region",
        before: Some(Box::new(|mut options| {
            options.context.insert("region".into(), "eu".into());
            options
        })),
        after: Some(Box::new(move |evaluation| {
            after_seen.lock().unwrap().push(evaluation.key.clone());
            evaluation
        })),
        observe: Some(Box::new(move |evaluation, options| {
            context_seen
                .lock()
                .unwrap()
                .push(options.context.get("region").cloned());
            observed.lock().unwrap().push((
                evaluation.type_name().to_string(),
                evaluation.key.clone(),
                serde_json::to_value(&evaluation.reason).unwrap(),
                options.source,
            ));
        })),
    }]);

    assert!(f.is_enabled("paid", None));
    assert_eq!(
        f.get_variation("plain", None, None).as_deref(),
        Some("treatment")
    );
    assert_eq!(
        f.get_variable_integer("plain", "limit", None, None),
        Some(5)
    );
    assert_eq!(
        f.get_global_variable_string("theme", None, None).as_deref(),
        Some("light")
    );

    assert_eq!(*after.lock().unwrap(), ["paid", "plain", "plain", "theme"]);
    let seen: Vec<(String, String)> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(kind, key, _, source)| {
            assert_eq!(*source, EvaluationSource::Application);
            (kind.clone(), key.clone())
        })
        .collect();
    assert_eq!(
        seen,
        [
            ("flag".to_string(), "paid".to_string()),
            ("variation".into(), "plain".into()),
            ("variable".into(), "plain".into()),
            ("variable".into(), "theme".into()),
        ]
    );
    assert!(contexts
        .lock()
        .unwrap()
        .iter()
        .all(|region| region == &Some("eu".into())));
}

#[test]
fn a_module_that_takes_no_part_in_evaluations_does_not_observe() {
    struct Quiet(Arc<AtomicBool>);
    impl FeaturevisorModule for Quiet {
        fn observe_evaluation(&self, _: &Evaluation, _: &ObserveEvaluationOptions<'_>) {
            self.0.store(true, Ordering::SeqCst);
        }
        fn takes_part_in_evaluations(&self) -> bool {
            false
        }
    }
    let observed = Arc::new(AtomicBool::new(false));
    let (f, _, _) = setup(Vec::new());
    let _added = f.add_module(Arc::new(Quiet(Arc::clone(&observed))));
    assert!(f.is_enabled("paid", None));
    assert!(!observed.load(Ordering::SeqCst));
}

#[test]
fn an_observer_that_panics_changes_nothing_and_is_reported_once_per_module_and_revision() {
    let seen: Seen = Arc::default();
    let (f, _, diagnostics) = setup(vec![
        Hooks {
            name: "broken",
            observe: Some(Box::new(|evaluation, _| {
                if evaluation.key == "paid" {
                    panic!("observer failed");
                }
            })),
            ..Default::default()
        },
        recorder(&seen),
    ]);

    assert!(f.is_enabled("paid", None));
    assert!(f.is_enabled("paid", None));
    assert_eq!(
        f.get_global_variable_string("theme", None, None).as_deref(),
        Some("light")
    );
    // The observers after it still see every evaluation.
    let keys: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|seen| seen.1.clone())
        .collect();
    assert_eq!(keys, ["paid", "paid", "theme"]);
    assert_eq!(count(&diagnostics, "module_observer_error"), 1);

    f.set_datafile(DatafileInput::Json(datafile("2")), true);
    assert!(f.is_enabled("paid", None));
    assert_eq!(count(&diagnostics, "module_observer_error"), 2);
}

#[test]
fn an_observer_that_evaluates_starts_a_session_of_its_own() {
    let inner: Arc<Mutex<Option<Featurevisor>>> = Arc::default();
    let reads = Arc::new(Mutex::new(Vec::new()));
    let reading = Arc::new(AtomicBool::new(false));
    let (instance, answers) = (Arc::clone(&inner), Arc::clone(&reads));
    let (f, _, diagnostics) = setup(vec![Hooks {
        name: "reader",
        observe: Some(Box::new(move |evaluation, _| {
            // Once, since the read here is observed too.
            if evaluation.key == "paid" && !reading.swap(true, Ordering::SeqCst) {
                let f = instance.lock().unwrap().clone().unwrap();
                answers
                    .lock()
                    .unwrap()
                    .push(f.evaluate_flag("loop", None).reason);
            }
        })),
        ..Default::default()
    }]);
    *inner.lock().unwrap() = Some(f.clone());

    assert!(f.is_enabled("paid", None));
    // No lock held while observing, and the observer's read of a feature that reads
    // itself fails in its own session, not in the session of the read it observed.
    assert_eq!(*reads.lock().unwrap(), [EvaluationReason::Error]);
    assert_eq!(count(&diagnostics, "evaluation_error"), 1);
    *inner.lock().unwrap() = None;
}

#[test]
fn evaluate_answers_through_every_phase_with_an_evaluation_built_from_the_answer() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::new(Mutex::new(Vec::new()));
    let (before_calls, after_calls, observe_calls, seen) = (
        Arc::clone(&calls),
        Arc::clone(&calls),
        Arc::clone(&calls),
        Arc::clone(&observed),
    );
    let (_f, api, diagnostics) = setup(vec![Hooks {
        name: "phases",
        before: Some(Box::new(move |mut options| {
            let entry = options.entry().map(|entry| entry.kind.clone());
            before_calls
                .lock()
                .unwrap()
                .push(format!("before {entry:?}"));
            options.context.insert("region".into(), "eu".into());
            options
        })),
        after: Some(Box::new(move |mut evaluation| {
            after_calls
                .lock()
                .unwrap()
                .push(format!("after {}", evaluation.type_name()));
            if evaluation.evaluation_type == EvaluationType::Entry {
                evaluation.reason = EvaluationReason::Package("changed".into());
            }
            evaluation
        })),
        observe: Some(Box::new(move |evaluation, options| {
            observe_calls
                .lock()
                .unwrap()
                .push(format!("observe {}", evaluation.type_name()));
            seen.lock().unwrap().push((
                evaluation.clone(),
                options.source,
                options.context.get("plan").cloned(),
            ));
        })),
    }]);
    let readers = HashMap::new();
    let callback_calls = Arc::clone(&calls);

    let evaluation = api.evaluate(
        &request().with_context(context!("plan" => "pro")),
        |scope| {
            callback_calls.lock().unwrap().push("callback".to_string());
            PackageAnswer::new("answered").with_details(json!([
                scope.context().get("region").map(|v| v.to_json()),
                scope.context().get("plan").map(|v| v.to_json()),
                scope.match_conditions(&json!("*"), &readers),
            ]))
        },
    );

    assert_eq!(evaluation.evaluation_type, EvaluationType::Entry);
    assert_eq!(evaluation.key, "first");
    assert_eq!(evaluation.type_name(), "test");
    // What after_evaluation returned, which the package builds its result from.
    assert_eq!(
        evaluation.reason,
        EvaluationReason::Package("changed".into())
    );
    assert_eq!(
        evaluation.details.as_deref(),
        Some(&json!(["eu", "pro", true]))
    );
    assert_eq!(evaluation.error, None);
    assert_eq!(
        *calls.lock().unwrap(),
        [
            "before Some(\"test\")",
            "callback",
            "after test",
            "observe test"
        ]
    );
    let observed = observed.lock().unwrap();
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].0, evaluation);
    assert_eq!(observed[0].1, EvaluationSource::Application);
    assert_eq!(observed[0].2, Some("pro".into()));
    assert_eq!(count(&diagnostics, "evaluation_error"), 0);
    // A reason is written as its text, as JavaScript writes it.
    let written = serde_json::to_value(&evaluation).unwrap();
    assert_eq!(written["reason"], "changed");
    assert_eq!(written["key"], "first");
    assert_eq!(written["details"], json!(["eu", "pro", true]));
    let read: Evaluation = serde_json::from_value(written).unwrap();
    assert_eq!(read.reason, EvaluationReason::Package("changed".into()));
}

#[test]
fn a_failed_condition_fails_the_answer_once_whatever_the_callback_answers() {
    let seen: Seen = Arc::default();
    let (_f, api, diagnostics) = setup(vec![recorder(&seen)]);
    let readers = HashMap::new();
    let mut later = None;

    let evaluation = api.evaluate(&request(), |scope| {
        assert!(!scope.match_conditions(&json!([{ "feature": "loop" }]), &readers));
        // Every condition after a failure fails too, so the callback cannot answer in part.
        later = Some(scope.match_conditions(&json!("*"), &readers));
        PackageAnswer::new("answered")
    });

    assert_eq!(later, Some(false));
    assert_eq!(evaluation.reason, EvaluationReason::Error);
    assert!(
        evaluation.error.as_deref().unwrap().contains("Circular"),
        "{evaluation:?}"
    );
    assert_eq!(evaluation.details, None);
    assert_eq!(count(&diagnostics, "evaluation_error"), 1);
    // The failed dependency is seen through the answer it failed.
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        (seen[0].0.as_str(), seen[0].1.as_str(), &seen[0].2),
        ("test", "first", &json!("error"))
    );
}

#[test]
fn a_failure_in_any_phase_answers_error_and_is_observed() {
    let seen: Seen = Arc::default();
    let fail_in = Arc::new(Mutex::new(""));
    let (before_fail, after_fail) = (Arc::clone(&fail_in), Arc::clone(&fail_in));
    let mut module = recorder(&seen);
    module.before = Some(Box::new(move |options| {
        if *before_fail.lock().unwrap() == "before" {
            panic!("before failed");
        }
        options
    }));
    module.after = Some(Box::new(move |evaluation| {
        if *after_fail.lock().unwrap() == "after" {
            panic!("after failed");
        }
        evaluation
    }));
    let (_f, api, diagnostics) = setup(vec![module]);

    let answers: Vec<(EvaluationReason, Option<String>)> = ["callback", "value", "before", "after"]
        .into_iter()
        .map(|phase| {
            *fail_in.lock().unwrap() = phase;
            let evaluation = api.evaluate(&request(), |_| match phase {
                "callback" => panic!("callback failed"),
                "value" => PackageAnswer::failed("value failed"),
                _ => PackageAnswer::new("answered"),
            });
            (evaluation.reason, evaluation.error)
        })
        .collect();

    assert_eq!(
        answers,
        ["callback", "value", "before", "after"]
            .map(|phase| (EvaluationReason::Error, Some(format!("{phase} failed"))))
    );
    assert_eq!(count(&diagnostics, "evaluation_error"), 4);
    let reasons: Vec<Value> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|seen| seen.2.clone())
        .collect();
    assert_eq!(reasons, vec![json!("error"); 4]);
}

#[test]
fn evaluate_treats_an_answered_error_as_a_failure_so_it_has_an_error_and_no_after_phase() {
    let seen: Seen = Arc::default();
    let after = Arc::new(Mutex::new(Vec::new()));
    let reasons = Arc::clone(&after);
    let mut module = recorder(&seen);
    module.after = Some(Box::new(move |evaluation| {
        reasons.lock().unwrap().push(evaluation.reason.clone());
        evaluation
    }));
    let (_f, api, diagnostics) = setup(vec![module]);

    let evaluation = api.evaluate(&request(), |_| {
        PackageAnswer::new("error").with_details(json!({}))
    });

    assert_eq!(evaluation.reason, EvaluationReason::Error);
    assert!(
        evaluation
            .error
            .as_deref()
            .unwrap()
            .contains("PackageAnswer::failed"),
        "{evaluation:?}"
    );
    assert_eq!(evaluation.details, None);
    assert_eq!(count(&diagnostics, "evaluation_error"), 1);
    assert!(after.lock().unwrap().is_empty());
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!((seen[0].1.as_str(), &seen[0].2), ("first", &json!("error")));
}

#[test]
fn an_answer_of_a_known_reason_is_that_reason() {
    let (_f, api, _) = setup(Vec::new());
    let evaluation = api.evaluate(&request(), |_| PackageAnswer::new("feature_not_found"));
    assert_eq!(evaluation.reason, EvaluationReason::FeatureNotFound);
    assert_eq!(evaluation.reason.as_str(), "feature_not_found");
    let evaluation = api.evaluate(&request(), |_| PackageAnswer::new("answered"));
    assert_eq!(
        evaluation.reason,
        EvaluationReason::Package("answered".into())
    );
    assert_eq!(evaluation.reason.as_str(), "answered");
}

#[test]
fn the_scope_says_when_evaluate_has_failed_and_read_never_does() {
    let (_f, api, _) = setup(Vec::new());
    let readers = HashMap::new();
    let mut states = Vec::new();
    api.evaluate(&request(), |scope| {
        states.push(scope.failed());
        scope.match_conditions(&json!([{ "feature": "loop" }]), &readers);
        states.push(scope.failed());
        PackageAnswer::new("answered")
    });
    let read = api.read(&request(), |scope| {
        scope.match_conditions(&json!([{ "feature": "loop" }]), &readers);
        scope.failed()
    });
    assert_eq!(states, [false, true]);
    assert!(!read);
}

#[test]
fn read_returns_the_callbacks_result_with_no_after_evaluation_and_nothing_observed() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (after_calls, observe_calls) = (Arc::clone(&calls), Arc::clone(&calls));
    let (_f, api, _) = setup(vec![Hooks {
        name: "phases",
        after: Some(Box::new(move |evaluation| {
            after_calls.lock().unwrap().push("after");
            evaluation
        })),
        observe: Some(Box::new(move |_, _| {
            observe_calls.lock().unwrap().push("observe")
        })),
        ..Default::default()
    }]);
    let readers = HashMap::new();

    let result = api.read(
        &PackageEvaluationRequest::new("schema", "signUp").with_context(context!("region" => "eu")),
        |scope| {
            (
                scope.match_conditions(&json!("*"), &readers),
                scope.context().get("region").cloned(),
            )
        },
    );

    assert_eq!(result, (true, Some("eu".into())));
    assert!(calls.lock().unwrap().is_empty());
}

#[test]
fn read_fails_only_the_condition_that_failed() {
    let (_f, api, diagnostics) = setup(Vec::new());
    let readers = HashMap::new();
    let result = api.read(&request(), |scope| {
        [
            scope.match_conditions(&json!([{ "feature": "loop" }]), &readers),
            scope.match_conditions(&json!("*"), &readers),
        ]
    });
    assert_eq!(result, [false, true]);
    assert_eq!(count(&diagnostics, "evaluation_error"), 1);
}

#[test]
fn a_closed_instances_api_answers_from_the_callback_alone() {
    let (f, api, _) = setup(Vec::new());
    drop(f);
    let readers = HashMap::new();
    let evaluation = api.evaluate(&request(), |scope| {
        PackageAnswer::new(if scope.match_conditions(&json!("*"), &readers) {
            "matched"
        } else {
            "unmatched"
        })
    });
    assert_eq!(
        evaluation.reason,
        EvaluationReason::Package("unmatched".into())
    );
    assert_eq!(evaluation.key, "first");
    assert!(!api.read(&request(), |scope| scope
        .match_conditions(&json!("*"), &readers)));
}

#[test]
fn each_thread_passes_its_own_source_down_the_call() {
    let seen: Seen = Arc::default();
    let (f, _, _) = setup(vec![recorder(&seen)]);
    let keys = vec!["paid".to_string()];
    std::thread::scope(|scope| {
        let bulk = scope.spawn(|| {
            for _ in 0..200 {
                f.get_feature_evaluations(None, &keys, None);
                f.get_global_variable_evaluations(None, &["theme".to_string()], None);
            }
        });
        let application = scope.spawn(|| {
            for _ in 0..200 {
                assert!(f.is_enabled("plain", None));
                assert!(f.get_variable("plain", "limit", None, None).is_some());
            }
        });
        bulk.join().unwrap();
        application.join().unwrap();
    });
    // A count kept on the instance would have marked some of plain's reads bulk.
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 800);
    for (_, key, _, source) in seen.iter() {
        let expected = match key.as_str() {
            "paid" | "theme" => EvaluationSource::Bulk,
            _ => EvaluationSource::Application,
        };
        assert_eq!(*source, expected, "{key}");
    }
}

#[test]
fn an_observers_own_read_during_a_bulk_read_is_its_own_application_read() {
    let seen: Seen = Arc::default();
    let instance: Arc<Mutex<Option<Featurevisor>>> = Arc::default();
    let (recorded, reader) = (Arc::clone(&seen), Arc::clone(&instance));
    let (f, _, _) = setup(vec![Hooks {
        name: "reader",
        observe: Some(Box::new(move |evaluation, options| {
            recorded.lock().unwrap().push((
                evaluation.type_name().to_string(),
                evaluation.key.clone(),
                json!(evaluation.reason.as_str()),
                options.source,
            ));
            if options.source == EvaluationSource::Bulk {
                let f = reader.lock().unwrap().clone();
                if let Some(f) = f {
                    f.is_enabled("plain", None);
                }
            }
        })),
        ..Default::default()
    }]);
    *instance.lock().unwrap() = Some(f.clone());

    f.get_feature_evaluations(None, &["paid".to_string()], None);

    let sources: Vec<(String, EvaluationSource)> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|(_, key, _, source)| (key.clone(), *source))
        .collect();
    assert_eq!(
        sources,
        [
            ("paid".to_string(), EvaluationSource::Bulk),
            ("plain".to_string(), EvaluationSource::Application)
        ]
    );
    *instance.lock().unwrap() = None;
}

/// Removes the module named `observer` in its `after_evaluation`, or adds one.
struct Membership {
    instance: Arc<Mutex<Option<Featurevisor>>>,
    add: Option<Arc<dyn FeaturevisorModule>>,
}

impl FeaturevisorModule for Membership {
    fn name(&self) -> Option<&str> {
        Some("membership")
    }

    fn after_evaluation(&self, evaluation: Evaluation, _: &EvaluateOptions) -> Evaluation {
        if let Some(f) = self.instance.lock().unwrap().take() {
            match &self.add {
                Some(module) => {
                    let _added = f.add_module(Arc::clone(module));
                }
                None => f.remove_module("observer"),
            }
        }
        evaluation
    }
}

/// Records what it observes, and when it is closed.
struct Closable(Arc<Mutex<Vec<String>>>);

impl FeaturevisorModule for Closable {
    fn name(&self) -> Option<&str> {
        Some("observer")
    }

    fn observe_evaluation(&self, evaluation: &Evaluation, _: &ObserveEvaluationOptions<'_>) {
        self.0
            .lock()
            .unwrap()
            .push(format!("observe {}", evaluation.type_name()));
    }

    fn close(&self) {
        self.0.lock().unwrap().push("close".into());
    }
}

#[test]
fn the_observe_phase_uses_the_membership_installed_when_it_starts() {
    for package in [false, true] {
        // A module the after phase removes is closed and observes nothing more.
        let (f, api, _) = setup(Vec::new());
        let instance = Arc::new(Mutex::new(None));
        let calls = Arc::new(Mutex::new(Vec::new()));
        let _membership = f.add_module(Arc::new(Membership {
            instance: Arc::clone(&instance),
            add: None,
        }));
        let _observer = f.add_module(Arc::new(Closable(Arc::clone(&calls))));
        *instance.lock().unwrap() = Some(f.clone());
        if package {
            api.evaluate(&request(), |_| PackageAnswer::new("answered"));
        } else {
            assert!(f.is_enabled("paid", None));
        }
        assert_eq!(*calls.lock().unwrap(), ["close"], "package {package}");

        // A module the after phase adds observes the evaluation it joined.
        let (f, api, _) = setup(Vec::new());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let instance = Arc::new(Mutex::new(Some(f.clone())));
        let _membership = f.add_module(Arc::new(Membership {
            instance,
            add: Some(Arc::new(Closable(Arc::clone(&calls)))),
        }));
        if package {
            api.evaluate(&request(), |_| PackageAnswer::new("answered"));
        } else {
            assert!(f.is_enabled("paid", None));
        }
        let expected = if package {
            "observe test"
        } else {
            "observe flag"
        };
        assert_eq!(*calls.lock().unwrap(), [expected], "package {package}");
    }
}

#[test]
fn a_package_evaluation_reads_back_from_json_as_it_was_written() {
    let (f, api, _) = setup(Vec::new());
    let evaluation = api.evaluate(&PackageEvaluationRequest::new("schema", "signUp"), |_| {
        PackageAnswer::new("valid").with_details(json!({ "valid": true }))
    });

    let written = serde_json::to_value(&evaluation).unwrap();
    assert_eq!(
        written,
        json!({ "type": "schema", "key": "signUp", "reason": "valid", "details": { "valid": true } })
    );
    let read: Evaluation = serde_json::from_value(written).unwrap();
    assert_eq!(read, evaluation);
    assert_eq!(read.type_name(), "schema");
    assert_eq!(read.evaluation_type, EvaluationType::Entry);

    // Feature evaluations too, a global variable's with no feature key.
    for evaluation in [
        f.evaluate_flag("paid", None),
        f.evaluate_variable("plain", "limit", None, None),
        f.evaluate_global_variable("theme", None, None),
    ] {
        let read: Evaluation =
            serde_json::from_value(serde_json::to_value(&evaluation).unwrap()).unwrap();
        assert_eq!(read, evaluation);
    }
}

#[test]
fn a_value_getters_diagnostics_name_the_key_of_what_it_read() {
    let keys = Arc::new(Mutex::new(Vec::new()));
    let found = Arc::clone(&keys);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile("1"))),
        log_level: Some(LogLevel::Warn),
        on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
            found.lock().unwrap().push((
                diagnostic.code.clone(),
                diagnostic.details["evaluation"].get("key").cloned(),
            ));
        })),
        ..Default::default()
    });

    f.get_global_variable("old", None, None);
    f.is_enabled("missing", None);

    assert_eq!(
        *keys.lock().unwrap(),
        [
            ("deprecated_variable".to_string(), Some(json!("old"))),
            ("feature_not_found".to_string(), Some(json!("missing")))
        ]
    );
}

#[test]
fn an_observer_can_be_called_in_a_test_of_its_own() {
    let seen: Seen = Arc::default();
    let module = recorder(&seen);
    let (f, _, _) = setup(Vec::new());
    let context = context!("region" => "eu");
    let options = ObserveEvaluationOptions::new(EvaluationSource::Dependency, &context);
    module.observe_evaluation(&f.evaluate_flag("paid", None), &options);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].3, EvaluationSource::Dependency);
}

#[test]
fn a_failed_evaluation_is_named_and_observed_as_a_successful_one_would_be() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&seen);
    let (f, _, _) = setup(vec![Hooks {
        name: "redirect",
        before: Some(Box::new(|mut options| {
            options.context.insert("region".into(), "eu".into());
            if options.feature_key == "old" {
                options.feature_key = "paid".into();
            }
            if options.variable_key.as_deref() == Some("former") {
                options.variable_key = Some("theme".into());
            }
            options
        })),
        // Fails after evaluating, so the evaluation failed in the after phase.
        after: Some(Box::new(|evaluation| {
            if evaluation.key == "paid" || evaluation.key == "theme" {
                panic!("after failed");
            }
            evaluation
        })),
        observe: Some(Box::new(move |evaluation, options| {
            observed.lock().unwrap().push((
                evaluation.key.clone(),
                evaluation.feature_key.clone(),
                evaluation.reason.clone(),
                options.context.get("region").cloned(),
            ));
        })),
    }]);

    let flag = f.evaluate_flag("old", None);
    let global = f.evaluate_global_variable("former", None, None);

    assert_eq!(
        (flag.key.as_str(), flag.feature_key.as_str(), &flag.reason),
        ("paid", "paid", &EvaluationReason::Error)
    );
    assert_eq!(
        (global.key.as_str(), global.variable_key.as_deref()),
        ("theme", Some("theme"))
    );
    assert_eq!(
        *seen.lock().unwrap(),
        [
            (
                "paid".to_string(),
                "paid".to_string(),
                EvaluationReason::Error,
                Some("eu".into())
            ),
            (
                "theme".to_string(),
                String::new(),
                EvaluationReason::Error,
                Some("eu".into())
            )
        ]
    );
}

#[test]
fn a_dependency_read_twice_is_observed_once_whatever_the_context_holds() {
    let seen: Seen = Arc::default();
    let (_f, api, _) = setup(vec![recorder(&seen)]);
    let readers = HashMap::new();
    let mut context = context!("region" => "eu");
    context.insert(
        "ratio".into(),
        featurevisor::AttributeValue::Double(f64::NAN),
    );
    context.insert("zero".into(), featurevisor::AttributeValue::Double(-0.0));
    context.insert(
        "since".into(),
        featurevisor::AttributeValue::Date(
            featurevisor::chrono::DateTime::parse_from_rfc3339("2026-12-09T10:00:00Z").unwrap(),
        ),
    );

    api.evaluate(&request().with_context(context), |scope| {
        scope.match_conditions(&json!([{ "feature": "paid" }]), &readers);
        scope.match_conditions(&json!([{ "feature": "paid" }]), &readers);
        PackageAnswer::new("answered")
    });

    let keys: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|seen| seen.1.clone())
        .collect();
    assert_eq!(keys, ["paid", "first"]);
}

#[test]
fn a_before_phase_that_fails_leaves_none_of_its_changes() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&seen);
    let (f, api, _) = setup(vec![
        Hooks {
            name: "redirect",
            before: Some(Box::new(|mut options| {
                options.context.insert("region".into(), "eu".into());
                if options.feature_key == "paid" {
                    options.feature_key = "plain".into();
                }
                options
            })),
            ..Default::default()
        },
        Hooks {
            name: "broken",
            before: Some(Box::new(|options| {
                if options.feature_key == "plain" || options.entry().is_some() {
                    panic!("before failed");
                }
                options
            })),
            observe: Some(Box::new(move |evaluation, options| {
                observed.lock().unwrap().push((
                    evaluation.key.clone(),
                    options.context.get("region").cloned(),
                ));
            })),
            ..Default::default()
        },
    ]);

    let flag = f.evaluate_flag("paid", None);
    let region = api.read(&request(), |scope| scope.context().get("region").cloned());

    // Named as the application asked, with the context the evaluation began with.
    assert_eq!(
        (flag.key.as_str(), &flag.reason),
        ("paid", &EvaluationReason::Error)
    );
    assert_eq!(*seen.lock().unwrap(), [("paid".to_string(), None)]);
    // A read goes on with the options before the modules, none of the phase applied.
    assert_eq!(region, None);
}

/// A failed variation or variable gives the call's default whatever failed, a module's
/// `after_evaluation`, its `before_evaluation` for a global variable, or the dependency
/// session, and the detailed evaluation carries it with reason `error`.
macro_rules! assert_defaults_on_failure {
    ($reader:expr) => {{
        let reader = $reader;
        let variation_default = OverrideOptions {
            default_variation_value: Some("fallback".into()),
            ..Default::default()
        };
        let variable_default = |value: VariableValue| OverrideOptions {
            default_variable_value: Some(value),
            ..Default::default()
        };
        let none = Context::default();

        let variation = reader.evaluate_variation("plain", Some(&none), Some(&variation_default));
        assert_eq!(variation.reason, EvaluationReason::Error);
        assert_eq!(variation.variation_value.as_deref(), Some("fallback"));
        assert_eq!(
            reader.get_variation("plain", Some(&none), Some(&variation_default)),
            Some("fallback".to_string())
        );
        assert_eq!(reader.get_variation("plain", None, None), None);

        let limit = reader.evaluate_variable(
            "plain",
            "limit",
            Some(&none),
            Some(&variable_default(VariableValue::Integer(3))),
        );
        assert_eq!(limit.reason, EvaluationReason::Error);
        assert_eq!(limit.variable_value, Some(VariableValue::Integer(3)));
        assert_eq!(
            reader.get_variable(
                "plain",
                "limit",
                Some(&none),
                Some(&variable_default(VariableValue::Integer(3)))
            ),
            Some(VariableValue::Integer(3))
        );
        assert_eq!(reader.get_variable("plain", "limit", None, None), None);

        let dark = variable_default(VariableValue::String("dark".into()));
        let theme = reader.evaluate_global_variable("theme", Some(&none), Some(&dark));
        assert_eq!(theme.reason, EvaluationReason::Error);
        assert_eq!(
            theme.variable_value,
            Some(VariableValue::String("dark".into()))
        );
        assert_eq!(
            reader.get_global_variable("theme", Some(&none), Some(&dark)),
            Some(VariableValue::String("dark".into()))
        );
        assert_eq!(reader.get_global_variable("theme", None, None), None);

        // A dependency cycle fails the evaluation that asked for it.
        assert_eq!(
            reader.get_variation("loop", Some(&none), Some(&variation_default)),
            Some("fallback".to_string())
        );
    }};
}

#[test]
fn a_failed_variation_or_variable_gives_the_calls_default_whatever_failed() {
    let failing = || Hooks {
        name: "failing",
        before: Some(Box::new(|options| {
            if options.evaluation_type == EvaluationType::Variable && options.feature_key.is_empty()
            {
                panic!("before failed");
            }
            options
        })),
        after: Some(Box::new(|evaluation| {
            if evaluation.evaluation_type == EvaluationType::Variation || evaluation.key == "plain"
            {
                panic!("after failed");
            }
            evaluation
        })),
        ..Default::default()
    };

    let (f, _api, _diagnostics) = setup(vec![failing()]);
    assert_defaults_on_failure!(f);

    let (f, _api, _diagnostics) = setup(vec![failing()]);
    assert_defaults_on_failure!(f.spawn(Context::default(), SpawnOptions::default()));
}
