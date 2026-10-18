use featurevisor::{
    create_featurevisor, AttributeValue, DatafileInput, Diagnostic, EvaluateOptions, Evaluation,
    EvaluationReason, EvaluationType, Featurevisor, FeaturevisorModule, FeaturevisorOptions,
    LogLevel, OverrideOptions, VariableValue,
};
use serde_json::json;
use std::sync::{Arc, Mutex};

struct Trace(Arc<Mutex<Vec<String>>>, bool);

fn label(options: &EvaluateOptions) -> &str {
    if options.feature_key.is_empty() {
        options.variable_key.as_deref().unwrap()
    } else {
        &options.feature_key
    }
}

impl FeaturevisorModule for Trace {
    fn name(&self) -> Option<&str> {
        Some("late")
    }
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        self.0
            .lock()
            .unwrap()
            .push(format!("before:{}", label(&options)));
        options
    }
    fn after_evaluation(
        &self,
        mut evaluation: Evaluation,
        options: &EvaluateOptions,
    ) -> Evaluation {
        self.0
            .lock()
            .unwrap()
            .push(format!("after:{}", label(options)));
        if self.1 && options.feature_key == "gate" {
            evaluation.enabled = Some(false);
        }
        evaluation
    }
}

#[test]
fn module_membership_refreshes_between_phases_for_feature_and_global_roots() {
    for global in [false, true] {
        for disable_gate in [false, true] {
            for removal in [false, true] {
                let trace = Arc::new(Mutex::new(Vec::new()));
                let owner = Arc::new(Mutex::new(None::<Featurevisor>));
                let module = Arc::new(Trace(trace.clone(), disable_gate));
                let f = create_featurevisor(FeaturevisorOptions {
                datafile: Some(DatafileInput::Json(json!({
                    "schemaVersion":"4","revision":"modules","segments":{},
                    "features":{
                        "broken":{"hash":"broken","bucketBy":"userId","conditions":"[broken","traffic":[]},
                        "gate":{"hash":"gate","bucketBy":"userId","traffic":[{"key":"all","conditions":"*","percentage":100000}]},
                        "subject":{"hash":"subject","bucketBy":"userId","conditions":{"or":[{"feature":"broken"},{"feature":"gate"}]},"traffic":[{"key":"all","conditions":"*","percentage":100000}]}
                    },
                    "variables":{"subject":{"hash":"subject","type":"string","defaultValue":"matched","conditions":{"or":[{"feature":"broken"},{"feature":"gate"}]}}}
                }).to_string())),
                log_level: Some(LogLevel::Error),
                on_diagnostic: Some(Arc::new({
                    let owner = owner.clone();
                    let module = module.clone();
                    move |d: &Diagnostic| {
                        if d.code == "conditions_parse_error" {
                            let f = owner.lock().unwrap().as_ref().unwrap().clone();
                            if removal { f.remove_module("late"); }
                            else { f.add_module(module.clone()); }
                        }
                    }
                })),
                ..Default::default()
            });
                *owner.lock().unwrap() = Some(f.clone());
                if removal {
                    f.add_module(module);
                }
                let result = if global {
                    f.evaluate_global_variable("subject", None, None)
                } else {
                    f.evaluate_flag("subject", None)
                };
                if disable_gate && !removal {
                    assert_eq!(result.reason, EvaluationReason::ConditionsUnmet);
                    assert_ne!(result.enabled, Some(true));
                    assert!(result.variable_value.is_none());
                } else if global {
                    assert_eq!(result.variable_value.unwrap().to_json(), json!("matched"));
                } else {
                    assert_eq!(result.enabled, Some(true));
                }
                let expected = if removal {
                    vec!["before:subject", "before:broken"]
                } else {
                    vec!["after:broken", "before:gate", "after:gate", "after:subject"]
                };
                assert_eq!(
                    *trace.lock().unwrap(),
                    expected,
                    "global={global}, removal={removal}"
                );
                f.close();
                owner.lock().unwrap().take();
            }
        }
    }
}

struct RemoveBefore {
    owner: Arc<Mutex<Option<Featurevisor>>>,
    trace: Arc<Mutex<Vec<String>>>,
    second: bool,
}
impl FeaturevisorModule for RemoveBefore {
    fn name(&self) -> Option<&str> {
        Some(if self.second { "second" } else { "first" })
    }
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        self.trace
            .lock()
            .unwrap()
            .push(format!("before:{}", self.name().unwrap()));
        if !self.second {
            self.owner
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .remove_module("second");
        }
        options
    }
    fn after_evaluation(&self, evaluation: Evaluation, _: &EvaluateOptions) -> Evaluation {
        self.trace
            .lock()
            .unwrap()
            .push(format!("after:{}", self.name().unwrap()));
        evaluation
    }
}

struct OptionsBefore;
impl FeaturevisorModule for OptionsBefore {
    fn before_evaluation(&self, mut options: EvaluateOptions) -> EvaluateOptions {
        if options.dependency_of.is_none() {
            options
                .context
                .insert("phase".into(), AttributeValue::from("before"));
            options.default_variable_value = Some(VariableValue::String("changed".into()));
            options.default_variation_value = Some("changed variation".into());
        }
        options
    }
}

