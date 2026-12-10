//! The evaluation contract's later rules, and what the other ports taught, held in Rust: a
//! failure while evaluating, a dependency for each evaluation that reads it, failures in
//! nested evaluations, diagnostics every subscriber gets, the observe phase's membership,
//! evaluations written as JavaScript writes them, and state shared between threads.

use featurevisor::{
    context, create_featurevisor, ConfigureBucketKeyOptions, DatafileInput, Diagnostic,
    EvaluateOptions, Evaluation, EvaluationReason, Featurevisor, FeaturevisorModule,
    FeaturevisorOptions, LogLevel, ObserveEvaluationOptions, OverrideOptions, VariableValue,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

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
