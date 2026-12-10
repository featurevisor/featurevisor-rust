use featurevisor::{
    create_featurevisor, AttributeValue, DatafileInput, EvaluateOptions, EvaluationDependency,
    Featurevisor, FeaturevisorChild, FeaturevisorModule, FeaturevisorOptions, SpawnOptions,
    VariableValue,
};
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

fn graph_datafile() -> String {
    json!({
        "schemaVersion": "2", "revision": "session", "segments": {}, "features": {},
        "variables": {
            "leaf": {"type": "boolean", "defaultValue": true},
            "left": {"type": "boolean", "defaultValue": true,
                "conditions": [{"variable": "leaf", "operator": "equals", "value": true}]},
            "right": {"type": "boolean", "defaultValue": true,
                "conditions": [{"variable": "leaf", "operator": "equals", "value": true}]},
            "root": {"type": "boolean", "defaultValue": true, "disabledValue": false,
                "conditions": [
                    {"variable": "left", "operator": "equals", "value": true},
                    {"variable": "right", "operator": "equals", "value": true}
                ]}
        }
    })
    .to_string()
}

type Visit = (String, Option<EvaluationDependency>, Option<String>);

struct SessionModule {
    visits: Arc<Mutex<Vec<Visit>>>,
    transform_context: bool,
    instance: Arc<Mutex<Option<Featurevisor>>>,
    reentered: Arc<AtomicBool>,
}

impl FeaturevisorModule for SessionModule {
    fn before_evaluation(&self, mut options: EvaluateOptions) -> EvaluateOptions {
        let key = options.variable_key.clone().unwrap_or_default();
        if self.transform_context && (key == "left" || key == "right") {
            options
                .context
                .insert("country".to_string(), AttributeValue::String(key.clone()));
        }
        let country = match options.context.get("country") {
            Some(AttributeValue::String(value)) => Some(value.clone()),
            _ => None,
        };
        self.visits
            .lock()
            .unwrap()
            .push((key.clone(), options.dependency_of.clone(), country));
        if key == "leaf" && self.transform_context && !self.reentered.swap(true, Ordering::SeqCst) {
            let instance = self.instance.lock().unwrap().clone().unwrap();
            assert_eq!(
                instance.get_global_variable("leaf", None, None),
                Some(VariableValue::Boolean(true))
            );
        }
        options
    }
}

#[test]
fn diamond_memo_is_request_local_and_marks_immediate_parent() {
    let visits = Arc::new(Mutex::new(Vec::new()));
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(graph_datafile())),
        modules: vec![Arc::new(SessionModule {
            visits: Arc::clone(&visits),
            transform_context: false,
            instance: Arc::new(Mutex::new(None)),
            reentered: Arc::new(AtomicBool::new(false)),
        })],
        ..Default::default()
    });
    assert_eq!(
        f.get_global_variable("root", None, None),
        Some(VariableValue::Boolean(true))
    );
    let first = visits.lock().unwrap().clone();
    assert_eq!(
        first.iter().map(|item| item.0.as_str()).collect::<Vec<_>>(),
        ["root", "left", "leaf", "right", "leaf"]
    );
    assert!(first[0].1.is_none());
    assert_eq!(
        first[2]
            .1
            .as_ref()
            .and_then(|parent| parent.variable_key.as_deref()),
        Some("left")
    );
    assert_eq!(
        f.get_global_variable("root", None, None),
        Some(VariableValue::Boolean(true))
    );
    assert_eq!(visits.lock().unwrap().len(), 10);
}

struct StickyScalingModule {
    visits: Arc<Mutex<Vec<(featurevisor::EvaluationType, String)>>>,
}

impl FeaturevisorModule for StickyScalingModule {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        if options.dependency_of.is_some() {
            self.visits.lock().unwrap().push((
                options.evaluation_type,
                options
                    .variable_key
                    .clone()
                    .unwrap_or_else(|| options.feature_key.clone()),
            ));
        }
        options
    }
}

