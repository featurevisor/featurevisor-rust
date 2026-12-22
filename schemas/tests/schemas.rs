//! What is the Rust package's own: values, parse, messages, checks in code, patterns, lifecycle and threads.

use featurevisor::{
    context, create_featurevisor, AttributeValue, DatafileInput, Diagnostic, EvaluateOptions,
    Featurevisor, FeaturevisorModule, FeaturevisorOptions, LogLevel,
};
use featurevisor_schemas::{
    HandleOptions, Message, OptionSource, ParseError, Refinement, SchemaOption, Schemas,
    SchemasOptions, Translator,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const SCHEMAS: &str = r#"{
  "signUp": {"hash": "s1", "type": "object",
    "properties": {
      "username": {"type": "string", "minLength": 3, "annotations": {"title": "Username"}},
      "password": {"type": "string", "minLength": 8},
      "confirm": {"type": "string"},
      "city": {"type": "string"},
      "country": {"type": "string", "enum": ["nl", "de"]},
      "code": {"type": "string", "pattern": "^[A-Z]{2}$"},
      "tags": {"type": "array", "items": {"type": "string"}}
    },
    "required": ["username", "password"]},
  "spaced": {"hash": "p1", "type": "string", "pattern": "^a\\sb$"},
  "braces": {"hash": "b1", "type": "string", "pattern": "^a{$"},
  "dots": {"hash": "d1", "type": "string", "pattern": "^a.b$"},
  "hexless": {"hash": "h1", "type": "string", "pattern": "^\\h$"},
  "broken": {"hash": "x1", "type": "string", "pattern": "^(a)\\1$"}
}"#;

fn datafile(revision: &str, schemas: &str) -> DatafileInput {
    DatafileInput::Json(format!(
        r#"{{"schemaVersion":"4","revision":"{revision}","segments":{{}},"features":{{}},"variables":{{}},"schemas":{schemas}}}"#
    ))
}

fn instance() -> (Featurevisor, Arc<Mutex<Vec<String>>>) {
    let diagnostics = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&diagnostics);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile("1", SCHEMAS)),
        log_level: Some(LogLevel::Warn),
        on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
            seen.lock().unwrap().push(diagnostic.code.clone())
        })),
        ..Default::default()
    });
    (f, diagnostics)
}

fn valid() -> Value {
    json!({ "username": "ada", "password": "long enough", "confirm": "long enough" })
}

fn codes(issues: &[featurevisor_schemas::SchemaIssue]) -> Vec<&str> {
    issues.iter().map(|issue| issue.code.as_str()).collect()
}

/// A module that adds the country, as one reading a request's would, and notes what it evaluates.
struct Geo(Arc<Mutex<Vec<String>>>);

impl FeaturevisorModule for Geo {
    fn name(&self) -> Option<&str> {
        Some("geo")
    }

    fn before_evaluation(&self, mut options: EvaluateOptions) -> EvaluateOptions {
        let entry = options
            .entry()
            .map(|entry| format!("{} {}", entry.kind, entry.key.clone().unwrap_or_default()));
        self.0.lock().unwrap().push(entry.unwrap_or_default());
        options
            .context
            .insert("country".into(), AttributeValue::String("nl".into()));
        options
    }
}

#[test]
fn gives_the_context_a_module_adds_to_mutations_issue_entries_and_views_as_it_gives_it_to_flags() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let schemas = r#"{"signUp":{"hash":"s1","type":"object","properties":{"taxId":{"type":"string"},"name":{"type":"string"}},"required":[],
      "mutations":[{"key":"dutch","conditions":[{"attribute":"country","operator":"equals","value":"nl"}],"operations":[{"op":"appendUnique","path":["required"],"value":"taxId"}]}],
      "issues":[{"key":"noAda","conditions":["dutch",{"input":"name","operator":"equals","value":"Ada"}],"path":"name","message":"Pick another name"}]}}"#;
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(format!(
            r#"{{"schemaVersion":"4","revision":"1","features":{{}},"variables":{{}},"segments":{{"dutch":{{"conditions":[{{"attribute":"country","operator":"equals","value":"nl"}}]}}}},"schemas":{schemas}}}"#
        ))),
        log_level: Some(LogLevel::Fatal),
        modules: vec![Arc::new(Geo(Arc::clone(&seen)))],
        ..Default::default()
    });
    let s = Schemas::new(&f);
    let at = |issues: &[featurevisor_schemas::SchemaIssue]| {
        issues
            .iter()
            .map(|issue| {
                let path: Vec<String> = issue.path.iter().map(ToString::to_string).collect();
                format!("{} {}", issue.code, path.join("."))
            })
            .collect::<Vec<_>>()
    };

    // The entry about the name reads no field, so a missing VAT number does not hold it back.
    assert_eq!(
        at(&s.validate("signUp", &json!({ "name": "Ada" }), None).issues),
        vec!["required taxId", "refine name"]
    );
    assert_eq!(
        at(&s
            .validate("signUp", &json!({ "name": "Ada", "taxId": "x" }), None)
            .issues),
        vec!["refine name"]
    );
    assert!(
        s.get("signUp")
            .with_input(&json!({}), None)
            .field("taxId")
            .constraints()
            .required
    );
    // One evaluation per validation and per view, each the schema's own.
    let seen = seen.lock().unwrap();
    assert!(!seen.is_empty());
    assert!(seen.iter().all(|entry| entry == "schema signUp"));
}

#[derive(Debug, Deserialize, PartialEq)]
struct SignUp {
    username: String,
    password: String,
}

