//! A schema validation as an evaluation, beyond what conformance/schemas-evaluations.json
//! pins: reads are not observed, details never carry a value or a message, an application's
//! panic reaches the caller once modules saw the evaluation fail, and checks in code run after
//! the evaluation with the context modules left.

use featurevisor::{
    context, create_featurevisor, DatafileInput, EvaluateOptions, Evaluation, Featurevisor,
    FeaturevisorModule, FeaturevisorOptions, LogLevel, ObserveEvaluationOptions,
};
use featurevisor_schemas::{HandleOptions, Refinement, Schemas, SchemasOptions};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

fn instance() -> Featurevisor {
    create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(
            json!({
                "schemaVersion": "4",
                "revision": "1",
                "segments": {},
                "features": {},
                "variables": {},
                "schemas": {
                    "signUp": {
                        "hash": "s1",
                        "type": "object",
                        "properties": {
                            "email": { "type": "string", "minLength": 3 },
                            "country": { "type": "string" },
                            "state": { "type": "string" }
                        },
                        "required": ["email"],
                        "messages": { "email": { "minLength": "At least {minLength} characters" } },
                        "mutations": [{
                            "key": "unitedStates",
                            "conditions": [{ "input": "country", "operator": "equals", "value": "US" }],
                            "operations": [{ "op": "set", "path": ["required"], "value": ["email", "state"] }]
                        }]
                    }
                }
            })
            .to_string(),
        )),
        context: Some(context!("userId" => "user-1")),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    })
}

/// Records what modules see of every evaluation, and adds `region` to the context.
struct Audit {
    observed: Arc<Mutex<Vec<Evaluation>>>,
    after: Arc<Mutex<Vec<String>>>,
}

impl FeaturevisorModule for Audit {
    fn before_evaluation(&self, mut options: EvaluateOptions) -> EvaluateOptions {
        options.context.insert("region".into(), "eu".into());
        options
    }

    fn after_evaluation(&self, evaluation: Evaluation, _: &EvaluateOptions) -> Evaluation {
        self.after.lock().unwrap().push(evaluation.key.clone());
        evaluation
    }

    fn observe_evaluation(&self, evaluation: &Evaluation, _: &ObserveEvaluationOptions<'_>) {
        self.observed.lock().unwrap().push(evaluation.clone());
    }
}

type Recorded<T> = Arc<Mutex<Vec<T>>>;

fn audited(f: &Featurevisor) -> (Recorded<Evaluation>, Recorded<String>) {
    let (observed, after) = (Arc::default(), Arc::default());
    let _added = f.add_module(Arc::new(Audit {
        observed: Arc::clone(&observed),
        after: Arc::clone(&after),
    }));
    (observed, after)
}

#[test]
fn details_name_each_issue_never_a_value_or_a_message() {
    let f = instance();
    let (observed, after) = audited(&f);
    let s = Schemas::new(&f);

    let result = s.validate("signUp", &json!({ "email": "a@b", "country": "US" }), None);

    assert_eq!(result.issues.len(), 1);
    let observed = observed.lock().unwrap();
    assert_eq!(observed.len(), 1);
    let details = observed[0].details.clone().unwrap();
    assert_eq!(
        details,
        json!({
            "valid": false,
            "hash": "s1",
            "issues": [{ "path": ["state"], "code": "required", "mutation": "unitedStates" }]
        })
    );
    let written = serde_json::to_string(&*observed).unwrap();
    assert!(
        !written.contains("a@b") && !written.contains("is required"),
        "{written}"
    );
    assert_eq!(*after.lock().unwrap(), ["signUp"]);
}

#[test]
fn describing_a_field_is_a_read_so_nothing_is_observed() {
    let f = instance();
    let (observed, after) = audited(&f);
    let s = Schemas::new(&f);

    let state = s
        .get("signUp")
        .with_input(&json!({ "country": "US" }), None)
        .field("state");
    assert!(state.constraints().required);

    assert!(observed.lock().unwrap().is_empty());
    assert!(after.lock().unwrap().is_empty());
}

#[test]
fn checks_in_code_run_after_the_evaluation_with_the_context_modules_left() {
    let f = instance();
    let (observed, _) = audited(&f);
    let s = Schemas::new(&f);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (regions, order) = (Arc::clone(&seen), Arc::clone(&observed));
    let handle = s.get_with(
        "signUp",
        HandleOptions::new().refine(Refinement::new("domain", "email", move |value, info| {
            // The schema's evaluation was already observed when a check runs.
            regions.lock().unwrap().push((
                info.context.get("region").cloned(),
                order.lock().unwrap().len(),
            ));
            Ok(value
                .as_str()
                .is_some_and(|email| email.ends_with("@example.com")))
        })),
    );

    let result = handle.validate(&json!({ "email": "ada@elsewhere.com" }), None);

    assert_eq!(
        result
            .issues
            .iter()
            .map(|issue| issue.code.as_str())
            .collect::<Vec<_>>(),
        ["refine"]
    );
    assert_eq!(*seen.lock().unwrap(), [(Some("eu".into()), 1)]);
    // The evaluation answers for the rules, which passed.
    let observed = observed.lock().unwrap();
    assert_eq!(serde_json::to_value(&observed[0].reason).unwrap(), "valid");
}

#[test]
fn a_panic_of_the_applications_own_reaches_the_caller_once_modules_saw_the_evaluation_fail() {
    let f = instance();
    let (observed, _) = audited(&f);
    let s = Schemas::with_options(
        &f,
        SchemasOptions::new().translate(|_, _| panic!("translator broke")),
    );

    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        s.validate("signUp", &json!({}), None)
    }))
    .unwrap_err();

    assert_eq!(panic.downcast_ref::<&str>(), Some(&"translator broke"));
    let reasons: Vec<Value> = observed
        .lock()
        .unwrap()
        .iter()
        .map(|evaluation| serde_json::to_value(&evaluation.reason).unwrap())
        .collect();
    assert_eq!(reasons, [json!("error")]);
    assert_eq!(
        observed.lock().unwrap()[0].error.as_deref(),
        Some("translator broke")
    );
}
