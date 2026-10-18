use super::test_checks::{
    evaluate_assertion_checks_detailed, CheckDiagnosticCollector, NativeCheckResolver,
};
use crate::{
    create_featurevisor, AttributeValue, Context, DatafileContent, DatafileInput, EvaluationReason,
    FeaturevisorOptions, LogLevel, VariableValue,
};
use serde_json::{json, Value};

#[test]
fn portable_semver_conditions_requirements_and_checks() {
    let fixture: Value =
        serde_json::from_str(include_str!("../../conformance/semver.json")).unwrap();
    assert_eq!(fixture["kind"], "featurevisor.semver");
    assert_eq!(fixture["version"], 1);
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    let mut executed = 0;
    for case in cases {
        for reverse in [false, true] {
            let (left, right) = if reverse {
                (&case["right"], &case["left"])
            } else {
                (&case["left"], &case["right"])
            };
            let order = case["order"].as_i64().map(|n| if reverse { -n } else { n });
            for (operator, expected) in [
                ("semverEquals", order == Some(0)),
                ("semverNotEquals", order.is_some_and(|n| n != 0)),
                ("semverGreaterThan", order.is_some_and(|n| n > 0)),
                ("semverGreaterThanOrEquals", order.is_some_and(|n| n >= 0)),
                ("semverLessThan", order.is_some_and(|n| n < 0)),
                ("semverLessThanOrEquals", order.is_some_and(|n| n <= 0)),
            ] {
                let label = format!("{} reverse={reverse} {operator}", case["name"]);
                let requirement = json!({"variable":"source","operator":operator,"value":right});
                let feature_requirement = json!({"feature":"sourceFeature","variable":"version","operator":operator,"value":right});
                let datafile: DatafileContent = serde_json::from_value(json!({
                    "schemaVersion":"2","revision":"semver","segments":{},
                    "features":{"condition":{"bucketBy":"userId","traffic":[],"force":[{
                        "conditions":{"attribute":"version","operator":operator,"value":right},"enabled":true
                    }]},
                    "sourceFeature":{"bucketBy":"userId","traffic":[],"force":[{"segments":"*","enabled":true}],
                        "variablesSchema":{"version":{"type":"string","defaultValue":left}}}},
                    "variables":{
                        "source":{"type":"string","defaultValue":left},
                        "subject":{"type":"boolean","defaultValue":true,"disabledValue":false,"conditions":[requirement]},
                        "negated":{"type":"boolean","defaultValue":true,"disabledValue":false,"conditions":[{"not":[requirement]}]},
                        "featureSubject":{"type":"boolean","defaultValue":true,"disabledValue":false,"conditions":[feature_requirement]},
                        "featureNegated":{"type":"boolean","defaultValue":true,"disabledValue":false,"conditions":[{"not":[feature_requirement]}]}
                    }
                })).unwrap();
                let diagnostics = CheckDiagnosticCollector::default();
                let sdk = create_featurevisor(FeaturevisorOptions {
                    datafile: Some(DatafileInput::Content(datafile.clone())),
                    log_level: Some(LogLevel::Fatal),
                    on_diagnostic: Some(diagnostics.handler()),
                    ..Default::default()
                });
                let context: Context = [(
                    "version".into(),
                    AttributeValue::String(left.as_str().unwrap().into()),
                )]
                .into();
                assert_eq!(
                    sdk.is_enabled("condition", Some(&context)),
                    expected,
                    "{label}"
                );
                for (variable, value) in [
                    ("subject", expected),
                    ("negated", !expected),
                    ("featureSubject", expected),
                    ("featureNegated", !expected),
                ] {
                    let evaluation = sdk.evaluate_global_variable(variable, None, None);
                    if order.is_none() {
                        assert_eq!(
                            evaluation.reason,
                            EvaluationReason::Error,
                            "{label} {variable}"
                        );
                    } else {
                        assert_eq!(
                            evaluation.variable_value,
                            Some(VariableValue::Boolean(value)),
                            "{label} {variable}"
                        );
                    }
                }
                let check = json!({"variable":"source","operator":operator,"compareTo":{"variable":"other"}});
                // Resolve the right operand through another evaluated variable as well.
                let mut check_datafile = serde_json::to_value(&datafile).unwrap();
                check_datafile["variables"]["other"] =
                    json!({"type":"string","defaultValue":right});
                let check_datafile: DatafileContent =
                    serde_json::from_value(check_datafile).unwrap();
                let checker = create_featurevisor(FeaturevisorOptions {
                    datafile: Some(DatafileInput::Content(check_datafile.clone())),
                    log_level: Some(LogLevel::Fatal),
                    ..Default::default()
                });
                for (node, matched) in [
                    (check.clone(), expected),
                    (json!({"not":[check]}), !expected),
                ] {
                    let outcome = evaluate_assertion_checks_detailed(
                        &json!({"checks":[node]}),
                        None,
                        &NativeCheckResolver::parent(&checker, diagnostics.clone()),
                        &check_datafile,
                        "",
                    );
                    assert_eq!(
                        outcome.had_error,
                        order.is_none(),
                        "{label}: {:?}",
                        outcome.failures
                    );
                    assert_eq!(
                        outcome.failures.is_empty(),
                        order.is_some() && matched,
                        "{label}"
                    );
                }
                checker.close();
                sdk.close();
            }
        }
        executed += 1;
    }
    assert_eq!(executed, cases.len());
}
