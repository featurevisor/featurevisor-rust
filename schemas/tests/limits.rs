//! What a request chooses costs no more than it should, and what is kept answers as what is not.

use featurevisor::*;
use featurevisor_schemas::*;
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn datafile(revision: &str, schemas: Value) -> DatafileInput {
    let features = json!({"beta": {"key": "beta", "bucketBy": "userId",
        "traffic": [{"key": "all", "segments": "*", "percentage": 0, "allocation": []}]}});
    DatafileInput::Json(
        json!({"schemaVersion": "4", "revision": revision, "segments": {}, "variables": {},
            "features": features, "schemas": schemas})
        .to_string(),
    )
}

fn instance(schemas: Value, modules: Vec<Arc<dyn FeaturevisorModule>>) -> Featurevisor {
    let mut context = Context::new();
    context.insert("userId".into(), "user-1".into());
    create_featurevisor(FeaturevisorOptions {
        datafile: Some(datafile("1", schemas)),
        context: Some(context),
        modules,
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    })
}

fn schemas(definitions: Value) -> Schemas {
    Schemas::new(&instance(definitions, Vec::new()))
}

fn nested(value: &Value, under: &str, levels: u64) -> Value {
    (0..levels).fold(value.clone(), |inner, _| json!({ under: inner }))
}

fn sorted(issues: impl Iterator<Item = Value>) -> Vec<String> {
    let mut found: Vec<String> = issues.map(|issue| issue.to_string()).collect();
    found.sort();
    found
}

fn written(issues: &[SchemaIssue]) -> Vec<String> {
    sorted(
        issues
            .iter()
            .map(|issue| serde_json::to_value(issue).unwrap()),
    )
}

fn listed(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

#[test]
fn the_fixtures_limits_answer_as_javascript_does() {
    let fixture: Value = serde_json::from_str(
        &std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../conformance/schemas-datafile.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let limits = &fixture["limits"];
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(limits["datafile"].to_string())),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    let s = Schemas::new(&f);
    let text = |value: &Value| value.as_str().unwrap().to_string();
    let path = |case: &Value| {
        text(&case["repeat"]).repeat(case["times"].as_u64().unwrap() as usize)
            + &text(&case["last"])
    };
    let mut ran = 0;
    for case in listed(&limits["values"]) {
        let value = nested(
            &case["value"],
            &text(&case["under"]),
            case["levels"].as_u64().unwrap(),
        );
        let result = s.validate(&text(&case["schema"]), &value, None);
        assert_eq!(
            written(&result.issues),
            sorted(listed(&case["issues"]).cloned()),
            "{case}"
        );
        ran += 1;
    }
    for case in listed(&limits["names"]) {
        let name = path(case);
        let value = s
            .get(&text(&case["schema"]))
            .from_form_data([(name.as_str(), "x")], None);
        let mut at = &value;
        let mut depth = 0;
        while let Some(inner) = at.get(text(&case["under"]).as_str()) {
            at = inner;
            depth += 1;
        }
        assert_eq!(depth, case["depth"].as_u64().unwrap(), "{case}");
        ran += 1;
    }
    for case in listed(&limits["fields"]) {
        let path = path(case);
        let view = s
            .get(&text(&case["schema"]))
            .with_input(&case["input"], None);
        let result = view.field(&path).validate(&case["value"], None);
        assert_eq!(
            written(&result.issues),
            sorted(listed(&case["issues"]).cloned()),
            "{}",
            case["times"]
        );
        if let Some(dependents) = case.get("dependents") {
            assert_eq!(&json!(view.dependents(&path)), dependents);
        }
        ran += 1;
    }
    assert!(ran > 5);
}

fn tree() -> Value {
    json!({"hash": "t", "type": "object", "properties": {
        "name": {"type": "string"},
        "children": {"type": "array", "items": {"schema": "tree"}}
    }})
}

#[test]
fn branches_that_lead_to_the_same_schema_try_each_value_once() {
    // Without that, forty levels would take 2 to the 40th tries.
    let s = schemas(json!({"rule": {"hash": "r", "oneOf": [
        {"type": "object", "properties": {"not": {"schema": "rule"}, "a": {"type": "string"}}},
        {"type": "object", "required": ["b"],
            "properties": {"not": {"schema": "rule"}, "b": {"type": "string", "trim": true}}}
    ]}}));
    let nest = |inner: Value| (0..40).fold(inner, |inner, _| json!({"not": inner, "a": "x"}));
    assert!(s.is_valid("rule", &nest(json!({"a": "x"})), None));
    let result = s.validate("rule", &nest(json!({"b": " y "})), None);
    let given = nest(json!({"b": " y "}));
    assert_eq!(result.value(&given), Some(&nest(json!({"b": "y"}))));
    let issues = s.validate("rule", &nest(json!({"c": 1})), None).issues;
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].code, "oneOf");
    assert!(issues[0].path.is_empty());
}

