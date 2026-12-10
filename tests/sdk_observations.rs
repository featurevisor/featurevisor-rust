//! Runs conformance/sdk-observations.json: every evaluation runs `before_evaluation`, the
//! evaluation, `after_evaluation` and `observe_evaluation` once each, and an observer sees
//! what the caller gets.

use featurevisor::{
    create_featurevisor, AttributeValue, ConfigureBucketKeyOptions, Context, DatafileContent,
    DatafileInput, Diagnostic, EvaluateOptions, Evaluation, EvaluationReason, EvaluationType,
    Featurevisor, FeaturevisorModule, FeaturevisorOptions, LogLevel, ModuleApi,
    ObserveEvaluationOptions, OverrideOptions, PackageAnswer, PackageEvaluationRequest,
    SpawnOptions, VariableValue,
};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

fn fixture() -> Value {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/conformance/sdk-observations.json"
    ))
    .unwrap();
    let fixture: Value = serde_json::from_str(&text).unwrap();
    // An unknown kind or version is refused before any case runs.
    assert_eq!(fixture["kind"], "featurevisor.sdk-observations");
    assert_eq!(fixture["schemaVersion"], 1);
    fixture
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

/// An evaluation's type as the fixture writes it: a package entry's own kind, such as `test`.
fn reason_of(evaluation: &Evaluation) -> Value {
    serde_json::to_value(&evaluation.reason).unwrap()
}

/// What a module of the case does, as the fixture describes it.
struct CaseModule {
    name: String,
    spec: Value,
}

impl FeaturevisorModule for CaseModule {
    fn name(&self) -> Option<&str> {
        Some(&self.name)
    }

    fn before_evaluation(&self, mut options: EvaluateOptions) -> EvaluateOptions {
        let Some(before) = self.spec.get("beforeEvaluation") else {
            return options;
        };
        if let Some(throw_for) = before.get("throwFor") {
            let (kind, key) = match options.entry() {
                Some(entry) => (entry.kind.clone(), entry.key.clone().unwrap_or_default()),
                None => (
                    serde_json::to_value(options.evaluation_type)
                        .unwrap()
                        .as_str()
                        .unwrap()
                        .to_string(),
                    // A global variable has no feature, so its own key names it.
                    match (&options.feature_key, &options.variable_key) {
                        (feature, Some(variable)) if feature.is_empty() => variable.clone(),
                        (feature, _) => feature.clone(),
                    },
                ),
            };
            if throw_for["type"] == kind.as_str() && throw_for["key"] == key.as_str() {
                panic!("module failed");
            }
        }
        if let Some(context) = before.get("context") {
            options.context.extend(context_of(context));
        }
        if let Some(redirect) = before["featureKey"].get(&options.feature_key) {
            options.feature_key = redirect.as_str().unwrap().to_string();
        }
        options
    }

    fn bucket_key(&self, options: ConfigureBucketKeyOptions) -> String {
        if self.spec["bucketKey"]["throws"] == true {
            panic!("bucketKey failed");
        }
        options.bucket_key
    }

    fn after_evaluation(&self, mut evaluation: Evaluation, _: &EvaluateOptions) -> Evaluation {
        let Some(after) = self.spec.get("afterEvaluation") else {
            return evaluation;
        };
        if let Some(throw_for) = after.get("throwFor") {
            if throw_for["type"] == evaluation.type_name() && throw_for["key"] == evaluation.key {
                panic!("module failed");
            }
        }
        if after["type"] != evaluation.type_name() {
            return evaluation;
        }
        for (field, value) in after["set"].as_object().into_iter().flatten() {
            match field.as_str() {
                "enabled" => evaluation.enabled = value.as_bool(),
                "reason" => evaluation.reason = serde_json::from_value(value.clone()).unwrap(),
                "details" => evaluation.details = Some(Arc::new(value.clone())),
                other => panic!("the runner cannot set {other}"),
            }
        }
        evaluation
    }

    fn observe_evaluation(&self, _: &Evaluation, _: &ObserveEvaluationOptions<'_>) {
        if self.spec["observeEvaluation"]["throws"] == true {
            panic!("observer failed");
        }
    }
}

