use featurevisor::{
    context, create_featurevisor, DatafileInput, Diagnostic, EvaluateOptions, Evaluation,
    Featurevisor, FeaturevisorModule, FeaturevisorOptions, LogLevel, OverrideOptions,
    VariableValue,
};
use serde_json::json;
use std::sync::{Arc, Mutex};

struct PartialUpdateBeforeRead(Arc<Mutex<Option<Featurevisor>>>);

struct RootStickyChange(Arc<Mutex<Option<Featurevisor>>>);
impl FeaturevisorModule for RootStickyChange {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        if options.feature_key == "subject" && options.dependency_of.is_none() {
            let f = self.0.lock().unwrap().as_ref().unwrap().clone();
            f.set_sticky_features(
                [(
                    "subject".into(),
                    featurevisor::EvaluatedFeature {
                        enabled: false,
                        variation: None,
                        variables: None,
                    },
                )]
                .into(),
                true,
            );
        }
        options
    }
}

#[test]
fn root_feature_before_hooks_refresh_inherited_sticky_features() {
    let holder = Arc::new(Mutex::new(None));
    let data = json!({"schemaVersion":"4","revision":"root-sticky","segments":{},"features":{
        "subject":{"bucketBy":"id","traffic":[{"key":"all","conditions":"*","percentage":100000}]}}});
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(data.to_string())),
        modules: vec![Arc::new(RootStickyChange(holder.clone()))],
        ..Default::default()
    });
    *holder.lock().unwrap() = Some(f.clone());
    assert!(!f.is_enabled("subject", None));
    holder.lock().unwrap().take();
    f.close();
}

struct GateDefaults;

struct ReplaceAfterSource {
    owner: Arc<Mutex<Option<Featurevisor>>>,
    replacement: serde_json::Value,
}

impl FeaturevisorModule for ReplaceAfterSource {
    fn after_evaluation(&self, evaluation: Evaluation, _: &EvaluateOptions) -> Evaluation {
        if evaluation.variable_key.as_deref() == Some("mutator") {
            let f = self.owner.lock().unwrap().as_ref().unwrap().clone();
            f.set_datafile(DatafileInput::Json(self.replacement.to_string()), true);
            f.set_context(context!("country" => "de", "added" => true), true);
        }
        evaluation
    }
}

#[test]
fn live_sources_keep_the_selected_owner_effective_context_and_fresh_root_recovery() {
    for feature_source in [false, true] {
        let mut source = json!({"variable":"leaf"});
        if feature_source {
            source["feature"] = json!("source");
        }
        let member = |key: &str| {
            let mut value = source.clone();
            value["key"] = json!(key);
            value
        };
        let initial = json!({"schemaVersion":"4","revision":"old","segments":{},
            "features":{"source":{"bucketBy":"id","variablesSchema":{"leaf":{"type":"integer","defaultValue":1}},
                "traffic":[{"key":"all","conditions":"*","percentage":100000}]}},
            "variables":{"leaf":{"type":"integer","defaultValue":1},"mutator":{"type":"boolean","defaultValue":true},
                "context":{"type":"string","conditions":[{"attribute":"country","operator":"equals","value":"nl"},{"attribute":"added","operator":"notExists"}],"defaultValue":"preserved","disabledValue":"changed"},
                "view":{"type":"object","compose":[member("before"),{"key":"mutator","variable":"mutator"},member("after"),member("again"),{"key":"context","variable":"context"}]}}});
        let mut replacement = initial.clone();
        replacement["revision"] = json!("new");
        replacement["variables"]["leaf"]["defaultValue"] = json!(2);
        replacement["features"]["source"]["variablesSchema"]["leaf"]["defaultValue"] = json!(2);
        replacement["variables"]["view"]["compose"] = json!([member("fresh")]);
        let owner = Arc::new(Mutex::new(None));
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(initial.to_string())),
            context: Some(context!("country" => "nl")),
            modules: vec![Arc::new(ReplaceAfterSource {
                owner: owner.clone(),
                replacement,
            })],
            ..Default::default()
        });
        *owner.lock().unwrap() = Some(f.clone());
        assert_eq!(
            f.get_global_variable("view", None, None).unwrap().to_json(),
            json!({"before":1,"mutator":true,"after":2,"again":2,"context":"preserved"})
        );
        assert_eq!(
            f.get_global_variable("view", None, None).unwrap().to_json(),
            json!({"fresh":2})
        );
        assert_eq!(
            f.get_global_variable_string("context", None, None)
                .as_deref(),
            Some("changed")
        );
        owner.lock().unwrap().take();
        f.close();
    }
}

