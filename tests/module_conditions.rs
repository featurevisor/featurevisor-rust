//! match_conditions on the module API, as the JavaScript SDK's moduleConditions.spec.ts pins it.

use featurevisor::{
    context, create_featurevisor, AttributeValue, ConditionReader, DatafileInput, Diagnostic,
    EvaluateOptions, Evaluation, EvaluationDependency, EvaluationType, FeaturevisorModule,
    FeaturevisorOptions, MatchConditionsOptions, ModuleApi, PackageEvaluationRequest,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

struct Capture(Arc<Mutex<Option<ModuleApi>>>);

impl FeaturevisorModule for Capture {
    fn name(&self) -> Option<&str> {
        Some("@featurevisor/schemas")
    }

    fn setup(&self, api: &ModuleApi) {
        *self.0.lock().unwrap() = Some(api.clone());
    }
}

type Seen = Arc<Mutex<Vec<(String, Option<EvaluationDependency>)>>>;

struct Observer(Seen);

impl FeaturevisorModule for Observer {
    fn name(&self) -> Option<&str> {
        Some("observer")
    }

    fn after_evaluation(&self, evaluation: Evaluation, options: &EvaluateOptions) -> Evaluation {
        self.0.lock().unwrap().push((
            evaluation.feature_key.clone(),
            options.dependency_of.clone(),
        ));
        evaluation
    }
}

/// A module that adds context, as one reading a request's country would, and notes what it sees.
struct Geo {
    before: Arc<Mutex<Vec<String>>>,
    after: Seen,
}

impl FeaturevisorModule for Geo {
    fn name(&self) -> Option<&str> {
        Some("geo")
    }

    fn before_evaluation(&self, mut options: EvaluateOptions) -> EvaluateOptions {
        if let Some(entry) = options.entry() {
            let country = match options.context.get("country") {
                Some(AttributeValue::String(country)) => country.clone(),
                _ => String::new(),
            };
            self.before.lock().unwrap().push(format!(
                "{} {} {}",
                entry.kind,
                entry.key.clone().unwrap_or_default(),
                country
            ));
        }
        options
            .context
            .insert("country".into(), AttributeValue::String("nl".into()));
        options
    }

    fn after_evaluation(&self, evaluation: Evaluation, options: &EvaluateOptions) -> Evaluation {
        self.after.lock().unwrap().push((
            evaluation.feature_key.clone(),
            options.dependency_of.clone(),
        ));
        evaluation
    }
}

fn setup(modules: Vec<Arc<dyn FeaturevisorModule>>) -> (ModuleApi, Arc<Mutex<Vec<String>>>) {
    let diagnostics = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&diagnostics);
    let datafile = json!({
        "schemaVersion": "4",
        "revision": "1",
        "segments": {
            "dutch": { "hash": "d1", "conditions": [{ "attribute": "country", "operator": "equals", "value": "nl" }] },
            "payingDutch": { "hash": "p1", "conditions": { "and": ["dutch", { "feature": "paid" }] } }
        },
        "features": { "paid": { "hash": "f1", "bucketBy": "userId", "traffic": [{ "key": "everyone", "conditions": "*", "percentage": 100000 }] } },
        "variables": {}
    });
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        context: Some(context!("country" => "nl")),
        on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
            seen.lock().unwrap().push(diagnostic.code.clone())
        })),
        log_level: Some(featurevisor::LogLevel::Error),
        modules,
        ..Default::default()
    });
    let api = Arc::new(Mutex::new(None));
    let _remove = f.add_module(Arc::new(Capture(Arc::clone(&api)))).unwrap();
    let api = api.lock().unwrap().clone().unwrap();
    // The instance lives on through the test's clone.
    std::mem::forget(f);
    (api, diagnostics)
}

fn reader(value: Arc<Mutex<Value>>) -> MatchConditionsOptions {
    let read: ConditionReader =
        Arc::new(move |path: &str| value.lock().unwrap().get(path).cloned());
    MatchConditionsOptions {
        readers: HashMap::from([("input".to_string(), read)]),
        ..Default::default()
    }
}

#[test]
fn answers_attributes_segments_and_feature_leaves_with_the_engine() {
    let (api, diagnostics) = setup(Vec::new());
    let none = MatchConditionsOptions::default();
    assert!(api.match_conditions(&json!("*"), None, &none));
    assert!(api.match_conditions(
        &json!([{ "attribute": "country", "operator": "equals", "value": "nl" }]),
        None,
        &none
    ));
    assert!(!api.match_conditions(&json!("dutch"), Some(&context!("country" => "de")), &none));
    assert!(api.match_conditions(&json!("payingDutch"), None, &none));
    assert!(!api.match_conditions(&json!({ "not": [{ "feature": "paid" }] }), None, &none));
    // Conditions as JSON text, as Core writes them by default.
    assert!(api.match_conditions(&json!("[\"dutch\"]"), None, &none));
    assert!(diagnostics.lock().unwrap().is_empty());
}

