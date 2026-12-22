//! What a server or a form needs of the package: reading what was posted, starting values,
//! what a view says of its fields, and schemas no value can run out of stack on.

use featurevisor::{create_featurevisor, DatafileInput, FeaturevisorOptions, LogLevel};
use featurevisor_schemas::{order_issues, PathPart, Schemas};
use serde_json::{json, Value};

fn schemas(definitions: Value) -> Schemas {
    let datafile = json!({
        "schemaVersion": "4", "revision": "1", "segments": {}, "features": {}, "variables": {},
        "schemas": definitions,
    });
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    Schemas::new(&f)
}

fn account() -> Schemas {
    schemas(json!({
        "account": {
            "hash": "a1", "type": "object",
            "properties": {
                "name": {"type": "string", "trim": true, "blank": "absent", "annotations": {"title": "Name", "default": "Ada"}},
                "age": {"type": "integer", "minimum": 18},
                "agreed": {"type": "boolean"},
                "tags": {"type": "array", "items": {"type": "string"}},
                "since": {"type": "string", "format": "date"}
            },
            "required": ["name", "age"],
            "annotations": {"order": ["name", "age", "agreed", "tags", "since"]}
        }
    }))
}

#[test]
fn a_form_is_read_from_the_names_and_texts_a_browser_posts() {
    let account = account().get("account");
    // Anything that iterates names and texts, in the order they were posted.
    let posted = vec![
        ("name", " Ada "),
        ("age", "36"),
        ("tags", "a"),
        ("tags", "b"),
        ("extra", "1"),
    ];
    let read = account.from_form_data(posted, None);
    assert_eq!(
        read,
        json!({"name": " Ada ", "age": 36, "agreed": false, "tags": ["a", "b"]})
    );
    // The text of a number a double cannot hold stays text, which the rules then refuse.
    let big = account.from_form_data([("age", "12345678901234567890")], None);
    assert_eq!(big["age"], json!("12345678901234567890"));
    assert!(!account.is_valid(&big, None));
    // An empty text leaves its field out.
    assert_eq!(
        account.from_form_data([("name", "")], None).get("name"),
        None
    );
}

#[test]
fn what_validating_answers_with_is_the_value_as_the_rules_read_it() {
    let account = account().get("account");
    let given = json!({"name": "  Ada  ", "age": 20, "since": "2026-12-24"});
    let result = account.validate(&given, None);
    assert!(result.is_valid());
    assert_eq!(
        result.value(&given),
        Some(&json!({"name": "Ada", "age": 20, "since": "2026-12-24"}))
    );
    // What the rules change nothing in is the value given, which is not copied.
    let plain = json!({"name": "Ada", "age": 20});
    let unchanged = account.validate(&plain, None);
    assert!(std::ptr::eq(unchanged.value(&plain).unwrap(), &plain));
    // What was given is never changed.
    assert_eq!(given["name"], json!("  Ada  "));
    let blank = account.validate(&json!({"name": "   ", "age": 20}), None);
    assert_eq!(blank.issues.len(), 1);
    assert_eq!(blank.issues[0].code, "required");
    assert_eq!(blank.value(&json!({"name": "   ", "age": 20})), None);
    assert_eq!(
        account
            .validate(&json!({"age": 20, "since": "2026-02-30"}), None)
            .issues[0]
            .code,
        "required"
    );
    assert!(!account.is_valid(
        &json!({"name": "a", "age": 20, "since": "2026-02-30"}),
        None
    ));
}

#[test]
fn starting_values_start_from_the_defaults_for_no_record_and_for_one_saved_as_null() {
    let account = account().get("account");
    assert_eq!(account.starting_values(None, None), json!({"name": "Ada"}));
    assert_eq!(
        account.starting_values(Some(&Value::Null), None),
        json!({"name": "Ada"})
    );
    let saved = json!({"age": 40, "name": null, "extra": true});
    let before = saved.clone();
    assert_eq!(
        account.starting_values(Some(&saved), None),
        json!({"age": 40})
    );
    assert_eq!(saved, before);
}

#[test]
fn a_view_says_what_is_required_what_is_missing_and_what_it_sends() {
    let account = account().get("account");
    let view = account.with_input(&json!({"name": " ", "age": 20}), None);
    assert_eq!(view.payload(), Some(json!({"age": 20})));
    let progress = view.progress();
    assert_eq!(progress.required, ["name", "age"]);
    assert_eq!(progress.missing, ["name"]);
    assert!(!view.excluded());
    assert_eq!(account.hash().as_deref(), Some("a1"));
    assert_eq!(account.version(), "a1");
}

#[test]
fn issues_come_in_the_order_of_the_form() {
    let account = account().get("account");
    let value = json!({"tags": [1, "a"], "age": 3, "stray": 1});
    let issues = account.validate(&value, None).issues;
    let ordered = order_issues(&issues, &account.with_input(&value, None));
    let paths: Vec<Vec<PathPart>> = ordered.iter().map(|issue| issue.path.clone()).collect();
    let name = PathPart::Key("name".into());
    let age = PathPart::Key("age".into());
    let tags = PathPart::Key("tags".into());
    assert_eq!(paths[0], vec![name]);
    assert_eq!(paths[1], vec![age]);
    assert_eq!(paths[2], vec![tags, PathPart::Index(0)]);
}

#[test]
fn a_schema_that_comes_back_to_itself_starts_no_deeper_than_once() {
    let tree = schemas(json!({
        "tree": {
            "hash": "t1", "type": "object",
            "properties": {
                "label": {"type": "string", "annotations": {"default": "node"}},
                "child": {"schema": "tree"}
            }
        }
    }))
    .get("tree");
    assert_eq!(tree.starting_values(None, None), json!({"label": "node"}));
}

