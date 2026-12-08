use featurevisor::{
    create_featurevisor, AttributeValue, ConfigureBucketKeyOptions, ConfigureBucketValueOptions,
    Context, DatafileInput, Diagnostic, EventDetails, EventName, FeaturevisorModule,
    FeaturevisorOptions, LogLevel, ModuleApi, StickyFeatures, StickyVariables, VariableValue,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

struct FixedBucket(u32);

impl FeaturevisorModule for FixedBucket {
    fn bucket_value(&self, _options: ConfigureBucketValueOptions) -> u32 {
        self.0
    }
}

/// Gives every evaluation the same bucket key, so a fixture's key is bucketed exactly as written.
struct FixedBucketKey(String);

impl FeaturevisorModule for FixedBucketKey {
    fn bucket_key(&self, _options: ConfigureBucketKeyOptions) -> String {
        self.0.clone()
    }
}

struct ReportingModule;

impl FeaturevisorModule for ReportingModule {
    fn name(&self) -> Option<&str> {
        Some("conformance")
    }

    fn setup(&self, api: &ModuleApi) {
        api.report_diagnostic(Diagnostic::new(
            LogLevel::Info,
            "module_ready",
            "Module ready",
        ));
    }
}

struct PanickingModule;

impl FeaturevisorModule for PanickingModule {
    fn name(&self) -> Option<&str> {
        Some("broken")
    }

    fn setup(&self, _api: &ModuleApi) {
        panic!("setup failed");
    }
}

fn datafile(segments: Value, features: Value) -> featurevisor::DatafileContent {
    serde_json::from_value(json!({
        "schemaVersion": "2",
        "revision": "test",
        "segments": segments,
        "features": features
    }))
    .expect("valid datafile")
}

fn feature(segments: Value, conditions: Value) -> featurevisor::DatafileContent {
    datafile(
        json!({ "segment": { "conditions": conditions } }),
        json!({ "feature": { "bucketBy": "userId", "traffic": [{ "key": "rule", "segments": segments, "percentage": 100000, "enabled": true }] } }),
    )
}

fn condition_feature(condition: Value) -> featurevisor::DatafileContent {
    feature(json!("segment"), condition)
}

#[test]
fn fixture_version_and_every_section_are_present() {
    let fixture: Value = serde_json::from_str(include_str!("../conformance/sdk-v3.json")).unwrap();
    assert_eq!(fixture["version"], 16);
    for section in [
        "bucketing",
        "regularExpressions",
        "typedVariables",
        "datafile",
        "globalVariables",
        "requiredFeatures",
        "requiredFeatureGroups",
        "requiredVariables",
        "diagnostics",
        "numericBucketKeys",
        "portableConditions",
        "conditionCases",
        "childInstances",
        "defaults",
        "diagnosticCase",
        "nativeContexts",
        "bucketedNumbers",
    ] {
        assert!(
            fixture.get(section).is_some(),
            "missing conformance section {section}"
        );
    }
    let condition_cases = fixture["conditionCases"].as_array().unwrap();
    assert!(!condition_cases.is_empty());
    let mut executed = 0;
    for case in condition_cases {
        let datafile = feature(json!("segment"), case["condition"].clone());
        let context: Context = case["context"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, value)| (key.clone(), AttributeValue::from_json(value.clone())))
            .collect();
        assert_eq!(
            create_featurevisor(FeaturevisorOptions {
                datafile: Some(DatafileInput::Content(datafile)),
                ..Default::default()
            })
            .is_enabled("feature", Some(&context)),
            case["expected"].as_bool().unwrap(),
            "{}",
            case["name"]
        );
        executed += 1;
    }
    assert_eq!(executed, condition_cases.len());
}

#[test]
fn portable_v4_cases_run_twice_through_getter_and_detailed_evaluation() {
    let fixture: Value =
        serde_json::from_str(include_str!("../conformance/sdk-v4-cases.json")).unwrap();
    assert_eq!(fixture["version"], 1);
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    let mut executed = 0;
    for case in cases {
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(
                serde_json::to_string(&case["datafile"]).unwrap(),
            )),
            ..Default::default()
        });
        // A datafile that fails to load must never pass as an evaluation error.
        assert_eq!(
            Some(f.get_revision().as_str()),
            case["datafile"]["revision"].as_str(),
            "{} loads",
            case["name"]
        );
        let context: Context = case["context"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, value)| (key.clone(), AttributeValue::from_json(value.clone())))
            .collect();
        let original_context = context.clone();
        for pass in 1..=2 {
            let getter = f
                .get_global_variable("subject", Some(&context), None)
                .map(|value| value.to_json())
                .unwrap_or(Value::Null);
            assert_eq!(
                getter, case["expected"]["value"],
                "{} pass {pass} getter",
                case["name"]
            );
            let evaluation = f.evaluate_global_variable("subject", Some(&context), None);
            let detail_value = evaluation
                .variable_value
                .as_ref()
                .map(VariableValue::to_json)
                .unwrap_or(Value::Null);
            assert_eq!(
                detail_value, case["expected"]["value"],
                "{} pass {pass} detail value",
                case["name"]
            );
            let detail = serde_json::to_value(evaluation).unwrap();
            for (key, expected) in case["expected"].as_object().unwrap() {
                if key != "value" {
                    assert_eq!(
                        detail.get(key).unwrap_or(&Value::Null),
                        expected,
                        "{} pass {pass} {key}",
                        case["name"]
                    );
                }
            }
        }
        assert_eq!(context, original_context, "{}", case["name"]);
        f.close();
        executed += 1;
    }
    assert_eq!(executed, cases.len());
}