/// Records what `after_evaluation` gets and what each observer sees.
struct Recorder {
    after: Arc<Mutex<Vec<Value>>>,
    observations: Arc<Mutex<Vec<Value>>>,
    context_keys: Vec<String>,
}

impl FeaturevisorModule for Recorder {
    fn name(&self) -> Option<&str> {
        Some("recorder")
    }

    fn after_evaluation(&self, evaluation: Evaluation, _: &EvaluateOptions) -> Evaluation {
        self.after
            .lock()
            .unwrap()
            .push(json!({ "type": evaluation.type_name(), "key": evaluation.key }));
        evaluation
    }

    fn observe_evaluation(&self, evaluation: &Evaluation, options: &ObserveEvaluationOptions<'_>) {
        let value = match evaluation.evaluation_type {
            EvaluationType::Flag => evaluation.enabled.map(Value::Bool),
            EvaluationType::Variation => evaluation
                .variation_value
                .clone()
                .or_else(|| evaluation.variation.as_ref().map(|v| v.value.clone()))
                .map(Value::String),
            EvaluationType::Variable => evaluation.variable_value.as_ref().map(|v| v.to_json()),
            _ => evaluation.details.as_deref().cloned(),
        };
        let mut record = Map::new();
        record.insert("type".into(), evaluation.type_name().into());
        record.insert("key".into(), evaluation.key.clone().into());
        record.insert(
            "source".into(),
            serde_json::to_value(options.source).unwrap(),
        );
        record.insert("reason".into(), reason_of(evaluation));
        if let Some(value) = value {
            record.insert("value".into(), value);
        }
        if !self.context_keys.is_empty() {
            // A key the context lacks stays absent, never null.
            let context: Map<String, Value> = self
                .context_keys
                .iter()
                .filter_map(|key| Some((key.clone(), options.context.get(key)?.to_json())))
                .collect();
            record.insert("context".into(), Value::Object(context));
        }
        self.observations
            .lock()
            .unwrap()
            .push(Value::Object(record));
    }
}

struct Capture(Arc<Mutex<Option<ModuleApi>>>);

impl FeaturevisorModule for Capture {
    fn name(&self) -> Option<&str> {
        Some("package")
    }

    fn setup(&self, api: &ModuleApi) {
        *self.0.lock().unwrap() = Some(api.clone());
    }

    fn takes_part_in_evaluations(&self) -> bool {
        false
    }
}

fn arg_str(call: &Value, index: usize) -> &str {
    call["args"][index].as_str().unwrap()
}

