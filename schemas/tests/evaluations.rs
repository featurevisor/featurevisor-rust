//! Runs conformance/schemas-evaluations.json: what a schema validation tells modules,
//! through `after_evaluation` and `observe_evaluation`, and the result built from what
//! comes back.

use featurevisor::{
    create_featurevisor, AttributeValue, Context, DatafileInput, Diagnostic, EvaluateOptions,
    Evaluation, EvaluationType, FeaturevisorModule, FeaturevisorOptions, LogLevel,
    ObserveEvaluationOptions,
};
use featurevisor_schemas::Schemas;
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};

fn context_of(value: &Value) -> Context {
    value
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, item)| (key.clone(), AttributeValue::from_json(item.clone())))
        .collect()
}

/// A case's module: for an evaluation of its type, a copy with the fields in `set`.
struct Sets(Value);

impl FeaturevisorModule for Sets {
    fn after_evaluation(&self, mut evaluation: Evaluation, _: &EvaluateOptions) -> Evaluation {
        if self.0["type"] != evaluation.type_name() {
            return evaluation;
        }
        for (field, value) in self.0["set"].as_object().unwrap() {
            match field.as_str() {
                "reason" => evaluation.reason = serde_json::from_value(value.clone()).unwrap(),
                "details" => evaluation.details = Some(Arc::new(value.clone())),
                other => panic!("the runner cannot set {other}"),
            }
        }
        evaluation
    }
}

/// Records what each observer sees: type, key, source, reason and value.
struct Recorder(Arc<Mutex<Vec<Value>>>);

impl FeaturevisorModule for Recorder {
    fn observe_evaluation(&self, evaluation: &Evaluation, options: &ObserveEvaluationOptions<'_>) {
        let value = match evaluation.evaluation_type {
            EvaluationType::Flag => evaluation.enabled.map(Value::Bool),
            _ => evaluation.details.as_deref().cloned(),
        };
        let mut record = Map::new();
        record.insert("type".into(), evaluation.type_name().into());
        record.insert("key".into(), evaluation.key.clone().into());
        record.insert(
            "source".into(),
            serde_json::to_value(options.source).unwrap(),
        );
        record.insert(
            "reason".into(),
            serde_json::to_value(&evaluation.reason).unwrap(),
        );
        if let Some(value) = value {
            record.insert("value".into(), value);
        }
        self.0.lock().unwrap().push(Value::Object(record));
    }
}

/// Whether issues match as an unordered list, by path and code, and by mutation
/// only for an expected issue that gives one.
fn issues_match(actual: &[Value], expected: &[Value]) -> bool {
    let mut left: Vec<&Value> = actual.iter().collect();
    actual.len() == expected.len()
        && expected.iter().all(|wanted| {
            let found = left.iter().position(|issue| {
                issue["path"] == wanted["path"]
                    && issue["code"] == wanted["code"]
                    && wanted
                        .get("mutation")
                        .map_or(true, |mutation| &issue["mutation"] == mutation)
            });
            found.map(|index| left.remove(index)).is_some()
        })
}

/// A schema's details with issues in a fixed order, since they compare unordered.
fn sorted_details(mut observation: Value) -> Value {
    if let Some(issues) = observation["value"].get("issues").cloned() {
        let mut issues = issues.as_array().unwrap().clone();
        issues.sort_by_key(|issue| issue.to_string());
        observation["value"]["issues"] = Value::Array(issues);
    }
    observation
}

#[test]
fn schemas_evaluations_conformance() {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../conformance/schemas-evaluations.json"
    ))
    .unwrap();
    let fixture: Value = serde_json::from_str(&text).unwrap();
    // An unknown kind or version is refused before any case runs.
    assert_eq!(fixture["kind"], "featurevisor.schemas-evaluations");
    assert_eq!(fixture["schemaVersion"], 1);
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        // A module the runner cannot build fails the case clearly, before any is added.
        for module in case["modules"].as_array().into_iter().flatten() {
            for (phase, part) in module.as_object().unwrap() {
                assert_eq!(
                    phase, "afterEvaluation",
                    "{name}: the runner cannot build {phase}"
                );
                for key in part.as_object().unwrap().keys() {
                    assert!(
                        key == "type" || key == "set",
                        "{name}: the runner cannot build afterEvaluation's {key}"
                    );
                }
                for field in part["set"].as_object().unwrap().keys() {
                    assert!(
                        field == "reason" || field == "details",
                        "{name}: the runner cannot set {field}"
                    );
                }
            }
        }
        let diagnostics = Arc::new(Mutex::new(Vec::new()));
        let reported = Arc::clone(&diagnostics);
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(fixture["datafile"].to_string())),
            context: Some(context_of(&fixture["context"])),
            log_level: Some(LogLevel::Warn),
            on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
                if diagnostic.level <= LogLevel::Warn {
                    reported.lock().unwrap().push(diagnostic.code.clone());
                }
            })),
            ..Default::default()
        });
        for module in case["modules"].as_array().into_iter().flatten() {
            let _added = f
                .add_module(Arc::new(Sets(module["afterEvaluation"].clone())))
                .unwrap();
        }
        let observations = Arc::new(Mutex::new(Vec::new()));
        let _added = f
            .add_module(Arc::new(Recorder(Arc::clone(&observations))))
            .unwrap();
        let schemas = Schemas::new(&f);

        let result = schemas.validate(case["schema"].as_str().unwrap(), &case["value"], None);

        let expected = case["issues"].as_array().unwrap();
        let actual: Vec<Value> = result
            .issues
            .iter()
            .map(|issue| json!({ "path": issue.path, "code": issue.code, "mutation": issue.mutation }))
            .collect();
        assert!(
            issues_match(&actual, expected),
            "{name}: issues {actual:?}, expected {expected:?}"
        );
        let observed: Vec<Value> = observations
            .lock()
            .unwrap()
            .iter()
            .cloned()
            .map(sorted_details)
            .collect();
        let wanted: Vec<Value> = case["observations"]
            .as_array()
            .unwrap()
            .iter()
            .cloned()
            .map(sorted_details)
            .collect();
        assert_eq!(observed, wanted, "{name}: observations");
        let mut diagnostics = diagnostics.lock().unwrap().clone();
        diagnostics.sort();
        // A case without diagnostics expects none.
        let mut wanted: Vec<String> = case["diagnostics"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|code| code.as_str().unwrap().to_string())
            .collect();
        wanted.sort();
        assert_eq!(diagnostics, wanted, "{name}: diagnostics");
    }
}