#[test]
fn precomputed_and_runtime_programs_stay_equivalent_across_child_state_and_datafile_updates() {
    let fixture: Value =
        serde_json::from_str(include_str!("../conformance/sdk-v4-cases.json")).unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    let datafile_for = |name: &str| {
        cases
            .iter()
            .find(|case| case["name"] == name)
            .unwrap_or_else(|| panic!("missing portable case {name:?}"))["datafile"]
            .clone()
    };
    let expected_child = json!({
        "stage": "parent",
        "rows": [{ "id": 0, "tags": [] }, { "id": 1, "tags": ["parent", "child"] }],
        "flags": ["a"]
    });
    let expected_parent = json!({
        "stage": "parent", "rows": [{ "id": 1, "tags": ["parent"] }], "flags": ["a"]
    });
    let expected_reset = json!({ "stage": "reset", "rows": [], "flags": [] });
    let expected_default = json!({
        "stage": "default", "rows": [{ "id": 1, "tags": [] }], "flags": [null, "a"]
    });

    for (initial, next) in [
        (
            "first match precomputed stringified: child",
            "first match runtime stringified: child",
        ),
        (
            "first match runtime stringified: child",
            "first match precomputed stringified: child",
        ),
    ] {
        let root = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(datafile_for(initial).to_string())),
            context: Some(Context::from([
                ("region".to_string(), AttributeValue::from("eu")),
                ("eligible".to_string(), AttributeValue::from(true)),
            ])),
            ..Default::default()
        });
        let child = root.spawn(
            Context::from([("country".to_string(), AttributeValue::from("nl"))]),
            Default::default(),
        );
        let sticky_child = root.spawn(
            Context::from([("country".to_string(), AttributeValue::from("nl"))]),
            featurevisor::SpawnOptions {
                sticky_variables: Some(StickyVariables::from([(
                    "permission".to_string(),
                    VariableValue::Boolean(false),
                )])),
                ..Default::default()
            },
        );

        assert_eq!(
            child
                .get_global_variable("subject", None, None)
                .unwrap()
                .to_json(),
            expected_child,
            "{initial} child context"
        );
        assert_eq!(
            sticky_child
                .get_global_variable("subject", None, None)
                .unwrap()
                .to_json(),
            expected_parent,
            "{initial} sticky child"
        );
        child.set_context(
            Context::from([("reset".to_string(), AttributeValue::from(true))]),
            false,
        );
        assert_eq!(
            child
                .get_global_variable("subject", None, None)
                .unwrap()
                .to_json(),
            expected_reset,
            "{initial} literal reset"
        );

        root.set_datafile(
            DatafileInput::Content(
                serde_json::from_value(json!({
                    "schemaVersion": "2",
                    "revision": "cache-update",
                    "segments": { "europe": { "conditions": "[{\"attribute\":\"region\",\"operator\":\"equals\",\"value\":\"asia\"}]" } },
                    "features": {},
                    "variables": {}
                }))
                .unwrap(),
            ),
            false,
        );
        assert_eq!(
            child
                .get_global_variable("subject", None, None)
                .unwrap()
                .to_json(),
            expected_default,
            "{initial} merged selector update"
        );

        child.set_context(
            Context::from([("reset".to_string(), AttributeValue::from(false))]),
            false,
        );
        root.set_datafile(DatafileInput::Json(datafile_for(next).to_string()), true);
        assert_eq!(
            child
                .get_global_variable("subject", None, None)
                .unwrap()
                .to_json(),
            expected_child,
            "{initial} replacement representation"
        );
        sticky_child.close();
        child.close();
        root.close();
    }
}

fn variable_requirement(value: &Value) -> Value {
    match value {
        Value::String(variable) => json!({
            "variable": variable,
            "operator": "equals",
            "value": true
        }),
        Value::Object(group) => {
            let (operator, members) = group.iter().next().expect("requirement group");
            json!({
                (operator): members
                    .as_array()
                    .expect("requirement members")
                    .iter()
                    .map(variable_requirement)
                    .collect::<Vec<_>>()
            })
        }
        _ => panic!("unexpected requirement leaf"),
    }
}

