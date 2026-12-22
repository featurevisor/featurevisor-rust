//! Runs what the README's Schemas part says of forms, against schemas written to fit it.

use featurevisor::{context, create_featurevisor, DatafileInput, FeaturevisorOptions, LogLevel};
use featurevisor_schemas::{order_issues, Schemas};
use serde_json::{json, Value};

fn schemas() -> (featurevisor::Featurevisor, Schemas) {
    let datafile = json!({
        "schemaVersion": "4", "revision": "1", "segments": {}, "features": {}, "variables": {},
        "schemas": {
            "signUp": {
                "hash": "s1", "type": "object",
                "properties": {
                    "email": {"type": "string"},
                    "displayName": {"type": "string", "minLength": 2, "trim": true, "blank": "absent", "annotations": {"title": "Display name"}},
                    "country": {"type": "string", "enum": ["nl", "de", "be"], "annotations": {"default": "nl"}},
                    "accountType": {"type": "string", "enum": ["personal", "business"]},
                    "taxId": {"type": "string"},
                    "invites": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {"name": {"type": "string"}, "admin": {"type": "boolean"}},
                            "required": [],
                            "mutations": [{
                                "key": "adminNeedsName",
                                "conditions": [{"input": "admin", "operator": "equals", "value": true}],
                                "operations": [{"op": "appendUnique", "path": ["required"], "value": "name"}]
                            }]
                        }
                    }
                },
                "required": ["accountType", "displayName"],
                "annotations": {"order": ["displayName", "email", "country"]},
                "mutations": [
                    {
                        "key": "business",
                        "conditions": [{"input": "accountType", "operator": "equals", "value": "business"}],
                        "operations": [{"op": "appendUnique", "path": ["required"], "value": "taxId"}]
                    },
                    {
                        "key": "personal",
                        "conditions": [{"input": "accountType", "operator": "equals", "value": "personal"}],
                        "operations": [{"op": "set", "path": ["properties", "taxId", "excluded"], "value": true}]
                    }
                ]
            },
            "order": {
                "hash": "o1", "type": "object",
                "properties": {"deposit": {"type": "integer", "maximum": {"attribute": "depositLimit", "ifMissing": {"value": 100}}}}
            }
        }
    });
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile.to_string())),
        log_level: Some(LogLevel::Fatal),
        ..Default::default()
    });
    let s = Schemas::new(&f);
    (f, s)
}

#[test]
fn start_a_form() {
    let (_f, s) = schemas();
    let sign_up = s.get("signUp");
    assert_eq!(
        sign_up.starting_values(None, None),
        json!({"country": "nl"})
    );
    let saved = json!({ "id": 7, "displayName": "Ada", "accountType": null });
    assert_eq!(
        sign_up.starting_values(Some(&saved), None),
        json!({"displayName": "Ada", "country": "nl"})
    );
    assert_eq!(
        sign_up.field("invites[]").starting_values(None, None),
        json!({})
    );
    assert_eq!(s.get("missing").starting_values(None, None), json!({}));
}

#[test]
fn leave_out_what_does_not_apply() {
    let (_f, s) = schemas();
    let sign_up = s.get("signUp");
    let view = sign_up.with_input(
        &json!({
            "email": "user-1@example.com",
            "displayName": " Ada ",
            "accountType": "personal",
            "taxId": "NL123456789B01",
        }),
        None,
    );
    assert!(view.field("taxId").excluded());
    assert_eq!(
        view.payload(),
        Some(
            json!({"email": "user-1@example.com", "displayName": "Ada", "accountType": "personal"})
        )
    );
}

#[test]
fn show_what_is_left() {
    let (_f, s) = schemas();
    let sign_up = s.get("signUp");
    let progress = sign_up
        .with_input(&json!({ "accountType": "business" }), None)
        .progress();
    assert_eq!(progress.required, ["accountType", "displayName", "taxId"]);
    assert_eq!(progress.missing, ["displayName", "taxId"]);
}

#[test]
fn validate_again_at_the_right_time() {
    let (f, s) = schemas();
    let sign_up = s.get("signUp");
    assert_eq!(sign_up.dependents("accountType"), ["taxId"]);
    assert_eq!(sign_up.dependents("invites.2.admin"), ["invites.2.name"]);
    let order = s.get("order");
    let before = order.version();
    f.set_context(context! { "depositLimit" => 500 }, false);
    assert_ne!(order.version(), before);
}

#[test]
fn read_form_data() {
    let (_f, s) = schemas();
    let sign_up = s.get("signUp");
    let posted: Vec<(String, String)> = [
        ("displayName", "Ada"),
        ("accountType", "personal"),
        ("invites.0.name", "Grace"),
        ("invites.0.admin", "on"),
        ("button", "send"),
    ]
    .iter()
    .map(|(name, text)| (name.to_string(), text.to_string()))
    .collect();
    let value = sign_up.from_form_data(posted, None);
    assert_eq!(
        value,
        json!({
            "displayName": "Ada", "accountType": "personal",
            "invites": [{"name": "Grace", "admin": true}]
        })
    );
    let result = sign_up.validate(&value, None);
    assert!(result.is_valid(), "{:?}", result.issues);
}

#[test]
fn order_the_issues() {
    let (_f, s) = schemas();
    let value = json!({"email": 1, "displayName": "A", "accountType": "other"});
    let result = s.validate("signUp", &value, None);
    let ordered: Vec<Value> =
        order_issues(&result.issues, &s.get("signUp").with_input(&value, None))
            .iter()
            .map(|issue| json!(issue.field()))
            .collect();
    assert_eq!(
        ordered,
        [json!("displayName"), json!("email"), json!("accountType")]
    );
}