#[test]
fn later_segments_use_new_definitions_while_the_loaded_owner_finishes_its_old_rule() {
    let initial = json!({"schemaVersion":"4","revision":"old","segments":{"s":{"conditions":"*"}},
        "features":{"subject":{"bucketBy":"id","conditions":["s",{"variable":"mutator","operator":"equals","value":true},{"not":["s"]}],
            "traffic":[{"key":"old","conditions":"*","percentage":100000}]}},
        "variables":{"mutator":{"type":"boolean","defaultValue":true}}});
    let mut replacement = initial.clone();
    replacement["revision"] = json!("new");
    replacement["segments"]["s"]["conditions"] = json!([]);
    replacement["features"]["subject"]["conditions"] = json!("*");
    replacement["features"]["subject"]["traffic"][0]["key"] = json!("new");
    let owner = Arc::new(Mutex::new(None));
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(initial.to_string())),
        modules: vec![Arc::new(ReplaceAfterSource {
            owner: owner.clone(),
            replacement,
        })],
        ..Default::default()
    });
    *owner.lock().unwrap() = Some(f.clone());
    let first = f.evaluate_flag("subject", None);
    assert_eq!(first.reason, featurevisor::EvaluationReason::Rule);
    assert_eq!(first.rule_key.as_deref(), Some("old"));
    assert_eq!(first.traffic.unwrap().key, "old");
    assert_eq!(
        f.evaluate_flag("subject", None).rule_key.as_deref(),
        Some("new")
    );
    assert_eq!(f.get_segment("s").unwrap().conditions, json!([]));
    owner.lock().unwrap().take();
    f.close();
}

#[test]
fn segment_depth_counts_terminal_expressions_consistently_and_recovers_after_failure() {
    for terminal in [
        json!("*"),
        json!({"not":[null]}),
        json!({"attribute":"country","operator":"equals","value":"nl"}),
    ] {
        let limit = if terminal.get("attribute").is_some() {
            257
        } else {
            256
        };
        for count in [255, 256, 257, 258] {
            let mut data = json!({"schemaVersion":"4","revision":"terminal","segments":{},"features":{
                "subject":{"bucketBy":"id","conditions":"s0","traffic":[{"key":"all","conditions":"*","percentage":100000}]},
                "safe":{"bucketBy":"id","traffic":[{"key":"all","conditions":"*","percentage":100000}]}}});
            for index in 0..count {
                data["segments"][format!("s{index}")] = json!({"conditions":if index == count - 1 { terminal.clone() } else { json!(format!("s{}",index+1)) }});
            }
            let f = create_featurevisor(FeaturevisorOptions {
                datafile: Some(DatafileInput::Json(data.to_string())),
                context: Some(context!("country" => "nl")),
                ..Default::default()
            });
            let result = f.evaluate_flag("subject", None);
            assert_eq!(
                result.reason,
                if count > limit {
                    featurevisor::EvaluationReason::Error
                } else {
                    featurevisor::EvaluationReason::Rule
                },
                "{terminal}: {count}"
            );
            assert!(f.is_enabled("safe", None));
            f.close();
        }
    }
}

impl FeaturevisorModule for GateDefaults {
    fn before_evaluation(&self, mut options: EvaluateOptions) -> EvaluateOptions {
        options.default_variable_value = Some("module default".into());
        options
    }
}

#[test]
fn nonarray_not_getters_are_safe_and_composed_null_gates_ignore_explicit_defaults() {
    for operand in [
        json!(null),
        json!("missing"),
        json!({}),
        json!(false),
        json!(1),
    ] {
        let data = json!({"schemaVersion":"4","revision":"not","segments":{"s":{"conditions":{"not":operand}}},
            "features":{"direct":{"bucketBy":"id","conditions":{"not":operand},"traffic":[{"key":"all","conditions":"*","percentage":100000}]},
                "segment":{"bucketBy":"id","conditions":"s","traffic":[{"key":"all","conditions":"*","percentage":100000}]}}});
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(data.to_string())),
            ..Default::default()
        });
        assert!(!f.is_enabled("direct", None), "{operand}");
        assert!(!f.is_enabled("segment", None), "{operand}");
        f.close();
    }
    let data = json!({"schemaVersion":"4","revision":"null-gates","segments":{},"features":{},"variables":{
        "gated":{"type":"string","conditions":null,"compose":"neverRead"},
        "disabled":{"type":"string","conditions":null,"compose":"neverRead","disabledValue":"disabled"}}});
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(data.to_string())),
        modules: vec![Arc::new(GateDefaults)],
        ..Default::default()
    });
    let options = OverrideOptions {
        default_variable_value: Some("caller default".into()),
        ..Default::default()
    };
    assert_eq!(
        f.get_global_variable("gated", None, Some(&options)),
        Some(VariableValue::Null)
    );
    assert_eq!(
        f.get_global_variable("disabled", None, Some(&options)),
        Some("disabled".into())
    );
    f.close();
}

impl FeaturevisorModule for PartialUpdateBeforeRead {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        if options.feature_key == "broken" {
            let f = self.0.lock().unwrap().as_ref().unwrap().clone();
            f.set_datafile(
                DatafileInput::Json(
                    json!({"schemaVersion":"4","revision":"partial",
                    "segments":{},"features":{},"variables":{}})
                    .to_string(),
                ),
                false,
            );
            assert_eq!(
                f.get_feature("broken").unwrap().conditions,
                Some(json!({"or":[]}))
            );
        }
        options
    }
}

