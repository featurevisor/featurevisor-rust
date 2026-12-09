//! Conditions this SDK does not know fail closed and report
//! `condition_unsupported`, and a known comparison written wrongly does not
//! match, without failing the evaluation or stopping the datafile loading.

use featurevisor::{
    context, create_featurevisor, ConditionReader, DatafileInput, Diagnostic, EvaluationReason,
    Featurevisor, FeaturevisorModule, FeaturevisorOptions, LogLevel, MatchConditionsOptions,
    ModuleApi, PackageEvaluationRequest,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

type Seen = Arc<Mutex<Vec<Diagnostic>>>;

fn instance(datafile: Value) -> (Featurevisor, Seen) {
    let seen: Seen = Arc::default();
    let sink = Arc::clone(&seen);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        log_level: Some(LogLevel::Warn),
        on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
            sink.lock().unwrap().push(diagnostic.clone());
        })),
        ..Default::default()
    });
    (f, seen)
}

fn codes(seen: &Seen) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|diagnostic| diagnostic.code.clone())
        .collect()
}

fn flag(conditions: Value) -> Value {
    json!({"bucketBy": "userId", "traffic": [{"key": "rule", "conditions": conditions, "percentage": 100000}]})
}

fn datafile(features: Value) -> Value {
    json!({
        "schemaVersion": "4",
        "revision": "1",
        "featurevisorVersion": "4.99.0",
        "segments": {"future": {"conditions": {"attribute": "country", "operator": "equalsIgnoringCase", "value": "NL"}}},
        "features": features,
        "variables": {"threshold": {"type": "integer", "defaultValue": 5}}
    })
}

#[test]
fn a_known_comparison_written_wrongly_does_not_match_and_not_around_it_matches() {
    let wrong = [
        json!({"attribute": "country", "operator": 5, "value": "nl"}),
        json!({"attribute": "country", "value": "nl"}),
        json!({"attribute": 5, "operator": "equals", "value": "nl"}),
        json!({"attribute": "country", "operator": "matches", "value": "nl", "regexFlags": 5}),
        json!({"variable": "threshold", "operator": 5, "value": 5}),
        json!({"variable": "threshold", "value": 5}),
        json!({"variable": 5, "operator": "equals", "value": 5}),
        json!({"feature": 5, "variable": "threshold", "operator": "equals", "value": 5}),
        json!({"variable": "threshold", "operator": 5, "valueFrom": {"attribute": "cart"}}),
        json!({"feature": "other", "enabled": "yes"}),
        json!({"feature": "other", "variation": 5}),
        json!({"feature": 5}),
    ];
    for conditions in wrong {
        let (f, seen) = instance(datafile(json!({
            "subject": flag(conditions.clone()),
            "negated": flag(json!({"not": [conditions.clone()]})),
            "other": flag(json!("*")),
        })));
        assert_eq!(f.get_revision(), "1", "{conditions}: the datafile loads");
        let context = context!("userId" => "user-1", "country" => "nl", "cart" => 3);
        for pass in 1..=2 {
            let subject = f.evaluate_flag("subject", Some(&context));
            assert_eq!(subject.enabled, Some(false), "{conditions}: pass {pass}");
            assert_ne!(subject.reason, EvaluationReason::Error, "{conditions}");
            let negated = f.evaluate_flag("negated", Some(&context));
            assert_eq!(negated.enabled, Some(true), "{conditions}: pass {pass}");
            assert_eq!(negated.rule_key.as_deref(), Some("rule"), "{conditions}");
        }
        assert!(f.is_enabled("other", Some(&context)), "{conditions}");
        assert_eq!(codes(&seen), Vec::<String>::new(), "{conditions}");
    }
}

