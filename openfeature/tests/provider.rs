use featurevisor::{
    create_featurevisor, DatafileInput, FeaturevisorModule, FeaturevisorOptions, LogLevel,
};
use featurevisor_openfeature::{FeaturevisorProvider, FeaturevisorProviderOptions};
use open_feature::{
    provider::FeatureProvider, EvaluationContext, EvaluationErrorCode, EvaluationReason,
    FlagMetadataValue, OpenFeature,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const DATAFILE: &str = r#"{
  "schemaVersion":"2",
  "revision":"openfeature-test",
  "segments":{},
  "features":{
    "checkout":{
      "bucketBy":"userId",
      "variations":[{"value":"on","variables":{"title":"Hello","count":3,"ratio":1.5,"visible":true,"config":{"colour":"blue"},"json":"{\"nested\":true}","invalidJson":"not-json"}}],
      "variablesSchema":{
        "title":{"type":"string","defaultValue":"Default"},
        "count":{"type":"integer","defaultValue":0},
        "ratio":{"type":"double","defaultValue":0},
        "visible":{"type":"boolean","defaultValue":false},
        "config":{"type":"object","defaultValue":{}},
        "json":{"type":"json","defaultValue":"{}"},
        "invalidJson":{"type":"json","defaultValue":"{}"}
      },
      "force":[
        {"conditions":{"attribute":"userId","operator":"equals","value":"forced-user"},"enabled":true,"variation":"on"},
        {"conditions":{"attribute":"userId","operator":"equals","value":""},"enabled":true,"variation":"on"}
      ],
      "traffic":[{"key":"all","segments":"*","percentage":100000,"variation":"on"}]
    },
    "empty":{"bucketBy":"userId","variations":[],"traffic":[{"key":"all","segments":"*","percentage":100000,"allocation":[]}]},
    "disabled":{
      "bucketBy":"userId",
      "disabledVariationValue":"off",
      "variations":[{"value":"on"}],
      "force":[{"conditions":{"attribute":"blocked","operator":"equals","value":true},"enabled":false}],
      "traffic":[{"key":"all","segments":"*","percentage":100000,"variation":"on"}]
    },
    "allocated":{
      "bucketBy":"userId",
      "variations":[{"value":"on"}],
      "traffic":[{"key":"all","segments":"*","percentage":100000,"allocation":[{"variation":"on","range":[0,100000]}]}]
    }
  },
  "variables":{
    "supportEmail":{"type":"string","defaultValue":"support@example.com","overrides":[{"key":"nl","conditions":{"attribute":"country","operator":"equals","value":"nl"},"value":"nl@example.com"}]},
    "settings":{"type":"object","defaultValue":{"enabled":true,"limits":[1,2]}},
    "globalJson":{"type":"json","defaultValue":"{\"source\":\"global\"}"}
  }
}"#;

