//! The featurevisor CLI with schema specs, which validate their values with this
//! crate as the JavaScript CLI does: `cargo run -p featurevisor-schemas --features cli --bin featurevisor -- test`.

use clap::Parser;
use featurevisor::cli::{register_schema_validator, run, Cli, SchemaChecked};
use featurevisor::Featurevisor;
use featurevisor_schemas::{FieldConstraints, PathPart, SchemaHandle, SchemaIssue, Schemas};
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

/// A field path of keys and indexes as a handle writes it, never joined with dots by hand.
fn field_path(steps: &[Value]) -> String {
    let path = steps
        .iter()
        .map(|step| match step.as_str() {
            Some(key) => PathPart::Key(key.to_string()),
            None => PathPart::Index(step.as_u64().unwrap_or_default() as usize),
        })
        .collect::<Vec<_>>();
    SchemaIssue::new(path, "", "").field()
}

/// Whether a path names a field of a view, walked by the value: a key the value holds or its
/// object lists, or a row of a list.
fn names_field(view: &SchemaHandle, value: &Value, path: &Value) -> bool {
    let Some(path) = path.as_array() else {
        return true;
    };
    let mut at = view.clone();
    let mut held = Some(value);
    for step in path {
        let next = match step.as_u64() {
            Some(row) => {
                let found = held.and_then(|held| held.get(row as usize));
                if found.is_none() && !matches!(at.render_as(), Some("list" | "multiselect")) {
                    return false;
                }
                found
            }
            None => {
                let Some(key) = step.as_str() else {
                    return false;
                };
                let found = held.and_then(|held| held.get(key));
                let child = at.field(&field_path(std::slice::from_ref(step)));
                if found.is_none()
                    && child.render_as().is_none()
                    && !at.fields().iter().any(|field| field.name() == key)
                {
                    return false;
                }
                found
            }
        };
        at = at.field(&field_path(std::slice::from_ref(step)));
        held = next;
    }
    true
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
    if !last.is_string() {
        return json!({});
    }
    let parent = if path.len() > 1 {
        view.field(&field_path(&path[..path.len() - 1]))
    } else {
        view.clone()
    };
    parent
        .field_constraints()
        .get(&field_path(std::slice::from_ref(last)))
        .map_or_else(|| json!({}), constraints_map)
}

/// The fields a view leaves out, as `expectedExcluded` lists them: every field of each object the
/// value holds, the value itself included, and each key it holds besides, such as one of another variant,
/// and each row of each list it holds. An excluded field is listed, and nothing inside it. A field
/// the value lacks is listed when excluded, but an object or a list it lacks is not walked.
fn excluded_in(
    handle: &SchemaHandle,
    value: &Value,
    path: &mut Vec<Value>,
    found: &mut Vec<Value>,
) {
    if let (Value::Array(rows), Some("list")) = (value, handle.render_as()) {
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
    } else if value.is_object() || path.is_empty() {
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
        .map(|path| {
            if names_field(&view, value, path) {
                constraints_at(&view, path)
            } else {
                Value::Null
            }
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use featurevisor::{create_featurevisor, DatafileInput, FeaturevisorOptions, LogLevel};

    fn instance(schemas: Value) -> Featurevisor {
        create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(
                json!({"schemaVersion": "4", "revision": "1", "segments": {}, "features": {},
                    "variables": {}, "schemas": schemas})
                .to_string(),
            )),
            log_level: Some(LogLevel::Fatal),
            ..Default::default()
        })
    }

    #[test]
    fn a_constraint_path_must_name_a_field() {
        let text = json!({"type": "string"});
        let f = instance(
            json!({"order": {"hash": "o", "type": "object", "properties": {
                "name": text,
                "items": {"type": "array", "items": {"type": "object", "properties": {"note": text}}},
                "labels": {"type": "object", "additionalProperties": text},
                "extras": {"type": "object", "additionalProperties": true},
                "payment": {"type": "object", "oneOf": [
                    {"type": "object", "properties": {"method": {"const": "card"}, "cardToken": text}},
                    {"type": "object", "properties": {"method": {"const": "bank"}, "iban": text}}
                ]}
            }}}),
        );
        let value =
            json!({"name": "Ada", "extras": {"colour": "red"}, "payment": {"method": "card"}});
        for (path, named) in [
            (json!([]), true),
            (json!(["name"]), true),
            (json!(["items", 7, "note"]), true),
            (json!(["labels", "any"]), true),
            (json!(["extras", "colour"]), true),
            (json!(["payment", "cardToken"]), true),
            (json!(["payment", "iban"]), true),
            (json!(["nmae"]), false),
            (json!(["items", 7, "nte"]), false),
            (json!(["name", 0]), false),
            (json!(["name", "first"]), false),
            (json!(["items", "note"]), false),
            (json!(["extras", "size"]), false),
            (json!(["payment", "nope"]), false),
        ] {
            let found = validate(&f, "order", &value, std::slice::from_ref(&path)).constraints;
            assert_eq!(!found[0].is_null(), named, "{path}");
        }
    }

    #[test]
    fn excluded_fields_walk_the_rows_of_a_schema_that_is_a_list() {
        let age = json!({"type": "integer", "excluded": true});
        let f = instance(json!({
            "guests": {"hash": "g", "type": "array", "items": {"type": "object",
                "properties": {"kind": {"type": "string"}, "age": age},
                "mutations": [{"key": "child",
                    "conditions": [{"input": "kind", "operator": "equals", "value": "child"}],
                    "operations": [{"op": "set", "path": ["properties", "age", "excluded"], "value": false}]}]}},
            "person": {"hash": "p", "type": "object", "properties": {"age": age}}
        }));
        let guests = json!([{"kind": "child", "age": 7}, {"kind": "adult"}]);
        assert_eq!(
            validate(&f, "guests", &guests, &[]).excluded,
            [json!([1, "age"])]
        );
        // The value itself is walked by its fields, whether or not it is an object.
        assert_eq!(
            validate(&f, "person", &Value::Null, &[]).excluded,
            [json!(["age"])]
        );
    }
}
