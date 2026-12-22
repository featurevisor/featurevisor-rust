//! The featurevisor CLI with schema specs, which validate their values with this
//! crate as the JavaScript CLI does: `cargo run -p featurevisor-schemas --features cli --bin featurevisor -- test`.

use clap::Parser;
use featurevisor::cli::{register_schema_validator, run, Cli, SchemaChecked};
use featurevisor::Featurevisor;
use featurevisor_schemas::{Constraints, PathPart, SchemaHandle, Schemas};
use serde_json::{json, Map, Value};

/// What a spec's constraints are called, the ones the rules set only. A whole number is written as one.
fn constraints_map(constraints: &Constraints) -> Value {
    let number = |value: f64| {
        if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
            json!(value as i64)
        } else {
            json!(value)
        }
    };
    let mut found = Map::new();
    if constraints.required {
        found.insert("required".into(), json!(true));
    }
    for (name, value) in [
        (
            "minLength",
            constraints.min_length.map(|value| value as f64),
        ),
        (
            "maxLength",
            constraints.max_length.map(|value| value as f64),
        ),
        ("min", constraints.min),
        ("max", constraints.max),
        ("step", constraints.step.map(|value| value as f64)),
    ] {
        if let Some(value) = value {
            found.insert(name.into(), number(value));
        }
    }
    if constraints.multiple {
        found.insert("multiple".into(), json!(true));
    }
    Value::Object(found)
}

/// A field's constraints as a form reads them from a view: the object holding it lists them by
/// key, so a row's field reads its row's, and the value itself has its own.
fn constraints_at(view: &SchemaHandle, path: &Value) -> Value {
    let Some(path) = path.as_array() else {
        return json!({});
    };
    let Some(last) = path.last() else {
        return if view.render_as().as_deref() == Some("object") {
            Value::Object(
                view.field_constraints()
                    .iter()
                    .map(|(name, constraints)| (name.clone(), constraints_map(constraints)))
                    .collect(),
            )
        } else {
            constraints_map(&view.constraints())
        };
    };
    // A row's own place has no constraints of its own.
    let Some(name) = last.as_str() else {
        return json!({});
    };
    let parent = if path.len() > 1 {
        let steps: Vec<String> = path[..path.len() - 1]
            .iter()
            .map(|step| {
                step.as_str()
                    .map_or_else(|| step.to_string(), str::to_string)
            })
            .collect();
        view.field(&steps.join("."))
    } else {
        view.clone()
    };
    parent
        .field_constraints()
        .get(name)
        .map_or_else(|| json!({}), constraints_map)
}

/// The issues a value has, as a test result shows them, without the schema key every issue
/// repeats, and what a form reads at each path a spec expects constraints for, once the schema's
/// handle has the value.
fn validate(f: &Featurevisor, schema: &str, value: &Value, paths: &[Value]) -> SchemaChecked {
    let schemas = Schemas::new(f);
    let issues = schemas
        .validate(schema, value, None)
        .issues
        .into_iter()
        .map(|issue| {
            let path = issue
                .path
                .iter()
                .map(|part| match part {
                    PathPart::Key(key) => json!(key),
                    PathPart::Index(index) => json!(index),
                })
                .collect();
            let mut described = Map::new();
            described.insert("path".into(), Value::Array(path));
            described.insert("code".into(), json!(issue.code));
            if let Some(mutation) = issue.mutation {
                described.insert("mutation".into(), json!(mutation));
            }
            described.insert("message".into(), json!(issue.message));
            described.insert("params".into(), Value::Object(issue.params));
            Value::Object(described)
        })
        .collect();
    let constraints = if paths.is_empty() {
        Vec::new()
    } else {
        let view = schemas.get(schema).with_input(value, None);
        paths
            .iter()
            .map(|path| constraints_at(&view, path))
            .collect()
    };
    schemas.close();
    SchemaChecked::new(issues, constraints)
}

fn main() {
    register_schema_validator(validate);
    let cli = Cli::try_parse().unwrap_or_else(|error| error.exit());
    if let Err(error) = run(cli) {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