#[tokio::test]
async fn shared_provider_conformance() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../conformance/openfeature-provider.json")).unwrap();
    assert_eq!(fixture["kind"], "featurevisor.openfeature-provider");
    assert_eq!(fixture["schemaVersion"], 1);
    let cases = fixture["cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    let make_provider = |field: &str| {
        FeaturevisorProvider::new(FeaturevisorProviderOptions {
            featurevisor_options: FeaturevisorOptions {
                datafile: Some(DatafileInput::Json(fixture["datafile"].to_string())),
                log_level: Some(LogLevel::Fatal),
                ..Default::default()
            },
            targeting_key_field: field.to_string(),
            ..Default::default()
        })
        .unwrap()
    };
    let provider = make_provider("userId");
    fn portable_value(value: &open_feature::Value) -> serde_json::Value {
        use open_feature::Value;
        match value {
            Value::Bool(v) => serde_json::json!(v),
            Value::Int(v) => serde_json::json!(v),
            Value::Float(v) => serde_json::json!(v),
            Value::String(v) => serde_json::json!(v),
            Value::Array(v) => serde_json::Value::Array(v.iter().map(portable_value).collect()),
            Value::Struct(v) => serde_json::Value::Object(
                v.fields
                    .iter()
                    .map(|(k, v)| (k.clone(), portable_value(v)))
                    .collect(),
            ),
        }
    }
    let context_for = |source: &serde_json::Value| {
        let mut context = EvaluationContext::default();
        if let Some(key) = source
            .get("targetingKey")
            .and_then(serde_json::Value::as_str)
        {
            context = context.with_targeting_key(key);
        }
        for (key, value) in source.as_object().unwrap() {
            if key != "targetingKey" {
                if let Some(text) = value.as_str() {
                    context = context.with_custom_field(key, text);
                } else if let Some(boolean) = value.as_bool() {
                    context = context.with_custom_field(key, boolean);
                }
            }
        }
        context
    };
    let mut executed = 0;
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let source = case["context"].clone();
        let context = context_for(&source);
        let key = case["flagKey"].as_str().unwrap();
        let expected = &case["expected"];
        if name == "feature JSON null" || name == "global JSON null" {
            // The upstream Rust structure type has no null representation.
            // Exercise this accepted native limitation instead of skipping it.
            let error = provider
                .resolve_struct_value(key, &context)
                .await
                .unwrap_err();
            assert_eq!(error.code, EvaluationErrorCode::TypeMismatch, "{name}");
            assert_eq!(case["context"], source, "{name} input mutated");
            executed += 1;
            continue;
        }
        match case["type"].as_str().unwrap() {
            "boolean" => match provider.resolve_bool_value(key, &context).await {
                Ok(result) => {
                    assert_eq!(result.value, expected["value"].as_bool().unwrap(), "{name}");
                    if let Some(reason) = expected["reason"].as_str() {
                        assert_eq!(result.reason.unwrap().to_string(), reason, "{name}");
                    }
                    assert!(expected.get("errorCode").is_none(), "{name}");
                }
                Err(error) => assert_eq!(
                    error.code.to_string(),
                    expected["errorCode"]
                        .as_str()
                        .unwrap_or_else(|| panic!("{name}: unexpected {error:?}")),
                    "{name}"
                ),
            },
            "string" => match provider.resolve_string_value(key, &context).await {
                Ok(result) => {
                    assert_eq!(result.value, expected["value"].as_str().unwrap(), "{name}");
                    if let Some(reason) = expected["reason"].as_str() {
                        assert_eq!(result.reason.unwrap().to_string(), reason, "{name}");
                    }
                    assert_eq!(
                        result.variant.as_deref(),
                        expected["variant"].as_str(),
                        "{name}"
                    );
                    assert!(expected.get("errorCode").is_none(), "{name}");
                }
                Err(error) => assert_eq!(
                    error.code.to_string(),
                    expected["errorCode"]
                        .as_str()
                        .unwrap_or_else(|| panic!("{name}: unexpected {error:?}")),
                    "{name}"
                ),
            },
            "object" => match provider.resolve_struct_value(key, &context).await {
                Ok(result) => {
                    assert!(
                        expected.get("errorCode").is_none(),
                        "{name}: unexpected success"
                    );
                    let actual = portable_value(&open_feature::Value::Struct(result.value));
                    assert_eq!(actual, expected["value"], "{name}");
                    if let Some(reason) = expected["reason"].as_str() {
                        assert_eq!(result.reason.unwrap().to_string(), reason, "{name}");
                    }
                }
                Err(error) => assert_eq!(
                    error.code.to_string(),
                    expected["errorCode"]
                        .as_str()
                        .unwrap_or_else(|| panic!("{name}: unexpected {error:?}")),
                    "{name}"
                ),
            },
            other => panic!("unknown case type {other}"),
        }
        assert_eq!(case["context"], source, "{name} input mutated");
        executed += 1;
    }
    assert_eq!(executed, cases.len());
    for case in fixture["targetingCases"].as_array().unwrap() {
        let source = case["context"].clone();
        let result = provider
            .resolve_bool_value("targetOnly", &context_for(&source))
            .await;
        assert_eq!(
            result.map(|details| details.value).unwrap_or(false),
            case["expectedValue"].as_bool().unwrap(),
            "{}",
            case["name"]
        );
        assert_eq!(case["context"], source);
    }
    let custom = make_provider("accountId");
    let case = &fixture["customTargetingCase"];
    assert_eq!(
        custom
            .resolve_bool_value(
                case["flagKey"].as_str().unwrap(),
                &context_for(&case["context"])
            )
            .await
            .unwrap()
            .value,
        case["expectedValue"].as_bool().unwrap()
    );
}