#[test]
fn large_sticky_handoffs_keep_duplicate_reads_memoized_for_parent_and_child() {
    let datafile = json!({
        "schemaVersion": "2", "revision": "sticky-scale", "segments": {},
        "features": {"gate": {"bucketBy": "userId", "traffic": [
            {"key": "all", "segments": "*", "percentage": 100000}
        ]}},
        "variables": {
            "leaf": {"type": "integer", "defaultValue": 1},
            "root": {"type": "integer", "defaultValue": 1, "disabledValue": 0,
                "conditions": [
                    {"feature":"gate"}, {"feature":"gate"},
                    {"variable": "leaf", "operator": "equals", "value": 1},
                    {"variable": "leaf", "operator": "equals", "value": 1}
                ]}
        }
    });
    for size in [0, 100, 1000, 5000] {
        for kind in ["features", "variables"] {
            for child_scope in [false, true] {
                let visits = Arc::new(Mutex::new(Vec::new()));
                let mut features = featurevisor::StickyFeatures::new();
                let mut variables = featurevisor::StickyVariables::new();
                for index in 0..size {
                    if kind == "features" {
                        features.insert(
                            format!("unrelated{index}"),
                            featurevisor::EvaluatedFeature {
                                enabled: true,
                                variation: None,
                                variables: None,
                            },
                        );
                    } else {
                        variables
                            .insert(format!("unrelated{index}"), VariableValue::Integer(index));
                    }
                }
                let f = create_featurevisor(FeaturevisorOptions {
                    datafile: Some(DatafileInput::Json(datafile.to_string())),
                    sticky_features: if child_scope {
                        None
                    } else {
                        Some(features.clone())
                    },
                    sticky_variables: if child_scope {
                        None
                    } else {
                        Some(variables.clone())
                    },
                    modules: vec![Arc::new(StickyScalingModule {
                        visits: Arc::clone(&visits),
                    })],
                    ..Default::default()
                });
                let mut context = featurevisor::Context::new();
                context.insert("userId".into(), AttributeValue::String("test".into()));
                let child = if child_scope {
                    Some(f.spawn(
                        context.clone(),
                        SpawnOptions {
                            sticky_features: Some(features),
                            sticky_variables: Some(variables),
                        },
                    ))
                } else {
                    None
                };
                let value = if let Some(child) = &child {
                    child.get_global_variable("root", None, None)
                } else {
                    f.get_global_variable("root", Some(&context), None)
                };
                assert_eq!(value, Some(VariableValue::Integer(1)));
                assert_eq!(
                    *visits.lock().unwrap(),
                    vec![
                        (featurevisor::EvaluationType::Flag, "gate".into()),
                        (featurevisor::EvaluationType::Variable, "leaf".into()),
                    ],
                    "size={size} kind={kind} child={child_scope}"
                );
                if let Some(child) = child {
                    child.close();
                }
                f.close();
            }
        }
    }
}

#[test]
fn transformed_contexts_and_reentrant_public_calls_have_separate_scopes() {
    let visits = Arc::new(Mutex::new(Vec::new()));
    let instance = Arc::new(Mutex::new(None));
    let reentered = Arc::new(AtomicBool::new(false));
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(graph_datafile())),
        modules: vec![Arc::new(SessionModule {
            visits: Arc::clone(&visits),
            transform_context: true,
            instance: Arc::clone(&instance),
            reentered: Arc::clone(&reentered),
        })],
        ..Default::default()
    });
    *instance.lock().unwrap() = Some(f.clone());
    assert_eq!(
        f.get_global_variable("root", None, None),
        Some(VariableValue::Boolean(true))
    );
    assert!(reentered.load(Ordering::SeqCst));
    let countries = visits
        .lock()
        .unwrap()
        .iter()
        .filter(|item| item.0 == "leaf")
        .filter_map(|item| item.2.clone())
        .collect::<Vec<_>>();
    assert_eq!(countries, ["left", "right"]);
}

#[test]
fn requirement_path_failure_does_not_become_a_null_match() {
    let datafile = json!({
        "schemaVersion": "2", "revision": "invalid-requirement", "segments": {}, "features": {},
        "variables": {
            "leaf": {"type": "boolean", "defaultValue": true},
            "source": {"type": "boolean", "defaultValue": true,
                "conditions": [{"variable": "leaf", "path": "uncompiled", "operator": "isNull"}]},
            "subject": {"type": "boolean", "defaultValue": true,
                "conditions": [{"variable": "source", "operator": "isNull"}]}
        }
    });
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        ..Default::default()
    });
    assert_eq!(f.get_global_variable("source", None, None), None);
    assert_eq!(
        f.evaluate_global_variable("subject", None, None).reason,
        featurevisor::EvaluationReason::Error
    );
}

struct LiveSetterModule {
    instance: Arc<Mutex<Option<Featurevisor>>>,
    leaf_reads: Arc<Mutex<usize>>,
}

impl FeaturevisorModule for LiveSetterModule {
    fn after_evaluation(
        &self,
        evaluation: featurevisor::Evaluation,
        _options: &EvaluateOptions,
    ) -> featurevisor::Evaluation {
        match evaluation.variable_key.as_deref() {
            Some("leaf") => *self.leaf_reads.lock().unwrap() += 1,
            Some("mutator") => self
                .instance
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .set_sticky_variables(
                    [("leaf".to_string(), VariableValue::Integer(2))].into(),
                    false,
                ),
            _ => {}
        }
        evaluation
    }
}