#[test]
fn validates_json_values_and_parses_into_a_type() {
    let (f, _) = instance();
    let schemas = Schemas::new(&f);
    assert!(schemas.validate("signUp", &valid(), None).is_valid());
    let result = schemas.validate(
        "signUp",
        &json!({ "username": "ad", "password": "short" }),
        None,
    );
    assert_eq!(codes(&result.issues), ["minLength", "minLength"]);
    assert_eq!(
        schemas
            .validate(
                "signUp",
                &json!({ "username": 5, "password": "long enough" }),
                None
            )
            .issues[0]
            .params["received"],
        "number"
    );
    // An empty object and an empty array stay apart.
    assert_eq!(
        schemas.validate("signUp", &json!([]), None).issues[0].params["received"],
        "array"
    );
    let parsed: SignUp = schemas.parse("signUp", &valid(), None).unwrap();
    assert_eq!(
        parsed,
        SignUp {
            username: "ada".into(),
            password: "long enough".into()
        }
    );
    match schemas.parse::<SignUp>("signUp", &json!({ "password": "x" }), None) {
        Err(ParseError::Invalid(error)) => {
            assert_eq!(error.schema, "signUp");
            assert_eq!(error.to_string(), "signUp: 2 issues. Username is required.");
            assert_eq!(
                error.flattened().field_errors["password"],
                [r#"Value at "password" must be at least 8 characters long (got 1)."#]
            );
        }
        other => panic!("expected an invalid value, got {other:?}"),
    }
    // A value that passes but is not the type asked for.
    assert!(matches!(
        schemas.parse::<Vec<String>>("signUp", &valid(), None),
        Err(ParseError::Deserialize(_))
    ));
    let issue = serde_json::to_value(
        &schemas
            .validate("signUp", &json!({ "password": "long enough" }), None)
            .issues[0],
    )
    .unwrap();
    assert_eq!(
        issue,
        json!({ "message": "Username is required.", "path": ["username"], "code": "required",
                "params": { "key": "username", "title": "Username" }, "schema": "signUp" })
    );
    assert_eq!(
        serde_json::to_value(schemas.validate("signUp", &valid(), None).flattened()).unwrap(),
        json!({ "formErrors": [], "fieldErrors": {} })
    );
}

#[test]
fn words_issues_from_the_form_the_application_and_the_translator() {
    let (f, _) = instance();
    let schemas = Schemas::with_options(
        &f,
        SchemasOptions::new()
            .message("required", "{title} is needed")
            .message(
                "minLength",
                Message::function(|params: &Map<String, Value>, _| {
                    format!("At least {}", params["minLength"])
                }),
            ),
    );
    let mut messages: Vec<String> = schemas
        .validate("signUp", &json!({ "password": "x" }), None)
        .issues
        .into_iter()
        .map(|issue| issue.message)
        .collect();
    messages.sort();
    assert_eq!(messages, ["At least 8", "Username is needed"]);
    let form = schemas.get_with(
        "signUp",
        HandleOptions::new().message(
            "password",
            "minLength",
            "Use {minLength} characters or more",
        ),
    );
    let mut messages: Vec<String> = form
        .validate(&json!({ "password": "x" }), None)
        .issues
        .into_iter()
        .map(|issue| issue.message)
        .collect();
    messages.sort();
    assert_eq!(messages, ["Use 8 characters or more", "Username is needed"]);
    let translate: Translator =
        Arc::new(|issue, _| (issue.code == "required").then(|| "Vereist".to_string()));
    let translated = Schemas::with_options(
        &f,
        SchemasOptions::new().translate(move |issue, info| translate(issue, info)),
    );
    assert_eq!(
        translated
            .validate("signUp", &json!({ "password": "long enough" }), None)
            .issues[0]
            .message,
        "Vereist"
    );
}

#[test]
fn runs_refinements_after_the_rules_where_they_found_nothing() {
    let (f, _) = instance();
    let sign_up = Schemas::new(&f).get_with(
        "signUp",
        HandleOptions::new()
            .refine(
                Refinement::new("passwordsMatch", "confirm", |value, info| {
                    Ok(Some(value) == info.read("password"))
                })
                .reads(["password"])
                .message("Passwords must match"),
            )
            .refine(Refinement::new("usernameFree", "username", |value, _| {
                Ok(value != "taken")
            }))
            .refine(Refinement::new("unreachable", "city", |_, _| {
                Err("service down".into())
            })),
    );
    assert!(sign_up.validate(&valid(), None).is_valid());
    let result = sign_up.validate(&json!({ "username": "taken", "password": "long enough", "confirm": "other", "city": "Utrecht" }), None);
    assert_eq!(codes(&result.issues), ["refine", "refine", "refineError"]);
    assert_eq!(result.issues[0].message, "Passwords must match");
    assert_eq!(
        Value::Object(result.issues[1].params.clone()),
        json!({ "refine": "usernameFree", "title": "Username" })
    );
    assert_eq!(
        result.issues[2].message,
        r#"Value at "city" could not be checked."#
    );
    // A rule's issue at the field, or in a field a check reads, holds the check back.
    let held = sign_up.validate(
        &json!({ "username": "ab", "password": "short", "confirm": "other" }),
        None,
    );
    assert_eq!(codes(&held.issues), ["minLength", "minLength"]);
    // A check that panics reports refineError too.
    let panicking = Schemas::new(&f).get_with(
        "signUp",
        HandleOptions::new().refine(Refinement::new("broken", "username", |_, _| {
            panic!("broken check")
        })),
    );
    assert_eq!(
        codes(&panicking.validate(&valid(), None).issues),
        ["refineError"]
    );
}

#[test]
fn looks_up_values_and_suggests_choices_from_option_sources() {
    let (f, _) = instance();
    let cities = Arc::new(HashMap::from([
        ("utrecht", "Utrecht"),
        ("rotterdam", "Rotterdam"),
        ("amsterdam", "Amsterdam"),
    ]));
    let (searched, looked) = (Arc::clone(&cities), Arc::clone(&cities));
    let source = OptionSource::new("cities", "city")
        .search(move |query, _| {
            let mut found: Vec<SchemaOption> = searched
                .iter()
                .filter(|(_, title)| title.to_lowercase().starts_with(&query.to_lowercase()))
                .map(|(value, title)| SchemaOption::new(*value).with("title", *title))
                .collect();
            found.sort_by(|left, right| left.title().cmp(&right.title()));
            Ok(found)
        })
        .lookup(move |value, _| {
            Ok(value
                .as_str()
                .and_then(|value| looked.get(value))
                .map(|title| Map::from_iter([("title".to_string(), Value::from(*title))])))
        });
    let sign_up = Schemas::new(&f).get_with("signUp", HandleOptions::new().option_source(source));
    let city = sign_up.field("city");
    assert!(city.can_search());
    assert!(!sign_up.field("username").can_search());
    let suggestions = city.search("ut", None).unwrap();
    assert_eq!(
        suggestions
            .iter()
            .map(|option| option.value.clone())
            .collect::<Vec<_>>(),
        [json!("utrecht")]
    );
    assert_eq!(suggestions[0].title(), Some("Utrecht"));
    assert_eq!(
        city.lookup(&json!("rotterdam"), None)
            .unwrap()
            .unwrap()
            .title(),
        Some("Rotterdam")
    );
    assert!(city.lookup(&json!("amstelveen"), None).unwrap().is_none());
    // The schema's own choices come first.
    assert_eq!(
        sign_up
            .field("country")
            .lookup(&json!("nl"), None)
            .unwrap()
            .unwrap()
            .value,
        json!("nl")
    );
    let result = sign_up.validate(
        &json!({ "username": "ada", "password": "long enough", "city": "amstelveen" }),
        None,
    );
    assert_eq!(codes(&result.issues), ["enum"]);
    assert_eq!(
        Value::Object(result.issues[0].params.clone()),
        json!({ "optionSource": "cities" })
    );
    assert_eq!(
        result.issues[0].message,
        r#"Value at "city" is not one of its choices."#
    );
}

#[test]
fn reads_patterns_as_javascript_does() {
    let (f, diagnostics) = instance();
    let schemas = Schemas::new(&f);
    let code = |text: &str| {
        let mut value = valid();
        value["code"] = json!(text);
        value
    };
    // Anchors are the start and end of the value, never of a line.
    assert!(schemas.is_valid("signUp", &code("DE"), None));
    assert!(!schemas.is_valid("signUp", &code("DE\n"), None));
    // A whitespace class takes JavaScript's whitespace, such as a no break space and the BOM, and not NEL.
    assert!(schemas.is_valid("spaced", &json!("a\u{A0}b"), None));
    assert!(schemas.is_valid("spaced", &json!("a\u{FEFF}b"), None));
    assert!(!schemas.is_valid("spaced", &json!("a\u{85}b"), None));
    // A brace that starts no quantifier, or an escape without a meaning such as \h, does not compile
    // with the u flag, so it fails every value, as in JavaScript.
    assert!(!schemas.is_valid("braces", &json!("a{"), None));
    assert!(schemas.is_valid("dots", &json!("a\u{85}b"), None));
    assert!(!schemas.is_valid("dots", &json!("a\rb"), None));
    // The u flag reads code points, so a dot takes an emoji whole.
    assert!(schemas.is_valid("dots", &json!("a\u{1F600}b"), None));
    assert!(!schemas.is_valid("hexless", &json!("h"), None));
    // A back reference, which the regex crate has not, fails every value, and says so once.
    assert_eq!(
        codes(&schemas.validate("broken", &json!("aa"), None).issues),
        ["pattern"]
    );
    schemas.validate("broken", &json!("b"), None);
    assert_eq!(
        diagnostics
            .lock()
            .unwrap()
            .iter()
            .filter(|code| *code == "schema_pattern_unsupported")
            .count(),
        3
    );
}

#[test]
fn reports_a_missing_schema_or_field_as_an_issue_once() {
    let (f, diagnostics) = instance();
    let schemas = Schemas::new(&f);
    let missing = schemas.validate("nothing", &json!({}), None);
    assert_eq!(codes(&missing.issues), ["schemaNotFound"]);
    assert_eq!(
        missing.issues[0].message,
        r#"Schema "nothing" was not found."#
    );
    schemas.validate("nothing", &json!({}), None);
    assert_eq!(
        diagnostics
            .lock()
            .unwrap()
            .iter()
            .filter(|code| *code == "schema_not_found")
            .count(),
        1
    );
    let field = schemas
        .get("signUp")
        .field("address.city")
        .validate(&json!("x"), None);
    assert_eq!(
        Value::Object(field.issues[0].params.clone()),
        json!({ "schema": "signUp", "field": "address.city" })
    );
    assert_eq!(
        schemas.keys(),
        ["braces", "broken", "dots", "hexless", "signUp", "spaced"]
    );
    assert!(schemas.has("signUp"));
    assert!(!schemas.has("nothing"));
}

#[test]
fn reads_the_current_datafile_and_tells_when_a_schema_changes() {
    let (f, _) = instance();
    let schemas = Schemas::new(&f);
    let sign_up = schemas.get("signUp");
    let changes = Arc::new(Mutex::new(0));
    let counted = Arc::clone(&changes);
    let stop = sign_up.subscribe(move || *counted.lock().unwrap() += 1);
    assert_eq!(sign_up.field("username").constraints().min_length, Some(3));
    // A datafile that leaves the schema alone changes nothing.
    f.set_datafile(datafile("2", "{}"), false);
    assert_eq!(*changes.lock().unwrap(), 0);
    f.set_datafile(datafile("3", r#"{"signUp":{"hash":"s2","type":"object","properties":{"username":{"type":"string","minLength":5}}}}"#), false);
    assert_eq!(*changes.lock().unwrap(), 1);
    assert_eq!(sign_up.field("username").constraints().min_length, Some(5));
    assert_eq!(
        codes(&sign_up.validate(&json!({ "username": "ada" }), None).issues),
        ["minLength"]
    );
    stop();
    f.set_datafile(
        datafile("4", r#"{"signUp":{"hash":"s3","type":"object"}}"#),
        false,
    );
    assert_eq!(*changes.lock().unwrap(), 1);
}

#[test]
fn rules_change_with_the_context_and_the_input() {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile(
            "1",
            r#"{"profile":{"hash":"a1","type":"object","properties":{},"required":[],
              "mutations":[{"key":"nl","conditions":[{"attribute":"country","operator":"equals","value":"nl"}],
                "operations":[{"op":"set","path":["properties","postcode"],"value":{"type":"string","pattern":"^[0-9]{4}[A-Z]{2}$"}},
                              {"op":"append","path":["required"],"value":"postcode"}]}]}}"#,
        )),
        ..Default::default()
    });
    let schemas = Schemas::new(&f);
    assert!(schemas.is_valid("profile", &json!({}), None));
    let dutch = schemas.validate("profile", &json!({}), Some(&context!("country" => "nl")));
    assert_eq!(
        dutch
            .issues
            .iter()
            .map(|issue| (
                issue.code.as_str(),
                issue.field(),
                issue.mutation.as_deref()
            ))
            .collect::<Vec<_>>(),
        [("required", "postcode".to_string(), Some("nl"))]
    );
    assert!(schemas.is_valid(
        "profile",
        &json!({ "postcode": "1234AB" }),
        Some(&context!("country" => "nl"))
    ));
    assert_eq!(
        schemas
            .get("profile")
            .with_input(&json!({}), Some(&context!("country" => "nl")))
            .fields()
            .iter()
            .map(|field| field.name())
            .collect::<Vec<_>>(),
        ["postcode"]
    );
}

