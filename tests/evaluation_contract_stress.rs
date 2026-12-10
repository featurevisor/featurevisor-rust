//! Everything at once on one instance, from several threads: getters, bulk reads, children,
//! the module API's `evaluate` and `read`, modules added and removed with observers that
//! panic, `set_datafile` and `set_context`. A race the parts alone never meet shows here as
//! a panic that escapes, a wrong answer or a read marked with another thread's source.

use featurevisor::{
    context, create_featurevisor, DatafileInput, Diagnostic, EvaluateOptions, Evaluation,
    EvaluationReason, EvaluationSource, FeaturevisorModule, FeaturevisorOptions, LogLevel,
    ModuleApi, ObserveEvaluationOptions, PackageAnswer, PackageEvaluationRequest, SpawnOptions,
    VariableValue,
};
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};

const ROUNDS: usize = 150;

fn datafile(revision: usize) -> String {
    json!({
        "schemaVersion": "4",
        "revision": revision.to_string(),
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
                    "conditions": [{ "feature": "paid" }],
                    "percentage": 100000,
                    "allocation": [{ "variation": "treatment", "range": [0, 100000] }]
                }]
            }
        },
        "variables": { "theme": { "hash": "v1", "type": "string", "defaultValue": "light" } }
    })
    .to_string()
}

/// Checks each observation's source against the thread that read it: the bulk thread's own
/// reads are `Bulk`, and no other thread's ever is.
struct Sources {
    seen: Arc<AtomicUsize>,
    wrong: Arc<Mutex<Vec<String>>>,
}

impl FeaturevisorModule for Sources {
    fn name(&self) -> Option<&str> {
        Some("sources")
    }

    fn observe_evaluation(&self, evaluation: &Evaluation, options: &ObserveEvaluationOptions<'_>) {
        self.seen.fetch_add(1, Ordering::Relaxed);
        let thread = std::thread::current().name().unwrap_or("").to_string();
        let bulk = options.source == EvaluationSource::Bulk;
        let expected = match thread.as_str() {
            "bulk" => bulk || options.source == EvaluationSource::Dependency,
            _ => !bulk,
        };
        if !expected {
            self.wrong.lock().unwrap().push(format!(
                "{thread}: {} {} {:?}",
                evaluation.type_name(),
                evaluation.key,
                options.source
            ));
        }
    }
}

/// A module added and removed while others read, whose observer panics.
struct Flaky;

impl FeaturevisorModule for Flaky {
    fn before_evaluation(&self, mut options: EvaluateOptions) -> EvaluateOptions {
        options.context.insert("flaky".into(), true.into());
        options
    }

    fn after_evaluation(&self, evaluation: Evaluation, _: &EvaluateOptions) -> Evaluation {
        evaluation
    }

    fn observe_evaluation(&self, _: &Evaluation, _: &ObserveEvaluationOptions<'_>) {
        panic!("observer failed");
    }
}

struct Capture(Arc<Mutex<Option<ModuleApi>>>);

impl FeaturevisorModule for Capture {
    fn setup(&self, api: &ModuleApi) {
        *self.0.lock().unwrap() = Some(api.clone());
    }
    fn takes_part_in_evaluations(&self) -> bool {
        false
    }
}