#[test]
fn a_path_part_that_is_not_text_or_a_whole_number_from_zero_finds_nothing() {
    // A missing left side matches `notEquals` with a literal, as JavaScript answers.
    for (path, operator, matches) in [
        (json!([-1]), "equals", false),
        (json!([0.5]), "equals", false),
        (json!([true]), "equals", false),
        (json!([-1]), "notEquals", true),
        (json!([0.5]), "notEquals", true),
        (json!([null]), "notEquals", true),
    ] {
        let conditions =
            json!({"variable": "list", "path": path, "operator": operator, "value": "a"});
        let mut data = datafile(json!({
            "subject": flag(conditions.clone()),
            "negated": flag(json!({"not": [conditions.clone()]})),
        }));
        data["variables"]["list"] = json!({"type": "array", "defaultValue": ["a", "b"]});
        let (f, seen) = instance(data);
        let context = context!("userId" => "user-1");
        assert_eq!(
            f.is_enabled("subject", Some(&context)),
            matches,
            "{conditions}"
        );
        assert_eq!(
            f.is_enabled("negated", Some(&context)),
            !matches,
            "{conditions}"
        );
        assert_eq!(codes(&seen), Vec::<String>::new(), "{conditions}");
    }
}

#[test]
fn a_variable_path_that_is_not_compiled_still_fails_its_evaluation_and_nothing_else() {
    // Core compiles every path, and JavaScript fails the evaluation for one it did not.
    let wrong = [
        json!({"attribute": "cart", "operator": "lessThan", "valueFrom": {"variable": "threshold", "path": "a.b"}}),
        json!({"variable": "threshold", "path": "a.b", "operator": "equals", "value": 5}),
    ];
    for conditions in wrong {
        let (f, seen) = instance(datafile(json!({
            "subject": flag(conditions.clone()),
            "negated": flag(json!({"not": [conditions.clone()]})),
            "other": flag(json!("*")),
        })));
        assert_eq!(f.get_revision(), "1", "{conditions}: the datafile loads");
        let context = context!("userId" => "user-1", "country" => "nl", "cart" => 3);
        for key in ["subject", "negated"] {
            let evaluation = f.evaluate_flag(key, Some(&context));
            assert_eq!(
                evaluation.reason,
                EvaluationReason::Error,
                "{conditions}: {key}"
            );
            assert_eq!(evaluation.enabled, None, "{conditions}: {key}");
        }
        assert!(f.is_enabled("other", Some(&context)), "{conditions}");
        let codes = codes(&seen);
        assert!(
            codes.iter().all(|code| code == "evaluation_error"),
            "{conditions}: {codes:?}"
        );
        assert!(!codes.is_empty(), "{conditions}");
    }
}

#[test]
fn an_unknown_construct_is_reported_once_per_definition_and_load() {
    let (f, seen) = instance(datafile(json!({
        "subject": {"bucketBy": "userId", "traffic": [
            {"key": "a", "conditions": {"not": [{"attribute": "country", "operator": "equals", "value": "de", "item": 1}]}, "percentage": 100000},
            {"key": "b", "conditions": {"attribute": "country", "operator": "equalsIgnoringCase", "value": "NL"}, "percentage": 100000},
            {"key": "c", "conditions": "*", "percentage": 100000}
        ]},
        "viaSegment": flag(json!({"not": ["future"]})),
    })));
    let context = context!("userId" => "user-1", "country" => "nl");
    for _ in 0..3 {
        let evaluation = f.evaluate_flag("subject", Some(&context));
        assert_eq!(evaluation.rule_key.as_deref(), Some("c"));
        assert!(!f.is_enabled("viaSegment", Some(&context)));
    }
    let reported: Vec<Value> = seen
        .lock()
        .unwrap()
        .iter()
        .map(|diagnostic| {
            assert_eq!(diagnostic.code, "condition_unsupported");
            assert_eq!(diagnostic.level, LogLevel::Warn);
            json!([
                diagnostic.details["entityType"],
                diagnostic.details["entityKey"],
                diagnostic.details["construct"],
                diagnostic.details["featurevisorVersion"]
            ])
        })
        .collect();
    assert_eq!(
        reported,
        vec![
            json!(["feature", "subject", "key item", "4.99.0"]),
            json!(["segment", "future", "operator equalsIgnoringCase", "4.99.0"]),
        ]
    );
    // A definition replaced by an update is checked and reported again.
    f.set_datafile(
        DatafileInput::Json(
            json!({"schemaVersion": "4", "revision": "2", "segments": {}, "features": {
                "subject": flag(json!({"attribute": "country", "operator": "sameAs", "value": "nl"}))
            }})
            .to_string(),
        ),
        false,
    );
    assert!(!f.is_enabled("subject", Some(&context)));
    assert!(!f.is_enabled("subject", Some(&context)));
    let last = seen.lock().unwrap().last().cloned().unwrap();
    assert_eq!(last.details["construct"], "operator sameAs");
    assert!(!last.details.contains_key("featurevisorVersion"));
    assert_eq!(seen.lock().unwrap().len(), 3);
}