#[tokio::test]
async fn client_preserves_explicit_empty_targeting_key() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../conformance/openfeature-provider.json")).unwrap();
    let make_provider = |field: &str| {
        FeaturevisorProvider::new(FeaturevisorProviderOptions {
            featurevisor_options: FeaturevisorOptions {
                datafile: Some(DatafileInput::Json(fixture["datafile"].to_string())),
                log_level: Some(LogLevel::Fatal),
                ..Default::default()
            },
            targeting_key_field: field.to_string(),
            ..Default::default()
        })
        .unwrap()
    };
    let mut api = OpenFeature::default();
    api.set_provider(make_provider("userId")).await;
    let client = api.create_client();
    let source = EvaluationContext::default().with_custom_field("userId", "forced");
    assert!(
        client
            .get_bool_details("targetOnly", Some(&source), None)
            .await
            .unwrap()
            .value
    );
    let empty = source.clone().with_targeting_key("");
    assert!(!client
        .get_bool_details("targetOnly", Some(&empty), None)
        .await
        .map(|details| details.value)
        .unwrap_or(false));
    let other = source.clone().with_targeting_key("other");
    assert!(!client
        .get_bool_details("targetOnly", Some(&other), None)
        .await
        .map(|details| details.value)
        .unwrap_or(false));
    assert_eq!(
        source.custom_fields.get("userId"),
        EvaluationContext::default()
            .with_custom_field("userId", "forced")
            .custom_fields
            .get("userId")
    );
    api.shutdown().await;

    let mut custom_api = OpenFeature::default();
    custom_api.set_provider(make_provider("accountId")).await;
    let account = EvaluationContext::default()
        .with_targeting_key("")
        .with_custom_field("accountId", "old");
    assert!(
        custom_api
            .create_client()
            .get_bool_details("accountTargeted", Some(&account), None)
            .await
            .unwrap()
            .value
    );
    custom_api.shutdown().await;
}

fn provider() -> FeaturevisorProvider {
    FeaturevisorProvider::new(FeaturevisorProviderOptions {
        featurevisor_options: FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(DATAFILE.to_string())),
            log_level: Some(LogLevel::Fatal),
            ..Default::default()
        },
        ..Default::default()
    })
    .expect("valid provider")
}