#[test]
fn recursive_feature_and_variable_groups_match_the_canonical_fixture() {
    let fixture: Value = serde_json::from_str(include_str!("../conformance/sdk-v3.json")).unwrap();
    let feature_inputs = fixture["requiredFeatureGroupInputs"].as_array().unwrap();
    for group in fixture["requiredFeatureGroups"].as_array().unwrap() {
        for (index, input) in feature_inputs.iter().enumerate() {
            let datafile = json!({
                "schemaVersion": "2", "revision": "feature-groups", "segments": {},
                "features": {
                    "a": { "bucketBy": "userId", "traffic": [] },
                    "b": { "bucketBy": "userId", "traffic": [] },
                    "subject": {
                        "bucketBy": "userId",
                        "requiredFeatures": group["requirements"],
                        "traffic": [{ "key": "all", "segments": "*", "percentage": 100000 }]
                    }
                }
            });
            let sticky: StickyFeatures = ["a", "b"]
                .into_iter()
                .map(|key| {
                    (
                        key.to_string(),
                        featurevisor::EvaluatedFeature {
                            enabled: input[key].as_bool().unwrap(),
                            variation: None,
                            variables: None,
                        },
                    )
                })
                .collect();
            let f = create_featurevisor(FeaturevisorOptions {
                datafile: Some(DatafileInput::Json(datafile.to_string())),
                sticky_features: Some(sticky),
                ..Default::default()
            });
            assert_eq!(
                f.is_enabled("subject", None),
                group["results"][index].as_bool().unwrap(),
                "{} input {index}",
                group["name"]
            );
        }
    }

    let requirements = &fixture["requiredVariables"];
    for group in requirements["groups"].as_array().unwrap() {
        for (index, input) in requirements["groupInputs"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
        {
            let compiled = group["requirements"]
                .as_array()
                .unwrap()
                .iter()
                .map(variable_requirement)
                .collect::<Vec<_>>();
            let datafile = json!({
                "schemaVersion": "2", "revision": "variable-groups", "segments": {},
                "features": {},
                "variables": {
                    "a": { "type": "boolean", "defaultValue": false },
                    "b": { "type": "boolean", "defaultValue": false },
                    "subject": {
                        "type": "boolean", "defaultValue": true, "disabledValue": false,
                        "conditions": compiled
                    }
                }
            });
            let sticky: StickyVariables = ["a", "b"]
                .into_iter()
                .map(|key| {
                    (
                        key.to_string(),
                        VariableValue::Boolean(input[key].as_bool().unwrap()),
                    )
                })
                .collect();
            let f = create_featurevisor(FeaturevisorOptions {
                datafile: Some(DatafileInput::Json(datafile.to_string())),
                sticky_variables: Some(sticky),
                ..Default::default()
            });
            assert_eq!(
                f.get_global_variable_boolean("subject", None, None),
                Some(group["results"][index].as_bool().unwrap()),
                "{} input {index}",
                group["name"]
            );
        }
    }
}

#[test]
fn required_variables_match_canonical_root_override_program_and_feature_cases() {
    let fixture: Value = serde_json::from_str(include_str!("../conformance/sdk-v3.json")).unwrap();
    let required = &fixture["requiredVariables"];
    for case in required["stickyCases"].as_array().unwrap() {
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(required["datafile"].to_string())),
            sticky_features: Some(serde_json::from_value(case["stickyFeatures"].clone()).unwrap()),
            sticky_variables: Some(
                serde_json::from_value(case["stickyVariables"].clone()).unwrap(),
            ),
            ..Default::default()
        });
        let context = featurevisor::context!("userId" => "u");
        let expected = if case["matched"].as_bool().unwrap() {
            required["expected"]["matchedValue"].clone()
        } else {
            required["expected"]["defaultValue"].clone()
        };
        assert_eq!(
            f.is_enabled("gated", Some(&context)),
            case["matched"].as_bool().unwrap(),
            "{} gated",
            case["name"]
        );
        for key in ["root", "override"] {
            assert_eq!(
                f.get_global_variable(key, None, None)
                    .map(|value| value.to_json()),
                Some(expected.clone()),
                "{} {key}",
                case["name"]
            );
        }
        assert_eq!(
            f.get_global_variable("accumulated", None, None)
                .map(|value| value.to_json()),
            Some(case["accumulated"].clone()),
            "{} accumulated",
            case["name"]
        );
        assert_eq!(
            f.get_variable("featureOverride", "message", Some(&context), None)
                .map(|value| value.to_json()),
            Some(expected),
            "{} feature override",
            case["name"]
        );
    }
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(required["datafile"].to_string())),
        ..Default::default()
    });
    let evaluation = f.evaluate_global_variable("root", None, None);
    assert_eq!(
        evaluation.reason,
        featurevisor::EvaluationReason::ConditionsUnmet
    );
    assert!(evaluation.conditions.is_some());
    assert_eq!(
        f.get_global_variable("nullGate", None, None)
            .map(|value| value.to_json()),
        Some(json!("matched"))
    );
}