#[test]
fn schema_2_reports_on_loading() {
    let (f, seen) = instance(json!({
        "schemaVersion": "2",
        "revision": "1",
        "featurevisorVersion": "3.9.0",
        "segments": {"future": {"conditions": "[{\"attribute\":\"country\",\"operator\":\"equals\",\"value\":\"nl\",\"caseInsensitive\":true}]"}},
        "features": {"subject": {"bucketBy": "userId", "traffic": [{"key": "rule", "segments": {"not": ["future"]}, "percentage": 100000, "enabled": true}]}}
    }));
    assert_eq!(codes(&seen), ["condition_unsupported"]);
    assert_eq!(
        seen.lock().unwrap()[0].details["construct"],
        "key caseInsensitive"
    );
    assert_eq!(
        seen.lock().unwrap()[0].details["featurevisorVersion"],
        "3.9.0"
    );
    assert!(!f.is_enabled(
        "subject",
        Some(&context!("userId" => "user-1", "country" => "de"))
    ));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

struct Capture(Arc<Mutex<Option<ModuleApi>>>);

impl FeaturevisorModule for Capture {
    fn name(&self) -> Option<&str> {
        Some("package")
    }

    fn setup(&self, api: &ModuleApi) {
        *self.0.lock().unwrap() = Some(api.clone());
    }
}

fn package(datafile: Value) -> (Featurevisor, ModuleApi, Seen) {
    let (f, seen) = instance(datafile);
    let api = Arc::new(Mutex::new(None));
    f.add_module(Arc::new(Capture(Arc::clone(&api))));
    let api = api.lock().unwrap().clone().unwrap();
    (f, api, seen)
}

fn input(value: Value) -> HashMap<String, ConditionReader> {
    HashMap::from([(
        "input".to_string(),
        Arc::new(move |path: &str| value.get(path).cloned()) as ConditionReader,
    )])
}

fn unsupported(seen: &Seen) -> Vec<Value> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|diagnostic| diagnostic.code == "condition_unsupported")
        .map(|diagnostic| {
            // Without a key, entityKey is left out rather than null.
            let key = diagnostic.details.get("entityKey");
            assert!(key.map_or(true, Value::is_string), "{key:?}");
            json!([
                diagnostic.details["entityType"],
                key,
                diagnostic.details["construct"]
            ])
        })
        .collect()
}

#[test]
fn a_package_reports_each_entry_once_whatever_text_holds_the_construct() {
    let (_f, api, seen) = package(datafile(json!({})));
    let readers = input(json!({"email": "a@example.com"}));
    let options = |key: Option<&str>| MatchConditionsOptions {
        kind: Some("schema".into()),
        key: key.map(str::to_string),
        readers: readers.clone(),
    };
    let context = context!("country" => "nl");
    for round in 0..3 {
        for key in [Some("signUp"), Some("checkout"), None] {
            for value in ["a", "b"] {
                // Two texts, one construct: the entry reports it once.
                let text =
                    json!([{"input": "email", "operator": "equalsIgnoringCase", "value": value}])
                        .to_string();
                assert!(
                    !api.match_conditions(&json!(text), Some(&context), &options(key)),
                    "{round}"
                );
                let object = json!({"not": [{"input": "email", "operator": "equals", "value": value, "trim": true}]});
                assert!(
                    !api.match_conditions(&object, Some(&context), &options(key)),
                    "{round}"
                );
            }
        }
    }
    assert_eq!(
        unsupported(&seen),
        vec![
            json!(["schema", "signUp", "operator equalsIgnoringCase"]),
            json!(["schema", "signUp", "key trim"]),
            json!(["schema", "checkout", "operator equalsIgnoringCase"]),
            json!(["schema", "checkout", "key trim"]),
            json!(["schema", null, "operator equalsIgnoringCase"]),
            json!(["schema", null, "key trim"]),
        ]
    );
    assert_eq!(codes(&seen).len(), 6, "nothing besides");
}

