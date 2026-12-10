//! A schema validation as an evaluation, beyond what conformance/schemas-evaluations.json
//! pins: reads are not observed, details never carry a value or a message, an application's
//! panic reaches the caller once modules saw the evaluation fail, a condition that failed
//! stops the wording, and checks in code run after the evaluation with the context modules
//! left.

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
    let details = observed[0].details.as_deref().cloned().unwrap();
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

/// An instance whose `cyclic` schema has a mutation reading a feature that reads itself.
fn cyclic() -> Featurevisor {
    create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(
            json!({
                "schemaVersion": "4",
                "revision": "1",
                "segments": {},
                "features": {
                    "loop": { "hash": "f2", "bucketBy": "userId", "traffic": [{ "key": "self", "conditions": [{ "feature": "loop" }], "percentage": 100000 }] }
                },
                "variables": {},
                "schemas": {
                    "cyclic": {
                        "hash": "s3",
                        "type": "object",
                        "properties": { "email": { "type": "string" }, "country": { "type": "string" } },
                        "required": ["email"],
                        "mutations": [{
                            "key": "loops",
                            "conditions": [{ "feature": "loop" }],
                            "operations": [{ "op": "set", "path": ["required"], "value": ["email", "country"] }]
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

#[test]
fn the_translator_words_the_root_issue_of_a_value_failed_closed() {
    let f = cyclic();
    let s = Schemas::with_options(
        &f,
        SchemasOptions::new().translate(|issue, _| Some(format!("worded {}", issue.code))),
    );

    let result = s.validate("cyclic", &json!({ "email": "a@b" }), None);

    assert_eq!(result.issues.len(), 1);
    assert_eq!(result.issues[0].code, "refineError");
    assert_eq!(result.issues[0].message, "worded refineError");
}

#[test]
fn a_condition_that_failed_stops_the_wording_of_issues_nobody_sees() {
    let f = cyclic();
    let (observed, _) = audited(&f);
    let worded = Arc::new(Mutex::new(Vec::new()));
    let words = Arc::clone(&worded);
    let s = Schemas::with_options(
        &f,
        SchemasOptions::new().translate(move |issue, _| {
            words.lock().unwrap().push(issue.code.clone());
            if issue.code == "required" {
                panic!("the translator cannot word required");
            }
            None
        }),
    );

    // A missing email is an issue the result never shows, since the mutation's condition
    // failed the evaluation, so its wording never runs and cannot fail the caller.
    let result = s.validate("cyclic", &json!({}), None);

    assert_eq!(
        result
            .issues
            .iter()
            .map(|issue| issue.code.as_str())
            .collect::<Vec<_>>(),
        ["refineError"]
    );
    assert_eq!(*worded.lock().unwrap(), ["refineError"]);
    let reasons: Vec<Value> = observed
        .lock()
        .unwrap()
        .iter()
        .map(|evaluation| json!(evaluation.reason.as_str()))
        .collect();
    assert_eq!(reasons, [json!("error")]);
}

#[test]
fn a_field_in_a_root_view_with_a_check_is_observed_once() {
    let f = instance();
    let (observed, _) = audited(&f);
    let s = Schemas::new(&f);
    let handle = s.get_with(
        "signUp",
        HandleOptions::new().refine(
            Refinement::new("domain", "email", |value, _| {
                Ok(value
                    .as_str()
                    .is_some_and(|email| email.ends_with("@example.com")))
            })
            .reads(["country"]),
        ),
    );
    let field = handle
        .with_input(&json!({ "email": "a@b", "country": "NL" }), None)
        .field("email");

    let result = field.validate(&json!("ada@elsewhere.com"), None);

    assert_eq!(
        result
            .issues
            .iter()
            .map(|issue| issue.code.as_str())
            .collect::<Vec<_>>(),
        ["refine"]
    );
    // The root's issues the check reads are a read, so only the validation is observed.
    assert_eq!(observed.lock().unwrap().len(), 1);
}

#[test]
fn a_field_in_a_view_stops_at_a_condition_that_failed() {
    let f = cyclic();
    let worded = Arc::new(Mutex::new(Vec::new()));
    let words = Arc::clone(&worded);
    let s = Schemas::with_options(
        &f,
        SchemasOptions::new().translate(move |issue, _| {
            words.lock().unwrap().push(issue.code.clone());
            None
        }),
    );
    // The view's mutation reads a feature that reads itself, so the field's own issue,
    // a type, is never worded: only the root issue of the value failed closed is.
    let email = s
        .get("cyclic")
        .with_input(&json!({ "country": "NL" }), None)
        .field("email");

    let result = email.validate(&json!(5), None);

    assert_eq!(
        result
            .issues
            .iter()
            .map(|issue| issue.code.as_str())
            .collect::<Vec<_>>(),
        ["refineError"]
    );
    assert_eq!(*worded.lock().unwrap(), ["refineError"]);
    // Describing a field in the view keeps its rules as they are: the mutation that would
    // make country required is not applied.
    let country = s
        .get("cyclic")
        .with_input(&json!({ "country": "NL" }), None)
        .field("country");
    assert!(!country.constraints().required);
}

/// Returns each schema evaluation as a copy of its own, made the way a module may make one.
struct Copies(&'static str);

impl FeaturevisorModule for Copies {
    fn after_evaluation(&self, evaluation: Evaluation, _: &EvaluateOptions) -> Evaluation {
        if evaluation.type_name() != "schema" {
            return evaluation;
        }
        match self.0 {
            "clone" => evaluation.clone(),
            "json" => serde_json::from_value(serde_json::to_value(&evaluation).unwrap()).unwrap(),
            // A new evaluation built from the fields JavaScript writes, the reason as text.
            _ => serde_json::from_value(json!({
                "type": evaluation.type_name(),
                "key": evaluation.key,
                "reason": evaluation.reason.as_str(),
                "details": evaluation.details.as_deref(),
            }))
            .unwrap(),
        }
    }
}

#[test]
fn a_module_that_returns_a_copy_of_a_validation_changes_nothing() {
    let valid = json!({ "email": "a@b.c" });
    let invalid = json!({ "email": "a", "country": "US" });
    let issues = |result: &featurevisor_schemas::ValidationResult| {
        let mut issues: Vec<(String, String)> = result
            .issues
            .iter()
            .map(|issue| (format!("{:?}", issue.path), issue.code.clone()))
            .collect();
        issues.sort();
        issues
    };
    let expected = {
        let s = Schemas::new(&instance());
        (
            s.validate("signUp", &valid, None),
            s.validate("signUp", &invalid, None),
        )
    };
    assert!(expected.0.is_valid() && !expected.1.is_valid());
    for copy in ["clone", "json", "built"] {
        let f = instance();
        let _added = f.add_module(Arc::new(Copies(copy)));
        let s = Schemas::new(&f);
        let passed = s.validate("signUp", &valid, None);
        let failed = s.validate("signUp", &invalid, None);
        assert!(passed.is_valid(), "{copy}");
        assert!(!failed.is_valid(), "{copy}");
        assert_eq!(issues(&failed), issues(&expected.1), "{copy}");
    }
}

/// Writes into the first validation's details through `Arc::make_mut`.
struct Writes(std::sync::atomic::AtomicBool);

impl FeaturevisorModule for Writes {
    fn after_evaluation(&self, mut evaluation: Evaluation, _: &EvaluateOptions) -> Evaluation {
        if !self.0.swap(true, std::sync::atomic::Ordering::SeqCst) {
            if let Some(details) = evaluation.details.as_mut() {
                Arc::make_mut(details)["touched"] = json!(true);
            }
        }
        evaluation
    }
}

#[test]
fn details_shared_between_validations_stay_as_they_were_when_a_module_writes_its_own() {
    let f = instance();
    let _writes = f.add_module(Arc::new(Writes(Default::default())));
    let (observed, _) = audited(&f);
    let s = Schemas::new(&f);
    let valid = json!({ "email": "a@b.c" });

    assert!(s.validate("signUp", &valid, None).is_valid());
    assert!(s.validate("signUp", &valid, None).is_valid());

    // The shared valid answer is read only: a write copies it, and the next validation
    // answers the details it always had.
    let observed = observed.lock().unwrap();
    assert_eq!(observed[0].details.as_deref().unwrap()["touched"], true);
    assert_eq!(
        observed[1].details.as_deref().cloned().unwrap(),
        json!({ "valid": true, "hash": "s1", "issues": [] })
    );
}
