use featurevisor::{
    create_featurevisor, AttributeValue, Context, DatafileInput, FeaturevisorOptions, Operator,
    VariableValue,
};
use serde_json::{json, Value};

fn cases() -> Vec<(Value, Value, bool, bool)> {
    vec![
        (
            json!(["admin", 2, true, null]),
            json!(["missing", 2.0]),
            true,
            true,
        ),
        (json!(["admin", 2, true, null]), json!([true]), true, true),
        (json!(["admin", 2, true, null]), json!([null]), true, true),
        (json!(["admin"]), json!(["admin", "admin"]), true, true),
        (
            json!(["admin", "admin"]),
            json!(["other", "admin"]),
            true,
            true,
        ),
        (json!(["admin"]), json!(["admin", "other"]), true, true),
        (json!([1]), json!([true]), false, true),
        (json!([true]), json!([1]), false, true),
        (json!([false]), json!([0]), false, true),
        (json!(["1"]), json!([1]), false, true),
        (json!([1]), json!(["1"]), false, true),
        (json!(["true"]), json!([true]), false, true),
        (json!([{}, [1], "admin"]), json!(["admin"]), true, true),
        (json!([{}, [1]]), json!([null, 1]), false, true),
        (json!([]), json!([null]), false, true),
        (json!(["admin"]), json!([]), false, true),
        (json!([]), json!([]), false, true),
        (json!(null), json!([]), false, false),
        (json!("admin"), json!(["admin"]), false, false),
        (json!(1), json!([1]), false, false),
        (json!(true), json!([true]), false, false),
        (json!({}), json!([]), false, false),
        (json!(["admin"]), json!(null), false, false),
        (json!(["admin"]), json!("admin"), false, false),
        (json!(["admin"]), json!(1), false, false),
        (json!(["admin"]), json!(true), false, false),
        (json!(["admin"]), json!({}), false, false),
        (json!(["admin"]), json!(["admin", {}]), false, false),
        (json!(["admin"]), json!([[], "admin"]), false, false),
    ]
}

#[test]
fn includes_any_conditions_and_requirements_share_strict_membership() {
    for (actual, candidates, found, valid) in cases() {
        for operator in ["includesAny", "notIncludesAny"] {
            let expected = valid
                && if operator == "includesAny" {
                    found
                } else {
                    !found
                };
            let condition =
                json!({"attribute":"profile.items","operator":operator,"value":candidates});
            for source in [
                json!({"variable":"source","path":["items"]}),
                json!({"feature":"sourceFeature","variable":"items"}),
                json!({"variable":"source","path":["missing"]}),
            ] {
                let requirement_expected = expected && source["path"] != json!(["missing"]);
                let mut requirement = source;
                requirement["operator"] = json!(operator);
                requirement["value"] = candidates.clone();
                let datafile = json!({
                    "schemaVersion":"2", "revision":"includes-any", "segments":{"condition":{"conditions":condition}},
                    "features":{
                        "condition":{"bucketBy":"userId","traffic":[{"key":"all","segments":"condition","percentage":100000,"enabled":true}]},
                        "gate":{"bucketBy":"userId","conditions":[requirement],"traffic":[{"key":"all","segments":"*","percentage":100000,"enabled":true}]},
                        "sourceFeature":{"bucketBy":"userId","variablesSchema":{"items":{"type":"object","defaultValue":actual}},"traffic":[{"key":"all","segments":"*","percentage":100000,"enabled":true}]},
                        "override":{"bucketBy":"userId","variablesSchema":{"result":{"type":"boolean","defaultValue":false}},"traffic":[{"key":"all","segments":"*","percentage":100000,"enabled":true,"variableOverrides":{"result":[{"key":"matched","conditions":[requirement],"value":true}]}}]}
                    },
                    "variables":{
                        "source":{"type":"object","defaultValue":{"items":actual}},
                        "gate":{"type":"boolean","defaultValue":true,"disabledValue":false,"conditions":[requirement]}
                    }
                });
                let f = create_featurevisor(FeaturevisorOptions {
                    datafile: Some(DatafileInput::Json(datafile.to_string())),
                    ..Default::default()
                });
                let context: Context = [(
                    "profile".to_string(),
                    AttributeValue::from_json(json!({"items":actual})),
                )]
                .into();
                for _ in 0..2 {
                    assert_eq!(
                        f.is_enabled("condition", Some(&context)),
                        expected,
                        "{operator}: {actual} / {candidates}"
                    );
                    assert_eq!(
                        f.is_enabled("gate", None),
                        requirement_expected,
                        "requirement {operator}: {actual} / {candidates}"
                    );
                    assert_eq!(
                        f.get_global_variable("gate", None, None),
                        Some(VariableValue::Boolean(requirement_expected))
                    );
                    assert_eq!(
                        f.get_variable("override", "result", None, None),
                        Some(VariableValue::Boolean(requirement_expected))
                    );
                }
                f.close();
            }
        }
    }
}

#[test]
fn includes_any_wire_names_missing_paths_and_logical_groups() {
    for (name, operator) in [
        ("includesAny", Operator::IncludesAny),
        ("notIncludesAny", Operator::NotIncludesAny),
    ] {
        assert_eq!(
            serde_json::from_value::<Operator>(json!(name)).unwrap(),
            operator
        );
        assert_eq!(serde_json::to_value(operator).unwrap(), json!(name));
        let invalid = json!({"attribute":"profile.items","operator":name,"value":["admin",{}]});
        for (condition, expected) in [
            (invalid.clone(), false),
            (json!({"not":[invalid]}), true),
            (
                json!({"or":[invalid,{"attribute":"present","operator":"equals","value":true}]}),
                true,
            ),
        ] {
            let f = create_featurevisor(FeaturevisorOptions {
                datafile: Some(DatafileInput::Json(json!({"schemaVersion":"2","revision":"groups","segments":{"group":{"conditions":condition}},"features":{"flag":{"bucketBy":"userId","traffic":[{"key":"all","segments":"group","percentage":100000,"enabled":true}]}}}).to_string())),
                ..Default::default()
            });
            let context: Context = [("present".to_string(), AttributeValue::Boolean(true))].into();
            assert_eq!(f.is_enabled("flag", Some(&context)), expected);
            let mut present_context = context;
            present_context.insert(
                "profile".to_string(),
                AttributeValue::from_json(json!({"items":["admin"]})),
            );
            assert_eq!(f.is_enabled("flag", Some(&present_context)), expected);
            f.close();
        }
    }
}