fn keys(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|keys| {
            keys.iter()
                .map(|key| key.as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// A call's getter options, which only name the two defaults.
fn options_of(call: &Value) -> Option<OverrideOptions> {
    let options = call.get("options")?;
    for key in options.as_object().expect("an object").keys() {
        assert!(
            key == "defaultVariationValue" || key == "defaultVariableValue",
            "the runner cannot pass option {key}"
        );
    }
    Some(OverrideOptions {
        default_variation_value: options["defaultVariationValue"]
            .as_str()
            .map(str::to_string),
        default_variable_value: options
            .get("defaultVariableValue")
            .map(|value| VariableValue::from_json(value.clone())),
    })
}

/// A getter call on the instance or a child, with the fixture's arguments.
fn get(f: &Featurevisor, call: &Value) -> Value {
    // A call's options come after its keys and its context, an empty one when args give none.
    let options = options_of(call);
    let options = options.as_ref();
    let empty = Context::default();
    let context = options.map(|_| &empty);
    let args = call["args"].as_array().map(Vec::len).unwrap_or(0);
    let method = call["method"].as_str().unwrap();
    if let Some(child) = call.get("child") {
        let child = f.spawn(context_of(child), SpawnOptions::default());
        return match (method, args) {
            ("isEnabled", _) => json!(child.is_enabled(arg_str(call, 0), None)),
            ("getVariation", _) => json!(child.get_variation(arg_str(call, 0), context, options)),
            ("getVariable", 1) => json!(child
                .get_global_variable(arg_str(call, 0), context, options)
                .map(|v| v.to_json())),
            ("getVariable", _) => json!(child
                .get_variable(arg_str(call, 0), arg_str(call, 1), context, options)
                .map(|v| v.to_json())),
            ("getFeatureEvaluations", _) => json!(child.get_feature_evaluations(
                Some(&context_of(&call["args"][0])),
                &keys(&call["args"][1]),
                None
            )),
            ("getVariableEvaluations", _) => json!(child
                .get_global_variable_evaluations(
                    Some(&context_of(&call["args"][0])),
                    &keys(&call["args"][1]),
                    None
                )
                .into_iter()
                .map(|(k, v)| (k, v.to_json()))
                .collect::<HashMap<_, _>>()),
            other => panic!("unknown call {other:?}"),
        };
    }
    match (method, args) {
        ("isEnabled", _) => json!(f.is_enabled(arg_str(call, 0), None)),
        ("getVariation", _) => json!(f.get_variation(arg_str(call, 0), context, options)),
        ("getVariable", 1) => json!(f
            .get_global_variable(arg_str(call, 0), context, options)
            .map(|v| v.to_json())),
        ("getVariable", _) => json!(f
            .get_variable(arg_str(call, 0), arg_str(call, 1), context, options)
            .map(|v| v.to_json())),
        ("getFeatureEvaluations", _) => json!(f.get_feature_evaluations(
            Some(&context_of(&call["args"][0])),
            &keys(&call["args"][1]),
            None
        )),
        ("getVariableEvaluations", _) => json!(f
            .get_global_variable_evaluations(
                Some(&context_of(&call["args"][0])),
                &keys(&call["args"][1]),
                None
            )
            .into_iter()
            .map(|(k, v)| (k, v.to_json()))
            .collect::<HashMap<_, _>>()),
        other => panic!("unknown call {other:?}"),
    }
}

struct Outcome {
    observations: Vec<Value>,
    after: Vec<Value>,
    diagnostics: Vec<String>,
}

/// Fails clearly on a module behaviour this runner cannot build, before any module is
/// added, rather than as a panic inside a hook that the SDK would catch.
fn check_module_spec(name: &str, spec: &Value) {
    let known = |value: &Value, keys: &[&str], what: &str| {
        for key in value.as_object().expect("an object").keys() {
            assert!(
                keys.contains(&key.as_str()),
                "{name}: the runner cannot build {what} {key}"
            );
        }
    };
    known(
        spec,
        &[
            "beforeEvaluation",
            "afterEvaluation",
            "bucketKey",
            "observeEvaluation",
        ],
        "a module's",
    );
    if let Some(before) = spec.get("beforeEvaluation") {
        known(
            before,
            &["context", "throwFor", "featureKey"],
            "beforeEvaluation's",
        );
    }
    if let Some(after) = spec.get("afterEvaluation") {
        known(after, &["type", "set", "throwFor"], "afterEvaluation's");
        known(
            after.get("set").unwrap_or(&json!({})),
            &["enabled", "reason", "details"],
            "a field to set,",
        );
    }
    if let Some(bucket_key) = spec.get("bucketKey") {
        known(bucket_key, &["throws"], "bucketKey's");
    }
    if let Some(observe) = spec.get("observeEvaluation") {
        known(observe, &["throws"], "observeEvaluation's");
    }
}

fn run(fixture: &Value, case: &Value) -> Outcome {
    let name = case["name"].as_str().unwrap();
    let diagnostics = Arc::new(Mutex::new(Vec::new()));
    let reported = Arc::clone(&diagnostics);
    let datafile: DatafileContent = serde_json::from_value(fixture["datafile"].clone()).unwrap();
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Content(datafile.clone())),
        context: Some(context_of(&fixture["context"])),
        log_level: Some(LogLevel::Error),
        on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
            if diagnostic.level == LogLevel::Error {
                reported.lock().unwrap().push(diagnostic.code.clone());
            }
        })),
        ..Default::default()
    });
    for spec in case["modules"].as_array().into_iter().flatten() {
        check_module_spec(name, spec);
    }
    for (index, spec) in case["modules"].as_array().into_iter().flatten().enumerate() {
        let _added = f
            .add_module(Arc::new(CaseModule {
                name: format!("case-module-{index}"),
                spec: spec.clone(),
            }))
            .unwrap();
    }
    let after = Arc::new(Mutex::new(Vec::new()));
    let observations = Arc::new(Mutex::new(Vec::new()));
    let _added = f
        .add_module(Arc::new(Recorder {
            after: Arc::clone(&after),
            observations: Arc::clone(&observations),
            context_keys: keys(&case["observeContext"]),
        }))
        .unwrap();
    let captured = Arc::new(Mutex::new(None));
    let _added = f
        .add_module(Arc::new(Capture(Arc::clone(&captured))))
        .unwrap();
    let api = captured.lock().unwrap().clone().unwrap();

    for (index, call) in case["calls"].as_array().unwrap().iter().enumerate() {
        let method = call["method"].as_str().unwrap();
        let value = match method {
            "setDatafile" => {
                let mut next = datafile.clone();
                next.revision = call["revision"].as_str().unwrap().to_string();
                assert!(f.set_datafile(DatafileInput::Content(next), true));
                continue;
            }
            "evaluate" | "read" => {
                let entry = &call["entry"];
                let request = PackageEvaluationRequest::new(
                    entry["type"].as_str().unwrap(),
                    entry["key"].as_str().unwrap(),
                );
                let readers = HashMap::new();
                if method == "read" {
                    json!(api.read(&request, |scope| scope
                        .match_conditions(&entry["conditions"], &readers)))
                } else {
                    let caught = entry["catch"] == true;
                    assert!(
                        caught || entry.get("then").is_none(),
                        "{name}: then is matched only with catch"
                    );
                    let evaluation = api.evaluate(&request, |scope| {
                        let matched = scope.match_conditions(&entry["conditions"], &readers);
                        if caught {
                            // Rust has nothing to catch: a failed condition answers false. `then`
                            // is matched always, failed or not, so a dependency it reads again is
                            // read twice, and after a failure it answers false too, so a callback
                            // that goes on cannot answer in part.
                            let then = entry.get("then").expect("catch matches then");
                            let later = scope.match_conditions(then, &readers);
                            assert!(!(scope.failed() && later), "{name}: a failure is kept");
                        }
                        let mut details = Map::new();
                        details.insert("matched".into(), matched.into());
                        if let Some(region) = scope.context().get("region") {
                            details.insert("region".into(), region.to_json());
                        }
                        PackageAnswer::new("answered").with_details(Value::Object(details))
                    });
                    let mut value = json!({
                        "type": evaluation.type_name(),
                        "key": evaluation.key,
                        "reason": reason_of(&evaluation),
                    });
                    if evaluation.reason != EvaluationReason::Error {
                        value["details"] = evaluation
                            .details
                            .as_deref()
                            .cloned()
                            .unwrap_or(Value::Null);
                    }
                    value
                }
            }
            _ => get(&f, call),
        };
        if let Some(expected) = call.get("value") {
            assert_eq!(&value, expected, "{name}: call {}", index + 1);
        }
    }
    let observations = observations.lock().unwrap().clone();
    let after = after.lock().unwrap().clone();
    let diagnostics = diagnostics.lock().unwrap().clone();
    Outcome {
        observations,
        after,
        diagnostics,
    }
}

#[test]
fn sdk_observations_conformance() {
    let fixture = fixture();
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let outcome = run(&fixture, case);
        assert_eq!(
            Value::Array(outcome.observations),
            case["observations"],
            "{name}: observations"
        );
        if let Some(expected) = case.get("afterEvaluation") {
            assert_eq!(
                &Value::Array(outcome.after),
                expected,
                "{name}: afterEvaluation"
            );
        }
        let expected: Vec<String> = keys(&case["diagnostics"]);
        assert_eq!(outcome.diagnostics, expected, "{name}: diagnostics");
    }
}
