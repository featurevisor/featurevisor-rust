use featurevisor::{
    create_featurevisor, ConfigureBucketValueOptions, Context, DatafileContent, DatafileInput,
    EvaluationReason, FeaturevisorModule, FeaturevisorOptions, LogLevel,
};
use serde_json::json;
use std::sync::{Arc, Mutex};

struct FixedBucket(u32);

impl FeaturevisorModule for FixedBucket {
    fn bucket_value(&self, _: ConfigureBucketValueOptions) -> u32 {
        self.0
    }
}

#[test]
fn legacy_feature_ranges_are_ignored() {
    for ranges in [
        json!([[0, 10000]]),
        json!([[0, 100000]]),
        json!([]),
        json!(null),
        json!({"removed": true}),
        json!("ignored"),
    ] {
        for percentage in [0, 25000, 50000, 100000] {
            let datafile: DatafileContent = serde_json::from_value(json!({
                "schemaVersion": "2", "revision": "legacy", "segments": {},
                "features": {"experiment": {
                    "bucketBy": "userId", "ranges": ranges,
                    "variations": [{"value": "a"}, {"value": "b"}],
                    "traffic": [{"key": "all", "segments": "*", "percentage": percentage,
                        "allocation": [{"variation": "a", "range": [0, 50000]},
                            {"variation": "b", "range": [50000, 100000]}]}]
                }}
            }))
            .unwrap();
            assert!(serde_json::to_value(&datafile.features["experiment"])
                .unwrap()
                .get("ranges")
                .is_none());
            for bucket in [10000, 40000, 60000] {
                let diagnostics = Arc::new(Mutex::new(Vec::new()));
                let observed = Arc::clone(&diagnostics);
                let sdk = create_featurevisor(FeaturevisorOptions {
                    datafile: Some(DatafileInput::Content(datafile.clone())),
                    log_level: Some(LogLevel::Warn),
                    on_diagnostic: Some(Arc::new(move |diagnostic| {
                        observed.lock().unwrap().push(diagnostic.clone())
                    })),
                    modules: vec![Arc::new(FixedBucket(bucket))],
                    ..Default::default()
                });
                let context: Context = [("userId".to_string(), "123".into())].into();
                let enabled = percentage > 0 && bucket <= percentage;
                let evaluation = sdk.evaluate_flag("experiment", Some(&context));
                assert_eq!(
                    evaluation.enabled,
                    Some(enabled),
                    "{ranges}, {percentage}, {bucket}"
                );
                assert_eq!(
                    evaluation.reason,
                    if enabled || percentage == 0 {
                        EvaluationReason::Rule
                    } else {
                        EvaluationReason::NoMatch
                    }
                );
                assert_eq!(
                    sdk.get_variation("experiment", Some(&context), None)
                        .as_deref(),
                    if enabled {
                        Some(if bucket < 50000 { "a" } else { "b" })
                    } else {
                        None
                    }
                );
                sdk.close();
                assert!(
                    diagnostics.lock().unwrap().is_empty(),
                    "Ignored ranges must not cause warnings or errors"
                );
            }
        }
    }
}

#[test]
fn required_features_mutual_exclusion_with_normal_hashing() {
    let datafile = json!({
        "schemaVersion": "2", "revision": "requirements", "segments": {},
        "features": {
            "allocation": {"bucketBy": "userId", "variations": [{"value": "a"}, {"value": "b"}, {"value": "holdout"}],
                "traffic": [{"key": "all", "segments": "*", "percentage": 100000,
                    "allocation": [{"variation": "a", "range": [0, 40000]}, {"variation": "b", "range": [40000, 80000]}, {"variation": "holdout", "range": [80000, 100000]}]}]},
            "experimentA": {"bucketBy": "userId", "requiredFeatures": [{"feature": "allocation", "variation": "a"}],
                "traffic": [{"key": "all", "segments": "*", "percentage": 100000}]},
            "experimentB": {"bucketBy": "userId", "requiredFeatures": [{"feature": "allocation", "variation": "b"}],
                "traffic": [{"key": "all", "segments": "*", "percentage": 100000}]},
            "primary": {"bucketBy": "userId", "traffic": [{"key": "all", "segments": "*", "percentage": 50000}]},
            "secondary": {"bucketBy": "userId", "requiredFeatures": [{"feature": "primary", "enabled": false}],
                "traffic": [{"key": "all", "segments": "*", "percentage": 100000}]}
        }
    });
    let sdk = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        ..Default::default()
    });
    let mut a_count = 0;
    let mut b_count = 0;
    let mut holdout_count = 0;
    let mut primary_count = 0;
    for user in 0..20000 {
        let context: Context = [("userId".to_string(), format!("user-{user}").into())].into();
        let a = sdk.is_enabled("experimentA", Some(&context));
        let b = sdk.is_enabled("experimentB", Some(&context));
        let primary = sdk.is_enabled("primary", Some(&context));
        let secondary = sdk.is_enabled("secondary", Some(&context));
        assert!(!(a && b), "user {user}");
        assert_ne!(primary, secondary, "user {user}");
        let variation = sdk.get_variation("allocation", Some(&context), None);
        assert_eq!(a, variation.as_deref() == Some("a"));
        assert_eq!(b, variation.as_deref() == Some("b"));
        assert_eq!(!a && !b, variation.as_deref() == Some("holdout"));
        let b_reversed = sdk.is_enabled("experimentB", Some(&context));
        let a_reversed = sdk.is_enabled("experimentA", Some(&context));
        let secondary_reversed = sdk.is_enabled("secondary", Some(&context));
        let primary_reversed = sdk.is_enabled("primary", Some(&context));
        assert_eq!(
            (b_reversed, a_reversed, secondary_reversed, primary_reversed),
            (b, a, secondary, primary)
        );
        assert_eq!(
            sdk.evaluate_variation("allocation", Some(&context), None)
                .reason,
            EvaluationReason::Allocated
        );
        if a {
            a_count += 1;
        }
        if b {
            b_count += 1;
        }
        if variation.as_deref() == Some("holdout") {
            holdout_count += 1;
        }
        if primary {
            primary_count += 1;
        }
    }
    assert!(
        (7000..=9000).contains(&a_count),
        "Allocation A population: {a_count}"
    );
    assert!(
        (7000..=9000).contains(&b_count),
        "Allocation B population: {b_count}"
    );
    assert!(
        (3000..=5000).contains(&holdout_count),
        "Holdout population: {holdout_count}"
    );
    assert!(
        (9000..=11000).contains(&primary_count),
        "Priority population: {primary_count}"
    );
    println!("20,000 users: A={a_count}, B={b_count}, holdout={holdout_count}, primary={primary_count}; zero overlap in both evaluation orders");
    sdk.close();
}
