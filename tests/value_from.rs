//! Comparisons that read their other side through `valueFrom`, beside what the
//! conformance fixtures pin: the dependency memo, threads and the typed leaves.

use featurevisor::{
    context, create_featurevisor, ConditionReader, DatafileInput, EvaluateOptions, EvaluationType,
    FeaturevisorModule, FeaturevisorOptions, MatchConditionsOptions, ModuleApi, PlainCondition,
    VariableCondition,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Counts the reads of a variable made as a dependency of another evaluation.
struct Reads(Arc<AtomicUsize>);

impl FeaturevisorModule for Reads {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        if options.evaluation_type == EvaluationType::Variable
            && options.variable_key.as_deref() == Some("threshold")
            && options.dependency_of.is_some()
        {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
        options
    }
}

#[test]
fn a_variable_with_no_value_is_read_once_per_evaluation() {
    let reads = Arc::new(AtomicUsize::new(0));
    let compared = |from: Value| {
        json!([
            {"attribute": "a", "operator": "notEquals", "valueFrom": from},
            {"attribute": "b", "operator": "notEquals", "valueFrom": from}
        ])
    };
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(
            json!({
                "schemaVersion": "4", "revision": "1", "segments": {},
                "features": {
                    // Disabled, and its variable has no disabledValue, so it has no value.
                    "banner": {"bucketBy": "userId", "traffic": [{"key": "off", "conditions": "*", "percentage": 0}],
                        "variablesSchema": {"threshold": {"type": "integer", "defaultValue": 10}}},
                    "feature": {"bucketBy": "userId", "traffic": [{"key": "rule", "percentage": 100000,
                        "conditions": compared(json!({"feature": "banner", "variable": "threshold"}))}]},
                    "global": {"bucketBy": "userId", "traffic": [{"key": "rule", "percentage": 100000,
                        "conditions": compared(json!({"variable": "threshold"}))}]}
                },
                // Its conditions are unmet and it has no defaultValue, so it has no value either.
                "variables": {"threshold": {"type": "integer", "conditions": {"attribute": "never", "operator": "exists"}}}
            })
            .to_string(),
        )),
        modules: vec![Arc::new(Reads(Arc::clone(&reads)))],
        ..Default::default()
    });
    for key in ["feature", "global"] {
        reads.store(0, Ordering::SeqCst);
        // Both comparisons read nothing on the other side, so each notEquals matches.
        assert!(f.is_enabled(
            key,
            Some(&context!("userId" => "user-1", "a" => 1, "b" => 2))
        ));
        assert_eq!(reads.load(Ordering::SeqCst), 1, "{key}");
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
}

#[test]
fn threads_matching_at_once_each_read_their_own_readers() {
    let api = Arc::new(Mutex::new(None));
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(
            json!({
                "schemaVersion": "4", "revision": "1", "segments": {}, "features": {},
                "variables": {"maxGuests": {"type": "integer", "defaultValue": 4}}
            })
            .to_string(),
        )),
        modules: vec![Arc::new(Capture(Arc::clone(&api)))],
        ..Default::default()
    });
    let api = api.lock().unwrap().clone().unwrap();
    let wrong = Arc::new(AtomicUsize::new(0));
    let threads: Vec<_> = (0..8)
        .map(|thread| {
            let (api, wrong) = (api.clone(), Arc::clone(&wrong));
            std::thread::spawn(move || {
                for round in 0..200 {
                    let guests = thread * 1000 + round;
                    let reader: ConditionReader = Arc::new(move |path: &str| match path {
                        "guests" => Some(json!(guests)),
                        "nothing" => None,
                        _ => Some(Value::Null),
                    });
                    let readers = HashMap::from([("input".to_string(), reader)]);
                    // A literal of its own in every leaf, for every thread and round. A
                    // missing left side matches nothing, a missing other side notEquals.
                    let conditions = json!([
                        {"input": "guests", "operator": "equals", "value": guests},
                        {"attribute": "guests", "operator": "equals", "valueFrom": {"input": "guests"}},
                        {"variable": "maxGuests", "operator": "lessThan", "valueFrom": {"input": "guests"}},
                        {"not": [{"input": "nothing", "operator": "notEquals", "valueFrom": {"attribute": "guests"}}]},
                        {"input": "guests", "operator": "notEquals", "valueFrom": {"attribute": "absent"}}
                    ]);
                    let as_text = json!(conditions.to_string());
                    let context = context!("guests" => guests);
                    let options = MatchConditionsOptions {
                        kind: Some("schema".into()),
                        key: Some(format!("entry{thread}")),
                        readers: readers.clone(),
                    };
                    for (conditions, expected) in [(&conditions, guests > 4), (&as_text, guests > 4)] {
                        if api.match_conditions(conditions, Some(&context), &options) != expected {
                            wrong.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    let mut other = context.clone();
                    other.insert("guests".into(), (guests + 1).into());
                    if api.match_conditions(&conditions, Some(&other), &options) {
                        wrong.fetch_add(1, Ordering::SeqCst);
                    }
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(wrong.load(Ordering::SeqCst), 0);
    f.close();
}

#[test]
fn typed_leaves_carry_value_from_as_written() {
    for source in [
        json!({"attribute": "billingCountry"}),
        json!({"variable": "threshold", "path": ["eu"]}),
        json!({"feature": "freeShipping", "variable": "threshold"}),
        json!({"input": "total"}),
    ] {
        let plain = json!({"attribute": "cart", "operator": "lessThan", "valueFrom": source});
        let condition: PlainCondition = serde_json::from_value(plain.clone()).unwrap();
        assert_eq!(condition.value_from.as_ref(), Some(&source));
        assert_eq!(condition.value, None);
        assert_eq!(serde_json::to_value(&condition).unwrap(), plain);
        let variable = json!({"variable": "max", "operator": "lessThan", "valueFrom": source});
        let condition: VariableCondition = serde_json::from_value(variable.clone()).unwrap();
        assert_eq!(condition.value_from.as_ref(), Some(&source));
        assert_eq!(serde_json::to_value(&condition).unwrap(), variable);
    }
    let literal = json!({"attribute": "country", "operator": "equals", "value": "nl"});
    let condition: PlainCondition = serde_json::from_value(literal.clone()).unwrap();
    assert_eq!(condition.value_from, None);
    assert_eq!(serde_json::to_value(&condition).unwrap(), literal);
}
