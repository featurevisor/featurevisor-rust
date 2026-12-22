//! Runs conformance/sdk-package-conditions.json: conditions in a package evaluation, as packages answer them.

use featurevisor::{
    create_featurevisor, AttributeValue, ConditionReader, Context, DatafileInput, Diagnostic,
    EvaluateOptions, FeaturevisorModule, FeaturevisorOptions, LogLevel, ModuleApi, PackageAnswer,
    PackageEvaluationRequest,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

struct Capture(Arc<Mutex<Option<ModuleApi>>>);

impl FeaturevisorModule for Capture {
    fn name(&self) -> Option<&str> {
        Some("package")
    }

    fn setup(&self, api: &ModuleApi) {
        *self.0.lock().unwrap() = Some(api.clone());
    }
}

/// A module whose `before_evaluation` merges this context over every evaluation's.
struct AddsContext(Context);

impl FeaturevisorModule for AddsContext {
    fn name(&self) -> Option<&str> {
        Some("context")
    }

    fn before_evaluation(&self, mut options: EvaluateOptions) -> EvaluateOptions {
        options.context.extend(self.0.clone());
        options
    }
}

fn context_of(value: &Value) -> Context {
    value
        .as_object()
        .map(|object| {
            object
                .iter()
                .map(|(key, item)| (key.clone(), AttributeValue::from_json(item.clone())))
                .collect()
        })
        .unwrap_or_default()
}

/// One `condition_unsupported` a package's conditions reported: its entry's kind and key.
fn report(diagnostic: &Diagnostic) -> Value {
    json!({
        "entityType": diagnostic.details.get("entityType"),
        "entityKey": diagnostic.details.get("entityKey"),
    })
}

/// Readers named in the order given, each reading the case's `input` by key. An absent key
/// reads as nothing, which differs from null. The readers are a `HashMap`, which keeps no
/// order, so the order a call lists cannot reach the SDK: its check keys reader names apart
/// from their order, which the case naming them in two orders pins.
fn readers_of(names: &[&str], input: &Value) -> HashMap<String, ConditionReader> {
    names
        .iter()
        .map(|name| {
            let input = input.clone();
            let reader: ConditionReader = Arc::new(move |path: &str| input.get(path).cloned());
            (name.to_string(), reader)
        })
        .collect()
}

/// Sets `value` at `path` in conditions the runner keeps, in place, as a package holding its
/// own conditions changes them. Text steps name an object's key, numbers a list's index.
fn patch(conditions: &mut Value, path: &[Value], value: &Value) {
    let (last, parents) = path.split_last().expect("a patch names a path");
    let mut target = conditions;
    for step in parents {
        target = match step {
            Value::String(key) => target.get_mut(key.as_str()),
            Value::Number(index) => target.get_mut(index.as_u64().unwrap() as usize),
            other => panic!("a path step {other}"),
        }
        .expect("a patch's path exists");
    }
    match last {
        Value::String(key) => {
            target
                .as_object_mut()
                .expect("an object")
                .insert(key.clone(), value.clone());
        }
        Value::Number(index) => {
            target.as_array_mut().expect("a list")[index.as_u64().unwrap() as usize] =
                value.clone();
        }
        other => panic!("a path step {other}"),
    }
}

/// Runs a case with conditions `given`, on a fresh instance, so each form reports what it
/// reports on its own. Returns how many matches it made.
fn run(fixture: &Value, case: &Value, given: &Value, form: &str) -> usize {
    let name = format!("{} {form}", case["name"].as_str().unwrap());
    // Any warning or error other than an unknown construct failed the case for another reason.
    let others = Arc::new(Mutex::new(Vec::<String>::new()));
    let reports = Arc::new(Mutex::new(Vec::<Value>::new()));
    let (other, reported) = (Arc::clone(&others), Arc::clone(&reports));
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(fixture["datafile"].to_string())),
        context: Some(context_of(&fixture["context"])),
        log_level: Some(LogLevel::Warn),
        on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
            if diagnostic.code == "condition_unsupported" {
                reported.lock().unwrap().push(report(diagnostic));
            } else {
                other.lock().unwrap().push(diagnostic.code.clone());
            }
        })),
        ..Default::default()
    });
    assert_eq!(
        f.get_revision(),
        fixture["datafile"]["revision"].as_str().unwrap(),
        "{name}: loaded"
    );
    if let Some(added) = case.get("module") {
        let _added = f
            .add_module(Arc::new(AddsContext(context_of(&added["context"]))))
            .unwrap();
    }
    let api = Arc::new(Mutex::new(None));
    let _remove = f.add_module(Arc::new(Capture(Arc::clone(&api)))).unwrap();
    let api = api.lock().unwrap().clone().unwrap();
    let input = case.get("input").cloned().unwrap_or(Value::Null);
    let default_readers: &[&str] = if case.get("input").is_some() {
        &["input"]
    } else {
        &[]
    };
    let context = case.get("context").map(context_of);
    let matches = |conditions: &Value, key: &str, names: &[&str]| {
        let mut request = PackageEvaluationRequest::new("schema", key);
        if let Some(context) = &context {
            request = request.with_context(context.clone());
        }
        let readers = readers_of(names, &input);
        api.read(&request, |scope| {
            scope.match_conditions(conditions, &readers)
        })
    };
    let mut made = 0;
    match case.get("calls") {
        None => {
            // Twice, so a cached answer is the answer, each in a package evaluation as a package makes one.
            for attempt in 1..=2 {
                assert_eq!(
                    Some(matches(given, "subject", default_readers)),
                    case["expected"].as_bool(),
                    "{name} attempt {attempt}"
                );
                made += 1;
            }
            let expected = case.get("reports").cloned().unwrap_or(json!([]));
            assert_eq!(
                Value::Array(std::mem::take(&mut *reports.lock().unwrap())),
                expected,
                "{name}: reports"
            );
        }
        Some(calls) => {
            // One conditions object the package keeps and changes, as a package holding its own may.
            let mut conditions = given.clone();
            for (index, call) in calls.as_array().unwrap().iter().enumerate() {
                for change in call["patch"].as_array().into_iter().flatten() {
                    patch(
                        &mut conditions,
                        change["path"].as_array().unwrap(),
                        &change["value"],
                    );
                }
                let names: Vec<&str> = match call.get("readers") {
                    Some(names) => names
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|name| name.as_str().unwrap())
                        .collect(),
                    None => default_readers.to_vec(),
                };
                let key = call["key"].as_str().unwrap_or("subject");
                assert_eq!(
                    Some(matches(&conditions, key, &names)),
                    call["expected"].as_bool(),
                    "{name} call {}",
                    index + 1
                );
                let expected = call.get("reports").cloned().unwrap_or(json!([]));
                assert_eq!(
                    Value::Array(std::mem::take(&mut *reports.lock().unwrap())),
                    expected,
                    "{name} call {}: reports",
                    index + 1
                );
                made += 1;
            }
        }
    }
    assert_eq!(*others.lock().unwrap(), Vec::<String>::new(), "{name}");
    drop(f);
    made
}

