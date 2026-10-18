//! Serial, per getter benchmark for the exported sticky handoff path.
//! Run with: cargo run --release --example sticky_session_bench -- 5000

use featurevisor::{
    create_featurevisor, AttributeValue, Context, DatafileInput, EvaluatedFeature,
    FeaturevisorOptions, SpawnOptions, StickyFeatures, StickyVariables, VariableValue,
};
use serde_json::json;
use std::hint::black_box;
use std::time::Instant;

fn datafile() -> DatafileInput {
    DatafileInput::Json(
        json!({
            "schemaVersion": "2", "revision": "sticky-bench", "segments": {},
            "features": {"gate": {"bucketBy": "userId", "traffic": [
                {"key": "all", "segments": "*", "percentage": 100000}
            ]}},
            "variables": {
                "leaf": {"type": "integer", "defaultValue": 1},
                "root": {"type": "integer", "defaultValue": 1, "disabledValue": 0,
                    "requiredFeatures": ["gate", "gate"],
                    "requiredVariables": [
                        {"variable": "leaf", "operator": "equals", "value": 1},
                        {"variable": "leaf", "operator": "equals", "value": 1}
                    ]}
            }
        })
        .to_string(),
    )
}

fn sticky(kind: &str, size: usize) -> (StickyFeatures, StickyVariables) {
    let mut features = StickyFeatures::new();
    let mut variables = StickyVariables::new();
    if size > 0 {
        if kind == "features" {
            features.insert(
                "gate".into(),
                EvaluatedFeature {
                    enabled: true,
                    variation: None,
                    variables: None,
                },
            );
            for index in 1..size {
                features.insert(
                    format!("unrelated{index}"),
                    EvaluatedFeature {
                        enabled: true,
                        variation: None,
                        variables: None,
                    },
                );
            }
        } else {
            variables.insert("leaf".into(), VariableValue::Integer(1));
            for index in 1..size {
                variables.insert(
                    format!("unrelated{index}"),
                    VariableValue::Integer(index as i64),
                );
            }
        }
    }
    (features, variables)
}

fn main() {
    let iterations = std::env::args()
        .nth(1)
        .map(|value| value.parse::<usize>().expect("positive iteration count"))
        .unwrap_or(5000);
    assert!(iterations > 0);
    println!("kind,size,scope,iterations,mean_us");

    for kind in ["features", "variables"] {
        for size in [0, 100, 1000, 5000] {
            for scope in ["instance", "child"] {
                let (features, variables) = sticky(kind, size);
                let f = create_featurevisor(FeaturevisorOptions {
                    datafile: Some(datafile()),
                    sticky_features: if scope == "instance" {
                        Some(features.clone())
                    } else {
                        None
                    },
                    sticky_variables: if scope == "instance" {
                        Some(variables.clone())
                    } else {
                        None
                    },
                    ..Default::default()
                });
                let mut context = Context::new();
                context.insert("userId".into(), AttributeValue::String("bench".into()));
                let child = if scope == "child" {
                    Some(f.spawn(
                        context.clone(),
                        SpawnOptions {
                            sticky_features: Some(features),
                            sticky_variables: Some(variables),
                        },
                    ))
                } else {
                    None
                };
                let get = || {
                    if let Some(child) = &child {
                        child.get_global_variable("root", None, None)
                    } else {
                        f.get_global_variable("root", Some(&context), None)
                    }
                };
                for _ in 0..100 {
                    assert_eq!(get(), Some(VariableValue::Integer(1)));
                }
                let mut total_ns = 0_u128;
                for _ in 0..iterations {
                    let started = Instant::now();
                    let value = black_box(get());
                    total_ns += started.elapsed().as_nanos();
                    assert_eq!(value, Some(VariableValue::Integer(1)));
                }
                println!(
                    "{kind},{size},{scope},{iterations},{:.3}",
                    total_ns as f64 / iterations as f64 / 1000.0
                );
                if let Some(child) = child {
                    child.close();
                }
                f.close();
            }
        }
    }
}