#[test]
fn shares_a_featurevisor_instance_and_closes_cleanly() {
    let (f, diagnostics) = instance();
    let first = Schemas::new(&f);
    let second = Schemas::new(&f);
    assert!(first.is_valid("signUp", &valid(), None) && second.is_valid("signUp", &valid(), None));
    first.close();
    assert!(second.is_valid("signUp", &valid(), None));
    {
        let third = Schemas::new(&f);
        assert!(third.is_valid("signUp", &valid(), None));
        // Dropping the last clone closes it.
    }
    assert!(
        f.has_module("@featurevisor/schemas")
            || !diagnostics
                .lock()
                .unwrap()
                .iter()
                .any(|code| code == "duplicate_module")
    );
    assert!(!diagnostics
        .lock()
        .unwrap()
        .iter()
        .any(|code| code == "duplicate_module"));
    drop(second);
    assert!(!f.has_module("@featurevisor/schemas"));
}

#[test]
fn validates_from_many_threads_at_once() {
    let (f, _) = instance();
    let sign_up = Schemas::new(&f).get("signUp");
    let threads: Vec<_> = (0..8)
        .map(|index| {
            let sign_up = sign_up.clone();
            std::thread::spawn(move || {
                (0..50).all(|step| {
                    if (index + step) % 2 == 0 {
                        sign_up.is_valid(&valid(), None)
                    } else {
                        !sign_up.is_valid(&json!({ "username": "a", "password": "b" }), None)
                    }
                })
            })
        })
        .collect();
    assert!(threads.into_iter().all(|thread| thread.join().unwrap()));
}

#[test]
fn a_schema_that_references_itself_follows_the_value_and_fails_closed_in_a_loop() {
    let diagnostics = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&diagnostics);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile(
            "1",
            r#"{"list":{"hash":"l1","type":"array","items":{"oneOf":[{"schema":"list"},{"type":"string"}]}},
                "tree":{"hash":"t1","oneOf":[{"schema":"tree"},{"type":"string"}]}}"#,
        )),
        on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
            seen.lock().unwrap().push(diagnostic.code.clone())
        })),
        ..Default::default()
    });
    // A thread of its own has the default stack, smaller than the main thread's.
    std::thread::spawn(move || {
        let schemas = Schemas::new(&f);
        // A list of lists reads one level deeper each time.
        assert!(schemas.is_valid("list", &json!(["a", ["b", ["c"]]]), None));
        assert_eq!(
            codes(&schemas.validate("list", &json!([1]), None).issues),
            ["oneOf"]
        );
        // A schema that only references itself would never end, so it fails closed, and a branch
        // that leads back to it at the same value fails at once, so no value is taken by both.
        assert!(!schemas.is_valid("tree", &json!("a"), None));
        assert_eq!(
            codes(&schemas.validate("tree", &json!(1), None).issues),
            ["oneOf"]
        );
    })
    .join()
    .unwrap();
    assert_eq!(
        diagnostics
            .lock()
            .unwrap()
            .iter()
            .filter(|code| *code == "schema_reference_depth")
            .count(),
        1
    );
}

