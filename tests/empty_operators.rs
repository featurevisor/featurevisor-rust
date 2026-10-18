use featurevisor::{
    create_featurevisor, AttributeValue, Context, DatafileInput, FeaturevisorOptions, Operator,
    PlainCondition,
};
use serde_json::json;
use std::collections::HashMap;

fn condition_datafile(conditions: serde_json::Value) -> featurevisor::DatafileContent {
    serde_json::from_value(json!({
        "schemaVersion": "2",
        "revision": "empty-operators",
        "segments": { "segment": { "conditions": conditions } },
        "features": {
            "feature": {
                "bucketBy": "userId",
                "traffic": [{ "key": "all", "segments": "segment", "percentage": 100000, "enabled": true }]
            }
        }
    }))
    .unwrap()
}

fn context_value(value: serde_json::Value) -> Context {
    HashMap::from([("value".to_string(), AttributeValue::from_json(value))])
}

#[test]
fn empty_operators_match_only_supported_shallow_values() {
    let cases = [
        ("empty string", json!(""), "empty", true),
        ("empty string is not nonempty", json!(""), "notEmpty", false),
        ("whitespace is nonempty", json!(" "), "notEmpty", true),
        ("empty array", json!([]), "empty", true),
        ("array containing null", json!([null]), "notEmpty", true),
        ("empty object", json!({}), "empty", true),
        (
            "object containing null",
            json!({"x": null}),
            "notEmpty",
            true,
        ),
        ("null is not empty", json!(null), "empty", false),
        ("null is not nonempty", json!(null), "notEmpty", false),
        ("number is unsupported", json!(0), "empty", false),
        ("boolean is unsupported", json!(false), "notEmpty", false),
    ];

    for (name, value, operator, expected) in cases {
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(condition_datafile(json!({
                "attribute": "value",
                "operator": operator
            })))),
            ..Default::default()
        });
        assert_eq!(
            f.is_enabled("feature", Some(&context_value(value))),
            expected,
            "{name}"
        );
        f.close();
    }

    for operator in ["empty", "notEmpty"] {
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(condition_datafile(json!({
                "attribute": "missing",
                "operator": operator
            })))),
            ..Default::default()
        });
        assert!(
            !f.is_enabled("feature", Some(&Context::new())),
            "{operator}"
        );
        f.close();
    }

    let date = featurevisor::chrono::DateTime::parse_from_rfc3339("2026-09-18T00:00:00Z").unwrap();
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Content(condition_datafile(json!({
            "attribute": "value",
            "operator": "notEmpty"
        })))),
        ..Default::default()
    });
    let date_context = HashMap::from([("value".to_string(), AttributeValue::Date(date))]);
    assert!(!f.is_enabled("feature", Some(&date_context)));
    f.close();
}

#[test]
fn empty_operators_round_trip_and_apply_to_nested_variable_requirements() {
    for (wire, expected) in [("empty", Operator::Empty), ("notEmpty", Operator::NotEmpty)] {
        let condition: PlainCondition = serde_json::from_value(json!({
            "attribute": "value",
            "operator": wire
        }))
        .unwrap();
        assert_eq!(condition.operator, expected);
        assert_eq!(serde_json::to_value(condition).unwrap()["operator"], wire);
    }

    let datafile = serde_json::from_value(json!({
        "schemaVersion":"2", "revision":"empty-requirements", "segments":{}, "features":{},
        "variables":{
            "source":{"type":"json","defaultValue":"{\"nested\":{\"emptyArray\":[],\"arrayWithNull\":[null],\"emptyObject\":{},\"objectWithNull\":{\"x\":null}},\"whitespace\":\" \",\"null\":null,\"number\":0}"},
            "emptyArray":{"type":"boolean","defaultValue":true,"disabledValue":false,"conditions":[{"variable":"source","path":["nested","emptyArray"],"operator":"empty"}]},
            "arrayWithNull":{"type":"boolean","defaultValue":true,"disabledValue":false,"conditions":[{"variable":"source","path":["nested","arrayWithNull"],"operator":"notEmpty"}]},
            "emptyObject":{"type":"boolean","defaultValue":true,"disabledValue":false,"conditions":[{"variable":"source","path":["nested","emptyObject"],"operator":"empty"}]},
            "objectWithNull":{"type":"boolean","defaultValue":true,"disabledValue":false,"conditions":[{"variable":"source","path":["nested","objectWithNull"],"operator":"notEmpty"}]},
            "whitespace":{"type":"boolean","defaultValue":true,"disabledValue":false,"conditions":[{"variable":"source","path":["whitespace"],"operator":"notEmpty"}]},
            "nullEmpty":{"type":"boolean","defaultValue":true,"disabledValue":false,"conditions":[{"variable":"source","path":["null"],"operator":"empty"}]},
            "nullNotEmpty":{"type":"boolean","defaultValue":true,"disabledValue":false,"conditions":[{"variable":"source","path":["null"],"operator":"notEmpty"}]},
            "missingNotEmpty":{"type":"boolean","defaultValue":true,"disabledValue":false,"conditions":[{"variable":"source","path":["missing"],"operator":"notEmpty"}]},
            "numberEmpty":{"type":"boolean","defaultValue":true,"disabledValue":false,"conditions":[{"variable":"source","path":["number"],"operator":"empty"}]}
        }
    }))
    .unwrap();
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Content(datafile)),
        ..Default::default()
    });

    for key in [
        "emptyArray",
        "arrayWithNull",
        "emptyObject",
        "objectWithNull",
        "whitespace",
    ] {
        assert_eq!(
            f.get_global_variable_boolean(key, None, None),
            Some(true),
            "{key}"
        );
    }
    for key in [
        "nullEmpty",
        "nullNotEmpty",
        "missingNotEmpty",
        "numberEmpty",
    ] {
        assert_eq!(
            f.get_global_variable_boolean(key, None, None),
            Some(false),
            "{key}"
        );
    }
    f.close();
}
