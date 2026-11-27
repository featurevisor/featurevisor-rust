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

fn codes(issues: &[featurevisor_schemas::Issue]) -> Vec<&str> {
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
    let schemas = r#"{"signUp":{"hash":"s1","type":"object","properties":{"taxId":{"type":"string"},"name":{"type":"string"}},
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
    let at = |issues: &[featurevisor_schemas::Issue]| {
        issues
            .iter()
            .map(|issue| {
                let path: Vec<String> = issue.path.iter().map(ToString::to_string).collect();
                format!("{} {}", issue.code, path.join("."))
            })
            .collect::<Vec<_>>()
    };

    assert_eq!(
        at(&s.validate("signUp", &json!({ "name": "Ada" }), None).issues),
        vec!["required taxId"]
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
            .at("taxId")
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
            assert_eq!(
                error.to_string(),
                r#"signUp: 2 issues. Value at "username" is required."#
            );
            assert_eq!(
                error.flatten().field_errors["password"],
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
        json!({ "message": "Value at \"username\" is required.", "path": ["username"], "code": "required",
                "params": { "key": "username", "title": "Username" }, "schema": "signUp" })
    );
    assert_eq!(
        serde_json::to_value(schemas.validate("signUp", &valid(), None).flatten()).unwrap(),
        json!({ "formErrors": [], "fieldErrors": {} })
    );
}

#[test]
fn words_issues_from_the_form_the_application_and_the_translator() {
    let (f, _) = instance();
    let schemas = Schemas::with_options(
        &f,
        SchemasOptions {
            messages: HashMap::from([
                ("required".to_string(), Message::from("{title} is needed")),
                (
                    "minLength".to_string(),
                    Message::function(|params: &Map<String, Value>, _| {
                        format!("At least {}", params["minLength"])
                    }),
                ),
            ]),
            ..Default::default()
        },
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
        HandleOptions {
            messages: HashMap::from([(
                "password".to_string(),
                HashMap::from([(
                    "minLength".to_string(),
                    Message::from("Use {minLength} characters or more"),
                )]),
            )]),
            ..Default::default()
        },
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
        SchemasOptions {
            translate: Some(translate),
            ..Default::default()
        },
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
        HandleOptions {
            refine: vec![
                Refinement::new("passwordsMatch", "confirm", |value, info| {
                    Ok(Some(value) == info.read("password"))
                })
                .reads(["password"])
                .message("Passwords must match"),
                Refinement::new("usernameFree", "username", |value, _| Ok(value != "taken")),
                Refinement::new("unreachable", "city", |_, _| Err("service down".into())),
            ],
            ..Default::default()
        },
    );
    assert!(sign_up.has_checks());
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
    assert!(sign_up
        .validate_rules(
            &json!({ "username": "taken", "password": "long enough" }),
            None
        )
        .is_valid());
    // A check that panics reports refineError too.
    let panicking = Schemas::new(&f).get_with(
        "signUp",
        HandleOptions {
            refine: vec![Refinement::new("broken", "username", |_, _| {
                panic!("broken check")
            })],
            ..Default::default()
        },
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
    let sign_up = Schemas::new(&f).get_with(
        "signUp",
        HandleOptions {
            option_sources: vec![source],
            ..Default::default()
        },
    );
    let city = sign_up.at("city");
    assert!(city.is_searchable());
    assert!(!sign_up.at("username").is_searchable());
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
            .at("country")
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
        .at("address.city")
        .validate(&json!("x"), None);
    assert_eq!(
        Value::Object(field.issues[0].params.clone()),
        json!({ "schema": "signUp", "field": "address.city" })
    );
    assert_eq!(
        schemas.keys(),
        ["braces", "broken", "dots", "hexless", "signUp", "spaced"]
    );
    assert!(schemas.contains("signUp"));
    assert!(!schemas.contains("nothing"));
}

#[test]
fn reads_the_current_datafile_and_tells_when_a_schema_changes() {
    let (f, _) = instance();
    let schemas = Schemas::new(&f);
    let sign_up = schemas.get("signUp");
    let changes = Arc::new(Mutex::new(0));
    let counted = Arc::clone(&changes);
    let stop = sign_up.subscribe(move || *counted.lock().unwrap() += 1);
    assert_eq!(sign_up.at("username").constraints().min_length, Some(3));
    // A datafile that leaves the schema alone changes nothing.
    f.set_datafile(datafile("2", "{}"), false);
    assert_eq!(*changes.lock().unwrap(), 0);
    f.set_datafile(datafile("3", r#"{"signUp":{"hash":"s2","type":"object","properties":{"username":{"type":"string","minLength":5}}}}"#), false);
    assert_eq!(*changes.lock().unwrap(), 1);
    assert_eq!(sign_up.at("username").constraints().min_length, Some(5));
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
            .field_keys(),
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
        // A schema that only references itself would never end, so it fails closed.
        assert!(schemas.is_valid("tree", &json!("a"), None));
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