fn full_diagnostics(schemas: &str) -> (Featurevisor, Arc<Mutex<Vec<Diagnostic>>>) {
    let found = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&found);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile("1", schemas)),
        log_level: Some(LogLevel::Warn),
        on_diagnostic: Some(Arc::new(move |diagnostic: &Diagnostic| {
            seen.lock().unwrap().push(diagnostic.clone())
        })),
        ..Default::default()
    });
    (f, found)
}

#[test]
fn a_failing_check_reports_schema_check_error_once_per_revision() {
    let (f, found) = full_diagnostics(SCHEMAS);
    let sign_up = Schemas::new(&f).get_with(
        "signUp",
        HandleOptions::new()
            .refine(Refinement::new("down", "city", |_, _| {
                Err("service down".into())
            }))
            .refine(Refinement::new("boom", "username", |_, _| panic!("boom"))),
    );
    let value = json!({ "username": "ada", "password": "long enough", "city": "Utrecht" });
    for _ in 0..2 {
        assert_eq!(
            codes(&sign_up.validate(&value, None).issues),
            ["refineError", "refineError"]
        );
    }
    let reported = |name: &str| {
        found
            .lock()
            .unwrap()
            .iter()
            .filter(|diagnostic| diagnostic.code == name)
            .cloned()
            .collect::<Vec<_>>()
    };
    let errors = reported("schema_check_error");
    assert_eq!(errors.len(), 2);
    let down = errors
        .iter()
        .find(|d| d.details["check"] == "down")
        .unwrap();
    assert_eq!(
        down.message,
        r#"Check "down" of schema "signUp" threw or rejected, so the value it checks fails closed."#
    );
    assert_eq!(down.level, LogLevel::Error);
    assert_eq!(down.details["schemaKey"], "signUp");
    assert_eq!(down.details["path"], "city");
    assert_eq!(down.original_error.as_deref(), Some("service down"));
    // A new datafile revision reports again.
    f.set_datafile(datafile("2", SCHEMAS), false);
    sign_up.validate(&value, None);
    assert_eq!(reported("schema_check_error").len(), 4);
}

#[test]
fn a_missing_field_is_not_a_missing_schema() {
    let (f, found) = full_diagnostics(SCHEMAS);
    let schemas = Schemas::new(&f);
    let result = schemas
        .get("signUp")
        .field("nothing")
        .validate(&json!("x"), None);
    assert_eq!(codes(&result.issues), ["schemaNotFound"]);
    assert_eq!(result.issues[0].params["field"], "nothing");
    assert!(found
        .lock()
        .unwrap()
        .iter()
        .all(|d| d.code != "schema_not_found"));
    schemas.get("absent").validate(&json!("x"), None);
    schemas.get("absent").validate(&json!("x"), None);
    let missing = found
        .lock()
        .unwrap()
        .iter()
        .filter(|d| d.code == "schema_not_found")
        .count();
    assert_eq!(missing, 1);
}

#[test]
fn the_translator_runs_last_and_sees_the_mutation() {
    let schemas = r#"{"account":{"hash":"a1","type":"object",
        "properties":{"name":{"type":"string"}},"required":[],
        "mutations":[{"key":"needsName","conditions":{"attribute":"country","operator":"equals","value":"nl"},
          "operations":[{"op":"appendUnique","path":["required"],"value":"name"}]}]}}"#;
    let (f, _) = full_diagnostics(schemas);
    let mut country = featurevisor::Context::new();
    country.insert("country".into(), AttributeValue::String("nl".into()));
    f.set_context(country, false);
    let s = Schemas::with_options(
        &f,
        SchemasOptions::new().translate(|issue, _| issue.mutation.clone()),
    );
    assert_eq!(
        s.validate("account", &json!({}), None).issues[0].message,
        "needsName"
    );
}

#[test]
fn a_view_follows_the_context_after_it_is_made() {
    let schemas = r#"{"account":{"hash":"a1","type":"object",
        "properties":{"name":{"type":"string"}},"required":[],
        "mutations":[{"key":"needsName","conditions":{"attribute":"country","operator":"equals","value":"nl"},
          "operations":[{"op":"appendUnique","path":["required"],"value":"name"}]}]}}"#;
    let (f, _) = full_diagnostics(schemas);
    let name = Schemas::new(&f)
        .get("account")
        .with_input(&json!({}), None)
        .field("name");
    assert!(!name.constraints().required);
    let mut country = featurevisor::Context::new();
    country.insert("country".into(), AttributeValue::String("nl".into()));
    f.set_context(country, false);
    assert!(name.constraints().required);
}

#[test]
fn an_unknown_type_fails_every_value() {
    let (f, _) =
        full_diagnostics(r#"{"odd":{"hash":"o1","type":"date"},"nul":{"hash":"n1","type":null}}"#);
    let schemas = Schemas::new(&f);
    for key in ["odd", "nul"] {
        for value in [json!("x"), json!(1), json!({})] {
            assert_eq!(codes(&schemas.validate(key, &value, None).issues), ["type"]);
        }
    }
}

#[test]
fn a_schema_used_twice_keeps_its_constraints_for_each_field() {
    let (f, _) = full_diagnostics(
        r#"{"address":{"hash":"a1","type":"object","properties":{"city":{"type":"string","minLength":2}},"required":["city"]},
            "checkout":{"hash":"c1","type":"object","properties":{"billing":{"schema":"address"},"shipping":{"schema":"address"}}},
            "tree":{"hash":"t1","type":"object","properties":{"child":{"schema":"tree"},"name":{"type":"string"}}}}"#,
    );
    let schemas = Schemas::new(&f);
    let constraints = schemas.get("checkout").field_constraints();
    assert_eq!(constraints["billing.city"].min_length, Some(2));
    assert_eq!(constraints["shipping.city"].min_length, Some(2));
    // A schema that comes back to itself stops the walk.
    assert_eq!(schemas.get("tree").field_constraints().len(), 2);
    let list = Schemas::new(&f);
    assert!(list.get("tree").render_as().is_some());
}

#[test]
fn asking_for_a_key_the_datafile_lacks_keeps_no_handle() {
    let (f, _) = full_diagnostics(SCHEMAS);
    let schemas = Schemas::new(&f);
    schemas.get("absent");
    assert!(!schemas.has("absent"));
    assert_eq!(format!("{:?}", schemas), format!("{:?}", Schemas::new(&f)));
}

#[test]
fn serialises_issues_flattened_issues_constraints_options_and_progress_as_javascript_does() {
    let (f, _) = instance();
    let schemas = Schemas::new(&f);
    let result = schemas.validate("signUp", &json!({ "username": "ad" }), None);
    assert_eq!(
        serde_json::to_value(&result.issues).unwrap(),
        json!([
            {
                "message": "Value at \"password\" is required.",
                "path": ["password"],
                "code": "required",
                "params": { "key": "password" },
                "schema": "signUp"
            },
            {
                "message": "Username must be at least 3 characters long.",
                "path": ["username"],
                "code": "minLength",
                "params": { "minLength": 3, "length": 2, "title": "Username" },
                "schema": "signUp"
            }
        ])
    );
    assert_eq!(
        serde_json::to_value(result.flattened()).unwrap(),
        json!({
            "formErrors": [],
            "fieldErrors": {
                "username": ["Username must be at least 3 characters long."],
                "password": ["Value at \"password\" is required."]
            }
        })
    );
    let sign_up = schemas.get("signUp");
    assert_eq!(
        serde_json::to_value(sign_up.field("username").constraints()).unwrap(),
        json!({ "required": true, "minLength": 3 })
    );
    assert_eq!(
        serde_json::to_value(sign_up.field("tags").constraints()).unwrap(),
        json!({ "multiple": true })
    );
    assert_eq!(
        serde_json::to_value(sign_up.field("city").constraints()).unwrap(),
        json!({})
    );
    assert_eq!(
        serde_json::to_value(sign_up.field("country").options()).unwrap(),
        json!([{ "value": "nl" }, { "value": "de" }])
    );
    assert_eq!(
        serde_json::to_value(
            sign_up
                .with_input(&json!({ "username": "a" }), None)
                .progress()
        )
        .unwrap(),
        json!({ "required": ["username", "password"], "missing": ["password"] })
    );
}

