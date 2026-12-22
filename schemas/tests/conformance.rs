//! Runs conformance/schemas-validation.json, the cases every schemas package
//! passes, and the JavaScript package's answers on a datafile the CLI built.

use featurevisor::{
    create_featurevisor, AttributeValue, Context, DatafileInput, FeaturevisorOptions,
};
use featurevisor_schemas::{
    CheckAnswer, FieldConstraints, HandleOptions, OptionSource, Refinement, SchemaIssue,
    SchemaOption, Schemas,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// JSON text with keys sorted and numbers by value, so values compare by what they mean.
fn canonical(value: &Value) -> String {
    match value {
        Value::Number(number) => format!("{:?}", number.as_f64().unwrap_or(0.0)),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        Value::Object(entries) => {
            let sorted: BTreeMap<&String, &Value> = entries.iter().collect();
            let parts: Vec<String> = sorted
                .into_iter()
                .map(|(key, item)| format!("{}:{}", Value::from(key.as_str()), canonical(item)))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        other => other.to_string(),
    }
}

fn portable(issue: &SchemaIssue, message: bool) -> String {
    let mut fields = Map::new();
    fields.insert("code".into(), Value::from(issue.code.as_str()));
    fields.insert("path".into(), serde_json::to_value(&issue.path).unwrap());
    fields.insert("params".into(), Value::Object(issue.params.clone()));
    if let Some(mutation) = &issue.mutation {
        fields.insert("mutation".into(), Value::from(mutation.as_str()));
    }
    if message {
        fields.insert("message".into(), Value::from(issue.message.as_str()));
        fields.insert("schema".into(), Value::from(issue.schema.as_str()));
    }
    canonical(&Value::Object(fields))
}

fn context_of(value: &Value) -> Context {
    value
        .as_object()
        .into_iter()
        .flatten()
        .map(|(key, item)| (key.clone(), AttributeValue::from_json(item.clone())))
        .collect()
}

fn read(path: &str) -> Value {
    let text = std::fs::read_to_string(path).unwrap();
    // The fixture nests a value deeper than serde_json reads by default.
    let mut reader = serde_json::Deserializer::from_str(&text);
    reader.disable_recursion_limit();
    let value = serde::Deserialize::deserialize(&mut reader).unwrap();
    reader.end().unwrap();
    value
}

#[test]
fn validation_conformance() {
    let fixture = read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../conformance/schemas-validation.json"
    ));
    assert_eq!(fixture["kind"], "featurevisor.schemas-validation");
    assert_eq!(fixture["schemaVersion"], 3);
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    let mut failures: Vec<String> = Vec::new();
    for case in cases {
        let name = case["name"].as_str().unwrap().to_string();
        if std::env::var("TRACE_CASES").is_ok() {
            eprintln!("case: {name}");
        }
        let outcome = std::panic::catch_unwind(|| validation_case(case));
        match outcome {
            Ok(Ok(())) => {}
            Ok(Err(message)) => failures.push(format!("{name}: {message}")),
            Err(_) => failures.push(format!("{name}: panicked")),
        }
    }
    eprintln!("{} cases, {} failed", cases.len(), failures.len());
    assert!(
        failures.is_empty(),
        "{} of {} cases failed:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}

fn validation_case(case: &Value) -> Result<(), String> {
    let datafile = json!({
        "schemaVersion": "4", "revision": "1", "segments": case.get("segments").cloned().unwrap_or(json!({})),
        "features": {}, "variables": case.get("variables").cloned().unwrap_or(json!({})), "schemas": case["schemas"],
    });
    let diagnostics = Arc::new(Mutex::new(Vec::<String>::new()));
    let reported = diagnostics.clone();
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        context: Some(context_of(&case["context"])),
        // Errors reach on_diagnostic only at their own level or below.
        log_level: Some(featurevisor::LogLevel::Error),
        on_diagnostic: Some(Arc::new(move |diagnostic| {
            reported.lock().unwrap().push(diagnostic.code.clone());
        })),
        ..Default::default()
    });
    let schemas = Schemas::new(&f);
    let key = case["schema"].as_str().unwrap();
    let mut expected: Vec<String> = case["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|issue| {
            let mut fields = Map::new();
            for key in ["code", "path", "params", "mutation"] {
                if let Some(item) = issue.get(key) {
                    fields.insert(key.into(), item.clone());
                }
            }
            canonical(&Value::Object(fields))
        })
        .collect();
    expected.sort();
    // What a valid value answers with: what the case says was read, or the value itself.
    let wanted = case
        .get("validated")
        .or_else(|| case.get("payload"))
        .unwrap_or(&case["value"]);
    // Twice, so a compiled schema answers as a fresh one does.
    for _ in 0..2 {
        let result = schemas.validate(key, &case["value"], None);
        let mut actual: Vec<String> = result
            .issues
            .iter()
            .map(|issue| portable(issue, false))
            .collect();
        actual.sort();
        if actual != expected {
            return Err(format!("issues {actual:?}, expected {expected:?}"));
        }
        if expected.is_empty()
            && canonical(result.value(&case["value"]).unwrap_or(&Value::Null)) != canonical(wanted)
        {
            return Err(format!(
                "validated {:?}, expected {wanted}",
                result.value(&case["value"])
            ));
        }
    }
    if let Some(payload) = case.get("payload") {
        let view = schemas
            .get(key)
            .with_input(&case["value"], Some(&context_of(&case["context"])));
        let found = view.payload().unwrap_or(Value::Null);
        if canonical(&found) != canonical(payload) {
            return Err(format!("payload {found}, expected {payload}"));
        }
    }
    // The error diagnostics the case reports, each once, when it gives them.
    if let Some(wanted) = case.get("diagnostics").and_then(Value::as_array) {
        let mut wanted: Vec<String> = wanted
            .iter()
            .filter_map(|code| code.as_str().map(String::from))
            .collect();
        wanted.sort();
        let mut actual = diagnostics.lock().unwrap().clone();
        actual.sort();
        if actual != wanted {
            return Err(format!("diagnostics {actual:?}, expected {wanted:?}"));
        }
    }
    Ok(())
}

