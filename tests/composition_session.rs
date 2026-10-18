use featurevisor::{
    context, create_featurevisor, DatafileInput, DependencyPurpose, EvaluateOptions, Evaluation,
    EvaluationReason, Featurevisor, FeaturevisorModule, FeaturevisorOptions, OverrideOptions,
    SpawnOptions, VariableValue,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

type Trace = Arc<Mutex<Vec<(String, String, Option<DependencyPurpose>)>>>;

#[test]
fn invalid_composed_dependencies_abort_the_whole_result_and_sessions_recover() {
    for key in ["__proto__", "constructor", "prototype"] {
        let mut data = datafile();
        data["variables"]["broken"] =
            json!({"type":"object","compose":[{"key":key,"variable":"source"}]});
        data["variables"]["outer"] = json!({"type":"object","compose":[{"key":"good","variable":"source"},{"key":"broken","variable":"broken"}]});
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(data.to_string())),
            ..Default::default()
        });
        for _ in 0..2 {
            assert_eq!(
                f.evaluate_global_variable("outer", None, None).reason,
                EvaluationReason::Error
            );
            assert_eq!(f.get_global_variable("outer", None, None), None);
        }
        assert!(f.get_global_variable("source", None, None).is_some());
        f.close();
    }
}

#[test]
fn failed_composed_gates_and_explicit_null_feature_defaults_do_not_inherit_outer_defaults() {
    let mut data = datafile();
    data["variables"]["screen"]["conditions"] = json!([]);
    data["features"]["disabled"] = json!({"bucketBy":"userId","traffic":[],"variablesSchema":{"value":{"type":"string","defaultValue":"default","disabledValue":null,"useDefaultWhenDisabled":true}}});
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(data.to_string())),
        ..Default::default()
    });
    let options = OverrideOptions {
        default_variable_value: Some("outer".into()),
        ..Default::default()
    };
    assert_eq!(
        f.get_global_variable("screen", None, Some(&options)),
        Some(VariableValue::Null)
    );
    assert_eq!(
        f.evaluate_global_variable("screen", None, Some(&options))
            .variable_value,
        Some(VariableValue::Null)
    );
    assert_eq!(
        f.get_variable("disabled", "value", None, Some(&options)),
        Some(VariableValue::Null)
    );
    f.close();
}
struct TraceModule(Trace);
impl FeaturevisorModule for TraceModule {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        let key = options
            .variable_key
            .clone()
            .unwrap_or_else(|| options.feature_key.clone());
        let parent = options
            .dependency_of
            .as_ref()
            .and_then(|d| d.variable_key.clone().or_else(|| d.feature_key.clone()))
            .unwrap_or_default();
        self.0
            .lock()
            .unwrap()
            .push((key, parent, options.dependency_purpose));
        options
    }
    fn after_evaluation(&self, evaluation: Evaluation, options: &EvaluateOptions) -> Evaluation {
        if options.dependency_of.is_some() {
            assert!(options.dependency_purpose.is_some());
        }
        evaluation
    }
}

fn datafile() -> Value {
    json!({"schemaVersion":"4","revision":"composition-session","segments":{},"features":{},"variables":{
        "source":{"type":"object","defaultValue":{"limit":1,"values":[1,2]}},
        "alias":{"type":"object","compose":"source"},
        "screen":{"type":"object","conditions":{"variable":"source","path":["limit"],"operator":"equals","value":1},"compose":[{"key":"one","variable":"source"},{"key":"two","variable":"source"},{"key":"alias","variable":"alias"}],"overrideProgram":[{"key":"local","conditions":{"attribute":"country","operator":"equals","value":"nl"},"operations":[{"op":"set","path":["one","limit"],"value":2}],"onMatch":1,"onMiss":1}]}
    }})
}

#[test]
fn memo_separates_condition_composition_and_immediate_requesters_and_resets_each_call() {
    let trace = Trace::default();
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile().to_string())),
        modules: vec![Arc::new(TraceModule(Arc::clone(&trace)))],
        ..Default::default()
    });
    for _ in 0..2 {
        trace.lock().unwrap().clear();
        let mut value = f
            .get_global_variable("screen", Some(&context!("country"=>"nl")), None)
            .unwrap();
        let expected = json!({"one":{"limit":2,"values":[1,2]},"two":{"limit":1,"values":[1,2]},"alias":{"limit":1,"values":[1,2]}});
        assert_eq!(value.to_json(), expected);
        assert_eq!(
            *trace.lock().unwrap(),
            vec![
                ("screen".into(), "".into(), None),
                (
                    "source".into(),
                    "screen".into(),
                    Some(DependencyPurpose::Condition)
                ),
                (
                    "source".into(),
                    "screen".into(),
                    Some(DependencyPurpose::Composition)
                ),
                (
                    "alias".into(),
                    "screen".into(),
                    Some(DependencyPurpose::Composition)
                ),
                (
                    "source".into(),
                    "alias".into(),
                    Some(DependencyPurpose::Composition)
                ),
            ]
        );
        if let VariableValue::Object(object) = &mut value {
            object.insert("one".into(), VariableValue::Null);
        }
        assert_eq!(
            f.get_global_variable("source", None, None)
                .unwrap()
                .to_json(),
            json!({"limit":1,"values":[1,2]})
        );
    }
    f.close();
}