#[tokio::test]
async fn resolves_flags_variations_variables_and_global_variables() {
    let provider = provider();
    let context = EvaluationContext::default().with_targeting_key("forced-user");

    let flag = provider
        .resolve_bool_value("checkout", &context)
        .await
        .expect("flag");
    assert!(flag.value);
    assert_eq!(flag.reason, Some(EvaluationReason::TargetingMatch));

    let variation = provider
        .resolve_string_value("checkout:variation", &context)
        .await
        .expect("variation");
    assert_eq!(variation.value, "on");
    assert_eq!(variation.variant.as_deref(), Some("on"));

    assert_eq!(
        provider
            .resolve_string_value("checkout:title", &context)
            .await
            .expect("string")
            .value,
        "Hello"
    );
    assert_eq!(
        provider
            .resolve_int_value("checkout:count", &context)
            .await
            .expect("integer")
            .value,
        3
    );
    assert_eq!(
        provider
            .resolve_float_value("checkout:ratio", &context)
            .await
            .expect("float")
            .value,
        1.5
    );
    assert!(
        provider
            .resolve_bool_value("checkout:visible", &context)
            .await
            .expect("boolean variable")
            .value
    );

    let object = provider
        .resolve_struct_value("checkout:config", &context)
        .await
        .expect("object");
    assert_eq!(
        object.value.fields.get("colour"),
        Some(&open_feature::Value::String("blue".to_string()))
    );
    let json = provider
        .resolve_struct_value("checkout:json", &context)
        .await
        .expect("json object");
    assert_eq!(
        json.value.fields.get("nested"),
        Some(&open_feature::Value::Bool(true))
    );

    assert_eq!(
        provider
            .resolve_string_value("variable:supportEmail", &context)
            .await
            .expect("global string")
            .value,
        "support@example.com"
    );
    assert!(provider
        .resolve_struct_value("variable:settings", &context)
        .await
        .expect("global object")
        .value
        .fields
        .contains_key("limits"));
    assert_eq!(
        provider
            .resolve_struct_value("variable:globalJson", &context)
            .await
            .expect("global json")
            .value
            .fields
            .get("source"),
        Some(&open_feature::Value::String("global".to_string()))
    );
}

#[tokio::test]
async fn global_variable_name_can_equal_the_variation_selector() {
    let provider = FeaturevisorProvider::new(FeaturevisorProviderOptions {
        featurevisor_options: FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(DATAFILE.to_string())),
            ..Default::default()
        },
        variation_key: "supportEmail".to_string(),
        ..Default::default()
    })
    .expect("valid provider");
    assert_eq!(
        provider
            .resolve_string_value("variable:supportEmail", &EvaluationContext::default())
            .await
            .unwrap()
            .value,
        "support@example.com"
    );
}

#[tokio::test]
async fn maps_context_targeting_key_and_custom_configuration() {
    let provider = FeaturevisorProvider::new(FeaturevisorProviderOptions {
        featurevisor_options: FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(DATAFILE.to_string())),
            log_level: Some(LogLevel::Fatal),
            ..Default::default()
        },
        targeting_key_field: "accountId".to_string(),
        key_separator: "/".to_string(),
        variation_key: "$variation".to_string(),
        global_variable_prefix: "$variable".to_string(),
        ..Default::default()
    })
    .expect("valid provider");
    let context = EvaluationContext::default()
        .with_targeting_key("forced-user")
        .with_custom_field("country", "nl");

    assert_eq!(
        provider
            .resolve_string_value("checkout/$variation", &context)
            .await
            .expect("custom variation")
            .value,
        "on"
    );
    assert_eq!(
        provider
            .resolve_string_value("$variable/supportEmail", &context)
            .await
            .expect("custom global")
            .value,
        "nl@example.com"
    );

    let empty = provider
        .resolve_bool_value(
            "checkout",
            &EvaluationContext::default().with_targeting_key(""),
        )
        .await
        .expect("empty targeting key remains valid");
    assert!(empty.value);
}

#[tokio::test]
async fn reports_standard_errors_and_type_mismatches() {
    let provider = provider();
    let context = EvaluationContext::default();

    let missing = provider
        .resolve_bool_value("missing", &context)
        .await
        .expect_err("missing feature");
    assert_eq!(missing.code, EvaluationErrorCode::FlagNotFound);
    assert_eq!(
        missing.message.as_deref(),
        Some("Feature \"missing\" was not found")
    );

    assert_eq!(
        provider
            .resolve_string_value("checkout", &context)
            .await
            .expect_err("flag is not string")
            .code,
        EvaluationErrorCode::TypeMismatch
    );
    assert_eq!(
        provider
            .resolve_bool_value("checkout:title", &context)
            .await
            .expect_err("string is not boolean")
            .code,
        EvaluationErrorCode::TypeMismatch
    );
    assert_eq!(
        provider
            .resolve_int_value("checkout:ratio", &context)
            .await
            .expect_err("double is not integer")
            .code,
        EvaluationErrorCode::TypeMismatch
    );
    assert_eq!(
        provider
            .resolve_struct_value("checkout:invalidJson", &context)
            .await
            .expect_err("invalid json is not structure")
            .code,
        EvaluationErrorCode::TypeMismatch
    );
    assert_eq!(
        provider
            .resolve_string_value("empty:variation", &context)
            .await
            .expect_err("no variations")
            .code,
        EvaluationErrorCode::FlagNotFound
    );
    assert_eq!(
        provider
            .resolve_string_value("checkout:missing", &context)
            .await
            .expect_err("missing variable")
            .code,
        EvaluationErrorCode::FlagNotFound
    );
    let empty_global = provider
        .resolve_string_value("variable:", &context)
        .await
        .expect_err("empty global variable key");
    assert_eq!(empty_global.code, EvaluationErrorCode::FlagNotFound);
    assert_eq!(
        empty_global.message.as_deref(),
        Some("Global variable \"\" was not found")
    );
}