#[test]
fn live_setter_invalidates_prior_dependency_memo() {
    let datafile = json!({
        "schemaVersion":"2", "revision":"setter", "segments":{}, "features":{},
        "variables": {
            "leaf":{"type":"integer","defaultValue":1},
            "mutator":{"type":"boolean","defaultValue":true},
            "root":{"type":"integer","defaultValue":1,"disabledValue":0,"conditions":[
                {"variable":"leaf","operator":"equals","value":1},
                {"variable":"mutator","operator":"equals","value":true},
                {"variable":"leaf","operator":"equals","value":2}
            ]}
        }
    });
    let instance = Arc::new(Mutex::new(None));
    let reads = Arc::new(Mutex::new(0));
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        modules: vec![Arc::new(LiveSetterModule {
            instance: Arc::clone(&instance),
            leaf_reads: Arc::clone(&reads),
        })],
        ..Default::default()
    });
    *instance.lock().unwrap() = Some(f.clone());
    assert_eq!(
        f.get_global_variable("root", None, None),
        Some(VariableValue::Integer(1))
    );
    assert_eq!(*reads.lock().unwrap(), 2);
}

struct ChildRestoreModule {
    child: Arc<Mutex<Option<FeaturevisorChild>>>,
    reads: Arc<Mutex<usize>>,
}

impl FeaturevisorModule for ChildRestoreModule {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        let child = self.child.lock().unwrap().clone();
        if let Some(child) = child {
            match options.variable_key.as_deref() {
                Some("leaf") => {
                    let mut reads = self.reads.lock().unwrap();
                    *reads += 1;
                    if *reads == 1 {
                        child.set_sticky_variables(
                            [("leaf".to_string(), VariableValue::Integer(2))].into(),
                            false,
                        );
                    }
                }
                Some("restore") => child.set_sticky_variables(
                    [("leaf".to_string(), VariableValue::Integer(1))].into(),
                    true,
                ),
                _ => {}
            }
        }
        options
    }
}

#[test]
fn child_sticky_restoration_does_not_resurrect_prior_memo() {
    let datafile = json!({
        "schemaVersion":"2", "revision":"child", "segments":{}, "features":{},
        "variables": {
            "leaf":{"type":"integer","defaultValue":1},
            "restore":{"type":"integer","defaultValue":1},
            "root":{"type":"integer","defaultValue":1,"disabledValue":0,"conditions":[
                {"variable":"leaf","operator":"equals","value":2},
                {"variable":"restore","operator":"equals","value":1},
                {"variable":"leaf","operator":"equals","value":1}
            ]}
        }
    });
    let child_ref = Arc::new(Mutex::new(None));
    let reads = Arc::new(Mutex::new(0));
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        modules: vec![Arc::new(ChildRestoreModule {
            child: Arc::clone(&child_ref),
            reads: Arc::clone(&reads),
        })],
        ..Default::default()
    });
    let child = f.spawn(
        Default::default(),
        SpawnOptions {
            sticky_variables: Some([("leaf".to_string(), VariableValue::Integer(1))].into()),
            ..Default::default()
        },
    );
    *child_ref.lock().unwrap() = Some(child.clone());
    assert_eq!(
        child.get_global_variable("root", None, None),
        Some(VariableValue::Integer(1))
    );
    assert_eq!(*reads.lock().unwrap(), 2);
}

struct ParentAwareModule(Arc<Mutex<Vec<String>>>);

impl FeaturevisorModule for ParentAwareModule {
    fn after_evaluation(
        &self,
        mut evaluation: featurevisor::Evaluation,
        options: &EvaluateOptions,
    ) -> featurevisor::Evaluation {
        if evaluation.variable_key.as_deref() == Some("leaf") {
            if let Some(parent) = options
                .dependency_of
                .as_ref()
                .and_then(|parent| parent.variable_key.as_deref())
            {
                self.0.lock().unwrap().push(parent.to_string());
                evaluation.variable_value =
                    Some(VariableValue::Integer(if parent == "left" { 1 } else { 2 }));
            }
        }
        evaluation
    }
}