#[test]
fn a_branch_tried_again_beside_another_value_reads_what_is_beside_it_there() {
    let limit = json!({"lookup": {"table": {"small": 1, "large": 2}}, "key": {"input": "size"}});
    // The limit of a list, and the limit of its items, which see what is around the list.
    for tags in [
        json!({"type": "array", "items": {"type": "string"}, "maxItems": limit}),
        json!({"type": "array", "items": {"type": "string", "maxLength": limit}}),
    ] {
        let other = json!({"type": "array", "items": {"type": "string"}, "minItems": 9});
        let s = schemas(json!({
            "row": {"hash": "o", "type": "object", "properties": {
                "size": {"type": "string"}, "tags": {"oneOf": [tags, other]}}},
            "rows": {"hash": "r", "type": "array", "items": {"schema": "row"}}
        }));
        let issues = s
            .validate(
                "rows",
                &json!([{"size": "large", "tags": ["ab", "cd"]}, {"size": "small", "tags": ["ab", "cd"]}]),
                None,
            )
            .issues;
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].field(), "1.tags");
    }
}

#[test]
fn a_check_in_code_beside_many_failing_rows_looks_at_each_issue_once() {
    let s = schemas(
        json!({"team": {"hash": "t", "type": "object", "properties": {
        "rows": {"type": "array", "items": {"type": "object",
            "properties": {"email": {"type": "string", "minLength": 3}}}}}}}),
    );
    let asked = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&asked);
    let team = s.get_with(
        "team",
        HandleOptions::default().refine(Refinement::new("free", "rows[].email", move |_, _| {
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        })),
    );
    let rows: Vec<Value> = (0..20_000)
        .map(|index| json!({"email": (["x", "user"][index % 2])}))
        .collect();
    let started = Instant::now();
    let issues = team.validate(&json!({ "rows": rows }), None).issues;
    // Comparing each row with every issue, or copying the value for it, takes far longer.
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(issues.len(), 10_000);
    assert_eq!(asked.load(Ordering::SeqCst), 10_000);
}

#[test]
fn mutations_answer_the_same_past_the_combinations_a_node_keeps() {
    let mut properties = Map::new();
    let mut mutations = Vec::new();
    for at in 0..10 {
        let name = format!("f{at}");
        properties.insert(name.clone(), json!({"type": "boolean"}));
        properties.insert(format!("{name}Why"), json!({"type": "string"}));
        mutations.push(json!({"key": name,
            "conditions": {"input": name, "operator": "equals", "value": true},
            "operations": [{"op": "append", "path": ["required"], "value": format!("{name}Why")}]}));
    }
    let s = schemas(
        json!({"form": {"hash": "f", "type": "object", "required": [],
        "properties": properties, "mutations": mutations}}),
    );
    for _ in 0..2 {
        for bits in 0..1024u32 {
            let chosen: Vec<u32> = (0..10).filter(|at| bits & (1 << at) != 0).collect();
            let value: Map<String, Value> = chosen
                .iter()
                .map(|at| (format!("f{at}"), Value::Bool(true)))
                .collect();
            let mut found: Vec<String> = s
                .validate("form", &Value::Object(value), None)
                .issues
                .iter()
                .map(SchemaIssue::field)
                .collect();
            found.sort();
            let wanted: Vec<String> = chosen.iter().map(|at| format!("f{at}Why")).collect();
            assert_eq!(found, wanted);
        }
    }
}

