use featurevisor::{create_featurevisor, DatafileInput, EvaluationReason, FeaturevisorOptions};
use serde_json::json;

#[test]
fn alias_depth_is_exact_and_failure_does_not_leak_a_session() {
    for reads in [1, 32, 255, 256, 257] {
        let mut data = json!({"schemaVersion":"4","revision":"depth","segments":{},"features":{},"variables":{"leaf":{"type":"integer","defaultValue":7}}});
        for index in 0..reads {
            data["variables"][format!("v{index}")] = json!({"type":"integer","compose":if index == reads - 1 { "leaf".to_string() } else { format!("v{}",index+1) }});
        }
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(data.to_string())),
            ..Default::default()
        });
        let result = f.evaluate_global_variable("v0", None, None);
        assert_eq!(
            result.reason,
            if reads > 256 {
                EvaluationReason::Error
            } else {
                EvaluationReason::VariableComposed
            },
            "reads={reads}"
        );
        if reads <= 256 {
            assert_eq!(result.variable_value, Some(7_i64.into()));
        }
        assert_eq!(f.get_global_variable_integer("leaf", None, None), Some(7));
        f.close();
    }
}

#[test]
fn segments_and_getters_share_the_combined_depth_bound() {
    for (depth, matched) in [(120, true), (140, false)] {
        let mut data = json!({"schemaVersion":"4","revision":"depth","segments":{},"features":{"subject":{"bucketBy":"userId","conditions":"s0","traffic":[{"key":"all","conditions":"*","percentage":100000}]}},"variables":{"safe":{"type":"integer","defaultValue":7}}});
        for index in 0..depth {
            data["segments"][format!("s{index}")] =
                json!({"conditions":{"feature":format!("f{index}")}});
            data["features"][format!("f{index}")] = json!({"bucketBy":"userId","conditions":if index == depth-1 {"*".into()} else {format!("s{}",index+1)},"traffic":[{"key":"all","conditions":"*","percentage":100000}]});
        }
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(data.to_string())),
            ..Default::default()
        });
        assert_eq!(f.is_enabled("subject", None), matched, "depth={depth}");
        if !matched {
            assert_eq!(
                f.evaluate_flag("subject", None).reason,
                EvaluationReason::Error
            );
        }
        assert_eq!(f.get_global_variable_integer("safe", None, None), Some(7));
        f.close();
    }
}

#[test]
fn segment_only_chains_are_bounded_and_cleaned() {
    let mut data = json!({"schemaVersion":"4","revision":"segments","segments":{},"features":{"subject":{"bucketBy":"userId","conditions":"s0","traffic":[{"key":"all","conditions":"*","percentage":100000}]}},"variables":{"safe":{"type":"integer","defaultValue":7}}});
    for index in 0..260 {
        data["segments"][format!("s{index}")] =
            json!({"conditions":if index==259 {"*".to_string()} else {format!("s{}",index+1)}});
    }
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(data.to_string())),
        ..Default::default()
    });
    let result = f.evaluate_flag("subject", None);
    assert_eq!(result.reason, EvaluationReason::Error);
    assert_eq!(
        result.error.as_deref(),
        Some("Evaluation dependency depth exceeded")
    );
    assert_eq!(f.get_global_variable_integer("safe", None, None), Some(7));
    f.close();
}