#[test]
fn memo_identity_includes_immediate_requester_for_hooks() {
    let datafile = json!({
        "schemaVersion":"2", "revision":"parent-aware", "segments":{}, "features":{},
        "variables": {
            "leaf":{"type":"integer","defaultValue":0},
            "left":{"type":"integer","defaultValue":1,"conditions":[
                {"variable":"leaf","operator":"equals","value":1},{"variable":"leaf","operator":"equals","value":1}]},
            "right":{"type":"integer","defaultValue":1,"conditions":[
                {"variable":"leaf","operator":"equals","value":2},{"variable":"leaf","operator":"equals","value":2}]},
            "root":{"type":"integer","defaultValue":1,"conditions":[
                {"variable":"left","operator":"equals","value":1},{"variable":"right","operator":"equals","value":1},
                {"variable":"left","operator":"equals","value":1},{"variable":"right","operator":"equals","value":1}]}
        }
    });
    let parents = Arc::new(Mutex::new(Vec::new()));
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        modules: vec![Arc::new(ParentAwareModule(Arc::clone(&parents)))],
        ..Default::default()
    });
    assert_eq!(
        f.get_global_variable("root", None, None),
        Some(VariableValue::Integer(1))
    );
    assert_eq!(*parents.lock().unwrap(), ["left", "right"]);
}

struct OwnedResultModule {
    value: Arc<Mutex<VariableValue>>,
    reads: Arc<Mutex<usize>>,
}

impl FeaturevisorModule for OwnedResultModule {
    fn after_evaluation(
        &self,
        mut evaluation: featurevisor::Evaluation,
        _options: &EvaluateOptions,
    ) -> featurevisor::Evaluation {
        match evaluation.variable_key.as_deref() {
            Some("leaf") => {
                *self.reads.lock().unwrap() += 1;
                evaluation.variable_value = Some(self.value.lock().unwrap().clone());
            }
            Some("mutator") => {
                if let VariableValue::Object(object) = &mut *self.value.lock().unwrap() {
                    if let Some(VariableValue::Object(nested)) = object.get_mut("nested") {
                        nested.insert("value".to_string(), VariableValue::Integer(2));
                    }
                }
            }
            _ => {}
        }
        evaluation
    }
}

#[test]
fn memo_owns_nested_variable_results() {
    let datafile = json!({
        "schemaVersion":"2", "revision":"snapshot", "segments":{}, "features":{},
        "variables": {
            "leaf":{"type":"object","defaultValue":{}},
            "mutator":{"type":"integer","defaultValue":1},
            "root":{"type":"integer","defaultValue":1,"disabledValue":0,"conditions":[
                {"variable":"leaf","path":["nested","value"],"operator":"equals","value":1},
                {"variable":"mutator","operator":"equals","value":1},
                {"variable":"leaf","path":["nested","value"],"operator":"equals","value":1}
            ]}
        }
    });
    let value = Arc::new(Mutex::new(VariableValue::Object(
        [(
            "nested".to_string(),
            VariableValue::Object([("value".to_string(), VariableValue::Integer(1))].into()),
        )]
        .into(),
    )));
    let reads = Arc::new(Mutex::new(0));
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        modules: vec![Arc::new(OwnedResultModule {
            value: Arc::clone(&value),
            reads: Arc::clone(&reads),
        })],
        ..Default::default()
    });
    assert_eq!(
        f.get_global_variable("root", None, None),
        Some(VariableValue::Integer(1))
    );
    assert_eq!(*reads.lock().unwrap(), 1);
}

struct RedirectFeatureModule {
    force_on_redirect: bool,
    ancestor_visits: Option<Arc<AtomicUsize>>,
}

impl FeaturevisorModule for RedirectFeatureModule {
    fn before_evaluation(&self, mut options: EvaluateOptions) -> EvaluateOptions {
        if options.feature_key == "a" {
            if let Some(visits) = &self.ancestor_visits {
                visits.fetch_add(1, Ordering::SeqCst);
            }
        }
        if options.feature_key == "b" {
            options.feature_key = "a".to_string();
            if self.force_on_redirect {
                options.context.insert(
                    "phase".to_string(),
                    AttributeValue::String("forced".to_string()),
                );
            }
        }
        options
    }
}

#[test]
fn original_and_transformed_feature_cycles_return_errors() {
    let self_cycle = json!({
        "schemaVersion":"2", "revision":"self-cycle", "segments":{}, "features":{
            "a":{"bucketBy":"userId","requiredFeatures":[{"not":["a"]}],
                "traffic":[{"key":"all","segments":"*","percentage":100000}]}
        }
    });
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(self_cycle.to_string())),
        ..Default::default()
    });
    assert_eq!(
        f.evaluate_flag("a", None).reason,
        featurevisor::EvaluationReason::Error
    );
    let redirected = json!({
        "schemaVersion":"2", "revision":"redirect-cycle", "segments":{}, "features":{
            "a":{"bucketBy":"userId","requiredFeatures":["b"],
                "traffic":[{"key":"all","segments":"*","percentage":100000}]},
            "b":{"bucketBy":"userId","traffic":[{"key":"all","segments":"*","percentage":100000}]}
        }
    });
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(redirected.to_string())),
        modules: vec![Arc::new(RedirectFeatureModule {
            force_on_redirect: false,
            ancestor_visits: None,
        })],
        ..Default::default()
    });
    assert_eq!(
        f.evaluate_flag("a", None).reason,
        featurevisor::EvaluationReason::Error
    );
}