#[test]
fn composition_uses_child_context_and_sticky_maps_without_inheriting_outer_defaults() {
    let mut data = datafile();
    data["variables"]["child"] = json!({"type":"object","compose":[{"key":"value","variable":"missing"},{"key":"source","variable":"source"}]});
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(data.to_string())),
        context: Some(context!("country"=>"us")),
        ..Default::default()
    });
    let child = f.spawn(
        context!("country"=>"nl"),
        SpawnOptions {
            sticky_variables: Some(
                [(
                    "source".into(),
                    VariableValue::from_json(json!({"limit":1,"values":[]})),
                )]
                .into_iter()
                .collect(),
            ),
            ..Default::default()
        },
    );
    let options = OverrideOptions {
        default_variable_value: Some("outer".into()),
        ..Default::default()
    };
    assert_eq!(
        child
            .get_global_variable("child", None, Some(&options))
            .unwrap()
            .to_json(),
        json!({"value":null,"source":{"limit":1,"values":[]}})
    );
    let value = child
        .get_global_variable("screen", None, None)
        .unwrap()
        .to_json();
    assert_eq!(value["one"]["limit"], 2);
    assert_eq!(value["two"]["limit"], 1);
    assert_eq!(
        f.get_global_variable("screen", None, None)
            .unwrap()
            .to_json()["one"]["limit"],
        1
    );
    child.set_sticky_variables(
        [("screen".into(), VariableValue::Null)]
            .into_iter()
            .collect(),
        false,
    );
    assert_eq!(
        child.evaluate_global_variable("screen", None, None).reason,
        EvaluationReason::Sticky
    );
    assert_eq!(
        child.get_global_variable("screen", None, None),
        Some(VariableValue::Null)
    );
    child.close();
    f.close();
}

struct ChangeState(Arc<Mutex<Option<Featurevisor>>>);
impl FeaturevisorModule for ChangeState {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        if options.variable_key.as_deref() == Some("switch") {
            let f = self.0.lock().unwrap().as_ref().unwrap().clone();
            f.set_sticky_variables(
                [(
                    "source".into(),
                    VariableValue::from_json(json!({"limit":9})),
                )]
                .into_iter()
                .collect(),
                false,
            );
        }
        options
    }
}

#[test]
fn eager_sources_run_before_replacement_and_live_state_invalidates_later_memo_reads() {
    let holder = Arc::new(Mutex::new(None));
    let trace = Trace::default();
    let mut data = datafile();
    data["variables"]["switch"] = json!({"type":"boolean","defaultValue":true});
    data["variables"]["screen"] = json!({"type":"object","compose":[{"key":"before","variable":"source"},{"key":"switch","variable":"switch"},{"key":"after","variable":"source"},{"key":"again","variable":"source"}]});
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(data.to_string())),
        modules: vec![
            Arc::new(ChangeState(Arc::clone(&holder))),
            Arc::new(TraceModule(Arc::clone(&trace))),
        ],
        ..Default::default()
    });
    *holder.lock().unwrap() = Some(f.clone());
    let value = f
        .get_global_variable("screen", None, None)
        .unwrap()
        .to_json();
    assert_eq!(value["before"]["limit"], 1);
    assert_eq!(value["after"]["limit"], 9);
    assert_eq!(value["again"]["limit"], 9);
    assert_eq!(
        trace
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _, purpose)| key == "source"
                && *purpose == Some(DependencyPurpose::Composition))
            .count(),
        2
    );
    assert_eq!(value["switch"], true);
    // A whole replacement still consumes every source before running the program.
    data["variables"]["screen"]["overrideProgram"] = json!([{"key":"reset","conditions":"*","operations":[{"op":"set","path":[],"value":{"done":true}}],"onMatch":1,"onMiss":1}]);
    f.set_datafile(DatafileInput::Json(data.to_string()), true);
    f.set_sticky_variables(Default::default(), true);
    assert_eq!(
        f.get_global_variable("screen", None, None)
            .unwrap()
            .to_json(),
        json!({"done":true})
    );
    assert_eq!(
        f.get_global_variable("source", None, None)
            .unwrap()
            .to_json(),
        json!({"limit":9})
    );
    holder.lock().unwrap().take();
    f.close();
}