#[test]
fn a_field_path_as_long_as_a_request_likes_is_judged_alone_in_a_view() {
    let s = schemas(json!({ "tree": tree() }));
    let path = "children.0.".repeat(20_000) + "name";
    let view = s.get("tree").with_input(&json!({"name": "root"}), None);
    let field = view.field(&path);
    assert_eq!(field.validate(&json!(1), None).issues[0].code, "type");
    assert!(field.is_valid(&json!("leaf"), None));
    assert_eq!(
        field.with_input(&json!("leaf"), None).render_as(),
        Some("text")
    );
    assert!(view.dependents(&path).is_empty());
}

fn form_with_entry(conditions: Value) -> Value {
    let mut properties: Map<String, Value> = (0..100)
        .map(|at| (format!("f{at}"), json!({"type": "string"})))
        .collect();
    properties.insert("code".into(), json!({"type": "string", "excluded": true}));
    json!({"form": {"hash": "f", "type": "object", "properties": properties,
        "issues": [{"key": "same", "path": "f1", "conditions": conditions, "message": "Not the same"}]}})
}

fn values_of_form() -> Value {
    let mut values: Map<String, Value> =
        (0..100).map(|at| (format!("f{at}"), json!("x"))).collect();
    values.insert("code".into(), json!("secret"));
    Value::Object(values)
}

#[test]
fn every_field_of_a_view_is_judged_among_the_views_values() {
    let s = schemas(form_with_entry(
        json!({"input": "f0", "operator": "equals", "valueFrom": {"input": "f1"}}),
    ));
    let view = s.get("form").with_input(&values_of_form(), None);
    let failing: Vec<String> = (0..100)
        .map(|at| format!("f{at}"))
        .filter(|name| !view.field(name).is_valid(&json!("x"), None))
        .collect();
    assert_eq!(failing, ["f1"]);
    // A field with a value of its own is judged among the others as they are, and the view stays.
    assert!(view.field("f1").is_valid(&json!("y"), None));
    assert!(view.field("f0").is_valid(&json!("y"), None));
    assert!(!view.field("f1").is_valid(&json!("x"), None));
}