#[tokio::test]
async fn maps_targeting_split_and_disabled_reasons() {
    let provider = provider();

    let allocated = provider
        .resolve_string_value(
            "allocated:variation",
            &EvaluationContext::default().with_targeting_key("allocated-user"),
        )
        .await
        .expect("allocated variation");
    assert_eq!(allocated.value, "on");
    assert_eq!(allocated.reason, Some(EvaluationReason::Split));

    let overridden = provider
        .resolve_string_value(
            "variable:supportEmail",
            &EvaluationContext::default().with_custom_field("country", "nl"),
        )
        .await
        .expect("overridden global variable");
    assert_eq!(overridden.value, "nl@example.com");
    assert_eq!(overridden.reason, Some(EvaluationReason::TargetingMatch));

    let blocked_context = EvaluationContext::default().with_custom_field("blocked", true);
    let disabled = provider
        .resolve_bool_value("disabled", &blocked_context)
        .await
        .expect("forced disabled flag");
    assert!(!disabled.value);
    assert_eq!(disabled.reason, Some(EvaluationReason::TargetingMatch));

    let disabled_variation = provider
        .resolve_string_value("disabled:variation", &blocked_context)
        .await
        .expect("disabled variation");
    assert_eq!(disabled_variation.value, "off");
    assert_eq!(disabled_variation.reason, Some(EvaluationReason::Disabled));
}

#[tokio::test]
async fn maps_feature_conditions_unmet_to_disabled() {
    let provider = FeaturevisorProvider::new(FeaturevisorProviderOptions {
        featurevisor_options: FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(
                serde_json::json!({
                    "schemaVersion": "2", "revision": "reason", "segments": {},
                    "features": {
                        "dependent": {
                            "bucketBy": "userId", "requiredFeatures": ["missing"],
                            "traffic": [{ "key": "all", "segments": "*", "percentage": 100000 }]
                        }
                    }
                })
                .to_string(),
            )),
            log_level: Some(LogLevel::Fatal),
            ..Default::default()
        },
        ..Default::default()
    })
    .expect("provider");

    let result = provider
        .resolve_bool_value("dependent", &EvaluationContext::default())
        .await
        .expect("disabled value");
    assert!(!result.value);
    assert_eq!(result.reason, Some(EvaluationReason::Disabled));
    assert_eq!(
        result
            .flag_metadata
            .as_ref()
            .and_then(|metadata| metadata.values.get("featurevisorReason")),
        Some(&FlagMetadataValue::String("conditions_unmet".to_string()))
    );
}