#[test]
fn a_package_leaf_is_known_only_with_its_reader() {
    let (_f, api, seen) = package(datafile(json!({})));
    let text = json!(json!({"input": "email", "operator": "equals", "value": "a"}).to_string());
    let with = |readers| MatchConditionsOptions {
        kind: Some("schema".into()),
        key: Some("signUp".into()),
        readers,
    };
    let empty = HashMap::new();
    let mut two = input(json!({"email": "a"}));
    two.insert("other".into(), Arc::new(|_: &str| None) as ConditionReader);
    for _ in 0..2 {
        assert!(!api.match_conditions(&text, None, &with(empty.clone())));
        assert!(api.match_conditions(&text, None, &with(input(json!({"email": "a"})))));
        assert!(api.match_conditions(&text, None, &with(two.clone())));
    }
    assert_eq!(
        unsupported(&seen),
        vec![json!([
            "schema",
            "signUp",
            "comparison input,operator,value"
        ])]
    );
}

#[test]
fn a_package_block_holding_a_segment_that_fails_closed_does_not_match_even_under_not() {
    let (_f, api, seen) = package(datafile(json!({})));
    let options = MatchConditionsOptions {
        kind: Some("schema".into()),
        key: Some("signUp".into()),
        readers: input(json!({"email": "a"})),
    };
    for conditions in [
        json!({"not": ["future"]}),
        json!({"not": [{"and": ["future", {"input": "email", "operator": "equals", "value": "b"}]}]}),
        json!({"or": [{"not": ["future"]}, {"input": "email", "operator": "equals", "value": "a"}]}),
    ] {
        assert!(
            !api.match_conditions(&conditions, Some(&context!("country" => "de")), &options),
            "{conditions}"
        );
        let evaluated = api.evaluate(
            &PackageEvaluationRequest::new("schema", "signUp"),
            |scope| scope.match_conditions(&conditions, &options.readers),
        );
        assert!(!evaluated, "{conditions}");
    }
    assert_eq!(
        codes(&seen),
        ["condition_unsupported"],
        "the segment reports, and nothing else does"
    );
}

#[test]
fn a_package_comparison_written_wrongly_does_not_match_and_not_around_it_matches() {
    let (_f, api, seen) = package(datafile(json!({})));
    let options = MatchConditionsOptions {
        kind: Some("schema".into()),
        key: Some("signUp".into()),
        readers: input(json!({"email": "a"})),
    };
    let context = context!("country" => "nl");
    for wrong in [
        json!({"attribute": "country", "value": "nl"}),
        json!({"attribute": "country", "operator": 5, "value": "nl"}),
        json!({"input": "email", "value": "a"}),
        json!({"input": "email", "operator": "equals", "valueFrom": {"variable": "threshold", "path": [-1]}}),
        json!({"variable": "threshold", "operator": 5, "value": 5}),
        json!({"feature": "other", "enabled": "yes"}),
    ] {
        let negated = json!({"not": [wrong.clone()]});
        // Built in code, and as the JSON text Core writes, which is cached by text.
        for (conditions, matches) in [
            (wrong.clone(), false),
            (negated.clone(), true),
            (json!(wrong.to_string()), false),
            (json!(negated.to_string()), true),
        ] {
            for _ in 0..2 {
                assert_eq!(
                    api.match_conditions(&conditions, Some(&context), &options),
                    matches,
                    "{conditions}"
                );
                let evaluated = api.evaluate(
                    &PackageEvaluationRequest::new("schema", "signUp"),
                    |scope| scope.match_conditions(&conditions, &options.readers),
                );
                assert_eq!(evaluated, matches, "{conditions}");
            }
        }
    }
    assert_eq!(codes(&seen), Vec::<String>::new(), "nothing reports");
}