#[test]
fn no_schema_or_value_runs_a_walk_out_of_stack() {
    let hostile = schemas(json!({
        "self": {"hash": "h1", "oneOf": [{"schema": "self"}, {"type": "null"}]},
        "variant": {
            "hash": "h2", "type": "object",
            "properties": {"kind": {"const": "x"}},
            "oneOf": [{"schema": "variant"}, {"type": "object", "properties": {"kind": {"const": "y"}}}]
        },
        "list": {"hash": "h3", "type": "array", "uniqueItems": true},
        "a": {
            "hash": "ha", "type": "object", "properties": {"kind": {"const": "x"}},
            "oneOf": [{"schema": "b"}, {"type": "object", "properties": {"kind": {"const": "y"}}}]
        },
        "b": {
            "hash": "hb", "type": "object", "properties": {"kind": {"const": "z"}},
            "oneOf": [{"schema": "a"}, {"type": "object", "properties": {"kind": {"const": "w"}}}]
        }
    }));
    // Variants that lead to one another, which lint refuses, judge a value as JavaScript does.
    let mutual = hostile.get("a").validate(&json!({"kind": "x"}), None);
    assert_eq!(
        mutual
            .issues
            .iter()
            .map(|issue| issue.code.as_str())
            .collect::<Vec<_>>(),
        ["enum"]
    );
    for key in ["a", "b"] {
        let view = hostile.get(key).with_input(&json!({"kind": "x"}), None);
        let _ = (
            view.payload(),
            view.progress(),
            view.fields(),
            view.starting_values(None, None),
        );
    }
    for key in ["self", "variant"] {
        let handle = hostile.get(key);
        assert!(!handle.is_valid(&json!({"kind": "x"}), None), "{key}");
        let view = handle.with_input(&json!({"kind": "x"}), None);
        let _ = view.payload();
        let _ = view.progress();
        let _ = view.fields();
        let _ = view.starting_values(None, None);
    }
    // Two values nested past what a schema reads are the same to `uniqueItems`.
    let nested = |inside: Value| (0..1500).fold(inside, |value, _| Value::Array(vec![value]));
    let list = Value::Array(vec![nested(json!(1)), nested(json!(2))]);
    let result = hostile.get("list").validate(&list, None);
    assert!(result
        .issues
        .iter()
        .any(|issue| issue.code == "uniqueItems"));
    // Dropping a value this deep is itself deep, which the test leaves to the end of the process.
    std::mem::forget((list, result));
    // A list's length is the sender's to choose, and repeats are found in one pass over it.
    let long = Value::Array(
        (0..50_000)
            .map(|index| json!(index.to_string()))
            .chain([json!("0")])
            .collect(),
    );
    let repeated = hostile.get("list").validate(&long, None);
    assert_eq!(repeated.issues.len(), 1);
    assert_eq!(repeated.issues[0].params["index"], json!(50_000));
}

#[test]
fn handles_and_views_are_used_from_many_threads_at_once() {
    let account = account().get("account");
    let value = json!({"name": " Ada ", "age": 20});
    let wanted = (
        account.validate(&value, None).issues.len(),
        account.with_input(&value, None).payload(),
        account.with_input(&value, None).progress(),
        account.starting_values(None, None),
    );
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                for _ in 0..50 {
                    let view = account.with_input(&value, None);
                    let found = (
                        account.validate(&value, None).issues.len(),
                        view.payload(),
                        view.progress(),
                        account.starting_values(None, None),
                    );
                    assert_eq!(found, wanted);
                    assert_eq!(
                        account.from_form_data([("name", "Ada")], None)["name"],
                        json!("Ada")
                    );
                }
            });
        }
    });
}

#[test]
fn a_record_as_deep_as_validating_allows_starts_on_a_small_stack() {
    let tree = schemas(json!({
        "tree": {
            "hash": "t1", "type": "object",
            "properties": {"label": {"type": "string"}, "child": {"schema": "tree"}}
        }
    }))
    .get("tree");
    let mut saved = json!({"label": "leaf"});
    for _ in 0..126 {
        saved = json!({"label": "node", "child": saved});
    }
    let found = std::thread::Builder::new()
        // The smallest a thread gets, where frames are as small as a release build's.
        .stack_size(if cfg!(debug_assertions) {
            8 << 20
        } else {
            256 << 10
        })
        .spawn(move || {
            let valid = tree.validate(&saved, None).is_valid();
            let view = tree.with_input(&saved, None);
            let _ = view.payload();
            let _ = view.progress();
            let started = tree.starting_values(Some(&saved), None);
            let depth = std::iter::successors(Some(&started), |value| value.get("child")).count();
            std::mem::forget((saved, started));
            (depth, valid)
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(found, (127, true));
}

#[test]
fn choices_written_as_constants_and_nullable_lists_are_read_by_their_kind() {
    let s = schemas(json!({
        "form": {"hash": "f", "type": "object", "properties": {
            "level": {"oneOf": [{"const": 1}, {"const": 2}]},
            "extras": {"oneOf": [{"type": "array", "items": {"type": "string"}}, {"const": null}]},
            "loop": {"schema": "loop"}
        }},
        "loop": {"hash": "l", "oneOf": [{"schema": "loop"}, {"const": null}]}
    }));
    // Numbers as constants are numbers, a nullable list by its name twice fills both, and a schema that comes back to itself ends.
    assert_eq!(
        s.get("form")
            .from_form_body("level=2&extras=a&extras=b&loop=1", None),
        json!({"level": 2, "extras": ["a", "b"], "loop": "1"})
    );
}