struct Country(Arc<Mutex<&'static str>>);

impl FeaturevisorModule for Country {
    fn before_evaluation(&self, mut options: EvaluateOptions) -> EvaluateOptions {
        options
            .context
            .insert("country".into(), (*self.0.lock().unwrap()).into());
        options
    }
}

#[test]
fn a_modules_context_is_asked_for_every_time() {
    let country = Arc::new(Mutex::new("nl"));
    let f = instance(
        form_with_entry(json!({"attribute": "country", "operator": "equals", "value": "be"})),
        vec![Arc::new(Country(Arc::clone(&country)))],
    );
    let view = Schemas::new(&f)
        .get("form")
        .with_input(&values_of_form(), None);
    for (now, valid) in [("nl", true), ("be", false), ("nl", true)] {
        *country.lock().unwrap() = now;
        assert_eq!(view.field("f1").is_valid(&json!("x"), None), valid, "{now}");
    }
}

fn address(extra: Value) -> Value {
    let mut form = json!({"hash": "one", "type": "object", "required": [],
        "properties": {"vat": {"type": "string"}, "admin": {"type": "boolean"}}});
    for (key, value) in extra.as_object().unwrap() {
        form[key] = value.clone();
    }
    form
}

fn mutated() -> Value {
    address(json!({"mutations": [
        {"key": "nl", "conditions": {"attribute": "country", "operator": "equals", "value": "nl"},
            "operations": [{"op": "append", "path": ["required"], "value": "vat"}]},
        {"key": "beta", "conditions": {"feature": "beta"},
            "operations": [{"op": "set", "path": ["properties", "admin", "excluded"], "value": true}]}
    ]}))
}

/// What a listener for an event registered before the package reads once a change is made, from
/// handles and views made before it.
fn heard(event: EventName, start: Value, change: impl Fn(&Featurevisor)) -> (String, String) {
    let f = instance(json!({ "form": start }), Vec::new());
    type Say = Box<dyn Fn() -> String + Send + Sync>;
    let say: Arc<Mutex<Option<Say>>> = Arc::default();
    let found = Arc::new(Mutex::new(Vec::new()));
    let (asked, kept) = (Arc::clone(&say), Arc::clone(&found));
    let _stop = f.on(
        event,
        Arc::new(move |_| {
            if let Some(say) = &*asked.lock().unwrap() {
                kept.lock().unwrap().push(say());
            }
        }),
    );
    let s = Schemas::new(&f);
    let handle = s.get("form");
    let view = handle.with_input(&json!({}), None);
    let ask: Say = Box::new(move || {
        let mut codes: Vec<String> = s
            .validate("form", &json!({"admin": 1}), None)
            .issues
            .iter()
            .map(|issue| issue.code.clone())
            .collect();
        codes.sort();
        format!(
            "{} {} {} {} {} {} {codes:?}",
            handle.field("vat").constraints().required,
            handle.field("admin").excluded(),
            view.field("vat").constraints().required,
            view.field("admin").excluded(),
            handle.field_constraints()["vat"].required,
            view.field_constraints()["vat"].required,
        )
    });
    let before = ask();
    *say.lock().unwrap() = Some(ask);
    change(&f);
    let after = found.lock().unwrap().join(" | ");
    (before, after)
}

#[test]
fn a_listener_registered_before_the_package_reads_the_new_rules() {
    let (before, after) = heard(EventName::ContextSet, mutated(), |f| {
        let mut context = Context::new();
        context.insert("country".into(), "nl".into());
        f.set_context(context, false);
    });
    assert_eq!(before, r#"false false false false false false ["type"]"#);
    assert_eq!(
        after,
        r#"true false true false true true ["required", "type"]"#
    );

    let (_, after) = heard(EventName::StickyFeaturesSet, mutated(), |f| {
        let sticky = serde_json::from_value(json!({"beta": {"enabled": true}})).unwrap();
        f.set_sticky_features(sticky, false);
    });
    assert_eq!(after, "false true false true false false []");

    let required = |hash: &str| address(json!({"hash": hash, "required": ["vat"]}));
    for revision in ["2", "1"] {
        for (start, next) in [
            (mutated(), required("two")),
            // A datafile that keeps the schema's hash, as one set by hand can.
            (address(json!({})), required("one")),
        ] {
            let (_, after) = heard(EventName::DatafileSet, start, |f| {
                f.set_datafile(datafile(revision, json!({ "form": next })), false);
            });
            assert_eq!(
                after,
                r#"true false true false true true ["required", "type"]"#
            );
        }
    }
}

#[test]
fn a_fields_handle_is_located_again_after_a_referenced_schema_changes() {
    let definitions = |kind: &str| {
        json!({
            "part": {"hash": "p", "type": "object", "properties": {"vat": {"type": kind}}},
            "form": {"hash": "f", "type": "object", "properties": {"part": {"schema": "part"}}}
        })
    };
    let f = instance(definitions("string"), Vec::new());
    let field = Schemas::new(&f).get("form").field("part.vat");
    assert!(!field.is_valid(&json!(1), None));
    f.set_datafile(datafile("2", definitions("number")), false);
    assert!(field.is_valid(&json!(1), None));
}

#[test]
fn a_constant_merged_under_a_kept_revision_chooses_the_variant_it_names_now() {
    let definitions = |constant: &str| {
        json!({
            "pay": {"hash": "p", "type": "object", "oneOf": [
                {"type": "object", "properties": {"method": {"schema": "card"}, "number": {"type": "string"}},
                    "required": ["number"]},
                {"type": "object", "properties": {"method": {"const": "bank"}, "iban": {"type": "string"}},
                    "required": ["iban"]}
            ]},
            "card": {"hash": constant, "type": "string", "const": constant}
        })
    };
    let f = instance(definitions("card"), Vec::new());
    let pay = Schemas::new(&f).get("pay");
    let value = json!({"method": "credit"});
    assert!(!pay.validate(&value, None).issues.is_empty());
    f.set_datafile(
        datafile("1", json!({"card": definitions("credit")["card"]})),
        false,
    );
    let issues = pay.validate(&value, None).issues;
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].field(), "number");
}

