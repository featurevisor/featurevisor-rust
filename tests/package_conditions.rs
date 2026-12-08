//! Runs conformance/sdk-package-conditions.json: conditions in a package evaluation, as packages answer them.

use featurevisor::{
    create_featurevisor, AttributeValue, ConditionReader, Context, DatafileInput, Diagnostic,
    EvaluateOptions, FeaturevisorModule, FeaturevisorOptions, LogLevel, ModuleApi,
    PackageEvaluationRequest,
};
use serde_json::Value;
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
    assert_eq!(fixture["schemaVersion"], 1);
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        // Any warning or error other than an unknown construct failed the case for another reason.
        let others = Arc::new(Mutex::new(Vec::<String>::new()));
        let other = Arc::clone(&others);
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(fixture["datafile"].to_string())),
            context: Some(context_of(&fixture["context"])),
            log_level: Some(LogLevel::Warn),
            on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
                if diagnostic.code != "condition_unsupported" {
                    other.lock().unwrap().push(diagnostic.code.clone());
                }
            })),
            ..Default::default()
        });
        assert_eq!(
            f.get_revision(),
            fixture["datafile"]["revision"].as_str().unwrap(),
            "{}: loaded",
            case["name"]
        );
        if let Some(added) = case.get("module") {
            let _added = f
                .add_module(Arc::new(AddsContext(context_of(&added["context"]))))
                .unwrap();
        }
        let api = Arc::new(Mutex::new(None));
        let _remove = f.add_module(Arc::new(Capture(Arc::clone(&api)))).unwrap();
        let api = api.lock().unwrap().clone().unwrap();
        let mut readers: HashMap<String, ConditionReader> = HashMap::new();
        if let Some(input) = case.get("input") {
            let input = input.clone();
            // An absent key reads as nothing, which differs from null.
            readers.insert(
                "input".to_string(),
                Arc::new(move |path: &str| input.get(path).cloned()),
            );
        }
        let mut request = PackageEvaluationRequest::new("schema", "subject");
        if let Some(context) = case.get("context") {
            request = request.with_context(context_of(context));
        }
        // As written, and as JSON text, which Core writes and the check per text
        // and set of reader names serves. Conditions already written as text, or
        // a segment key, are passed as they are.
        let conditions = &case["conditions"];
        let text = match conditions {
            Value::String(_) => conditions.clone(),
            _ => Value::String(conditions.to_string()),
        };
        for (form, conditions) in [("as written", conditions), ("as text", &text)] {
            // Twice, so a cached answer is the answer, each in a package evaluation as a package makes one.
            for _ in 0..2 {
                let matched = api.evaluate(&request, |scope| {
                    scope.match_conditions(conditions, &readers)
                });
                assert_eq!(
                    Some(matched),
                    case["expected"].as_bool(),
                    "{} {form}",
                    case["name"]
                );
            }
        }
        assert_eq!(
            *others.lock().unwrap(),
            Vec::<String>::new(),
            "{}",
            case["name"]
        );
        drop(f);
    }
}
