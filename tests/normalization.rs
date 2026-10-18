use featurevisor::{
    create_featurevisor, DatafileInput, Diagnostic, EvaluationReason, Featurevisor,
    FeaturevisorOptions, LogLevel,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

fn base(version: &str) -> Value {
    json!({"schemaVersion":version,"revision":"accepted","segments":{},"features":{},"variables":{}})
}

#[test]
fn diagnostics_are_eager_for_legacy_lazy_for_v4_cached_before_reentry_and_scoped_to_entity_loads() {
    for version in ["2", "4"] {
        let holder = Arc::new(Mutex::new(None::<Featurevisor>));
        let observed = Arc::new(Mutex::new(Vec::new()));
        let copy = Arc::clone(&observed);
        let owner = Arc::clone(&holder);
        let f = create_featurevisor(FeaturevisorOptions {
            log_level: Some(LogLevel::Error),
            on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
                if diagnostic.code != "conditions_parse_error" {
                    return;
                }
                let f = owner.lock().unwrap().as_ref().unwrap().clone();
                assert_eq!(f.get_revision(), "accepted");
                copy.lock().unwrap().push(diagnostic.clone());
                assert_eq!(diagnostic.details.len(), 3);
                assert_eq!(diagnostic.details["entityType"], "feature");
                assert_eq!(diagnostic.details["entityKey"], "broken");
                assert_eq!(
                    f.get_feature("broken").unwrap().conditions,
                    Some(json!({"or":[]}))
                );
            })),
            ..Default::default()
        });
        *holder.lock().unwrap() = Some(f.clone());
        let mut data = base(version);
        data["features"]["broken"] = json!({"bucketBy":"userId","conditions":" {broken", "traffic":[{"key":"bad","conditions":" {broken","percentage":100000}]});
        data["features"]["healthy"] = json!({"bucketBy":"userId","traffic":[{"key":"all","conditions":"*","percentage":100000}]});
        assert!(f.set_datafile(DatafileInput::Json(data.to_string()), true));
        assert_eq!(
            observed.lock().unwrap().len(),
            if version == "2" { 2 } else { 0 }
        );
        assert_eq!(f.get_feature_keys().len(), 2);
        assert!(f.is_enabled("healthy", None));
        for _ in 0..2 {
            let evaluation = f.evaluate_flag("broken", None);
            assert_eq!(evaluation.reason, EvaluationReason::ConditionsUnmet);
            assert_eq!(evaluation.conditions, Some(json!({"or":[]})));
        }
        assert_eq!(observed.lock().unwrap().len(), 2);
        assert!(f.set_datafile(
            DatafileInput::Json(base(if version == "2" { "4" } else { "2" }).to_string()),
            false
        ));
        assert!(!f.is_enabled("broken", None));
        assert_eq!(observed.lock().unwrap().len(), 2);
        assert!(f.set_datafile(DatafileInput::Json(data.to_string()), false));
        assert!(!f.is_enabled("broken", None));
        assert_eq!(observed.lock().unwrap().len(), 4);
        assert!(f.set_datafile(DatafileInput::Json(data.to_string()), true));
        assert!(!f.is_enabled("broken", None));
        assert_eq!(observed.lock().unwrap().len(), 6);
        holder.lock().unwrap().take();
        f.close();
    }
}

#[test]
fn cold_mixed_version_merges_keep_legacy_empty_semantics_without_provenance_maps() {
    for replace in [false, true] {
        let mut legacy = base("2");
        legacy["segments"]["legacy"] = json!({"conditions":[]});
        legacy["features"]["old"] = json!({"bucketBy":"userId","traffic":[{"key":"all","segments":"legacy","percentage":100000}]});
        legacy["variables"]["old"] = json!({"type":"string","defaultValue":"no","overrides":[{"conditions":[],"value":"yes"}]});
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(legacy.to_string())),
            ..Default::default()
        });
        let mut modern = base("4");
        modern["segments"]["modern"] = json!({"conditions":[]});
        modern["features"]["new"] = json!({"bucketBy":"userId","traffic":[{"key":"all","conditions":"modern","percentage":100000}]});
        assert!(f.set_datafile(DatafileInput::Json(modern.to_string()), replace));
        assert!(!f.is_enabled("new", None));
        assert_eq!(f.is_enabled("old", None), !replace);
        assert_eq!(
            f.get_global_variable_string("old", None, None).as_deref(),
            if replace { None } else { Some("yes") }
        );
        // Loading a legacy fragment must not reinterpret retained modern selectors.
        assert!(f.set_datafile(DatafileInput::Json(base("2").to_string()), false));
        assert!(!f.is_enabled("new", None));
        f.close();
    }
}