#[test]
fn a_lists_items_read_what_is_beside_the_list_in_each_branch_around_it() {
    let limit = json!({"lookup": {"table": {"small": 1, "large": 9}}, "key": {"input": "size"}});
    let text = json!({"type": "string", "maxLength": limit});
    let nested = json!({"type": "array", "items": text});
    for (items, labels) in [(text.clone(), json!(["a"])), (nested, json!([["a"]]))] {
        let branch = |size: Value| json!({"type": "object", "properties": {"size": size, "labels": {"schema": "labels"}}});
        let s = schemas(json!({
            "labels": {"hash": "l", "oneOf": [
                {"type": "array", "items": items},
                {"type": "array", "items": {"type": "integer"}}
            ]},
            "sized": {"hash": "s", "oneOf": [
                branch(json!({"type": "string"})),
                branch(json!({"type": "string", "trim": true}))
            ]}
        }));
        // Untrimmed the size has no limit, and trimmed it has one the label keeps.
        let value = json!({"size": " small ", "labels": labels});
        let result = s.validate("sized", &value, None);
        assert_eq!(
            result.value(&value),
            Some(&json!({"size": "small", "labels": labels}))
        );
    }
}

#[test]
fn rows_that_a_double_cannot_tell_apart_come_back_as_they_were_given() {
    let row = json!({"type": "object", "required": ["name"], "additionalProperties": true,
        "properties": {"name": {"type": "string", "trim": true}}});
    let s = schemas(json!({
        "row": {"hash": "row", "type": "object", "additionalProperties": true,
            "properties": {"name": {"type": "string", "trim": true}}},
        "either": {"hash": "either", "oneOf": [row,
            {"type": "object", "properties": {"other": {"type": "string"}}, "required": ["other"]}]},
        "rows": {"hash": "rows", "type": "array", "items": {"schema": "row"}},
        "eithers": {"hash": "eithers", "type": "array", "items": {"schema": "either"}},
    }));
    let ids = [
        json!(9007199254740993u64),
        json!(9007199254740992u64),
        json!(u64::MAX),
        json!(i64::MIN),
        json!(4607182418800017408u64),
        json!(1.0),
        json!(1),
        json!(true),
        json!("1"),
        json!([1]),
        json!([[1], 2]),
        json!([1, [2]]),
        json!({"a": 1}),
        json!({"a": "1"}),
        json!({}),
        json!([]),
        json!(null),
    ];
    let rows = |name: &str| -> Value {
        ids.iter()
            .map(|id| json!({"id": id, "name": name}))
            .collect()
    };
    let (given, want) = (rows(" a "), rows("a"));
    for key in ["rows", "eithers"] {
        let result = s.validate(key, &given, None);
        assert_eq!(result.issues.len(), 0, "{key}");
        assert_eq!(result.value(&given), Some(&want), "{key}");
    }
}

/// A form whose payment is one of two schemas it only references, told apart by a constant.
fn checkout(constant: &str, field: &str) -> Value {
    let mut card = json!({"hash": format!("card-{constant}-{field}"), "type": "object",
        "properties": {"kind": {"const": constant}}, "required": ["kind", field]});
    card["properties"][field] = json!({"type": "string", "minLength": 4, "trim": true});
    json!({
        "form": {"hash": "form", "type": "object",
            "properties": {
                "express": {"type": "boolean"},
                "pay": {"oneOf": [{"schema": "card"}, {"schema": "bank"}]},
                "others": {"type": "array", "items": {"oneOf": [{"schema": "card"}, {"schema": "bank"}]}}
            },
            "mutations": [{"key": "express",
                "conditions": {"input": "express", "operator": "equals", "value": true},
                "operations": [{"op": "set", "path": ["properties", "pay", "annotations"],
                    "value": {"title": "Pay now"}}]}]},
        "card": card,
        "bank": {"hash": "bank", "type": "object",
            "properties": {"kind": {"const": "bank"}, "iban": {"type": "string"}},
            "required": ["kind", "iban"]}
    })
}