#[test]
fn global_variables_and_required_features_match_the_canonical_fixture() {
    let fixture: Value = serde_json::from_str(include_str!("../conformance/sdk-v3.json")).unwrap();
    let global = &fixture["globalVariables"];
    for case in global["cases"].as_array().unwrap() {
        let mut options = FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(
                serde_json::from_value(global["datafile"].clone()).unwrap(),
            )),
            ..Default::default()
        };
        if let Some(sticky) = case.get("stickyVariables") {
            options.sticky_variables = Some(serde_json::from_value(sticky.clone()).unwrap());
        }
        let f = create_featurevisor(options);
        let context: Context = case
            .get("context")
            .and_then(Value::as_object)
            .map(|values| {
                values
                    .iter()
                    .map(|(key, value)| (key.clone(), AttributeValue::from_json(value.clone())))
                    .collect()
            })
            .unwrap_or_default();
        let override_options = featurevisor::OverrideOptions {
            default_variable_value: case
                .get("defaultVariableValue")
                .cloned()
                .map(featurevisor::VariableValue::from_json),
            ..Default::default()
        };
        let evaluation = f.evaluate_global_variable(
            case["key"].as_str().unwrap(),
            Some(&context),
            Some(&override_options),
        );
        assert_eq!(
            serde_json::to_value(&evaluation.reason).unwrap(),
            case["expectedReason"],
            "{}",
            case["name"]
        );
        if let Some(expected) = case.get("expectedValue") {
            assert_eq!(
                evaluation
                    .variable_value
                    .as_ref()
                    .map(|value| value.to_json()),
                Some(expected.clone()),
                "{}",
                case["name"]
            );
        } else {
            assert!(evaluation.variable_value.is_none(), "{}", case["name"]);
        }
        assert_eq!(
            evaluation
                .variable_override_index
                .map(|value| Value::from(value as u64))
                .as_ref(),
            case.get("expectedOverrideIndex"),
            "{}",
            case["name"]
        );
        assert_eq!(
            evaluation.variable_override_key.as_deref(),
            case.get("expectedOverrideKey").and_then(Value::as_str),
            "{}",
            case["name"]
        );
        if let Some(expected) = case.get("expectedOverridePath") {
            assert_eq!(
                serde_json::to_value(&evaluation.variable_override_path).unwrap(),
                *expected,
                "{}",
                case["name"]
            );
        }
    }

    let required = &fixture["requiredFeatures"];
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Content(
            serde_json::from_value(required["datafile"].clone()).unwrap(),
        )),
        ..Default::default()
    });
    for case in required["cases"].as_array().unwrap() {
        assert_eq!(
            f.is_enabled(case["feature"].as_str().unwrap(), None),
            case["expectedEnabled"].as_bool().unwrap(),
            "{}",
            case["name"]
        );
    }
    let variable_case = &required["featureVariableCase"];
    assert!(f.is_enabled("enabledFeature", None));
    let evaluation = f.evaluate_variable(
        variable_case["feature"].as_str().unwrap(),
        variable_case["variable"].as_str().unwrap(),
        None,
        None,
    );
    assert_eq!(
        evaluation.variable_value.map(|value| value.to_json()),
        Some(variable_case["expectedValue"].clone())
    );
    assert_eq!(
        evaluation.variable_override_key.as_deref(),
        variable_case["expectedOverrideKey"].as_str()
    );
}

#[test]
fn prerequisite_evaluation_details_match_every_canonical_case() {
    let fixture: Value = serde_json::from_str(include_str!("../conformance/sdk-v3.json")).unwrap();
    let required = &fixture["requiredFeatures"];
    let cases = required["evaluationCases"].as_array().unwrap();
    assert!(!cases.is_empty());
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Content(
            serde_json::from_value(required["datafile"].clone()).unwrap(),
        )),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });

    for case in cases {
        let context: Context =
            serde_json::from_value(case.get("context").cloned().unwrap_or_else(|| json!({})))
                .unwrap();
        let evaluation = match case["type"].as_str().unwrap() {
            "flag" => f.evaluate_flag(case["feature"].as_str().unwrap(), Some(&context)),
            "variation" => {
                f.evaluate_variation(case["feature"].as_str().unwrap(), Some(&context), None)
            }
            "variable" => match case.get("feature") {
                Some(feature) => f.evaluate_variable(
                    feature.as_str().unwrap(),
                    case["variable"].as_str().unwrap(),
                    Some(&context),
                    None,
                ),
                None => f.evaluate_global_variable(
                    case["variable"].as_str().unwrap(),
                    Some(&context),
                    None,
                ),
            },
            other => panic!("unknown evaluation type: {other}"),
        };
        let actual = serde_json::to_value(evaluation).unwrap();
        for (field, expected) in case["expected"].as_object().unwrap() {
            assert_eq!(
                actual.get(field),
                Some(expected),
                "{}: {field}",
                case["name"]
            );
        }
    }
    f.close();
}