#[test]
fn flattens_and_orders_a_list_of_issues_that_holds_ones_of_your_own() {
    use featurevisor_schemas::{flatten_issues, order_issues, IssueCode, SchemaIssue};
    let (f, _) = instance();
    let schemas = Schemas::new(&f);
    let sign_up = schemas.get("signUp");
    let mut issues = sign_up.validate(&json!({}), None).issues;
    assert_eq!(issues[0].code, IssueCode::REQUIRED);
    let given = issues.len();
    issues.push(SchemaIssue::new(
        ["city"],
        "taken",
        "That city is registered",
    ));
    issues.push(SchemaIssue::new(
        ["username"],
        "taken",
        "That name is registered",
    ));
    issues.push(SchemaIssue::new(Vec::<&str>::new(), "busy", "Try again"));
    let ordered = order_issues(&issues, &sign_up);
    let flat = flatten_issues(&ordered);
    assert_eq!(flat.form_errors, vec!["Try again".to_string()]);
    assert_eq!(
        flat.field_errors.keys().cloned().collect::<Vec<_>>(),
        vec!["city", "password", "username"]
    );
    assert_eq!(flat.field_errors["username"].len(), 2);
    assert_eq!(given, 2);
    assert_eq!(ordered[0].code, "busy");
    assert_eq!(ordered[0].schema, "");
    assert!(ordered[0].params.is_empty());
}

#[test]
fn names_codes_and_render_kinds_as_constants() {
    use featurevisor_schemas::{IssueCode, RenderAs};
    let (f, _) = instance();
    let schemas = Schemas::new(&f);
    let sign_up = schemas.get("signUp");
    assert_eq!(sign_up.render_as(), Some(RenderAs::OBJECT));
    assert_eq!(sign_up.field("country").render_as(), Some(RenderAs::SELECT));
    assert_eq!(sign_up.field("tags").render_as(), Some(RenderAs::LIST));
    let missing = schemas.validate("nope", &json!({}), None);
    assert_eq!(missing.issues[0].code, IssueCode::SCHEMA_NOT_FOUND);
}

#[test]
fn keeps_a_decimal_step_whole() {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile(
            "1",
            r#"{"price":{"type":"object","properties":{"amount":{"type":"integer","multipleOf":0.5,"minimum":1}}}}"#,
        )),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    let constraints = Schemas::new(&f).get("price").field("amount").constraints();
    assert_eq!(constraints.step, Some(0.5));
    assert_eq!(constraints.min, Some(1.0));
    assert!(constraints
        .attributes()
        .contains(&("step", "0.5".to_string())));
}

#[test]
fn judges_a_one_of_of_references_by_what_they_say_now() {
    let pick = r#""pick":{"hash":"p","oneOf":[{"schema":"a"},{"schema":"b"}]}"#;
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile(
            "1",
            &format!(r#"{{{pick},"a":{{"hash":"a","const":"x"}},"b":{{"hash":"b","const":"y"}}}}"#),
        )),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    let schemas = Schemas::new(&f);
    assert_eq!(
        codes(&schemas.validate("pick", &json!("z"), None).issues),
        ["enum"]
    );
    // Only a referenced schema changes, with the revision as it was.
    f.set_datafile(
        datafile(
            "1",
            &format!(
                r#"{{{pick},"a":{{"hash":"a","const":"x"}},"b":{{"hash":"b2","type":"string"}}}}"#
            ),
        ),
        true,
    );
    assert!(schemas.validate("pick", &json!("z"), None).is_valid());
}

#[test]
fn reports_a_diagnostic_again_for_a_datafile_set_with_the_same_revision() {
    let (f, seen) = instance();
    let schemas = Schemas::new(&f);
    assert!(!schemas.validate("broken", &json!("a"), None).is_valid());
    assert!(!schemas.validate("broken", &json!("a"), None).is_valid());
    let count = |seen: &Arc<Mutex<Vec<String>>>| {
        seen.lock()
            .unwrap()
            .iter()
            .filter(|code| *code == "schema_pattern_unsupported")
            .count()
    };
    assert_eq!(count(&seen), 1);
    f.set_datafile(datafile("1", SCHEMAS.replace("s1", "s2").as_str()), true);
    assert!(!schemas.validate("broken", &json!("a"), None).is_valid());
    assert_eq!(count(&seen), 2);
}

#[test]
fn a_row_index_far_past_the_list_costs_nothing() {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile(
            "1",
            r#"{"order":{"type":"object","properties":{"items":{"type":"array","items":{"type":"object","properties":{"name":{"type":"string","minLength":2}}}}}}}"#,
        )),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    let schemas = Schemas::new(&f);
    let view = schemas
        .get("order")
        .with_input(&json!({ "items": [{ "name": "ab" }] }), None);
    let started = std::time::Instant::now();
    let field = view.field("items.999999999.name");
    assert!(field.is_valid(&json!("ab"), None));
    assert!(!field.is_valid(&json!("a"), None));
    let _ = (field.constraints(), field.payload(), view.progress());
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

#[test]
fn takes_a_forms_messages_nested_or_written_out() {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile(
            "1",
            r#"{"order":{"type":"object","properties":{"address":{"type":"object","properties":{"city":{"type":"string","minLength":3}}},"items":{"type":"array","items":{"type":"object","properties":{"name":{"type":"string","minLength":3}}}}}}}"#,
        )),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    let schemas = Schemas::new(&f);
    let value = json!({ "address": { "city": "a" }, "items": [{ "name": "b" }] });
    let flat = schemas.get_with(
        "order",
        HandleOptions::new()
            .message("address.city", "minLength", "City")
            .message("items[].name", "minLength", "Name"),
    );
    let nested = schemas.get_with(
        "order",
        HandleOptions::new().messages(&json!({
            "address": { "city": { "minLength": "City" } },
            "items": { "[]": { "name": { "minLength": "Name" } } }
        })),
    );
    let words = |handle: &featurevisor_schemas::SchemaHandle| -> Vec<String> {
        handle
            .validate(&value, None)
            .issues
            .iter()
            .map(|issue| issue.message.clone())
            .collect()
    };
    assert_eq!(words(&flat), vec!["City".to_string(), "Name".to_string()]);
    assert_eq!(words(&nested), words(&flat));
}

#[test]
fn lists_keys_by_code_point_and_reads_a_raw_form_body() {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile(
            "1",
            r#"{"b":{"type":"string"},"B":{"type":"string"},"a":{"type":"object","properties":{"n":{"type":"integer"},"s":{"type":"string"}}},"é":{"type":"string"}}"#,
        )),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    let schemas = Schemas::new(&f);
    assert_eq!(schemas.keys(), vec!["B", "a", "b", "é"]);
    assert_eq!(
        schemas
            .get("a")
            .from_form_body("n=1%2B2&s=a+b%20c&&s=%FF%zz&n=7", None),
        json!({ "n": 7, "s": "\u{fffd}%zz" })
    );
    assert_eq!(
        schemas.get("a").from_form_body("s=a+b%20c", None),
        json!({ "s": "a b c" })
    );
}

