use featurevisor::{
    create_featurevisor, DatafileInput, DependencyPurpose, EvaluateOptions, EvaluationDependency,
    EvaluationType, FeaturevisorModule, FeaturevisorOptions, LogLevel, VariableValue,
};
use serde_json::json;
use std::sync::{Arc, Mutex};

type Visits = Arc<Mutex<Vec<(EvaluationDependency, DependencyPurpose)>>>;

/// A requester's fields, compared one by one since `EvaluationDependency` can gain more.
type Requester = (EvaluationType, Option<String>, Option<String>, bool);

fn requester(
    evaluation_type: EvaluationType,
    feature_key: Option<&str>,
    variable_key: Option<&str>,
) -> Requester {
    (
        evaluation_type,
        feature_key.map(String::from),
        variable_key.map(String::from),
        false,
    )
}

fn requesters(visits: &Visits) -> Vec<(Requester, DependencyPurpose)> {
    visits
        .lock()
        .unwrap()
        .iter()
        .map(|(parent, purpose)| {
            (
                (
                    parent.evaluation_type,
                    parent.feature_key.clone(),
                    parent.variable_key.clone(),
                    parent.entry.is_some(),
                ),
                *purpose,
            )
        })
        .collect()
}

struct RequesterModule {
    visits: Visits,
    transform: bool,
}

impl FeaturevisorModule for RequesterModule {
    fn before_evaluation(&self, mut options: EvaluateOptions) -> EvaluateOptions {
        if let Some(parent) = &options.dependency_of {
            self.visits
                .lock()
                .unwrap()
                .push((parent.clone(), options.dependency_purpose.unwrap()));
        } else if self.transform {
            options.feature_key = "subject".into();
        }
        options
    }
}

#[test]
fn internal_flag_checks_keep_the_outer_requester_and_memo_across_selector_sites() {
    let dependency = json!({"feature":"gate"});
    let data = json!({"schemaVersion":"4","revision":"parity","segments":{},"features":{
        "gate":{"bucketBy":"userId","traffic":[{"key":"all","conditions":"*","percentage":100000}]},
        "subject":{"bucketBy":"userId","conditions":[dependency.clone(),dependency.clone()],
            "traffic":[{"key":"all","conditions":dependency,"percentage":100000,"allocation":[{"variation":"on","range":[0,100000]}]}],
            "variations":[{"value":"on"}],"variablesSchema":{"value":{"type":"string","defaultValue":"ok"}}}
    }});
    for transform in [false, true] {
        let visits = Visits::default();
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(data.to_string())),
            log_level: Some(LogLevel::Fatal),
            modules: vec![Arc::new(RequesterModule {
                visits: visits.clone(),
                transform,
            })],
            ..Default::default()
        });
        let key = if transform { "alias" } else { "subject" };
        for _ in 0..2 {
            visits.lock().unwrap().clear();
            assert_eq!(f.get_variation(key, None, None).as_deref(), Some("on"));
            assert_eq!(
                requesters(&visits),
                vec![(
                    requester(EvaluationType::Variation, Some("subject"), None),
                    DependencyPurpose::Condition
                )]
            );
            visits.lock().unwrap().clear();
            assert_eq!(f.get_variable(key, "value", None, None), Some("ok".into()));
            assert_eq!(
                requesters(&visits),
                vec![(
                    requester(EvaluationType::Variable, Some("subject"), Some("value")),
                    DependencyPurpose::Condition
                )]
            );
        }
        f.close();
    }
}

#[test]
fn repeated_invalid_json_leaves_memoize_the_ordinary_getter_null() {
    for feature_source in [false, true] {
        let mut leaf = json!({"variable":"source","operator":"isNull"});
        if feature_source {
            leaf["feature"] = json!("sourceFeature");
        }
        let data = json!({"schemaVersion":"4","revision":"json-errors","segments":{},"features":{
            "sourceFeature":{"bucketBy":"userId","traffic":[{"key":"all","conditions":"*","percentage":100000}],
                "variablesSchema":{"source":{"type":"json","defaultValue":"{oops"}}}
        },"variables":{
            "source":{"type":"json","defaultValue":"{oops"},
            "subject":{"type":"string","defaultValue":"ok","conditions":[leaf.clone(),leaf]}
        }});
        let errors = Arc::new(Mutex::new(Vec::new()));
        let observed = errors.clone();
        let visits = Visits::default();
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(data.to_string())),
            log_level: Some(LogLevel::Error),
            on_diagnostic: Some(Arc::new(move |diagnostic| {
                if diagnostic.message == "getVariable failed" {
                    observed.lock().unwrap().push(diagnostic.clone());
                }
            })),
            modules: vec![Arc::new(RequesterModule {
                visits: visits.clone(),
                transform: false,
            })],
            ..Default::default()
        });
        for attempt in 1..=2 {
            assert_eq!(
                f.get_global_variable("subject", None, None),
                Some("ok".into())
            );
            assert_eq!(errors.lock().unwrap().len(), attempt);
            assert_eq!(
                requesters(&visits),
                vec![
                    (
                        requester(EvaluationType::Variable, None, Some("subject")),
                        DependencyPurpose::Condition
                    );
                    attempt
                ]
            );
        }
        f.close();
    }
}

type Purposes = Arc<Mutex<Vec<Option<DependencyPurpose>>>>;
struct PurposeModule(Purposes);
impl FeaturevisorModule for PurposeModule {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        if options.variable_key.as_deref() == Some("source") {
            self.0.lock().unwrap().push(options.dependency_purpose);
        }
        options
    }
}

#[test]
fn json_string_aliases_decode_once_and_keep_condition_and_composition_memos_separate() {
    for value in ["123", "null", "{\"nested\":true}", "\"quoted\""] {
        let leaf = json!({"variable":"source","operator":"equals","value":value});
        let data = json!({"schemaVersion":"4","revision":"json-aliases","segments":{},"features":{},"variables":{
            "source":{"type":"json","defaultValue":json!(value).to_string()},
            "alias":{"type":"json","compose":"source"},
            "aliasAgain":{"type":"json","compose":"alias"},
            "subject":{"type":"object","conditions":[leaf.clone(),leaf],"compose":[{"key":"first","variable":"source"},{"key":"second","variable":"source"}]}
        }});
        let purposes = Purposes::default();
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(data.to_string())),
            log_level: Some(LogLevel::Fatal),
            modules: vec![Arc::new(PurposeModule(purposes.clone()))],
            ..Default::default()
        });
        for _ in 0..2 {
            purposes.lock().unwrap().clear();
            assert_eq!(
                f.get_global_variable("subject", None, None)
                    .unwrap()
                    .to_json(),
                json!({"first":value,"second":value})
            );
            assert_eq!(
                *purposes.lock().unwrap(),
                vec![
                    Some(DependencyPurpose::Condition),
                    Some(DependencyPurpose::Composition)
                ]
            );
            assert_eq!(
                f.get_global_variable("aliasAgain", None, None),
                Some(VariableValue::from(value))
            );
        }
        f.close();
    }
}
