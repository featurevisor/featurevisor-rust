use featurevisor::{
    create_featurevisor, DatafileInput, Evaluation, EvaluationReason, FeaturevisorOptions, LogLevel,
};
use serde_json::json;
use std::sync::{Arc, Mutex};

#[test]
fn unmet_feature_prerequisites_use_the_same_reason_in_evaluations_and_diagnostics() {
    let diagnostics = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&diagnostics);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Content(
            serde_json::from_value(json!({
                "schemaVersion": "2", "revision": "reason", "segments": {},
                "features": {
                    "dependent": {
                        "bucketBy": "userId", "requiredFeatures": ["missing"],
                        "traffic": [{ "key": "all", "segments": "*", "percentage": 100000 }]
                    }
                }
            }))
            .unwrap(),
        )),
        log_level: Some(LogLevel::Debug),
        on_diagnostic: Some(Arc::new(move |diagnostic| {
            observed.lock().unwrap().push(diagnostic.clone());
        })),
        ..Default::default()
    });

    let evaluation = f.evaluate_flag("dependent", None);
    assert_eq!(evaluation.reason, EvaluationReason::ConditionsUnmet);
    assert_eq!(evaluation.enabled, Some(false));
    let wire = serde_json::to_value(&evaluation).unwrap();
    assert_eq!(wire["reason"], "conditions_unmet");
    assert_eq!(wire["conditions"], json!([{ "feature": "missing" }]));
    assert_eq!(
        serde_json::from_value::<Evaluation>(wire.clone()).unwrap(),
        evaluation
    );

    let diagnostics = diagnostics.lock().unwrap();
    let diagnostic = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == "conditions_unmet")
        .expect("unmet prerequisite diagnostic");
    assert_eq!(diagnostic.details["reason"], "conditions_unmet");
    assert_eq!(diagnostic.details["evaluation"], wire);
    assert!(diagnostics
        .iter()
        .all(|diagnostic| diagnostic.code != "required"));
}

#[test]
fn required_is_not_an_evaluation_reason_alias() {
    // A reason no feature evaluation has reads as a package's own, never as a feature's.
    assert_eq!(
        serde_json::from_value::<EvaluationReason>(json!("required")).unwrap(),
        EvaluationReason::Package("required".into())
    );
    assert!(serde_json::from_value::<EvaluationReason>(json!(5)).is_err());
    assert_eq!(
        serde_json::from_value::<EvaluationReason>(json!("conditions_unmet")).unwrap(),
        EvaluationReason::ConditionsUnmet
    );
}