/// What a form's handle and a view of it say of a few values, each asked on its own.
fn answers(form: &SchemaHandle) -> Vec<String> {
    let mut answers = Vec::new();
    for kind in ["card", "credit", "bank"] {
        for express in [false, true] {
            let pay = json!({"kind": kind, "number": " 12 "});
            let value = json!({"express": express, "pay": pay, "others": [pay, {"kind": "bank"}]});
            let view = form.with_input(&value, None);
            let field = view.field("pay");
            answers.push(format!("{:?}", form.validate(&value, None).issues));
            answers.push(format!("{:?}", view.validate(&value, None).issues));
            answers.push(format!("{:?}", field.validate(&pay, None).issues));
            answers.push(format!("{:?}", field.field_constraints()));
            answers.push(format!("{:?}", field.annotations()));
        }
    }
    answers
}

#[test]
fn a_variant_only_referenced_is_read_as_it_is_after_each_change() {
    let of = |constant: &str, field: &str| answers(&schemas(checkout(constant, field)).get("form"));
    let steps = [
        ("card", "number"),
        // Its constant alone, then its fields alone, and then as it was at first.
        ("credit", "number"),
        ("credit", "token"),
        ("card", "number"),
    ];
    let f = instance(checkout("card", "number"), Vec::new());
    let form = Schemas::new(&f).get("form");
    let mut before = Vec::new();
    for (at, (constant, field)) in steps.iter().enumerate() {
        let card = json!({"card": checkout(constant, field)["card"]});
        f.set_datafile(datafile(&at.to_string(), card), false);
        let found = answers(&form);
        assert_eq!(found, of(constant, field), "{constant} {field}");
        assert_ne!(found, before, "{constant} {field}");
        // What is kept by now says the same.
        assert_eq!(answers(&form), found);
        before = found;
    }
}

#[test]
fn a_variant_that_goes_away_and_comes_back_is_read_as_it_is_each_time() {
    let whole = checkout("card", "number");
    let mut without = whole.clone();
    without.as_object_mut().unwrap().remove("card");
    let f = instance(whole.clone(), Vec::new());
    let form = Schemas::new(&f).get("form");
    let here = answers(&form);
    let gone = answers(&schemas(without.clone()).get("form"));
    assert_ne!(here, gone);
    for _ in 0..3 {
        f.set_datafile(datafile("2", without.clone()), true);
        assert_eq!(answers(&form), gone);
        f.set_datafile(datafile("1", whole.clone()), true);
        assert_eq!(answers(&form), here);
    }
}

#[test]
fn threads_validating_while_the_datafile_changes_read_one_datafile_or_the_other() {
    let [first, second] = [("card", "number"), ("credit", "token")]
        .map(|(constant, field)| checkout(constant, field));
    let [of_first, of_second] =
        [&first, &second].map(|definitions| answers(&schemas(definitions.clone()).get("form")));
    let f = instance(first.clone(), Vec::new());
    let form = Schemas::new(&f).get("form");
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while !done.load(Ordering::SeqCst) {
                    for (at, found) in answers(&form).into_iter().enumerate() {
                        assert!(
                            found == of_first[at] || found == of_second[at],
                            "{at}: {found}"
                        );
                    }
                }
            });
        }
        // The threads stop however this ends, so a failure is reported.
        let changed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for turn in 0..200 {
                let (definitions, wanted) = if turn % 2 == 0 {
                    (&second, &of_second)
                } else {
                    (&first, &of_first)
                };
                f.set_datafile(datafile(&turn.to_string(), definitions.clone()), true);
                // The thread that changed it reads the new one from then on.
                assert_eq!(&answers(&form), wanted, "{turn}");
            }
        }));
        done.store(true, Ordering::SeqCst);
        changed.unwrap_or_else(|error| std::panic::resume_unwind(error));
    });
}