#[test]
fn reads_leaves_only_the_package_knows_through_its_readers() {
    let (api, _) = setup(Vec::new());
    let value = Arc::new(Mutex::new(
        json!({ "accountType": "business", "password": "a", "confirm": "a", "nothing": null }),
    ));
    let readers = reader(Arc::clone(&value));
    let none = MatchConditionsOptions::default();
    assert!(api.match_conditions(&json!({ "and": ["dutch", { "input": "accountType", "operator": "equals", "value": "business" }] }), None, &readers));
    let same =
        json!({ "input": "confirm", "operator": "equals", "valueFrom": { "input": "password" } });
    assert!(api.match_conditions(&same, None, &readers));
    value.lock().unwrap()["confirm"] = json!("b");
    assert!(!api.match_conditions(&same, None, &readers));
    // value is always a value, even an object naming a reader.
    value.lock().unwrap()["confirm"] = json!("a");
    assert!(!api.match_conditions(
        &json!({ "input": "confirm", "operator": "equals", "value": { "input": "password" } }),
        None,
        &readers
    ));
    // A pattern read from a value never runs, nor a source no reader answers.
    assert!(!api.match_conditions(
        &json!({ "input": "confirm", "operator": "matches", "valueFrom": { "input": "password" } }),
        None,
        &readers
    ));
    assert!(!api.match_conditions(&json!({ "input": "confirm", "operator": "equals", "valueFrom": { "attribute": "country" } }), None, &readers));
    // Without a reader for its kind, a leaf does not match.
    assert!(!api.match_conditions(
        &json!({ "input": "accountType", "operator": "equals", "value": "business" }),
        None,
        &none
    ));
    // Absent differs from null.
    assert!(api.match_conditions(
        &json!({ "input": "missing", "operator": "notExists" }),
        None,
        &readers
    ));
    assert!(!api.match_conditions(
        &json!({ "input": "missing", "operator": "isNull" }),
        None,
        &readers
    ));
    assert!(api.match_conditions(
        &json!({ "input": "nothing", "operator": "isNull" }),
        None,
        &readers
    ));
    // An absent source compares as JavaScript's undefined: only an absent read equals it.
    assert!(!api.match_conditions(
        &json!({ "input": "nothing", "operator": "equals", "valueFrom": { "input": "missing" } }),
        None,
        &readers
    ));
    assert!(api.match_conditions(
        &json!({ "input": "missing", "operator": "equals", "valueFrom": { "input": "absent" } }),
        None,
        &readers
    ));
}

#[test]
fn gives_feature_leaves_to_modules_as_dependencies_of_the_packages_entry() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (api, _) = setup(vec![Arc::new(Observer(Arc::clone(&seen)))]);
    let options = MatchConditionsOptions {
        kind: Some("schema".into()),
        key: Some("signUp".into()),
        ..Default::default()
    };
    assert!(api.match_conditions(&json!([{ "feature": "paid" }]), None, &options));
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "paid");
    // Field by field, since a requester and its entry can gain fields.
    let parent = seen[0].1.as_ref().unwrap();
    assert_eq!(parent.evaluation_type, EvaluationType::Entry);
    assert_eq!(parent.feature_key, None);
    assert_eq!(parent.variable_key, None);
    let entry = parent.entry.as_ref().unwrap();
    assert_eq!(entry.kind, "schema");
    assert_eq!(entry.key.as_deref(), Some("signUp"));
}

#[test]
fn evaluates_the_entry_with_the_modules_a_getter_runs_and_answers_in_one_session() {
    let before = Arc::new(Mutex::new(Vec::new()));
    let after = Arc::new(Mutex::new(Vec::new()));
    let (api, _) = setup(vec![Arc::new(Geo {
        before: Arc::clone(&before),
        after: Arc::clone(&after),
    })]);
    let readers = HashMap::new();
    let request =
        PackageEvaluationRequest::new("schema", "signUp").with_context(context!("country" => "de"));

    let result = api.evaluate(&request, |scope| {
        (
            scope.context().get("country").cloned(),
            scope.match_conditions(&json!("dutch"), &readers),
            scope.match_conditions(&json!([{ "feature": "paid" }]), &readers),
            scope.match_conditions(&json!("payingDutch"), &readers),
        )
    });

    assert_eq!(
        result,
        (Some(AttributeValue::String("nl".into())), true, true, true)
    );
    assert_eq!(
        *before.lock().unwrap(),
        vec!["schema signUp de".to_string()]
    );
    // The feature is read once in the evaluation's session, for the entry.
    let after = after.lock().unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].0, "paid");
    let parent = after[0].1.as_ref().unwrap();
    assert_eq!(parent.evaluation_type, EvaluationType::Entry);
    let entry = parent.entry.as_ref().unwrap();
    assert_eq!(entry.kind, "schema");
    assert_eq!(entry.key.as_deref(), Some("signUp"));
}

#[test]
fn reports_evaluation_error_for_a_condition_that_cannot_be_answered() {
    let (api, diagnostics) = setup(Vec::new());
    let broken: ConditionReader = Arc::new(|_path: &str| panic!("broken reader"));
    let options = MatchConditionsOptions {
        readers: HashMap::from([("input".to_string(), broken)]),
        ..Default::default()
    };
    assert!(!api.match_conditions(
        &json!({ "input": "x", "operator": "equals", "value": 1 }),
        None,
        &options
    ));
    assert_eq!(*diagnostics.lock().unwrap(), vec!["evaluation_error"]);
}