#[test]
fn checks_give_params_run_in_order_and_stop_at_the_first_that_fails() {
    use featurevisor_schemas::CheckAnswer;
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile(
            "1",
            r#"{"page":{"hash":"p1","type":"object","properties":{"slug":{"type":"string","annotations":{"title":"Slug"}},"tags":{"type":"array","annotations":{"title":"Tags"},"items":{"type":"string"}}}}}"#,
        )),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    let schemas = Schemas::new(&f);
    let asked = Arc::new(Mutex::new(Vec::<String>::new()));
    let (first, second) = (Arc::clone(&asked), Arc::clone(&asked));
    let handle = schemas.get_with(
        "page",
        HandleOptions::new()
            .refine(
                Refinement::answering("free", "slug", move |value, _| {
                    first.lock().unwrap().push("free".into());
                    Ok(CheckAnswer::FailWith(
                        serde_json::from_value(json!({
                            "slug": value, "refine": "no", "title": "no"
                        }))
                        .unwrap(),
                    ))
                })
                .message("{title}: {slug} is taken"),
            )
            .refine(Refinement::new("second", "slug", move |_, _| {
                second.lock().unwrap().push("second".into());
                Ok(false)
            })),
    );
    let result = handle.validate(&json!({ "slug": "news" }), None);
    assert_eq!(codes(&result.issues), ["refine"]);
    assert_eq!(result.issues[0].message, "Slug: news is taken");
    assert_eq!(result.issues[0].params["refine"], "free");
    assert_eq!(result.issues[0].params["title"], "Slug");
    // The second check, on the same place, was not asked.
    assert_eq!(*asked.lock().unwrap(), vec!["free".to_string()]);
    // An item without a title of its own takes its list's.
    let tags = schemas.get("page").validate(&json!({ "tags": [1] }), None);
    assert_eq!(tags.issues[0].params["title"], "Tags");
}

#[test]
fn reads_and_dependents_include_what_checks_read() {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile(
            "1",
            r#"{"order":{"hash":"o1","type":"object","properties":{"number":{"type":"string"},"items":{"type":"array","items":{"type":"object","properties":{"admin":{"type":"boolean"}}}}}}}"#,
        )),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    let schemas = Schemas::new(&f);
    let handle = schemas.get_with(
        "order",
        HandleOptions::new()
            .refine(Refinement::new("hasAdmin", "items", |_, _| Ok(true)).reads(["items[].admin"])),
    );
    assert!(handle.reads().contains(&"items[].admin".to_string()));
    assert_eq!(handle.dependents("items.2.admin"), ["items"]);
    assert!(schemas.get("order").reads().is_empty());
}

#[test]
fn a_version_holds_what_the_rules_read_and_never_the_context() {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile(
            "1",
            r#"{"order":{"hash":"o1","type":"object","properties":{"deposit":{"type":"integer","maximum":{"attribute":"limit","ifMissing":{"value":100}}}}}}"#,
        )),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    let order = Schemas::new(&f).get("order");
    let before = order.version();
    // What the rules do not read changes nothing.
    f.set_context(context! { "language" => "nl" }, false);
    assert_eq!(order.version(), before);
    f.set_context(context! { "limit" => 500 }, false);
    let changed = order.version();
    assert_ne!(changed, before);
    assert!(!changed.contains("500") && !changed.contains("limit"));
}

#[test]
fn a_checks_issue_on_a_field_only_a_mutation_adds_has_its_title() {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile(
            "1",
            r#"{"profile":{"hash":"p1","type":"object","properties":{"name":{"type":"string"}},"required":[],
              "mutations":[{"key":"nick","conditions":[{"input":"name","operator":"equals","value":"Ada"}],
                "operations":[{"op":"set","path":["properties","nick"],"value":{"type":"string","annotations":{"title":"Nickname"}}}]}]}}"#,
        )),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    let handle = Schemas::new(&f).get_with(
        "profile",
        HandleOptions::new()
            .refine(Refinement::new("free", "nick", |_, _| Ok(false)).message("{title} is taken")),
    );
    let result = handle.validate(&json!({ "name": "Ada", "nick": "ada" }), None);
    assert_eq!(result.issues[0].message, "Nickname is taken");
}

#[test]
fn a_check_that_reads_its_own_field_across_rows_lists_the_other_rows_as_dependents() {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile(
            "1",
            r#"{"team":{"hash":"t1","type":"object","properties":{"invites":{"type":"array","items":{"type":"object","properties":{"email":{"type":"string"}}}}}}}"#,
        )),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    let handle = Schemas::new(&f).get_with(
        "team",
        HandleOptions::new().refine(
            Refinement::new("unique", "invites[].email", |_, _| Ok(true))
                .reads(["invites[].email"]),
        ),
    );
    assert_eq!(handle.dependents("invites.1.email"), ["invites[].email"]);
}

#[test]
fn a_check_does_not_run_in_a_variant_the_context_does_not_offer() {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile(
            "1",
            r#"{"pay":{"hash":"p1","type":"object","properties":{"method":{"type":"string"},"vat":{"type":"string"}},"required":[],
              "mutations":[{"key":"business","conditions":[{"attribute":"plan","operator":"equals","value":"business"}],
                "operations":[{"op":"set","path":["properties","company"],"value":{"type":"string"}}]}]}}"#,
        )),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    let asked = Arc::new(Mutex::new(0));
    let seen = Arc::clone(&asked);
    let handle = Schemas::new(&f).get_with(
        "pay",
        HandleOptions::new().refine(Refinement::new("registered", "company", move |_, _| {
            *seen.lock().unwrap() += 1;
            Ok(false)
        })),
    );
    let value = json!({ "company": "Acme" });
    handle.validate(&value, None);
    assert_eq!(*asked.lock().unwrap(), 0);
    let business = context! { "plan" => "business" };
    assert_eq!(handle.validate(&value, Some(&business)).issues.len(), 1);
    assert_eq!(*asked.lock().unwrap(), 1);
}

#[test]
fn a_subscription_hears_a_context_the_rules_read_and_not_one_they_do_not() {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile(
            "1",
            r#"{"order":{"hash":"o1","type":"object","properties":{"deposit":{"type":"integer","maximum":{"attribute":"limit","ifMissing":{"value":100}}}}}}"#,
        )),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    let heard = Arc::new(Mutex::new(0));
    let counter = Arc::clone(&heard);
    let _stop = Schemas::new(&f)
        .get("order")
        .subscribe(move || *counter.lock().unwrap() += 1);
    f.set_context(context! { "language" => "nl" }, false);
    assert_eq!(*heard.lock().unwrap(), 0);
    f.set_context(context! { "limit" => 500 }, false);
    assert_eq!(*heard.lock().unwrap(), 1);
}