#[test]
fn transformed_ancestor_only_cycles_on_next_prerequisite() {
    let without_recursion = json!({
        "schemaVersion":"2", "revision":"alias-forced", "segments":{}, "features":{
            "a":{"bucketBy":"userId","requiredFeatures":["b"],
                "force":[{"conditions":{"attribute":"phase","operator":"equals","value":"forced"},"enabled":true}],
                "traffic":[{"key":"all","segments":"*","percentage":100000,"enabled":true}]},
            "b":{"bucketBy":"userId","traffic":[{"key":"all","segments":"*","percentage":100000,"enabled":true}]}
        }
    });
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(without_recursion.to_string())),
        modules: vec![Arc::new(RedirectFeatureModule {
            force_on_redirect: true,
            ancestor_visits: None,
        })],
        ..Default::default()
    });
    let result = f.evaluate_flag("a", None);
    assert_ne!(result.reason, featurevisor::EvaluationReason::Error);
    assert_eq!(result.enabled, Some(true));

    let with_next_prerequisite = json!({
        "schemaVersion":"2", "revision":"alias-next", "segments":{}, "features":{
            "a":{"bucketBy":"userId","requiredFeatures":["b","c"],
                "force":[{"conditions":{"attribute":"phase","operator":"equals","value":"forced"},"enabled":true}],
                "traffic":[{"key":"all","segments":"*","percentage":100000,"enabled":true}]},
            "b":{"bucketBy":"userId","traffic":[{"key":"all","segments":"*","percentage":100000,"enabled":true}]},
            "c":{"bucketBy":"userId","requiredFeatures":["a"],
                "traffic":[{"key":"all","segments":"*","percentage":100000,"enabled":true}]}
        }
    });
    let ancestor_visits = Arc::new(AtomicUsize::new(0));
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(with_next_prerequisite.to_string())),
        modules: vec![Arc::new(RedirectFeatureModule {
            force_on_redirect: true,
            ancestor_visits: Some(Arc::clone(&ancestor_visits)),
        })],
        ..Default::default()
    });
    assert_eq!(
        f.evaluate_flag("a", None).reason,
        featurevisor::EvaluationReason::Error
    );
    assert_eq!(ancestor_visits.load(Ordering::SeqCst), 1);
}

#[test]
fn every_context_is_memoized_whatever_its_values() {
    let datafile = json!({
        "schemaVersion":"2", "revision":"negative-zero", "segments":{}, "features":{},
        "variables": {
            "leaf":{"type":"integer","defaultValue":1},
            "root":{"type":"integer","defaultValue":1,"conditions":[
                {"variable":"leaf","operator":"equals","value":1},
                {"variable":"leaf","operator":"equals","value":1}
            ]}
        }
    });
    // Doubles compare by their bits in the memo, so -0, NaN and infinities, and dates,
    // are remembered as any other value is: the leaf is read once for both conditions.
    for value in [
        AttributeValue::Double(-0.0),
        AttributeValue::Double(f64::NAN),
        AttributeValue::Double(f64::INFINITY),
        AttributeValue::Array(vec![AttributeValue::Double(f64::NAN)]),
        AttributeValue::Date(
            chrono::DateTime::parse_from_rfc3339("2026-12-09T10:00:00+01:00").unwrap(),
        ),
    ] {
        let visits = Arc::new(Mutex::new(Vec::new()));
        let mut context = std::collections::HashMap::new();
        context.insert("value".to_string(), value.clone());
        let f = create_featurevisor(FeaturevisorOptions {
            context: Some(context),
            datafile: Some(DatafileInput::Json(datafile.to_string())),
            modules: vec![Arc::new(SessionModule {
                visits: Arc::clone(&visits),
                transform_context: false,
                instance: Arc::new(Mutex::new(None)),
                reentered: Arc::new(AtomicBool::new(false)),
            })],
            ..Default::default()
        });
        assert_eq!(
            f.get_global_variable("root", None, None),
            Some(VariableValue::Integer(1))
        );
        assert_eq!(visits.lock().unwrap().len(), 2, "{value:?}");
    }
}