#[test]
fn global_variable_datafile_events_include_direct_and_dependency_changes() {
    let fixture: Value = serde_json::from_str(include_str!("../conformance/sdk-v3.json")).unwrap();
    for (case_key, expected_key, replace) in [
        ("merge", "expectedAfterMerge", false),
        ("replacement", "expectedAfterReplacement", true),
    ] {
        let update = &fixture["globalVariables"]["datafileUpdateCase"];
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(
                serde_json::from_value(update["initial"].clone()).unwrap(),
            )),
            ..Default::default()
        });
        if replace {
            f.set_datafile(
                DatafileInput::Content(serde_json::from_value(update["merge"].clone()).unwrap()),
                false,
            );
        }
        let observed = Arc::new(Mutex::new(None));
        let copy = Arc::clone(&observed);
        let _unsubscribe = f.on(
            EventName::DatafileSet,
            Arc::new(move |event| {
                if let EventDetails::DatafileSet(details) = event {
                    *copy.lock().unwrap() = Some(details.clone());
                }
            }),
        );
        f.set_datafile(
            DatafileInput::Content(serde_json::from_value(update[case_key].clone()).unwrap()),
            replace,
        );
        let details = observed.lock().unwrap().clone().unwrap();
        let mut features = details.features;
        let mut variables = details.variables;
        features.sort();
        variables.sort();
        let mut expected_features: Vec<String> =
            serde_json::from_value(update[expected_key]["changedFeatures"].clone()).unwrap();
        let mut expected_variables: Vec<String> =
            serde_json::from_value(update[expected_key]["changedVariables"].clone()).unwrap();
        expected_features.sort();
        expected_variables.sort();
        assert_eq!(features, expected_features, "{case_key}");
        assert_eq!(variables, expected_variables, "{case_key}");
    }

    let dependency = &fixture["globalVariables"]["dependencyUpdateCase"];
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Content(
            serde_json::from_value(dependency["initial"].clone()).unwrap(),
        )),
        ..Default::default()
    });
    let observed = Arc::new(Mutex::new(None));
    let copy = Arc::clone(&observed);
    let _unsubscribe = f.on(
        EventName::DatafileSet,
        Arc::new(move |event| {
            if let EventDetails::DatafileSet(details) = event {
                *copy.lock().unwrap() = Some(details.clone());
            }
        }),
    );
    f.set_datafile(
        DatafileInput::Content(serde_json::from_value(dependency["updated"].clone()).unwrap()),
        true,
    );
    let details = observed.lock().unwrap().clone().unwrap();
    let mut features = details.features;
    features.sort();
    let mut variables = details.variables;
    variables.sort();
    let mut expected_features: Vec<String> =
        serde_json::from_value(dependency["expectedChangedFeatures"].clone()).unwrap();
    expected_features.sort();
    let mut expected_variables: Vec<String> =
        serde_json::from_value(dependency["expectedChangedVariables"].clone()).unwrap();
    expected_variables.sort();
    assert_eq!(features, expected_features);
    assert_eq!(variables, expected_variables);
}