#[test]
fn a_key_a_path_would_read_otherwise_is_written_quoted() {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile(
            "1",
            r#"{"club":{"hash":"c1","type":"object","properties":{"labels":{"type":"object","additionalProperties":{"type":"string","minLength":3}}}}}"#,
        )),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    let schemas = Schemas::new(&f);
    let result = schemas.validate("club", &json!({ "labels": { "member.joined": "x" } }), None);
    assert_eq!(result.issues[0].field(), r#"labels["member.joined"]"#);
    assert_eq!(result.issues[0].params["key"], "member.joined");
    assert!(result
        .flattened()
        .field_errors
        .contains_key(r#"labels["member.joined"]"#));
    assert_eq!(
        schemas
            .get("club")
            .field(r#"labels["member.joined"]"#)
            .name(),
        "member.joined"
    );
}

fn contacts() -> featurevisor_schemas::SchemaHandle {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile(
            "1",
            r#"{"contacts":{"hash":"c1","type":"object","properties":{
              "summary":{"type":"string"},
              "lines":{"type":"array","items":{"type":"object","properties":{"qty":{"type":"number"}}}},
              "invites":{"type":"array","items":{"type":"object","properties":{"name":{"type":"string"},"email":{"type":"string"}}}},
              "emergencyContacts":{"type":"array","items":{"type":"object","properties":{"primary":{"type":"boolean"}}}}}}}"#,
        )),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    Schemas::new(&f).get_with(
        "contacts",
        HandleOptions::new()
            .refine(
                Refinement::new("uniqueEmail", "invites[].email", |_, _| Ok(true))
                    .reads(["invites[].email"]),
            )
            .refine(Refinement::new("total", "summary", |_, _| Ok(true)).reads(["lines"]))
            .refine(
                Refinement::new("onePrimary", "emergencyContacts", |value, _| {
                    Ok(value.as_array().map_or(0, |rows| {
                        rows.iter().filter(|row| row["primary"] == true).count()
                    }) == 1)
                })
                .reads(["emergencyContacts[].primary"]),
            )
            .refine(
                Refinement::new("rowFits", "emergencyContacts[]", |row, _| {
                    Ok(row.get("primary").is_some())
                })
                .reads(["emergencyContacts[].primary"]),
            ),
    )
}

#[test]
fn a_fields_handle_runs_a_check_that_reads_only_inside_the_field() {
    let handle = contacts();
    let rows = json!([{ "primary": true }, { "primary": true }]);
    let result = handle.field("emergencyContacts").validate(&rows, None);
    assert_eq!(codes(&result.issues), ["refine"]);
    let one = json!([{ "primary": true }]);
    assert!(handle
        .field("emergencyContacts")
        .validate(&one, None)
        .issues
        .is_empty());
    // A row that lacks a value is the one the row check reports.
    let mixed = json!([{ "primary": true }, {}]);
    let result = handle.field("emergencyContacts").validate(&mixed, None);
    assert_eq!(result.issues.len(), 1);
    assert_eq!(result.issues[0].path, [1.into()]);
    // A row's handle does not hold the other rows that a read of `[]` names, so it runs none of them.
    assert!(handle
        .field("emergencyContacts.1")
        .validate(&json!({}), None)
        .issues
        .is_empty());
}

#[test]
fn dependents_include_what_reads_around_and_across_rows() {
    let handle = contacts();
    // A check that reads `lines` reads what a change inside it changes.
    assert_eq!(handle.dependents("lines.0.qty"), ["summary"]);
    assert_eq!(handle.dependents("lines"), ["summary"]);
    // The unique email names the other rows, so it stays for a row and goes for the list.
    assert_eq!(handle.dependents("invites.0"), ["invites[].email"]);
    assert!(handle.dependents("invites").is_empty());
}

fn schemas_of(schemas: &str) -> Schemas {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile("1", schemas)),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    Schemas::new(&f)
}

fn messages(issues: &[featurevisor_schemas::SchemaIssue]) -> Vec<&str> {
    issues.iter().map(|issue| issue.message.as_str()).collect()
}

