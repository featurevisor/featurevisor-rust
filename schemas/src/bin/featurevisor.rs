//! The featurevisor CLI with schema specs, which validate their values with this
//! crate as the JavaScript CLI does: `cargo run -p featurevisor-schemas --features cli --bin featurevisor -- test`.

use clap::Parser;
use featurevisor::cli::{register_schema_validator, run, Cli, SchemaChecked};
use featurevisor::Featurevisor;
use featurevisor_schemas::{FieldConstraints, PathPart, SchemaHandle, Schemas};
use serde_json::{json, Map, Value};

/// What a spec's constraints are called, the ones the rules set only. A whole number is written as one.
fn constraints_map(constraints: &FieldConstraints) -> Value {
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
        ("step", constraints.step),
    ] {
        if let Some(value) = value {
            found.insert(name.into(), number(value));
        }
    }
    if constraints.multiple {
        found.insert("multiple".into(), json!(true));
    }
    for (name, value) in [
        ("minItems", constraints.min_items),
        ("maxItems", constraints.max_items),
    ] {
        if let Some(value) = value {
            found.insert(name.into(), json!(value));
        }
    }
    Value::Object(found)
}

/// A field path written from its steps, never by joining them with dots: a key is quoted in
/// brackets so it reads as that one key whatever it holds, and an index follows a dot.
fn field_path(steps: &[Value]) -> String {
    let mut text = String::new();
    for step in steps {
        match step.as_str() {
            Some(key) => text.push_str(&format!("[{}]", json!(key))),
            None => {
                if !text.is_empty() {
                    text.push('.');
                }
                text.push_str(&step.to_string());
            }
        }
    }
    text
}

/// A field's constraints as a form reads them from a view: the object holding it lists them by
/// key, so a row's field reads its row's, and the value itself has its own.
fn constraints_at(view: &SchemaHandle, path: &Value) -> Value {
    let Some(path) = path.as_array() else {
        return json!({});
    };
    let Some(last) = path.last() else {
        // An object has no constraints of its own, only its fields have.
        return if view.render_as() == Some("object") {
            json!({})
        } else {
            constraints_map(&view.constraints())
        };
    };
    // A row's own place has no constraints of its own.
    let Some(name) = last.as_str() else {
        return json!({});
    };
    let parent = if path.len() > 1 {
        view.field(&field_path(&path[..path.len() - 1]))
    } else {
        view.clone()
    };
    // How a handle writes the key: quoted where a path would read it otherwise.
    let reads_as_index = name == "0"
        || (name.len() <= 9
            && !name.starts_with('0')
            && !name.is_empty()
            && name.bytes().all(|byte| byte.is_ascii_digit()));
    let written =
        if name.is_empty() || name == "*" || name.contains(['.', '[', ']']) || reads_as_index {
            format!("[{}]", json!(name))
        } else {
            name.to_string()
        };
    parent
        .field_constraints()
        .get(&written)
        .map_or_else(|| json!({}), constraints_map)
}

/// The fields a view leaves out, as `expectedExcluded` lists them: every field of each object the
/// value holds, the root included, and each key it holds besides, such as one of another variant,
/// and each row of each list it holds. An excluded field is listed, and nothing inside it. A field
/// the value lacks is listed when excluded, but an object or a list it lacks is not walked.
fn excluded_in(
    handle: &SchemaHandle,
    value: &Value,
    path: &mut Vec<Value>,
    found: &mut Vec<Value>,
) {
    if value.is_object() || path.is_empty() {
        let mut keys: Vec<String> = handle.fields().iter().map(SchemaHandle::name).collect();
        for key in value.as_object().into_iter().flat_map(Map::keys) {
            if !keys.contains(key) {
                keys.push(key.clone());
            }
        }
        for key in keys {
            let child = handle.field(&field_path(&[json!(key)]));
            let own = value.get(&key);
            path.push(json!(key));
            if child.excluded() {
                found.push(Value::Array(path.clone()));
            } else if let Some(own) = own.filter(|own| own.is_object() || own.is_array()) {
                excluded_in(&child, own, path, found);
            }
            path.pop();
        }
    } else if let (Value::Array(rows), Some("list")) = (value, handle.render_as()) {
        for (index, row) in rows.iter().enumerate() {
            if row.is_object() || row.is_array() {
                path.push(json!(index));
                excluded_in(
                    &handle.field(&field_path(&[json!(index)])),
                    row,
                    path,
                    found,
                );
                path.pop();
            }
        }
    }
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
    let view = schemas.get(schema).with_input(value, None);
    let constraints = paths
        .iter()
        .map(|path| constraints_at(&view, path))
        .collect();
    let mut excluded = Vec::new();
    excluded_in(&view, value, &mut Vec::new(), &mut excluded);
    schemas.close();
    SchemaChecked::new(issues, constraints).with_excluded(excluded)
}

fn main() {
    register_schema_validator(validate);
    let cli = Cli::try_parse().unwrap_or_else(|error| error.exit());
    if let Err(error) = run(cli) {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
