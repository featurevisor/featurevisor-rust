use featurevisor::{
    create_featurevisor, Context, DatafileContent, DatafileInput, EvaluateOptions,
    FeaturevisorModule, FeaturevisorOptions,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

fn subset(actual: &Value, expected: &Value, label: &str) {
    if let Some(object) = expected.as_object() {
        assert!(
            actual.is_object(),
            "{label}: expected an object, got {actual}"
        );
        for (key, value) in object {
            assert!(actual.get(key).is_some(), "{label}.{key} is absent");
            subset(&actual[key], value, &format!("{label}.{key}"));
        }
    } else {
        assert!(
            json_equal(actual, expected),
            "{label}: {actual} != {expected}"
        );
    }
}

fn json_equal(actual: &Value, expected: &Value) -> bool {
    if actual == expected {
        return true;
    }
    match (actual, expected) {
        (Value::Number(a), Value::Number(b)) => {
            let (integer, float) = if a.is_f64() && !b.is_f64() {
                (b, a)
            } else if b.is_f64() && !a.is_f64() {
                (a, b)
            } else {
                return false;
            };
            let float = float.as_f64().unwrap();
            if float.fract() != 0.0 {
                return false;
            }
            if let Some(integer) = integer.as_u64() {
                (0.0..18_446_744_073_709_551_616.0).contains(&float) && float as u64 == integer
            } else {
                (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&float)
                    && Some(float as i64) == integer.as_i64()
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| json_equal(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(k, a)| b.get(k).is_some_and(|b| json_equal(a, b)))
        }
        _ => false,
    }
}

#[test]
fn fixture_numbers_are_numeric_but_not_boolean_or_string_values() {
    assert!(json_equal(&json!(1), &json!(1.0)));
    assert!(json_equal(
        &json!({"a":[-1, 0, 1]}),
        &json!({"a":[-1.0, 0.0, 1.0]})
    ));
    for wrong in [json!(true), json!("1"), json!(null)] {
        assert!(!json_equal(&json!(1), &wrong));
    }
    assert!(!json_equal(&json!({}), &json!([])));
    assert!(!json_equal(
        &json!(9_007_199_254_740_993u64),
        &json!(9_007_199_254_740_992.0)
    ));
    assert!(!json_equal(
        &json!(u64::MAX),
        &json!(18_446_744_073_709_551_616.0)
    ));
}

struct Reads(Arc<Mutex<Vec<Value>>>);
impl FeaturevisorModule for Reads {
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        if let Some(purpose) = options.dependency_purpose {
            let mut read = json!({"dependencyPurpose":purpose});
            if !options.feature_key.is_empty() {
                read["feature"] = json!(options.feature_key);
            }
            if let Some(key) = &options.variable_key {
                read["variable"] = json!(key);
            }
            self.0.lock().unwrap().push(read);
        }
        options
    }
}

#[test]
fn unified_conditions_all_cases_twice_with_preorder_dependency_callbacks() {
    let fixture: Value =
        serde_json::from_str(include_str!("../conformance/sdk-conditions.json")).unwrap();
    assert_eq!(fixture["version"], 1);
    assert_eq!(fixture["capability"], "unified-conditions");
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    let mut executed = 0;
    for case in cases {
        let datafile: DatafileContent = serde_json::from_value(case["datafile"].clone()).unwrap();
        let before = datafile.clone();
        let reads = Arc::new(Mutex::new(Vec::new()));
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(datafile.clone())),
            sticky_features: case["options"]
                .get("stickyFeatures")
                .map(|v| serde_json::from_value(v.clone()).unwrap()),
            sticky_variables: case["options"]
                .get("stickyVariables")
                .map(|v| serde_json::from_value(v.clone()).unwrap()),
            modules: vec![Arc::new(Reads(Arc::clone(&reads)))],
            ..Default::default()
        });
        let context: Context = serde_json::from_value(case["context"].clone()).unwrap();
        for pass in 0..2 {
            reads.lock().unwrap().clear();
            let evaluation = if case["type"] == "flag" {
                f.evaluate_flag(case["feature"].as_str().unwrap(), Some(&context))
            } else {
                f.evaluate_global_variable(case["variable"].as_str().unwrap(), Some(&context), None)
            };
            if let Some(expected) = case.get("dependencies") {
                assert_eq!(
                    &json!(*reads.lock().unwrap()),
                    expected,
                    "{} pass {pass} dependencies",
                    case["name"]
                );
            }
            let actual = serde_json::to_value(evaluation).unwrap();
            for (key, expected) in case["expected"].as_object().unwrap() {
                if key != "value" {
                    assert!(
                        actual.get(key).is_some(),
                        "{}: {key} is absent",
                        case["name"]
                    );
                    subset(
                        &actual[key],
                        expected,
                        &format!("{} pass {pass} {key}", case["name"]),
                    );
                }
            }
            if case["type"] == "flag" {
                assert_eq!(
                    f.is_enabled(case["feature"].as_str().unwrap(), Some(&context)),
                    case["expected"]["enabled"].as_bool().unwrap_or(false),
                    "{} getter",
                    case["name"]
                );
            } else {
                let value = f
                    .get_global_variable(case["variable"].as_str().unwrap(), Some(&context), None)
                    .map(|v| v.to_json())
                    .unwrap_or(Value::Null);
                assert!(
                    json_equal(&value, &case["expected"]["value"]),
                    "{} getter: {value}",
                    case["name"]
                );
            }
        }
        assert_eq!(datafile, before);
        f.close();
        executed += 1;
    }
    assert_eq!(executed, cases.len());
}

#[test]
fn composition_all_cases_twice_and_sources_unchanged() {
    let fixture: Value =
        serde_json::from_str(include_str!("../conformance/sdk-composition.json")).unwrap();
    assert_eq!(fixture["version"], 2);
    assert_eq!(fixture["capability"], "composition-and-overrides");
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    let mut executed = 0;
    for case in cases {
        let datafile: DatafileContent =
            serde_json::from_value(fixture["datafile"].clone()).unwrap();
        let before = datafile.clone();
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(datafile.clone())),
            sticky_features: case
                .get("stickyFeatures")
                .map(|v| serde_json::from_value(v.clone()).unwrap()),
            sticky_variables: case
                .get("stickyVariables")
                .map(|v| serde_json::from_value(v.clone()).unwrap()),
            ..Default::default()
        });
        let context: Context = serde_json::from_value(case["context"].clone()).unwrap();
        let key = case["variable"].as_str().unwrap();
        for pass in 0..2 {
            assert!(
                json_equal(
                    &f.get_global_variable(key, Some(&context), None)
                        .map(|v| v.to_json())
                        .unwrap_or(Value::Null),
                    &case["expectedValue"]
                ),
                "{} pass {pass}",
                case["name"]
            );
            subset(
                &serde_json::to_value(f.evaluate_global_variable(key, Some(&context), None))
                    .unwrap(),
                &case["expectedEvaluation"],
                case["name"].as_str().unwrap(),
            );
        }
        assert_eq!(datafile, before);
        assert_eq!(
            f.get_global_variable("policy", None, None)
                .map(|v| v.to_json()),
            Some(
                if case["stickyVariables"].get("policy") == Some(&Value::Null) {
                    Value::Null
                } else {
                    json!({"limit":50,"methods":["card"]})
                }
            )
        );
        f.close();
        executed += 1;
    }
    assert_eq!(executed, cases.len());
}