#[test]
fn fixture_bucketing_numbers_regex_and_typed_values_are_executed() {
    let fixture: Value = serde_json::from_str(include_str!("../conformance/sdk-v3.json")).unwrap();
    assert_eq!(fixture["bucketing"]["minimum"], 0);
    assert_eq!(fixture["bucketing"]["maximum"], 100000);
    for (bucket_value, expected) in fixture["bucketing"]["percentage"]["enabledAt"]
        .as_array()
        .unwrap()
        .iter()
        .zip([true, true])
    {
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(datafile(
                json!({}),
                json!({
                    "feature": {
                        "bucketBy": "userId",
                        "traffic": [{ "key": "rule", "segments": "*", "percentage": 50000 }]
                    }
                }),
            ))),
            modules: vec![Arc::new(FixedBucket(bucket_value.as_u64().unwrap() as u32))],
            ..Default::default()
        });
        assert_eq!(f.is_enabled("feature", None), expected);
    }
    for bucket_value in fixture["bucketing"]["percentage"]["disabledAt"]
        .as_array()
        .unwrap()
    {
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(datafile(
                json!({}),
                json!({
                    "feature": {
                        "bucketBy": "userId",
                        "traffic": [{ "key": "rule", "segments": "*", "percentage": 50000 }]
                    }
                }),
            ))),
            modules: vec![Arc::new(FixedBucket(bucket_value.as_u64().unwrap() as u32))],
            ..Default::default()
        });
        assert!(!f.is_enabled("feature", None));
    }
    for (bucket_value, expected) in fixture["bucketing"]["allocationExpectations"]
        .as_object()
        .unwrap()
    {
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(datafile(
                json!({}),
                json!({
                    "feature": {
                        "bucketBy": "userId",
                        "variations": [{ "value": "control" }, { "value": "treatment" }],
                        "traffic": [{ "key": "rule", "segments": "*", "percentage": 100000, "allocation": [
                            { "variation": "control", "range": [0, 50000] },
                            { "variation": "treatment", "range": [50000, 100000] }
                        ] }]
                    }
                }),
            ))),
            modules: vec![Arc::new(FixedBucket(bucket_value.parse::<u32>().unwrap()))],
            ..Default::default()
        });
        assert_eq!(
            f.get_variation("feature", None, None).as_deref(),
            Some(expected.as_str().unwrap())
        );
    }
    // The hash itself is checked beside the bucketer. Here the public evaluation buckets each key.
    let keys = fixture["bucketedNumbers"].as_array().unwrap();
    assert_eq!(keys.len(), 18);
    for item in keys {
        let key = item["bucketKey"].as_str().unwrap();
        let datafile = datafile(
            json!({}),
            json!({ "feature": { "bucketBy": "userId", "traffic": [{ "key": "rule", "segments": "*", "percentage": 100000, "enabled": true }] } }),
        );
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(datafile)),
            ..Default::default()
        });
        f.add_module(Arc::new(FixedBucketKey(key.to_string())));
        let context: Context = [("userId".to_string(), AttributeValue::from("user-1"))]
            .into_iter()
            .collect();
        let evaluation = f.evaluate_flag("feature", Some(&context));
        assert_eq!(evaluation.bucket_key.as_deref(), Some(key));
        assert_eq!(
            evaluation.bucket_value.map(u64::from),
            item["bucketedNumber"].as_u64(),
            "bucketed number of {key:?}"
        );
    }
    for item in fixture["numericBucketKeys"].as_array().unwrap() {
        let value = item["value"].as_f64().unwrap();
        let datafile = datafile(
            json!({}),
            json!({ "feature": { "bucketBy": "number", "traffic": [{ "key": "rule", "segments": "*", "percentage": 100000, "enabled": true }] } }),
        );
        let context: Context = [("number".to_string(), AttributeValue::Double(value))]
            .into_iter()
            .collect();
        let evaluation = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(datafile)),
            ..Default::default()
        })
        .evaluate_flag("feature", Some(&context));
        let expected_key = format!("{}.feature", item["expected"].as_str().unwrap());
        assert_eq!(
            evaluation.bucket_key.as_deref(),
            Some(expected_key.as_str())
        );
    }
    for item in fixture["regularExpressions"]["portableCases"]
        .as_array()
        .unwrap()
    {
        let datafile = feature(
            json!("segment"),
            json!({ "attribute": "value", "operator": "matches", "value": item["pattern"], "regexFlags": item["flags"] }),
        );
        let context: Context = [(
            "value".to_string(),
            AttributeValue::String(item["value"].as_str().unwrap().to_string()),
        )]
        .into_iter()
        .collect();
        let actual = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(datafile)),
            ..Default::default()
        })
        .is_enabled("feature", Some(&context));
        assert_eq!(
            actual,
            item["expected"].as_bool().unwrap(),
            "regex case {}",
            item["pattern"]
        );
    }
    let repeated_condition = json!({
        "attribute": "value",
        "operator": "matches",
        "value": fixture["regularExpressions"]["pattern"],
        "regexFlags": fixture["regularExpressions"]["flags"]
    });
    for (value, expected) in fixture["regularExpressions"]["values"]
        .as_array()
        .unwrap()
        .iter()
        .zip(fixture["regularExpressions"]["matches"].as_array().unwrap())
    {
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(feature(
                json!("segment"),
                repeated_condition.clone(),
            ))),
            ..Default::default()
        });
        let context = [(
            "value".to_string(),
            AttributeValue::from(value.as_str().unwrap()),
        )]
        .into_iter()
        .collect();
        assert_eq!(
            f.is_enabled("feature", Some(&context)),
            expected.as_bool().unwrap()
        );
    }
    for flag in fixture["portableConditions"]["rejectedRegexFlags"]
        .as_array()
        .unwrap()
    {
        let diagnostics = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&diagnostics);
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(condition_feature(json!({
                "attribute": "value",
                "operator": "matches",
                "value": "chrome",
                "regexFlags": flag
            })))),
            on_diagnostic: Some(Arc::new(move |diagnostic| {
                observed.lock().unwrap().push(diagnostic.clone())
            })),
            ..Default::default()
        });
        let context = [("value".to_string(), AttributeValue::from("chrome"))]
            .into_iter()
            .collect();
        assert!(!f.is_enabled("feature", Some(&context)), "flag {flag}");
        assert!(diagnostics
            .lock()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic.code == "condition_match_error"));
    }
    for item in fixture["typedVariables"].as_array().unwrap() {
        let schema_type = item["type"].as_str().unwrap();
        let datafile = datafile(
            json!({}),
            json!({ "feature": { "bucketBy": "userId", "variablesSchema": { "value": { "type": schema_type, "defaultValue": item["value"] } }, "traffic": [{ "key": "default", "segments": "*", "percentage": 100000, "enabled": true }] } }),
        );
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(datafile)),
            ..Default::default()
        });
        let valid = match schema_type {
            "integer" => f
                .get_variable_integer("feature", "value", None, None)
                .is_some(),
            "double" => f
                .get_variable_double("feature", "value", None, None)
                .is_some(),
            "boolean" => f
                .get_variable_boolean("feature", "value", None, None)
                .is_some(),
            _ => f.get_variable("feature", "value", None, None).is_some(),
        };
        assert_eq!(
            valid,
            item["valid"].as_bool().unwrap(),
            "typed variable {:?} with value {:?}",
            schema_type,
            item["value"]
        );
    }
}