struct OptionsAfter {
    transformed: bool,
    global: bool,
    roots: Arc<Mutex<usize>>,
}
impl FeaturevisorModule for OptionsAfter {
    fn after_evaluation(&self, evaluation: Evaluation, options: &EvaluateOptions) -> Evaluation {
        assert_eq!(
            options.context.get("stored"),
            Some(&AttributeValue::from(true))
        );
        assert_eq!(
            options.context.get("country"),
            Some(&AttributeValue::from("nl"))
        );
        if options.dependency_of.is_none() {
            assert_eq!(options.evaluation_type, EvaluationType::Variable);
            assert_eq!(
                options.variable_key.as_deref(),
                Some(if self.global { "subject" } else { "value" })
            );
            assert_eq!(
                options.default_variable_value,
                Some(VariableValue::String(
                    if self.transformed {
                        "changed"
                    } else {
                        "fallback"
                    }
                    .into()
                ))
            );
            assert_eq!(
                options.default_variation_value.as_deref(),
                Some(if self.transformed {
                    "changed variation"
                } else {
                    "variation fallback"
                })
            );
            if self.transformed {
                assert_eq!(
                    options.context.get("phase"),
                    Some(&AttributeValue::from("before"))
                );
            }
            if self.global {
                assert!(evaluation.variable.is_some());
            } else {
                assert!(evaluation.variable_schema.is_some());
            }
            *self.roots.lock().unwrap() += 1;
        } else if let Some(requester) = &options.dependency_of {
            assert_eq!(requester.evaluation_type, EvaluationType::Variable);
            assert_eq!(
                requester.feature_key.as_deref(),
                if self.global { None } else { Some("subject") }
            );
            assert_eq!(
                requester.variable_key.as_deref(),
                Some(if self.global { "subject" } else { "value" })
            );
        }
        evaluation
    }
}

#[test]
fn late_after_options_are_complete_and_preserve_before_changes() {
    for global in [false, true] {
        for transformed in [false, true] {
            let owner = Arc::new(Mutex::new(None::<Featurevisor>));
            let roots = Arc::new(Mutex::new(0));
            let after = Arc::new(OptionsAfter {
                global,
                transformed,
                roots: roots.clone(),
            });
            let f = create_featurevisor(FeaturevisorOptions {
                datafile:Some(DatafileInput::Json(json!({"schemaVersion":"4","revision":"options","segments":{},
                    "features":{
                        "broken":{"bucketBy":"userId","conditions":"[broken","traffic":[]},
                        "gate":{"bucketBy":"userId","traffic":[{"key":"all","conditions":"*","percentage":100000}]},
                        "subject":{"bucketBy":"userId","conditions":{"or":[{"feature":"broken"},{"feature":"gate"}]},
                            "variablesSchema":{"value":{"type":"string","defaultValue":"feature"}},
                            "traffic":[{"key":"all","conditions":"*","percentage":100000}]}
                    },"variables":{"subject":{"type":"string","defaultValue":"global","conditions":{"or":[{"feature":"broken"},{"feature":"gate"}]}}}
                }).to_string())),
                context:Some(featurevisor::context!{"stored"=>true,"country"=>"us"}),
                log_level:Some(LogLevel::Error),
                on_diagnostic:Some(Arc::new({
                    let owner = owner.clone(); let after = after.clone();
                    move |d:&Diagnostic| { if d.code=="conditions_parse_error" {owner.lock().unwrap().as_ref().unwrap().add_module(after.clone());}}
                })),
                ..Default::default()
            });
            *owner.lock().unwrap() = Some(f.clone());
            if transformed {
                f.add_module(Arc::new(OptionsBefore));
            }
            let context = featurevisor::context! {"country"=>"nl","userId"=>"call"};
            let defaults = OverrideOptions {
                default_variable_value: Some(VariableValue::String("fallback".into())),
                default_variation_value: Some("variation fallback".into()),
            };
            let value = if global {
                f.get_global_variable("subject", Some(&context), Some(&defaults))
            } else {
                f.get_variable("subject", "value", Some(&context), Some(&defaults))
            };
            assert_eq!(
                value.unwrap().to_json(),
                json!(if global { "global" } else { "feature" })
            );
            assert_eq!(*roots.lock().unwrap(), 1);
            f.close();
            owner.lock().unwrap().take();
        }
    }
}

#[test]
fn before_phase_keeps_its_starting_membership() {
    let owner = Arc::new(Mutex::new(None));
    let trace = Arc::new(Mutex::new(Vec::new()));
    let f = create_featurevisor(FeaturevisorOptions::default());
    *owner.lock().unwrap() = Some(f.clone());
    for second in [false, true] {
        f.add_module(Arc::new(RemoveBefore {
            owner: owner.clone(),
            trace: trace.clone(),
            second,
        }));
    }
    assert!(!f.is_enabled("missing", None));
    assert_eq!(
        *trace.lock().unwrap(),
        vec!["before:first", "before:second", "after:first"]
    );
    f.close();
    owner.lock().unwrap().take();
}