#[tokio::test]
async fn maps_conditions_unmet_to_disabled() {
    let datafile = r#"{
      "schemaVersion":"2","revision":"required-variable-provider","segments":{},"features":{},
      "variables":{
        "gate":{"type":"boolean","defaultValue":false},
        "subject":{"type":"string","defaultValue":"available","disabledValue":"blocked",
          "conditions":[{"variable":"gate","operator":"equals","value":true}]}
      }
    }"#;
    let provider = FeaturevisorProvider::new(FeaturevisorProviderOptions {
        featurevisor_options: FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(datafile.to_string())),
            log_level: Some(LogLevel::Fatal),
            ..Default::default()
        },
        ..Default::default()
    })
    .expect("provider");

    let result = provider
        .resolve_string_value("variable:subject", &EvaluationContext::default())
        .await
        .expect("disabled value");
    assert_eq!(result.value, "blocked");
    assert_eq!(result.reason, Some(EvaluationReason::Disabled));
    assert_eq!(
        result
            .flag_metadata
            .as_ref()
            .and_then(|metadata| metadata.values.get("featurevisorReason")),
        Some(&FlagMetadataValue::String("conditions_unmet".to_string()))
    );
}

#[tokio::test]
async fn exposes_metadata_and_works_through_openfeature_client() {
    let provider = provider();
    assert_eq!(provider.metadata().name, "Featurevisor");

    let mut api = OpenFeature::default();
    api.set_provider(provider).await;
    let client = api.create_client();
    let context = EvaluationContext::default().with_targeting_key("forced-user");
    let details = client
        .get_bool_details("checkout", Some(&context), None)
        .await
        .expect("client evaluation");
    assert!(details.value);
    assert_eq!(details.reason, Some(EvaluationReason::TargetingMatch));
    assert_eq!(
        details.flag_metadata.values.get("revision"),
        Some(&FlagMetadataValue::String("openfeature-test".to_string()))
    );
    assert_eq!(
        details.flag_metadata.values.get("featurevisorReason"),
        Some(&FlagMetadataValue::String("forced".to_string()))
    );
    api.shutdown().await;
}

#[tokio::test]
async fn reports_parse_errors_and_recovers_after_valid_datafile() {
    let provider = FeaturevisorProvider::new(FeaturevisorProviderOptions {
        featurevisor_options: FeaturevisorOptions {
            datafile: Some(DatafileInput::Json("{".to_string())),
            log_level: Some(LogLevel::Fatal),
            ..Default::default()
        },
        ..Default::default()
    })
    .expect("provider configuration");

    assert_eq!(
        provider.status(),
        open_feature::provider::ProviderStatus::Error
    );
    assert_eq!(
        provider
            .resolve_bool_value("checkout", &EvaluationContext::default())
            .await
            .expect_err("parse error")
            .code,
        EvaluationErrorCode::ParseError
    );
    assert!(provider
        .featurevisor()
        .set_datafile(DatafileInput::Json(DATAFILE.to_string()), true));
    assert_eq!(
        provider.status(),
        open_feature::provider::ProviderStatus::Ready
    );
    assert!(
        provider
            .resolve_bool_value(
                "checkout",
                &EvaluationContext::default().with_targeting_key("forced-user")
            )
            .await
            .expect("recovered")
            .value
    );

    assert!(!provider
        .featurevisor()
        .set_datafile(DatafileInput::Json("{".to_string()), true));
    assert_eq!(
        provider.status(),
        open_feature::provider::ProviderStatus::Error
    );
    assert_eq!(
        provider
            .resolve_bool_value("checkout", &EvaluationContext::default())
            .await
            .expect_err("later parse error")
            .code,
        EvaluationErrorCode::ParseError
    );
}

struct CloseModule(Arc<AtomicUsize>);