#[test]
fn fixture_portable_conditions_dates_semver_and_invalid_inputs_are_executed() {
    let fixture: Value = serde_json::from_str(include_str!("../conformance/sdk-v3.json")).unwrap();
    let dates = &fixture["portableConditions"]["dates"];
    let before = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Content(feature(
            json!("segment"),
            json!({
                "attribute": "date",
                "operator": "before",
                "value": dates[2]
            }),
        ))),
        ..Default::default()
    });
    let context = [(
        "date".to_string(),
        AttributeValue::from(dates[0].as_str().unwrap()),
    )]
    .into_iter()
    .collect();
    assert!(before.is_enabled("feature", Some(&context)));

    for (context_version, operator, expected_version, expected) in [
        ("1.2.3", "semverEquals", "1.2.3+build.5", true),
        ("1.2.3-beta.1", "semverLessThan", "1.2.3", true),
        ("1.2.3+build.5", "semverEquals", "1.2.3", true),
    ] {
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(feature(
                json!("segment"),
                json!({
                    "attribute": "version",
                    "operator": operator,
                    "value": expected_version
                }),
            ))),
            ..Default::default()
        });
        let context = [("version".to_string(), AttributeValue::from(context_version))]
            .into_iter()
            .collect();
        assert_eq!(f.is_enabled("feature", Some(&context)), expected);
    }

    let diagnostics = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&diagnostics);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Content(feature(
            json!("segment"),
            json!({
                "attribute": "version",
                "operator": "semverEquals",
                "value": fixture["portableConditions"]["semanticVersions"][0]
            }),
        ))),
        on_diagnostic: Some(Arc::new(move |diagnostic| {
            observed.lock().unwrap().push(diagnostic.clone())
        })),
        ..Default::default()
    });
    let context = [("version".to_string(), AttributeValue::from("invalid"))]
        .into_iter()
        .collect();
    assert!(!f.is_enabled("feature", Some(&context)));
    assert!(diagnostics.lock().unwrap().iter().any(|diagnostic| {
        diagnostic.code
            == fixture["portableConditions"]["invalidSemanticVersionDiagnosticCode"]
                .as_str()
                .unwrap()
    }));
}

#[test]
fn fixture_child_context_case_is_executed() {
    let fixture: Value = serde_json::from_str(include_str!("../conformance/sdk-v3.json")).unwrap();
    let datafile = datafile(
        json!({}),
        json!({
            "country": { "bucketBy": "userId", "traffic": [{ "key": "rule", "segments": "*", "conditions": { "attribute": "country", "operator": "equals", "value": "de" }, "percentage": 100000, "enabled": true }] },
            "plan": { "bucketBy": "userId", "traffic": [{ "key": "rule", "segments": "*", "conditions": { "attribute": "plan", "operator": "equals", "value": "free" }, "percentage": 100000, "enabled": true }] },
            "region": { "bucketBy": "userId", "traffic": [{ "key": "rule", "segments": "*", "conditions": { "attribute": "region", "operator": "equals", "value": "eu" }, "percentage": 100000, "enabled": true }] },
            "experiment": { "bucketBy": "userId", "variations": [{ "value": "control" }], "traffic": [{ "key": "rule", "segments": "*", "percentage": 100000, "allocation": [{ "variation": "control", "range": [0, 100000] }] }] },
            "config": { "bucketBy": "userId", "variablesSchema": { "value": { "type": "string", "defaultValue": "default" } }, "traffic": [{ "key": "rule", "segments": "*", "percentage": 100000, "variables": { "value": "child" } }] }
        }),
    );
    let parent_context: Context = fixture["childInstances"]["contextCase"]["parentAtSpawn"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, value)| (key.clone(), AttributeValue::from_json(value.clone())))
        .collect();
    let child_context: Context = fixture["childInstances"]["contextCase"]["child"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, value)| (key.clone(), AttributeValue::from_json(value.clone())))
        .collect();
    let parent_after_spawn: Context = fixture["childInstances"]["contextCase"]["parentAfterSpawn"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, value)| (key.clone(), AttributeValue::from_json(value.clone())))
        .collect();
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Content(datafile)),
        context: Some(parent_context),
        ..Default::default()
    });
    let child = f.spawn(child_context, Default::default());
    f.set_context(parent_after_spawn, false);
    let expected = &fixture["childInstances"]["contextCase"]["expected"];
    assert_eq!(
        child.is_enabled("country", None),
        expected["country"] == "de"
    );
    assert_eq!(child.is_enabled("plan", None), expected["plan"] == "free");
    assert_eq!(child.is_enabled("region", None), expected["region"] == "eu");
    assert_eq!(child.evaluate_flag("country", None).enabled, Some(true));
    assert_eq!(
        child.get_variation("experiment", None, None).as_deref(),
        Some("control")
    );
    assert_eq!(
        child.get_variable_string("config", "value", None, None),
        Some("child".to_string())
    );
}