#[test]
fn cold_retained_entities_share_normalization_across_active_partial_snapshots() {
    let holder = Arc::new(Mutex::new(None));
    let errors = Arc::new(Mutex::new(Vec::new()));
    let observed = errors.clone();
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(
            json!({"schemaVersion":"4","revision":"initial",
            "segments":{},"features":{"broken":{"bucketBy":"id","conditions":"[",
                "traffic":[]}},"variables":{}})
            .to_string(),
        )),
        log_level: Some(LogLevel::Error),
        on_diagnostic: Some(Arc::new(move |d: &Diagnostic| {
            if d.code == "conditions_parse_error" {
                observed.lock().unwrap().push(d.clone());
            }
        })),
        modules: vec![Arc::new(PartialUpdateBeforeRead(holder.clone()))],
        ..Default::default()
    });
    *holder.lock().unwrap() = Some(f.clone());
    assert!(!f.is_enabled("broken", None));
    assert_eq!(errors.lock().unwrap().len(), 1);
    assert!(!f.is_enabled("broken", None));
    assert_eq!(errors.lock().unwrap().len(), 1);
    holder.lock().unwrap().take();
    f.close();
}

struct SourceContext {
    owner: Arc<Mutex<Option<Featurevisor>>>,
    reads: Arc<Mutex<usize>>,
}

impl FeaturevisorModule for SourceContext {
    fn before_evaluation(&self, mut options: EvaluateOptions) -> EvaluateOptions {
        if options.feature_key == "source" {
            *self.reads.lock().unwrap() += 1;
            let f = self.owner.lock().unwrap().as_ref().unwrap().clone();
            options.context = f.get_context(None);
        }
        options
    }

    fn after_evaluation(&self, evaluation: Evaluation, _: &EvaluateOptions) -> Evaluation {
        if evaluation.variable_key.as_deref() == Some("mutator") {
            let f = self.owner.lock().unwrap().as_ref().unwrap().clone();
            f.set_context(context!("country" => "nl"), false);
        }
        evaluation
    }
}

#[test]
fn module_driven_context_state_invalidates_repeated_composed_feature_source_reads() {
    let holder = Arc::new(Mutex::new(None));
    let reads = Arc::new(Mutex::new(0));
    let data = json!({"schemaVersion":"4","revision":"context","segments":{},
        "features":{"source":{"bucketBy":"id","variablesSchema":{"value":{"type":"integer","defaultValue":1}},
            "traffic":[{"key":"all","conditions":"*","percentage":100000,"variableOverrides":{"value":[
                {"conditions":{"attribute":"country","operator":"equals","value":"nl"},"value":2}]}}]}},
        "variables":{"mutator":{"type":"boolean","defaultValue":true},"view":{"type":"object","compose":[
            {"key":"before","feature":"source","variable":"value"},{"key":"mutator","variable":"mutator"},
            {"key":"after","feature":"source","variable":"value"},{"key":"again","feature":"source","variable":"value"}]}}});
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(data.to_string())),
        context: Some(context!("country" => "us")),
        modules: vec![Arc::new(SourceContext {
            owner: holder.clone(),
            reads: reads.clone(),
        })],
        ..Default::default()
    });
    *holder.lock().unwrap() = Some(f.clone());
    assert_eq!(
        f.get_global_variable("view", None, None).unwrap().to_json(),
        json!({"before":1,"mutator":true,"after":2,"again":2})
    );
    assert_eq!(*reads.lock().unwrap(), 2);
    holder.lock().unwrap().take();
    f.close();
}

#[test]
fn composition_keeps_exact_getter_fallbacks_without_outer_defaults() {
    let data = json!({"schemaVersion":"4","revision":"fallbacks","segments":{},
        "features":{"off":{"bucketBy":"id","traffic":[],"disabledVariationValue":"",
            "variablesSchema":{"value":{"type":"string","defaultValue":"wrong","disabledValue":null,"useDefaultWhenDisabled":true}}}},
        "variables":{"zero":{"type":"integer","defaultValue":0},"false":{"type":"boolean","defaultValue":false},
            "empty":{"type":"string","defaultValue":""},"json":{"type":"json","defaultValue":"\"null\""},
            "view":{"type":"object","compose":[{"key":"zero","variable":"zero"},{"key":"false","variable":"false"},
                {"key":"empty","variable":"empty"},{"key":"json","variable":"json"},{"key":"missing","variable":"missing"},
                {"key":"disabled","feature":"off","variable":"value"},{"key":"flag","feature":"off"},
                {"key":"variation","feature":"off","variation":true}]}}});
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(data.to_string())),
        ..Default::default()
    });
    let options = OverrideOptions {
        default_variable_value: Some(VariableValue::from("outer")),
        ..Default::default()
    };
    for _ in 0..2 {
        assert_eq!(
            f.get_global_variable("view", None, Some(&options))
                .unwrap()
                .to_json(),
            json!({"zero":0,"false":false,"empty":"","json":"null","missing":null,"disabled":null,"flag":false,"variation":""})
        );
    }
    f.close();
}