#[tokio::test]
async fn client_updates_errors_recovery_and_shutdown_ownership() {
    for borrowed in [false, true] {
        let closed = Arc::new(AtomicUsize::new(0));
        let options = FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(
                if borrowed { DATAFILE } else { "{" }.to_string(),
            )),
            log_level: Some(LogLevel::Fatal),
            modules: vec![Arc::new(CloseModule(Arc::clone(&closed)))],
            ..Default::default()
        };
        let provider = if borrowed {
            FeaturevisorProvider::from_featurevisor(create_featurevisor(options)).unwrap()
        } else {
            FeaturevisorProvider::new(FeaturevisorProviderOptions {
                featurevisor_options: options,
                ..Default::default()
            })
            .unwrap()
        };
        let instance = provider.featurevisor().clone();
        let mut api = OpenFeature::default();
        api.set_provider(provider).await;
        let client = api.create_client();
        let context = EvaluationContext::default().with_targeting_key("forced-user");
        if !borrowed {
            assert_eq!(
                client
                    .get_bool_value("checkout", Some(&context), None)
                    .await
                    .unwrap_err()
                    .code,
                EvaluationErrorCode::ParseError
            );
        }
        assert!(instance.set_datafile(DatafileInput::Json(DATAFILE.to_string()), true));
        assert_eq!(
            client
                .get_bool_value("missing", Some(&context), None)
                .await
                .unwrap_err()
                .code,
            EvaluationErrorCode::FlagNotFound
        );
        assert_eq!(
            client
                .get_string_value("checkout:count", Some(&context), None)
                .await
                .unwrap_err()
                .code,
            EvaluationErrorCode::TypeMismatch
        );
        let updated = DATAFILE.replace("support@example.com", "updated@example.com");
        assert!(instance.set_datafile(DatafileInput::Json(updated.clone()), true));
        assert_eq!(
            client
                .get_string_value("variable:supportEmail", Some(&context), None)
                .await
                .unwrap(),
            "updated@example.com"
        );
        assert!(!instance.set_datafile(DatafileInput::Json("{".to_string()), true));
        assert_eq!(
            client
                .get_bool_value("checkout", Some(&context), None)
                .await
                .unwrap_err()
                .code,
            EvaluationErrorCode::ParseError
        );
        assert!(instance.set_datafile(DatafileInput::Json(updated), true));
        assert!(client
            .get_bool_value("checkout", Some(&context), None)
            .await
            .unwrap());
        drop(client);
        api.shutdown().await;
        assert_eq!(closed.load(Ordering::SeqCst), usize::from(!borrowed));
        if borrowed {
            assert!(instance.is_enabled("checkout", None));
        }
        instance.close();
        assert_eq!(closed.load(Ordering::SeqCst), 1);
    }
}

impl FeaturevisorModule for CloseModule {
    fn close(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn closes_owned_instances_but_not_borrowed_instances() {
    let owned_closed = Arc::new(AtomicUsize::new(0));
    {
        let provider = FeaturevisorProvider::new(FeaturevisorProviderOptions {
            featurevisor_options: FeaturevisorOptions {
                modules: vec![Arc::new(CloseModule(Arc::clone(&owned_closed)))],
                ..Default::default()
            },
            ..Default::default()
        })
        .expect("owned provider");
        provider.close();
        provider.close();
    }
    assert_eq!(owned_closed.load(Ordering::SeqCst), 1);

    let borrowed_closed = Arc::new(AtomicUsize::new(0));
    let featurevisor = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(DATAFILE.to_string())),
        modules: vec![Arc::new(CloseModule(Arc::clone(&borrowed_closed)))],
        ..Default::default()
    });
    {
        let provider = FeaturevisorProvider::from_featurevisor(featurevisor.clone())
            .expect("borrowed provider");
        provider.close();
    }
    assert_eq!(borrowed_closed.load(Ordering::SeqCst), 0);
    assert!(featurevisor.is_enabled("checkout", None));
    featurevisor.close();
    assert_eq!(borrowed_closed.load(Ordering::SeqCst), 1);
}

#[test]
fn rejects_ambiguous_or_empty_key_grammar() {
    let error = FeaturevisorProvider::new(FeaturevisorProviderOptions {
        global_variable_prefix: "global:variable".to_string(),
        ..Default::default()
    })
    .err()
    .expect("invalid prefix");
    assert_eq!(
        error.to_string(),
        "globalVariablePrefix cannot contain keySeparator"
    );

    assert_eq!(
        FeaturevisorProvider::new(FeaturevisorProviderOptions {
            key_separator: String::new(),
            ..Default::default()
        })
        .err()
        .expect("empty separator")
        .to_string(),
        "keySeparator cannot be empty"
    );
}