#[test]
fn fixture_datafile_defaults_diagnostics_and_native_contexts_are_executed() {
    let fixture: Value = serde_json::from_str(include_str!("../conformance/sdk-v3.json")).unwrap();
    let informational = datafile(json!({}), json!({}));
    let json_text = serde_json::to_string(&json!({ "schemaVersion": "informational", "revision": "other", "segments": {}, "features": {} })).unwrap();
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Content(informational)),
        ..Default::default()
    });
    f.set_datafile(DatafileInput::Json(json_text), true);
    assert_eq!(f.get_schema_version(), "informational");
    let defaults = &fixture["defaults"]["aggregateCase"];
    let default_datafile: featurevisor::DatafileContent =
        serde_json::from_value(defaults["datafile"].clone()).unwrap();
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Content(default_datafile.clone())),
        ..Default::default()
    });
    let options = featurevisor::OverrideOptions {
        default_variation_value: Some(
            defaults["defaultVariationValue"]
                .as_str()
                .unwrap()
                .to_string(),
        ),
        ..Default::default()
    };
    assert_eq!(
        f.get_variation("experiment", None, Some(&options)),
        Some(String::new())
    );
    for value in [
        featurevisor::VariableValue::String(String::new()),
        featurevisor::VariableValue::Integer(0),
        featurevisor::VariableValue::Boolean(false),
        featurevisor::VariableValue::Null,
    ] {
        assert_eq!(
            f.get_variable(
                "experiment",
                "missing",
                None,
                Some(&featurevisor::OverrideOptions {
                    default_variable_value: Some(value.clone()),
                    ..Default::default()
                })
            ),
            Some(value)
        );
    }

    let diagnostics = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = std::sync::Arc::clone(&diagnostics);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Content(default_datafile.clone())),
        modules: vec![std::sync::Arc::new(ReportingModule)],
        on_diagnostic: Some(std::sync::Arc::new(move |diagnostic| {
            observed.lock().unwrap().push(diagnostic.clone())
        })),
        ..Default::default()
    });
    let errors = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed_errors = std::sync::Arc::clone(&errors);
    let _unsubscribe = f.on(
        EventName::Error,
        std::sync::Arc::new(move |details| {
            if let EventDetails::Error { diagnostic } = details {
                observed_errors.lock().unwrap().push(diagnostic.clone());
            }
        }),
    );
    assert!(!f.is_enabled(
        fixture["diagnosticCase"]["featureKey"].as_str().unwrap(),
        None
    ));
    let _ = f.get_variable("experiment", "missing", None, None);
    f.set_datafile(DatafileInput::Json("not-json".to_string()), false);
    let diagnostics = diagnostics.lock().unwrap();
    let feature_not_found = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == "feature_not_found")
        .expect("feature_not_found diagnostic");
    assert_eq!(feature_not_found.level, featurevisor::LogLevel::Warn);
    let serialized = serde_json::to_value(feature_not_found).unwrap();
    for field in fixture["diagnostics"]["requiredFields"].as_array().unwrap() {
        assert!(serialized.get(field.as_str().unwrap()).is_some(), "{field}");
    }
    assert!(serialized["details"].is_object());
    let variable_not_found = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == "variable_not_found")
        .expect("variable_not_found diagnostic");
    for field in fixture["diagnostics"]["evaluationDetailFields"]
        .as_array()
        .unwrap()
    {
        assert!(
            variable_not_found
                .details
                .contains_key(field.as_str().unwrap()),
            "{field}"
        );
    }
    let module_ready = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == "module_ready")
        .expect("module diagnostic");
    assert_eq!(module_ready.module.as_deref(), Some("conformance"));
    assert!(module_ready.details.is_empty());
    let errors = errors.lock().unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].level, featurevisor::LogLevel::Error);

    let setup_diagnostics = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed_setup = std::sync::Arc::clone(&setup_diagnostics);
    let _ = create_featurevisor(FeaturevisorOptions {
        on_diagnostic: Some(std::sync::Arc::new(move |diagnostic| {
            observed_setup.lock().unwrap().push(diagnostic.clone())
        })),
        modules: vec![std::sync::Arc::new(PanickingModule)],
        ..Default::default()
    });
    let setup_diagnostics = setup_diagnostics.lock().unwrap();
    let setup_error = setup_diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code == "module_setup_error")
        .expect("module setup diagnostic");
    assert_eq!(setup_error.module_name.as_deref(), Some("broken"));
    assert!(setup_error.original_error.is_some());
    let module_ready_json = serde_json::to_value(module_ready).unwrap();
    let setup_error_json = serde_json::to_value(setup_error).unwrap();
    for field in fixture["diagnostics"]["moduleEnvelopeFields"]
        .as_array()
        .unwrap()
    {
        let field = field.as_str().unwrap();
        let present =
            module_ready_json.get(field).is_some() || setup_error_json.get(field).is_some();
        assert!(present, "{field}");
    }
    assert!(fixture["diagnostics"]["errorEventLevels"]
        .as_array()
        .unwrap()
        .iter()
        .any(|level| level == "error"));

    let numeric = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Content(condition_feature(json!({
            "attribute": "score",
            "operator": "greaterThan",
            "value": 1.5
        })))),
        ..Default::default()
    });
    for value in [AttributeValue::Integer(2), AttributeValue::Double(2.0)] {
        let context = [("score".to_string(), value)].into_iter().collect();
        assert!(numeric.is_enabled("feature", Some(&context)));
    }
    let includes = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Content(condition_feature(json!({
            "attribute": "roles",
            "operator": "includes",
            "value": "admin"
        })))),
        ..Default::default()
    });
    let context = [(
        "roles".to_string(),
        AttributeValue::Array(vec![
            AttributeValue::from("user"),
            AttributeValue::from("admin"),
        ]),
    )]
    .into_iter()
    .collect();
    assert!(includes.is_enabled("feature", Some(&context)));
}