#[test]
fn everything_at_once_on_one_instance() {
    let codes = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
    let reported = Arc::clone(&codes);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile(0))),
        context: Some(context!("userId" => "user-1")),
        log_level: Some(LogLevel::Warn),
        on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
            *reported
                .lock()
                .unwrap()
                .entry(diagnostic.code.clone())
                .or_default() += 1;
        })),
        ..Default::default()
    });
    let (seen, wrong) = (Arc::new(AtomicUsize::new(0)), Arc::default());
    let _sources = f.add_module(Arc::new(Sources {
        seen: Arc::clone(&seen),
        wrong: Arc::clone(&wrong),
    }));
    let captured = Arc::new(Mutex::new(None));
    let _capture = f.add_module(Arc::new(Capture(Arc::clone(&captured))));
    let api = captured.lock().unwrap().take().unwrap();
    let barrier = Barrier::new(7);

    std::thread::scope(|scope| {
        let named = |name: &str| std::thread::Builder::new().name(name.to_string());
        let threads = vec![
            named("getters")
                .spawn_scoped(scope, || {
                    barrier.wait();
                    for _ in 0..ROUNDS {
                        assert!(f.is_enabled("paid", None));
                        assert_eq!(
                            f.get_variation("plain", None, None).as_deref(),
                            Some("treatment")
                        );
                        assert_eq!(
                            f.get_variable("plain", "limit", None, None),
                            Some(VariableValue::Integer(5))
                        );
                        assert_eq!(
                            f.get_global_variable_string("theme", None, None).as_deref(),
                            Some("light")
                        );
                    }
                })
                .unwrap(),
            named("bulk")
                .spawn_scoped(scope, || {
                    barrier.wait();
                    let keys = vec!["paid".to_string(), "plain".to_string()];
                    let child = f.spawn(context!("country" => "nl"), SpawnOptions::default());
                    for _ in 0..ROUNDS {
                        let features = f.get_feature_evaluations(None, &keys, None);
                        assert_eq!(features.len(), 2);
                        let variables =
                            f.get_global_variable_evaluations(None, &["theme".into()], None);
                        assert_eq!(variables.len(), 1);
                        assert_eq!(child.get_feature_evaluations(None, &keys, None).len(), 2);
                    }
                    child.close();
                })
                .unwrap(),
            named("children")
                .spawn_scoped(scope, || {
                    barrier.wait();
                    for round in 0..ROUNDS {
                        let child = f.spawn(context!("round" => round), SpawnOptions::default());
                        child.set_context(context!("country" => "de"), false);
                        assert!(child.is_enabled("paid", None));
                        assert_eq!(
                            child.get_variation("plain", None, None).as_deref(),
                            Some("treatment")
                        );
                        child.close();
                    }
                })
                .unwrap(),
            named("packages")
                .spawn_scoped(scope, || {
                    barrier.wait();
                    let readers = HashMap::new();
                    let request = PackageEvaluationRequest::new("test", "first");
                    let conditions = json!([{ "feature": "paid" }]);
                    for _ in 0..ROUNDS {
                        let evaluation = api.evaluate(&request, |scope| {
                            PackageAnswer::new(if scope.match_conditions(&conditions, &readers) {
                                "matched"
                            } else {
                                "unmatched"
                            })
                        });
                        assert_eq!(
                            evaluation.reason,
                            EvaluationReason::Package("matched".into())
                        );
                        assert!(api.read(&request, |scope| scope
                            .match_conditions(&conditions, &readers)));
                    }
                })
                .unwrap(),
            named("modules")
                .spawn_scoped(scope, || {
                    barrier.wait();
                    for _ in 0..ROUNDS {
                        if let Some(remove) = f.add_module(Arc::new(Flaky)) {
                            assert!(f.is_enabled("paid", None));
                            remove();
                        }
                    }
                })
                .unwrap(),
            named("datafiles")
                .spawn_scoped(scope, || {
                    barrier.wait();
                    for revision in 1..=ROUNDS {
                        assert!(f.set_datafile(
                            DatafileInput::Json(datafile(revision)),
                            revision % 2 == 0
                        ));
                    }
                })
                .unwrap(),
            named("contexts")
                .spawn_scoped(scope, || {
                    barrier.wait();
                    for round in 0..ROUNDS {
                        f.set_context(context!(format!("key{round}") => round), false);
                        if round % 25 == 0 {
                            f.set_context(context!("userId" => "user-1"), true);
                        }
                    }
                })
                .unwrap(),
        ];
        for thread in threads {
            thread.join().unwrap();
        }
    });

    assert!(
        wrong.lock().unwrap().is_empty(),
        "{:?}",
        wrong.lock().unwrap()
    );
    assert!(seen.load(Ordering::Relaxed) > 0);
    let codes = codes.lock().unwrap();
    // Nothing failed but the observers that panic.
    assert!(
        codes.keys().all(|code| code == "module_observer_error"),
        "{codes:?}"
    );
    assert_eq!(f.get_revision(), ROUNDS.to_string());
}