#[test]
fn a_key_of_an_open_object_has_that_keys_dependents_and_a_listed_key_its_own() {
    let handle = schemas_of(r#"{"titles":{"hash":"t","type":"object","properties":{"en":{"type":"object","properties":{"note":{"type":"string"},"text":{"type":"string"}},"mutations":[{"key":"m","conditions":[{"input":"text","operator":"equals","value":"a"}],"operations":[{"op":"set","path":["required"],"value":["note"]}]}]}},"additionalProperties":{"type":"object","properties":{"note":{"type":"string"},"text":{"type":"string"}},"mutations":[{"key":"m","conditions":[{"input":"text","operator":"equals","value":"a"}],"operations":[{"op":"set","path":["required"],"value":["note"]}]}]}}}"#).get("titles");
    assert_eq!(handle.dependents("nl.text"), ["nl.note"]);
    assert_eq!(handle.dependents("en.text"), ["en.note"]);
}

#[test]
fn a_field_of_an_optional_open_object_decides_whether_a_key_it_requires_is_asked_for() {
    let handle = schemas_of(r#"{"page":{"hash":"p","type":"object","properties":{"titles":{"type":"object","additionalProperties":{"type":"object","properties":{"text":{"type":"string"}}},"required":["nl"]},"other":{"type":"string"}},"mutations":[{"key":"m","conditions":[{"input":"titles","operator":"exists"}],"operations":[{"op":"set","path":["required"],"value":["other"]}]}]}}"#).get("page");
    let mut found = handle.dependents("titles.nl.text");
    found.sort();
    assert!(found.contains(&"titles.nl".to_string()), "{found:?}");
}

#[test]
fn progress_counts_inside_the_values_of_an_open_object_in_name_order_after_the_fields_it_lists() {
    let value = json!({ "en": {}, "nl": {}, "de": {}, "nl.be": {} });
    let progress = schemas_of(r#"{"titles":{"hash":"o","type":"object","properties":{"en":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}},"additionalProperties":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]},"required":["en","fr"]}}"#).get("titles").with_input(&value, None).progress();
    assert_eq!(
        progress.required,
        ["fr", "en.text", "de.text", "nl.text", "[\"nl.be\"].text"]
    );
}

#[test]
fn progress_counts_inside_a_schema_that_holds_itself_at_every_depth_the_value_reaches() {
    let s = schemas_of(
        r#"{"comment":{"hash":"c","type":"object","properties":{"text":{"type":"string"},"replies":{"type":"array","items":{"schema":"comment"}}},"required":["text"]},"chain":{"hash":"d","type":"object","properties":{"name":{"type":"string"},"next":{"schema":"chain"}},"required":["name","next"]}}"#,
    );
    let value =
        json!({ "text": "Hello", "replies": [{ "replies": [{ "text": "Hi", "replies": [{}] }] }] });
    assert_eq!(
        s.get("comment").with_input(&value, None).progress().missing,
        ["replies.0.text", "replies.0.replies.0.replies.0.text"]
    );
    // One that always requires itself has no end, so what nothing was entered for is not followed.
    let chain = s
        .get("chain")
        .with_input(&json!({ "next": { "name": "b" } }), None);
    assert_eq!(chain.progress().missing, ["name"]);
}

#[test]
fn a_check_words_an_item_by_its_lists_title_however_deep_lists_nest_and_whatever_set_it() {
    let refused =
        |path: &str| Refinement::new(path, path, |_, _| Ok(false)).message("{title} is refused");
    let options = HandleOptions::new()
        .refine(refused("grid[][]"))
        .refine(refused("tags[]"));
    let handle = schemas_of(r#"{"form":{"hash":"f1","type":"object","properties":{"grid":{"type":"array","annotations":{"title":"Grid"},"items":{"type":"array","items":{"type":"string"}}},"tags":{"type":"array","items":{"type":"string"}}},"mutations":[{"key":"titled","conditions":"*","operations":[{"op":"set","path":["properties","tags","annotations"],"value":{"title":"Tags"}}]}]}}"#).get_with("form", options);
    let value = json!({ "grid": [["a"]], "tags": ["a"] });
    let result = handle.validate(&value, None);
    assert_eq!(
        messages(&result.issues),
        ["Grid is refused", "Tags is refused"]
    );
    let view = handle.with_input(&value, None);
    let one = view.field("grid.0.0").validate(&json!("a"), None);
    assert_eq!(messages(&one.issues), ["Grid is refused"]);
    let one = view.field("tags.0").validate(&json!("a"), None);
    assert_eq!(messages(&one.issues), ["Tags is refused"]);
}

#[test]
fn rules_entries_and_checks_name_a_lists_item_and_an_open_objects_value_alike() {
    let worded =
        json!({ "rows[]": { "type": "{title}, rule" }, "labels.*": { "type": "{key}, rule" } });
    let options = HandleOptions::new()
        .refine(Refinement::new("row", "rows[]", |_, _| Ok(false)).message("{title}, check"))
        .refine(Refinement::new("label", "labels.*", |_, _| Ok(false)).message("{key}, check"))
        .messages(&worded);
    let handle = schemas_of(r#"{"form":{"hash":"f2","type":"object","properties":{"rows":{"type":"array","annotations":{"title":"Rows"},"items":{"type":"object","properties":{"by":{"type":"string"}},"issues":[{"key":"entry","conditions":[{"input":"by","operator":"equals","value":"entry"}],"message":"{title}, entry"}]}},"labels":{"type":"object","additionalProperties":{"type":"object","properties":{"by":{"type":"string"}},"issues":[{"key":"entry","conditions":[{"input":"by","operator":"equals","value":"entry"}],"message":"{key}, entry"}]}}}}}"#).get_with("form", options);
    // An issue at a place holds back the checks of it, so each place has one.
    let value = json!({
        "rows": [1, { "by": "entry" }, {}],
        "labels": { "nl": 1, "a.b": { "by": "entry" }, "de": {} },
    });
    let result = handle.validate(&value, None);
    let mut found = messages(&result.issues);
    let mut wanted = [
        "Rows, rule",
        "Rows, entry",
        "nl, rule",
        "a.b, entry",
        "Rows, check",
        "de, check",
    ];
    // A serde_json map keeps no order of its own.
    found.sort();
    wanted.sort();
    assert_eq!(found, wanted);
}

#[test]
fn a_field_validated_alone_inside_an_optional_object_that_is_empty_or_absent_is_not_required() {
    let handle = schemas_of(r#"{"a":{"hash":"a1","type":"object","properties":{"address":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}}}}"#).get("a");
    for input in [json!({}), json!({ "address": {} })] {
        let field = handle.with_input(&input, None).field("address.city");
        let result = field.validate(&Value::Null, None);
        assert!(!codes(&result.issues).contains(&"required"), "{input}");
    }
}

#[test]
fn progress_does_not_call_a_required_key_of_an_open_object_missing_when_it_holds_an_empty_object() {
    let s = schemas_of(
        r#"{"any":{"hash":"o1","type":"object","additionalProperties":true,"required":["fr"]},"objects":{"hash":"o2","type":"object","additionalProperties":{"type":"object","properties":{"t":{"type":"string"}}},"required":["fr"]},"nested":{"hash":"o3","type":"object","properties":{"l":{"type":"object","required":["fr"]}},"required":["l"]}}"#,
    );
    for key in ["any", "objects"] {
        let progress = s.get(key).with_input(&json!({ "fr": {} }), None).progress();
        assert_eq!(progress.required, ["fr"], "{key}");
        assert!(progress.missing.is_empty(), "{key}");
    }
    let nested = s
        .get("nested")
        .with_input(&json!({ "l": { "fr": {} } }), None);
    assert!(nested.progress().missing.is_empty());
}

#[test]
fn variants_can_be_told_apart_by_schemas_that_hold_their_constants() {
    let handle = schemas_of(r#"{"order":{"type":"object","properties":{"pay":{"oneOf":[{"type":"object","properties":{"method":{"schema":"card","messages":{"enum":"Pay by card or bank."}},"token":{"type":"string"}},"required":["method","token"]},{"type":"object","properties":{"method":{"schema":"bank"},"iban":{"type":"string"}},"required":["method","iban"]}]}},"hash":"o1"},"card":{"hash":"k1","type":"string","const":"card"},"bank":{"hash":"k2","type":"string","const":"bank","messages":{"required":"Choose."}}}"#).get("order");
    let said = |pay: Value| {
        let result = handle.validate(&json!({ "pay": pay }), None);
        messages(&result.issues)
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    assert!(said(json!({ "method": "card", "token": "t" })).is_empty());
    assert!(said(json!({ "method": "bank", "iban": "i" })).is_empty());
    assert_eq!(
        said(json!({ "method": "bank" })),
        ["Value at \"pay.iban\" is required."]
    );
    assert_eq!(said(json!({ "method": "cash" })), ["Pay by card or bank."]);
    let offered: Vec<Value> = handle
        .field("pay.method")
        .options()
        .into_iter()
        .map(|option| option.value)
        .collect();
    assert_eq!(offered, [json!("card"), json!("bank")]);
}

#[test]
fn a_group_nobody_filled_in_asks_for_no_other_and_one_that_is_asked_for_does() {
    let handle = schemas_of(r#"{"form":{"hash":"g1","type":"object","properties":{"code":{"type":"string","blank":"absent"},"billing":{"type":"object","properties":{"name":{"type":"string"}},"required":["name"]},"shipping":{"type":"object","properties":{"street":{"type":"string"}},"required":["street"]},"contact":{"type":"object","properties":{"phone":{"type":"string"}},"required":["phone"]}},"dependentRequired":{"code":["shipping"],"billing":["shipping"],"shipping":["contact"]}}}"#).get("form");
    let untouched = json!({ "billing": {}, "shipping": {}, "contact": {} });
    let mut blank = untouched.clone();
    blank["code"] = json!(" ");
    for value in [&untouched, &blank] {
        let result = handle.validate(value, None);
        assert!(result.is_valid(), "{:?}", result.issues);
        assert_eq!(result.value(value), Some(&json!({})));
    }
    let asked = json!({ "billing": { "name": "Ada" }, "shipping": {}, "contact": {} });
    let mut found: Vec<(String, String)> = handle
        .validate(&asked, None)
        .issues
        .iter()
        .map(|issue| (issue.code.clone(), issue.field()))
        .collect();
    let required = |field: &str| ("required".to_string(), field.to_string());
    // A serde_json map keeps no order of its own, so neither do the issues.
    found.sort();
    assert_eq!(
        found,
        [required("contact.phone"), required("shipping.street")]
    );
}

#[test]
fn a_key_added_to_an_open_object_is_still_there_when_the_form_opens_again() {
    let handle = schemas_of(r#"{"form":{"hash":"g2","type":"object","properties":{"cover":{"type":"object","properties":{"title":{"type":"string","blank":"absent"}}},"pages":{"type":"object","additionalProperties":{"type":"object","properties":{"title":{"type":"string","blank":"absent"}}}}}}}"#).get("form");
    let pages = json!({ "en": { "title": "Hello" }, "nl": { "title": "" } });
    let saved = json!({ "cover": { "title": "" }, "pages": pages });
    assert_eq!(
        handle.starting_values(Some(&saved), None),
        json!({ "pages": pages })
    );
    let added = json!({ "pages": { "nl": {} } });
    assert_eq!(handle.starting_values(Some(&added), None), added);
}