#[test]
fn mixed_selectors_have_exact_flat_normalized_metadata_and_preserve_empty_operands() {
    for version in ["2", "3", "4"] {
        for conditions in [json!([]), json!([{"feature":"gate","enabled":false}])] {
            let mut data = base(version);
            data["features"]["subject"] = json!({"bucketBy":"userId", "conditions":conditions,"requiredFeatures":["missing"],"traffic":[]});
            let f = create_featurevisor(FeaturevisorOptions {
                datafile: Some(DatafileInput::Json(data.to_string())),
                ..Default::default()
            });
            let expected = if conditions.as_array().unwrap().is_empty() {
                json!([{"and":[]},{"feature":"missing"}])
            } else {
                json!([{"feature":"gate","enabled":false},{"feature":"missing"}])
            };
            assert_eq!(
                f.get_feature("subject").unwrap().conditions,
                Some(expected.clone())
            );
            let result = f.evaluate_flag("subject", None);
            assert_eq!(result.reason, EvaluationReason::ConditionsUnmet);
            assert_eq!(result.conditions, Some(expected));
            f.close();
        }
    }
}

#[test]
fn malformed_segments_fail_whole_selector_even_through_negation_and_aliases() {
    for version in ["2", "4"] {
        for raw in [
            "{",
            "[{\"feature\":",
            "\"unterminated",
            " \n {\"or\": [oops] }",
        ] {
            let mut data = base(version);
            data["segments"] = json!({"broken":{"conditions":raw},"alias":{"conditions":"broken"}});
            data["features"]["subject"] = json!({"bucketBy":"userId","conditions":{"not":["alias"]},"traffic":[{"key":"all","conditions":"*","percentage":100000}]});
            let f = create_featurevisor(FeaturevisorOptions {
                datafile: Some(DatafileInput::Json(data.to_string())),
                ..Default::default()
            });
            assert_eq!(
                f.evaluate_flag("subject", None).reason,
                EvaluationReason::ConditionsUnmet
            );
            assert!(!f.is_enabled("subject", None));
            f.close();
        }
    }
}

#[test]
fn only_released_legacy_locations_preserve_empty_and_and_old_unreleased_fields_are_ignored() {
    let mut data = base("2");
    data["features"] = json!({
        "root":{"bucketBy":"userId","conditions":[],"traffic":[{"key":"all","segments":"*","percentage":100000}]},
        "traffic":{"bucketBy":"userId","traffic":[{"key":"empty","conditions":[],"percentage":100000}]},
        "force":{"bucketBy":"userId","force":[{"conditions":[],"enabled":true}],"traffic":[]},
        "ignored":{"bucketBy":"userId","required":["missing"],"requiredVariables":"not even valid","traffic":[{"key":"all","segments":"*","percentage":100000}]}
    });
    data["variables"] = json!({"program":{"type":"string","defaultValue":"no","overrideProgram":[{"key":"empty","conditions":[],"operations":[{"op":"set","path":[],"value":"yes"}],"onMatch":1,"onMiss":1}]}});
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(data.to_string())),
        ..Default::default()
    });
    assert!(!f.is_enabled("root", None));
    assert!(!f.is_enabled("traffic", None));
    assert!(f.is_enabled("force", None));
    assert!(f.is_enabled("ignored", None));
    assert_eq!(
        f.get_global_variable_string("program", None, None)
            .as_deref(),
        Some("no")
    );
    f.close();
}