fn schemas_for(datafile: &str, context: &Value) -> Schemas {
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        context: Some(context_of(context)),
        log_level: Some(featurevisor::LogLevel::Fatal),
        ..Default::default()
    });
    Schemas::new(&f)
}

/// conformance/schemas-datafile.json: a datafile the CLI built, with conditions
/// as JSON text, against what the JavaScript package answers for it, messages
/// and handle members included.
const BUILT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../conformance/schemas-datafile.json"
);

/// The fixture's datafile as JSON text, and the fixture.
fn built() -> (String, Value) {
    let expected = read(BUILT);
    assert_eq!(expected["kind"], "featurevisor.schemas-datafile");
    assert_eq!(expected["schemaVersion"], 1);
    (expected["datafile"].to_string(), expected)
}

#[test]
fn a_built_datafile_validates_as_javascript_does() {
    let (datafile, expected) = built();
    for case in expected["cases"].as_array().unwrap() {
        let result = schemas_for(&datafile, &case["context"]).validate(
            case["schema"].as_str().unwrap(),
            &case["value"],
            None,
        );
        let mut actual: Vec<String> = result
            .issues
            .iter()
            .map(|issue| portable(issue, true))
            .collect();
        let mut wanted: Vec<String> = case["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(canonical)
            .collect();
        actual.sort();
        wanted.sort();
        assert_eq!(actual, wanted, "{} {}", case["schema"], case["value"]);
        // The issues are also the JSON an issue writes, and flattening them is too.
        let mut written: Vec<String> = result
            .issues
            .iter()
            .map(|issue| canonical(&serde_json::to_value(issue).unwrap()))
            .collect();
        written.sort();
        assert_eq!(written, wanted, "{} {}", case["schema"], case["value"]);
        assert_eq!(
            canonical(&serde_json::to_value(result.flattened()).unwrap()),
            canonical(&case["flattened"]),
            "{} {}",
            case["schema"],
            case["value"]
        );
    }
}

fn constraints_json(value: &FieldConstraints) -> Value {
    let mut fields = Map::new();
    if value.required {
        fields.insert("required".into(), json!(true));
    }
    for (name, item) in [
        ("minLength", value.min_length.map(|v| v as f64)),
        ("maxLength", value.max_length.map(|v| v as f64)),
        ("min", value.min),
        ("max", value.max),
        ("step", value.step),
        ("minItems", value.min_items.map(|v| v as f64)),
        ("maxItems", value.max_items.map(|v| v as f64)),
    ] {
        if let Some(item) = item {
            fields.insert(name.into(), json!(item));
        }
    }
    if value.multiple {
        fields.insert("multiple".into(), json!(true));
    }
    Value::Object(fields)
}

fn options_json(options: &[SchemaOption]) -> Value {
    Value::Array(
        options
            .iter()
            .map(|option| Value::Object(option.fields.clone()))
            .collect(),
    )
}

fn texts(value: &Value) -> Vec<String> {
    serde_json::from_value(value.clone()).unwrap()
}

#[test]
fn a_built_datafile_describes_fields_as_javascript_does() {
    let (datafile, expected) = built();
    let schemas = schemas_for(&datafile, &json!({}));
    let sign_up = schemas.get("signUp");
    let business = sign_up.with_input(&json!({ "accountType": "business" }), None);
    let bank = schemas.get("payment").with_input(
        &json!({ "method": "bank", "amount": 5000, "cardToken": "a" }),
        None,
    );
    let moving = schemas
        .get("household")
        .with_input(&json!({ "moving": true }), None);
    let membership = schemas.get("membership").with_input(
        &json!({
            "accountType": "personal", "companyName": "Acme", "nickname": "", "seats": null,
            "password": "", "billing": { "city": 5 }, "guests": [{ "email": " " }]
        }),
        None,
    );
    let member_business = schemas.get("membership").with_input(
        &json!({
            "accountType": "business", "companyName": " Acme ", "nickname": "  ",
            "billing": { "country": "nl" }, "guests": [{ "email": " " }]
        }),
        None,
    );
    let booking = schemas.get("booking");
    let booking_street = booking.with_input(
        &json!({ "street": "Markt", "guests": [{ "idType": "passport" }, {}] }),
        None,
    );
    let order = schemas.get("order");
    let dutch_order = order.with_input(
        &json!({ "country": "nl", "payment": "giftCard" }),
        Some(&context_of(
            &json!({ "country": "nl", "depositLimit": 500 }),
        )),
    );
    let delivery = schemas.get("delivery");
    let payment = schemas.get("payment");
    let household = schemas.get("household");
    let subscription = schemas.get("subscription");
    let handles = [
        ("signUp", sign_up.clone()),
        ("accountType", sign_up.field("accountType")),
        ("displayName", sign_up.field("displayName")),
        ("taxId", sign_up.field("taxId")),
        ("businessTaxId", business.field("taxId")),
        ("business", business.clone()),
        ("newsletter", sign_up.field("newsletter")),
        ("businessNewsletter", business.field("newsletter")),
        ("checkout", schemas.get("checkout")),
        ("register", schemas.get("register")),
        ("profile", schemas.get("profile")),
        ("delivery", delivery.clone()),
        (
            "deliveryExpress",
            delivery.with_input(&json!({ "country": "nl", "express": true }), None),
        ),
        ("payment", payment.clone()),
        ("paymentIban", payment.field("iban")),
        ("paymentBank", bank.clone()),
        ("paymentBankMethod", bank.field("method")),
        ("household", household.clone()),
        ("householdHoliday", household.field("holiday")),
        ("householdMoving", moving),
        ("membership", membership.clone()),
        ("membershipCompany", membership.field("companyName")),
        ("membershipBusiness", member_business.clone()),
        (
            "membershipBusinessCompany",
            member_business.field("companyName"),
        ),
        ("membershipGuest", member_business.field("guests.0")),
        (
            "membershipBusinessBilling",
            member_business
                .field("billing")
                .with_input(&json!({ "country": "nl", "city": 5 }), None),
        ),
        (
            "membershipBilling",
            schemas
                .get("membership")
                .field("billing")
                .with_input(&json!({ "city": 5 }), None),
        ),
        ("booking", booking.clone()),
        ("bookingCheckIn", booking.field("checkIn")),
        ("bookingStreet", booking_street.clone()),
        ("bookingStreetCity", booking_street.field("city")),
        ("bookingStreetGuest", booking_street.field("guests.0")),
        ("subscription", subscription.clone()),
        ("subscriptionReader", subscription.field("readers[]")),
        ("subscriptionNotify", subscription.field("notify")),
        ("order", order.clone()),
        ("dutchOrder", dutch_order.clone()),
        ("dutchOrderKind", dutch_order.field("documentKind")),
        (
            "orderInNl",
            schemas_for(&datafile, &json!({ "country": "nl" })).get("order"),
        ),
    ];
    assert_eq!(
        handles.len(),
        expected["members"].as_object().unwrap().len()
    );
    let mut failures: Vec<String> = Vec::new();
    for (name, handle) in handles {
        let wanted = &expected["members"][name];
        let mut check = |what: &str, found: String, wanted: String| {
            if found != wanted {
                failures.push(format!("{name} {what}: {found}, expected {wanted}"));
            }
        };
        check(
            "path",
            handle.path().to_string(),
            wanted["path"].as_str().unwrap().to_string(),
        );
        // Fields an order leaves out come in name order by code point, in every SDK.
        let field_keys: Vec<String> = handle.fields().iter().map(|field| field.name()).collect();
        check(
            "fieldKeys",
            format!("{field_keys:?}"),
            format!("{:?}", texts(&wanted["fieldKeys"])),
        );
        check(
            "renderAs",
            format!("{:?}", handle.render_as()),
            format!("{:?}", wanted["renderAs"].as_str().map(str::to_string)),
        );
        let mut reads = handle.reads();
        let mut wanted_reads = texts(&wanted["reads"]);
        reads.sort();
        wanted_reads.sort();
        check("reads", format!("{reads:?}"), format!("{wanted_reads:?}"));
        check(
            "annotations",
            canonical(&Value::Object(handle.annotations())),
            canonical(&wanted["annotations"]),
        );
        let (constraints, options) = if handle.render_as() == Some("object") {
            (
                Value::Object(
                    handle
                        .field_constraints()
                        .iter()
                        .map(|(path, value)| (path.clone(), constraints_json(value)))
                        .collect(),
                ),
                Value::Object(
                    handle
                        .field_options()
                        .iter()
                        .map(|(path, options)| (path.clone(), options_json(options)))
                        .collect(),
                ),
            )
        } else {
            (
                constraints_json(&handle.constraints()),
                options_json(&handle.options()),
            )
        };
        check(
            "constraints",
            canonical(&constraints),
            canonical(&wanted["constraints"]),
        );
        check(
            "options",
            canonical(&options),
            canonical(&wanted["options"]),
        );
        check(
            "hash",
            format!("{:?}", handle.hash()),
            format!("{:?}", wanted["hash"].as_str().map(str::to_string)),
        );
        // By each read, in whichever order the SDK finds them.
        let mut dependents = Map::new();
        for read in handle.reads() {
            let mut found = handle.dependents(&read);
            found.sort();
            dependents.insert(read, json!(found));
        }
        let mut wanted_dependents = Map::new();
        for (read, list) in wanted["dependents"].as_object().unwrap() {
            let mut list = texts(list);
            list.sort();
            wanted_dependents.insert(read.clone(), json!(list));
        }
        check(
            "dependents",
            canonical(&Value::Object(dependents)),
            canonical(&Value::Object(wanted_dependents)),
        );
        let progress = handle.progress();
        check(
            "progress",
            format!("{:?} {:?}", progress.required, progress.missing),
            format!(
                "{:?} {:?}",
                texts(&wanted["progress"]["required"]),
                texts(&wanted["progress"]["missing"])
            ),
        );
        check(
            "excluded",
            handle.excluded().to_string(),
            wanted["excluded"].to_string(),
        );
        check(
            "startingValues",
            canonical(&handle.starting_values(None, None)),
            canonical(&wanted["startingValues"]),
        );
        check(
            "payload",
            canonical(&handle.payload().unwrap_or(Value::Null)),
            canonical(&wanted["payload"]),
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn a_built_datafile_starts_and_reads_forms_as_javascript_does() {
    let (datafile, expected) = built();
    let mut failures: Vec<String> = Vec::new();
    for case in expected["starts"].as_array().unwrap() {
        let schemas = schemas_for(&datafile, &json!({}));
        let saved = case.get("saved").cloned();
        let before = saved.as_ref().map(canonical);
        let context = context_of(&case["context"]);
        let found = schemas
            .get(case["schema"].as_str().unwrap())
            .starting_values(saved.as_ref(), Some(&context));
        if canonical(&found) != canonical(&case["startingValues"]) {
            failures.push(format!(
                "{} starts with {}, expected {}",
                case["schema"],
                canonical(&found),
                canonical(&case["startingValues"])
            ));
        }
        // What was saved is as it was.
        assert_eq!(saved.as_ref().map(canonical), before);
    }
    for case in expected["forms"].as_array().unwrap() {
        let schemas = schemas_for(&datafile, &json!({}));
        let data: Vec<(String, String)> = case["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|pair| {
                (
                    pair[0].as_str().unwrap().to_string(),
                    pair[1].as_str().unwrap().to_string(),
                )
            })
            .collect();
        let found = schemas
            .get(case["schema"].as_str().unwrap())
            .from_form_data(data.clone(), None);
        let from_body = schemas
            .get(case["schema"].as_str().unwrap())
            .from_form_body(case["body"].as_str().unwrap(), None);
        if canonical(&from_body) != canonical(&case["value"]) {
            failures.push(format!(
                "{} {:?} reads {}, expected {}",
                case["schema"],
                case["body"],
                canonical(&from_body),
                canonical(&case["value"])
            ));
        }
        if canonical(&found) != canonical(&case["value"]) {
            failures.push(format!(
                "{} {:?} reads {}, expected {}",
                case["schema"],
                data,
                canonical(&found),
                canonical(&case["value"])
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn path_of(value: &Value) -> Vec<featurevisor_schemas::PathPart> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|part| match part {
            Value::Number(index) => {
                featurevisor_schemas::PathPart::Index(index.as_u64().unwrap() as usize)
            }
            other => featurevisor_schemas::PathPart::Key(other.as_str().unwrap().to_string()),
        })
        .collect()
}

#[test]
fn a_built_datafile_merges_orders_and_translates_as_javascript_does() {
    use featurevisor_schemas::{flatten_issues, order_issues};
    let (datafile, expected) = built();
    for case in expected["merged"].as_array().unwrap() {
        let schemas = schemas_for(&datafile, &json!({}));
        let handle = schemas.get(case["schema"].as_str().unwrap());
        let mut issues = Vec::new();
        for extra in case["extra"].as_array().unwrap() {
            issues.push(SchemaIssue::new(
                path_of(&extra["path"]),
                extra["code"].as_str().unwrap(),
                extra["message"].as_str().unwrap(),
            ));
        }
        // Your own come first, as a server adds them, and the order is the form's.
        issues.extend(handle.validate(&case["value"], None).issues);
        let ordered = order_issues(&issues, &handle);
        let pairs: Vec<Value> = ordered
            .iter()
            .map(|issue| json!([serde_json::to_value(&issue.path).unwrap(), issue.code]))
            .collect();
        assert_eq!(Value::Array(pairs), case["ordered"], "{}", case["value"]);
        assert_eq!(
            canonical(&serde_json::to_value(flatten_issues(&ordered)).unwrap()),
            canonical(&case["flattened"])
        );
    }
    for case in expected["translations"].as_array().unwrap() {
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(datafile.clone())),
            log_level: Some(featurevisor::LogLevel::Fatal),
            ..Default::default()
        });
        let schemas = Schemas::with_options(
            &f,
            featurevisor_schemas::SchemasOptions::new().translate(|issue, _| {
                (issue.code != "required").then(|| format!("{}|{}", issue.code, issue.message))
            }),
        );
        let messages: Vec<String> = schemas
            .validate(case["schema"].as_str().unwrap(), &case["value"], None)
            .issues
            .iter()
            .map(|issue| issue.message.clone())
            .collect();
        let wanted: Vec<String> = serde_json::from_value(case["messages"].clone()).unwrap();
        assert_eq!(messages, wanted, "{}", case["value"]);
    }
}

#[test]
fn a_built_datafile_judges_far_rows_and_datafile_updates_as_javascript_does() {
    let (datafile, expected) = built();
    for case in expected["farIndexes"].as_array().unwrap() {
        let schemas = schemas_for(&datafile, &json!({}));
        let view = schemas
            .get(case["schema"].as_str().unwrap())
            .with_input(&case["input"], None);
        let started = std::time::Instant::now();
        let issues = view
            .field(case["field"].as_str().unwrap())
            .validate(&case["value"], None)
            .issues;
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        let mut actual: Vec<String> = issues.iter().map(|issue| portable(issue, true)).collect();
        let mut wanted: Vec<String> = case["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(canonical)
            .collect();
        actual.sort();
        wanted.sort();
        assert_eq!(actual, wanted, "{} {}", case["field"], case["value"]);
    }
    let f = create_featurevisor(FeaturevisorOptions {
        log_level: Some(featurevisor::LogLevel::Fatal),
        ..Default::default()
    });
    let schemas = Schemas::new(&f);
    let handle = schemas.get("named");
    for case in expected["updates"].as_array().unwrap() {
        f.set_datafile(DatafileInput::Json(case["datafile"].to_string()), true);
        let mut actual: Vec<String> = handle
            .validate(&case["value"], None)
            .issues
            .iter()
            .map(|issue| portable(issue, true))
            .collect();
        let mut wanted: Vec<String> = case["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(canonical)
            .collect();
        actual.sort();
        wanted.sort();
        assert_eq!(actual, wanted, "{}", case["datafile"]);
    }
}

#[test]
fn the_constants_name_every_code_and_kind_the_fixture_lists() {
    use featurevisor_schemas::{IssueCode, RenderAs};
    let (_, expected) = built();
    let list = |value: &Value| -> Vec<String> {
        let mut found: Vec<String> = serde_json::from_value(value.clone()).unwrap();
        found.sort();
        found
    };
    let mut codes: Vec<String> = IssueCode::ALL.iter().map(|code| code.to_string()).collect();
    codes.sort();
    assert_eq!(codes, list(&expected["codes"]["issues"]));
    let mut kinds: Vec<String> = RenderAs::ALL.iter().map(|kind| kind.to_string()).collect();
    kinds.sort();
    assert_eq!(kinds, list(&expected["codes"]["renderAs"]));
}

#[test]
fn a_built_datafile_judges_a_views_fields_and_an_open_objects_keys_as_javascript_does() {
    let (datafile, expected) = built();
    let issues_of = |issues: &[featurevisor_schemas::SchemaIssue]| -> Vec<String> {
        let mut found: Vec<String> = issues.iter().map(|issue| portable(issue, true)).collect();
        found.sort();
        found
    };
    let wanted_of = |case: &Value| -> Vec<String> {
        let mut found: Vec<String> = case["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(canonical)
            .collect();
        found.sort();
        found
    };
    for case in expected["viewFields"].as_array().unwrap() {
        let schemas = schemas_for(&datafile, &json!({}));
        let field = schemas
            .get(case["schema"].as_str().unwrap())
            .with_input(&case["input"], None)
            .field(case["field"].as_str().unwrap());
        assert_eq!(
            issues_of(&field.validate(&case["value"], None).issues),
            wanted_of(case),
            "{} {} {}",
            case["field"],
            case["input"],
            case["value"]
        );
    }
    let open = &expected["openKeys"];
    let schemas = schemas_for(&open["datafile"].to_string(), &json!({}));
    for case in open["cases"].as_array().unwrap() {
        let handle = schemas.get(case["schema"].as_str().unwrap());
        let handle = match case.get("input") {
            Some(input) => handle.with_input(input, None),
            None => handle,
        };
        let handle = match case.get("field") {
            Some(field) => handle.field(field.as_str().unwrap()),
            None => handle,
        };
        // Rust has no "no value" for a field's handle, since null is one, so such a case is skipped.
        if case.get("field").is_some() && case.get("value").is_none() {
            continue;
        }
        let value = case.get("value").cloned().unwrap_or(Value::Null);
        assert_eq!(
            issues_of(&handle.validate(&value, None).issues),
            wanted_of(case),
            "{case}"
        );
    }
}

#[test]
fn a_built_datafile_reads_form_data_under_mutations_as_javascript_does() {
    let (_, expected) = built();
    let section = &expected["formsUnderMutations"];
    let datafile = section["datafile"].to_string();
    for case in section["cases"].as_array().unwrap() {
        let schemas = schemas_for(&datafile, &json!({}));
        let handle = schemas.get(case["schema"].as_str().unwrap());
        let context = context_of(&case["context"]);
        let found = handle.from_form_body(case["body"].as_str().unwrap(), Some(&context));
        assert_eq!(
            canonical(&found),
            canonical(&case["value"]),
            "{} {}",
            case["body"],
            case["context"]
        );
    }
}

fn sorted_texts(value: &Value) -> Vec<String> {
    let mut found = texts(value);
    found.sort();
    found
}

#[test]
fn a_built_datafile_reads_and_describes_by_the_value_as_javascript_does() {
    let (_, expected) = built();
    let section = &expected["byValue"];
    let datafile = section["datafile"].to_string();
    let mut failures: Vec<String> = Vec::new();
    // A change to a group, a list or a row has the dependents recorded.
    let schemas = schemas_for(&datafile, &json!({}));
    for case in section["dependents"].as_array().unwrap() {
        let at = case["path"].as_str().unwrap();
        let mut found = schemas.get(case["schema"].as_str().unwrap()).dependents(at);
        found.sort();
        let wanted = sorted_texts(&case["dependents"]);
        if found != wanted {
            failures.push(format!(
                "dependents of {at} in {} are {found:?}, expected {wanted:?}",
                case["schema"]
            ));
        }
    }
    for case in section["forms"].as_array().unwrap() {
        let schemas = schemas_for(&datafile, &json!({}));
        let handle = schemas.get(case["schema"].as_str().unwrap());
        let handle = match case.get("input") {
            Some(input) => handle.with_input(input, None),
            None => handle,
        };
        let value = handle.from_form_body(case["body"].as_str().unwrap(), None);
        if canonical(&value) != canonical(&case["value"]) {
            failures.push(format!(
                "form {} reads {}, expected {}",
                case["body"],
                canonical(&value),
                canonical(&case["value"])
            ));
            continue;
        }
        let mut found: Vec<String> = schemas
            .get(case["schema"].as_str().unwrap())
            .validate(&value, None)
            .issues
            .iter()
            .map(|issue| portable(issue, true))
            .collect();
        found.sort();
        let mut wanted: Vec<String> = case["issues"]
            .as_array()
            .unwrap()
            .iter()
            .map(canonical)
            .collect();
        wanted.sort();
        if found != wanted {
            failures.push(format!(
                "form {} has issues {found:?}, expected {wanted:?}",
                case["body"]
            ));
        }
    }
    for case in section["fields"].as_array().unwrap() {
        let schemas = schemas_for(&datafile, &case["context"]);
        let handle = schemas.get(case["schema"].as_str().unwrap());
        let handle = match case.get("input") {
            Some(input) => handle.with_input(input, None),
            None => handle,
        };
        let field = case["field"].as_str().unwrap();
        let handle = if field.is_empty() {
            handle
        } else {
            handle.field(field)
        };
        let name = format!("{} {}", case["schema"], case["field"]);
        let mut check = |what: &str, found: String, wanted: String| {
            if found != wanted {
                failures.push(format!("{name} {what}: {found}, expected {wanted}"));
            }
        };
        check(
            "path",
            handle.path().to_string(),
            case["path"].as_str().unwrap().to_string(),
        );
        check(
            "renderAs",
            format!("{:?}", handle.render_as()),
            format!("{:?}", case["renderAs"].as_str()),
        );
        let constraints = if handle.render_as() == Some("object") {
            Value::Object(
                handle
                    .field_constraints()
                    .iter()
                    .map(|(path, value)| (path.clone(), constraints_json(value)))
                    .collect(),
            )
        } else {
            constraints_json(&handle.constraints())
        };
        check(
            "constraints",
            canonical(&constraints),
            canonical(&case["constraints"]),
        );
        check(
            "annotations",
            canonical(&Value::Object(handle.annotations())),
            canonical(&case["annotations"]),
        );
        let mut reads = handle.reads();
        reads.sort();
        check(
            "reads",
            format!("{reads:?}"),
            format!("{:?}", sorted_texts(&case["reads"])),
        );
        let mut dependents = Map::new();
        for read in handle.reads() {
            let mut found = handle.dependents(&read);
            found.sort();
            dependents.insert(read, json!(found));
        }
        let mut wanted = Map::new();
        for (read, list) in case["dependents"].as_object().unwrap() {
            wanted.insert(read.clone(), json!(sorted_texts(list)));
        }
        check(
            "dependents",
            canonical(&Value::Object(dependents)),
            canonical(&Value::Object(wanted)),
        );
        let progress = handle.progress();
        check(
            "progress",
            format!("{:?} {:?}", progress.required, progress.missing),
            format!(
                "{:?} {:?}",
                texts(&case["progress"]["required"]),
                texts(&case["progress"]["missing"])
            ),
        );
        if let Some(value) = case.get("value") {
            let mut found: Vec<String> = handle
                .validate(value, None)
                .issues
                .iter()
                .map(|issue| portable(issue, true))
                .collect();
            found.sort();
            let mut wanted: Vec<String> = case["issues"]
                .as_array()
                .unwrap()
                .iter()
                .map(canonical)
                .collect();
            wanted.sort();
            check("issues", format!("{found:?}"), format!("{wanted:?}"));
        }
    }
    for case in section["starts"].as_array().unwrap() {
        let schemas = schemas_for(
            &datafile,
            &case.get("context").cloned().unwrap_or(json!({})),
        );
        let found = schemas
            .get(case["schema"].as_str().unwrap())
            .starting_values(case.get("saved"), None);
        if canonical(&found) != canonical(&case["startingValues"]) {
            failures.push(format!(
                "{} starts with {}, expected {}",
                case["schema"],
                canonical(&found),
                canonical(&case["startingValues"])
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn a_built_datafile_names_paths_and_follows_a_kept_revision_as_javascript_does() {
    let (datafile, expected) = built();
    for case in expected["paths"].as_array().unwrap() {
        let schemas = schemas_for(&datafile, &json!({}));
        let handle = schemas
            .get(case["schema"].as_str().unwrap())
            .field(case["field"].as_str().unwrap());
        assert_eq!(
            handle.path(),
            case["path"].as_str().unwrap(),
            "{}",
            case["field"]
        );
        assert_eq!(
            handle.name(),
            case["name"].as_str().unwrap(),
            "{}",
            case["field"]
        );
    }
    let merged = &expected["keptRevisionMerged"];
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(merged["first"].to_string())),
        log_level: Some(featurevisor::LogLevel::Fatal),
        ..Default::default()
    });
    let handle = Schemas::new(&f).get(merged["schema"].as_str().unwrap());
    for side in ["before", "after"] {
        if side == "after" {
            f.set_datafile(DatafileInput::Json(merged["merge"].to_string()), false);
        }
        let constraints = Value::Object(
            handle
                .field_constraints()
                .iter()
                .map(|(path, value)| (path.clone(), constraints_json(value)))
                .collect(),
        );
        assert_eq!(
            canonical(&constraints),
            canonical(&merged[side]["constraints"]),
            "{side}"
        );
        for (value, wanted) in merged["values"]
            .as_array()
            .unwrap()
            .iter()
            .zip(merged[side]["results"].as_array().unwrap())
        {
            let result = handle.validate(value, None);
            let issues: Vec<Value> = result
                .issues
                .iter()
                .map(|issue| serde_json::to_value(issue).unwrap())
                .collect();
            assert_eq!(
                canonical(&Value::from(issues)),
                canonical(&wanted["issues"]),
                "{side}"
            );
            if !wanted["value"].is_null() {
                assert_eq!(result.value(value), Some(&wanted["value"]), "{side}");
            }
        }
    }
    for case in std::slice::from_ref(&expected["keptRevision"]) {
        let steps = case["steps"].as_array().unwrap();
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(steps[0]["datafile"].to_string())),
            context: Some(context_of(&case["context"])),
            log_level: Some(featurevisor::LogLevel::Fatal),
            ..Default::default()
        });
        let schemas = Schemas::new(&f);
        let handle = schemas.get(case["schema"].as_str().unwrap());
        let mut before = handle.version();
        for (index, step) in steps.iter().enumerate() {
            if index > 0 {
                f.set_datafile(DatafileInput::Json(step["datafile"].to_string()), true);
            }
            let version = handle.version();
            assert_eq!(
                version != before,
                step["versionChanged"].as_bool().unwrap(),
                "step {index}"
            );
            before = version;
            let issues: Vec<Value> = {
                let mut found: Vec<String> = handle
                    .validate(&case["value"], None)
                    .issues
                    .iter()
                    .map(|issue| portable(issue, true))
                    .collect();
                found.sort();
                found.into_iter().map(Value::from).collect()
            };
            let mut wanted: Vec<String> = step["issues"]
                .as_array()
                .unwrap()
                .iter()
                .map(canonical)
                .collect();
            wanted.sort();
            assert_eq!(
                issues,
                wanted.into_iter().map(Value::from).collect::<Vec<_>>(),
                "step {index}"
            );
            let constraints = Value::Object(
                handle
                    .field_constraints()
                    .iter()
                    .map(|(path, value)| (path.clone(), constraints_json(value)))
                    .collect(),
            );
            assert_eq!(
                canonical(&constraints),
                canonical(&step["constraints"]),
                "step {index}"
            );
        }
    }
}

/// Issues with each run of one check over an open object's values in sorted order: it follows
/// the value's own key order, which a serde_json map does not keep.
fn open_values_sorted(issues: &[Value]) -> Vec<Value> {
    let mut sorted = issues.to_vec();
    let mut start = 0;
    while start < sorted.len() {
        let check = sorted[start]["params"]["refine"].clone();
        let run = sorted[start..]
            .iter()
            .take_while(|issue| {
                issue["params"].get("key").is_some() && issue["params"]["refine"] == check
            })
            .count();
        sorted[start..start + run].sort_by_key(canonical);
        start += run.max(1);
    }
    sorted
}

/// What every check and source of a case was asked, by its key and the value it was given.
type Asked = Arc<Mutex<Vec<Value>>>;

fn told(asked: &Asked, key: &str, value: &Value) {
    asked.lock().unwrap().push(json!([key, value]));
}

#[test]
fn a_built_datafile_runs_checks_in_code_as_javascript_does() {
    let (_, expected) = built();
    let section = &expected["checks"];
    let datafile = section["datafile"].to_string();
    let mut failures: Vec<String> = Vec::new();
    for case in section["cases"].as_array().unwrap() {
        let asked: Asked = Arc::default();
        let mut options = HandleOptions::new();
        for check in case["refine"].as_array().unwrap() {
            let key = check["key"].as_str().unwrap().to_string();
            let answer = check["answer"].clone();
            let (seen, name) = (Arc::clone(&asked), key.clone());
            let path = check["path"].as_str().unwrap();
            let mut refinement = Refinement::answering(key, path, move |value, _| {
                told(&seen, &name, value);
                Ok(match answer.get("params").and_then(Value::as_object) {
                    Some(params) => CheckAnswer::FailWith(params.clone()),
                    None => CheckAnswer::from(answer == true),
                })
            });
            if check.get("reads").is_some() {
                refinement = refinement.reads(texts(&check["reads"]));
            }
            if let Some(message) = check["message"].as_str() {
                refinement = refinement.message(message);
            }
            options = options.refine(refinement);
        }
        for source in case["optionSources"].as_array().unwrap() {
            let key = source["key"].as_str().unwrap().to_string();
            let (seen, name) = (Arc::clone(&asked), key.clone());
            let option = OptionSource::new(key, source["path"].as_str().unwrap());
            // One that says nothing of finding only searches.
            let mut option = match source["finds"].as_bool() {
                None => option.search(|_, _| Ok(Vec::new())),
                Some(finds) => option.lookup(move |value, _| {
                    told(&seen, &name, value);
                    Ok(finds.then(Map::new))
                }),
            };
            if source.get("reads").is_some() {
                option = option.reads(texts(&source["reads"]));
            }
            if let Some(message) = source["message"].as_str() {
                option = option.message(message);
            }
            options = options.option_source(option);
        }
        let handle =
            schemas_for(&datafile, &json!({})).get_with(case["schema"].as_str().unwrap(), options);
        let view = match case.get("input") {
            Some(input) => handle.with_input(input, None),
            None => handle.clone(),
        };
        let one = match case["field"].as_str() {
            Some(field) => view.field(field),
            None => view,
        };
        let result = one.validate(&case["value"], None);
        let mut check = |what: &str, actual: String, wanted: String| {
            if actual != wanted {
                failures.push(format!("{case}\n  {what}: {actual}\n  expected: {wanted}"));
            }
        };
        let issues: Vec<Value> = result
            .issues
            .iter()
            .map(|issue| serde_json::to_value(issue).unwrap())
            .collect();
        check(
            "issues",
            canonical(&json!(open_values_sorted(&issues))),
            canonical(&json!(open_values_sorted(
                case["issues"].as_array().unwrap()
            ))),
        );
        let mut seen: Vec<String> = asked.lock().unwrap().iter().map(canonical).collect();
        seen.sort();
        let mut wanted: Vec<String> = case["asked"]
            .as_array()
            .unwrap()
            .iter()
            .map(canonical)
            .collect();
        wanted.sort();
        check("asked", format!("{seen:?}"), format!("{wanted:?}"));
        let (mut reads, mut wanted) = (handle.reads(), texts(&case["reads"]));
        reads.sort();
        wanted.sort();
        check("reads", format!("{reads:?}"), format!("{wanted:?}"));
        for (path, dependents) in case["dependents"].as_object().unwrap() {
            check(
                path,
                canonical(&json!(handle.dependents(path))),
                canonical(dependents),
            );
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// What validating a value reports of schemas, as the fixture records it, sorted.
fn sorted_canonical(values: &[Value]) -> Vec<String> {
    let mut texts: Vec<String> = values.iter().map(canonical).collect();
    texts.sort();
    texts
}

#[test]
fn a_built_datafile_reports_diagnostics_as_javascript_does() {
    let (_, expected) = built();
    let section = &expected["diagnostics"];
    let cases = section["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    let mut failures: Vec<String> = Vec::new();
    for case in cases {
        let key = case["schema"].as_str().unwrap();
        let told = Arc::new(Mutex::new(Vec::<Value>::new()));
        let reported = Arc::clone(&told);
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(section["first"].to_string())),
            context: Some(context_of(&section["context"])),
            log_level: Some(featurevisor::LogLevel::Debug),
            on_diagnostic: Some(Arc::new(move |diagnostic| {
                if diagnostic.code.starts_with("schema_") {
                    reported.lock().unwrap().push(json!({
                        "level": diagnostic.level,
                        "code": diagnostic.code,
                        "details": diagnostic.details,
                    }));
                }
            })),
            ..Default::default()
        });
        let schemas = Schemas::new(&f);
        let mut check = |what: &str, actual: Vec<String>, wanted: &Value| {
            let wanted = sorted_canonical(wanted.as_array().unwrap());
            if actual != wanted {
                failures.push(format!("{key} {what}: {actual:?}\n  expected: {wanted:?}"));
            }
        };
        let validate = || {
            told.lock().unwrap().clear();
            let result = schemas.validate(key, &case["value"], None);
            (sorted_canonical(&told.lock().unwrap()), result)
        };
        let (first, result) = validate();
        check("first", first, &case["first"]);
        let issues: Vec<Value> = result
            .issues
            .iter()
            .map(|issue| serde_json::to_value(issue).unwrap())
            .collect();
        check("issues", sorted_canonical(&issues), &case["issues"]);
        check("again", validate().0, &case["again"]);
        assert!(f.set_datafile(DatafileInput::Json(section["second"].to_string()), false));
        check("renewed", validate().0, &case["renewed"]);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