#[test]
fn package_conditions_conformance() {
    let fixture: Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/conformance/sdk-package-conditions.json"
        ))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(fixture["kind"], "featurevisor.sdk-package-conditions");
    assert_eq!(
        fixture["schemaVersion"], 3,
        "a fixture version this runner knows"
    );
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    let (mut as_text, mut calls) = (0, 0);
    for case in cases {
        let conditions = &case["conditions"];
        run(&fixture, case, conditions, "as written");
        if case.get("calls").is_some() {
            calls += case["calls"].as_array().unwrap().len();
        } else if conditions.is_object() || conditions.is_array() {
            // Conditions given as objects answer the same as the JSON text Core would write for them.
            run(
                &fixture,
                case,
                &Value::String(conditions.to_string()),
                "as text",
            );
            as_text += 1;
        }
    }
    assert!(as_text > 0 && calls > 0);
}

/// An instance with the fixture's datafile and context, a module holding the
/// package's API, and the codes of every diagnostic reported.
fn reading_instance(
    fixture: &Value,
    added: Option<&Value>,
) -> (
    featurevisor::Featurevisor,
    ModuleApi,
    Arc<Mutex<Vec<String>>>,
) {
    let reported = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&reported);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(fixture["datafile"].to_string())),
        context: Some(context_of(&fixture["context"])),
        log_level: Some(LogLevel::Error),
        on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
            seen.lock().unwrap().push(diagnostic.code.clone());
        })),
        ..Default::default()
    });
    if let Some(added) = added {
        let _ = f.add_module(Arc::new(AddsContext(context_of(&added["context"]))));
    }
    let api = Arc::new(Mutex::new(None));
    let _ = f.add_module(Arc::new(Capture(Arc::clone(&api))));
    let api = api.lock().unwrap().clone().unwrap();
    (f, api, reported)
}

#[test]
fn package_reads_conformance() {
    let fixture: Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/conformance/sdk-package-conditions.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let cases = fixture["reads"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let (_f, api, reported) = reading_instance(&fixture, case.get("module"));
        let mut request = PackageEvaluationRequest::new("schema", "subject");
        if let Some(context) = case.get("context") {
            request = request.with_context(context_of(context));
        }
        // Twice, so a cached answer is the answer.
        for attempt in 1..=2 {
            let read = api.read(&request, |scope| scope.read(&case["source"]));
            if case.get("missing") == Some(&json!(true)) {
                assert_eq!(read, None, "{name} attempt {attempt}");
            } else {
                assert_eq!(
                    read,
                    Some(case["expected"].clone()),
                    "{name} attempt {attempt}"
                );
            }
        }
        let expected: Vec<&str> = case
            .get("diagnostics")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|code| code.as_str().unwrap())
            .collect();
        let reported = reported.lock().unwrap();
        assert!(
            reported
                .iter()
                .all(|code| expected.contains(&code.as_str())),
            "{name}: unexpected diagnostics {reported:?}"
        );
    }
}

#[test]
fn a_read_that_fails_fails_the_whole_of_evaluate() {
    let fixture: Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/conformance/sdk-package-conditions.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let (_f, api, _reported) = reading_instance(&fixture, None);
    let request = PackageEvaluationRequest::new("schema", "subject");
    let evaluation = api.evaluate(&request, |scope| {
        assert_eq!(scope.read(&json!({"variable": "loop"})), None);
        assert!(scope.failed());
        // Nothing after the failure answers, whatever the callback does with it.
        assert_eq!(scope.read(&json!({"attribute": "country"})), None);
        PackageAnswer::new("valid")
    });
    assert_eq!(serde_json::to_value(&evaluation.reason).unwrap(), "error");
}
