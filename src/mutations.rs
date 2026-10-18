use crate::types::{VariableMutationOperation, VariableValue};
use serde_json::Value as JsonValue;

const UNSAFE_KEYS: [&str; 3] = ["__proto__", "prototype", "constructor"];

#[derive(Clone, Debug)]
enum PathPart {
    Key(String),
    Index(usize),
    Selector {
        property: String,
        values: Vec<VariableValue>,
    },
}

fn is_unsafe(key: &str) -> bool {
    UNSAFE_KEYS.contains(&key)
}

fn index(value: &JsonValue) -> Option<usize> {
    let JsonValue::Number(number) = value else {
        return None;
    };
    if let Some(value) = number.as_u64() {
        return usize::try_from(value).ok();
    }
    let value = number.as_f64()?;
    if value.is_finite() && value >= 0.0 && value.fract() == 0.0 {
        Some(value as usize)
    } else {
        None
    }
}

fn is_primitive(value: &VariableValue) -> bool {
    matches!(
        value,
        VariableValue::String(_)
            | VariableValue::Integer(_)
            | VariableValue::Double(_)
            | VariableValue::Boolean(_)
            | VariableValue::Null
    ) && !matches!(value, VariableValue::Double(number) if !number.is_finite())
}

fn primitive_equal(left: &VariableValue, right: &VariableValue) -> bool {
    match (left, right) {
        (VariableValue::Integer(left), VariableValue::Integer(right)) => left == right,
        (VariableValue::Integer(left), VariableValue::Double(right)) => *left as f64 == *right,
        (VariableValue::Double(left), VariableValue::Integer(right)) => *left == *right as f64,
        (VariableValue::Double(left), VariableValue::Double(right)) => left == right,
        _ => left == right,
    }
}

fn parse_path(path: Option<&JsonValue>) -> Result<Vec<PathPart>, String> {
    let values = path
        .and_then(JsonValue::as_array)
        .ok_or_else(|| "Invalid variable mutation path".to_string())?;
    values
        .iter()
        .map(|value| {
            if let Some(key) = value.as_str() {
                if is_unsafe(key) {
                    return Err("Unsafe variable mutation key".to_string());
                }
                return Ok(PathPart::Key(key.to_string()));
            }
            if let Some(index) = index(value) {
                return Ok(PathPart::Index(index));
            }
            let select = value
                .as_object()
                .and_then(|value| value.get("select"))
                .and_then(JsonValue::as_object)
                .ok_or_else(|| "Invalid variable mutation path".to_string())?;
            let property = select
                .get("property")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "Invalid variable mutation path".to_string())?;
            if is_unsafe(property) {
                return Err("Unsafe variable mutation key".to_string());
            }
            let candidates = select
                .get("values")
                .and_then(JsonValue::as_array)
                .ok_or_else(|| "Invalid variable mutation path".to_string())?
                .iter()
                .cloned()
                .map(VariableValue::from_json)
                .collect::<Vec<_>>();
            if candidates.iter().any(|value| !is_primitive(value)) {
                return Err("Invalid variable mutation path".to_string());
            }
            Ok(PathPart::Selector {
                property: property.to_string(),
                values: candidates,
            })
        })
        .collect()
}

fn validate(operation: &VariableMutationOperation) -> Result<Vec<PathPart>, String> {
    if !matches!(
        operation.op.as_str(),
        "set"
            | "append"
            | "prepend"
            | "appendUnique"
            | "removeValue"
            | "before"
            | "after"
            | "remove"
    ) {
        return Err("Invalid variable mutation operation".to_string());
    }
    if operation.op != "remove" && operation.value.is_none() {
        return Err("Variable mutation operation requires a value".to_string());
    }
    if matches!(operation.op.as_str(), "appendUnique" | "removeValue")
        && !operation.value.as_ref().is_some_and(is_primitive)
    {
        return Err("Variable mutation operation requires a primitive value".to_string());
    }
    parse_path(operation.path.as_ref())
}

fn selected_index(
    values: &[VariableValue],
    property: &str,
    candidates: &[VariableValue],
) -> Option<usize> {
    values.iter().position(|item| {
        let VariableValue::Object(object) = item else {
            return false;
        };
        let Some(value) = object.get(property).filter(|value| is_primitive(value)) else {
            return false;
        };
        candidates
            .iter()
            .any(|candidate| primitive_equal(value, candidate))
    })
}

fn array_index(values: &[VariableValue], part: &PathPart) -> Option<usize> {
    match part {
        PathPart::Index(index) => Some(*index),
        PathPart::Selector {
            property,
            values: candidates,
        } => selected_index(values, property, candidates),
        PathPart::Key(_) => None,
    }
}

fn update_array(
    values: &[VariableValue],
    operation: &str,
    value: &VariableValue,
) -> Vec<VariableValue> {
    let found = values.iter().any(|item| primitive_equal(item, value));
    match operation {
        "removeValue" if found => values
            .iter()
            .filter(|item| !primitive_equal(item, value))
            .cloned()
            .collect(),
        "removeValue" => values.to_vec(),
        "appendUnique" if found => values.to_vec(),
        "prepend" => std::iter::once(value.clone())
            .chain(values.iter().cloned())
            .collect(),
        _ => values
            .iter()
            .cloned()
            .chain(std::iter::once(value.clone()))
            .collect(),
    }
}

fn update_final(
    current: &VariableValue,
    part: &PathPart,
    operation: &VariableMutationOperation,
) -> Result<VariableValue, String> {
    match current {
        VariableValue::Object(object) => {
            let PathPart::Key(key) = part else {
                return Err("Variable mutation expected an array".to_string());
            };
            if matches!(operation.op.as_str(), "before" | "after") {
                return Err(
                    "Variable mutation before/after requires an array element path".to_string(),
                );
            }
            let mut result = object.clone();
            if operation.op == "remove" {
                result.remove(key);
                return Ok(VariableValue::Object(result));
            }
            if operation.op == "set" {
                result.insert(key.clone(), operation.value.clone().unwrap());
                return Ok(VariableValue::Object(result));
            }
            match object.get(key) {
                Some(VariableValue::Array(values)) => {
                    let next =
                        update_array(values, &operation.op, operation.value.as_ref().unwrap());
                    result.insert(key.clone(), VariableValue::Array(next));
                }
                Some(VariableValue::Null) if operation.op != "removeValue" => {
                    result.insert(
                        key.clone(),
                        VariableValue::Array(update_array(
                            &[],
                            &operation.op,
                            operation.value.as_ref().unwrap(),
                        )),
                    );
                }
                Some(VariableValue::Null) => {}
                Some(_) => return Err("Variable mutation expected an array".to_string()),
                None if operation.op != "removeValue" => {
                    result.insert(
                        key.clone(),
                        VariableValue::Array(update_array(
                            &[],
                            &operation.op,
                            operation.value.as_ref().unwrap(),
                        )),
                    );
                }
                None => {}
            }
            Ok(VariableValue::Object(result))
        }
        VariableValue::Array(values) => {
            let Some(index) = array_index(values, part) else {
                return Ok(current.clone());
            };
            if operation.op == "remove" {
                if index >= values.len() {
                    return Ok(current.clone());
                }
                let mut result = values.clone();
                result.remove(index);
                return Ok(VariableValue::Array(result));
            }
            if operation.op == "set" {
                if index > values.len() {
                    return Ok(current.clone());
                }
                let mut result = values.clone();
                if index == result.len() {
                    result.push(operation.value.clone().unwrap());
                } else {
                    result[index] = operation.value.clone().unwrap();
                }
                return Ok(VariableValue::Array(result));
            }
            if matches!(operation.op.as_str(), "before" | "after") {
                if index >= values.len() {
                    return Ok(current.clone());
                }
                let mut result = values.clone();
                let offset = if operation.op == "after" { 1 } else { 0 };
                result.insert(index + offset, operation.value.clone().unwrap());
                return Ok(VariableValue::Array(result));
            }
            if index >= values.len() {
                return Ok(current.clone());
            }
            if matches!(values[index], VariableValue::Null) {
                return Ok(current.clone());
            }
            let VariableValue::Array(nested) = &values[index] else {
                return Err("Variable mutation expected an array".to_string());
            };
            let mut result = values.clone();
            result[index] = VariableValue::Array(update_array(
                nested,
                &operation.op,
                operation.value.as_ref().unwrap(),
            ));
            Ok(VariableValue::Array(result))
        }
        _ => Err(match part {
            PathPart::Key(_) => "Variable mutation expected an object".to_string(),
            _ => "Variable mutation expected an array".to_string(),
        }),
    }
}

fn update_at_path(
    current: &VariableValue,
    path: &[PathPart],
    operation: &VariableMutationOperation,
) -> Result<VariableValue, String> {
    if path.is_empty() {
        return match operation.op.as_str() {
            "set" => Ok(operation.value.clone().unwrap()),
            "remove" => Err("Cannot remove the root variable value".to_string()),
            "before" | "after" => {
                Err("Variable mutation before/after requires an array element path".to_string())
            }
            _ if matches!(current, VariableValue::Null) => Ok(current.clone()),
            _ => match current {
                VariableValue::Array(values) => Ok(VariableValue::Array(update_array(
                    values,
                    &operation.op,
                    operation.value.as_ref().unwrap(),
                ))),
                _ => Err("Variable mutation expected an array".to_string()),
            },
        };
    }
    if matches!(current, VariableValue::Null) {
        return Ok(current.clone());
    }
    if path.len() == 1 {
        return update_final(current, &path[0], operation);
    }
    match current {
        VariableValue::Object(object) => {
            let PathPart::Key(key) = &path[0] else {
                return Err("Variable mutation expected an array".to_string());
            };
            let Some(child) = object.get(key) else {
                return Ok(current.clone());
            };
            if matches!(child, VariableValue::Null) {
                return Ok(current.clone());
            }
            let next = update_at_path(child, &path[1..], operation)?;
            let mut result = object.clone();
            result.insert(key.clone(), next);
            Ok(VariableValue::Object(result))
        }
        VariableValue::Array(values) => {
            let Some(index) = array_index(values, &path[0]) else {
                return Ok(current.clone());
            };
            let Some(child) = values.get(index) else {
                return Ok(current.clone());
            };
            if matches!(child, VariableValue::Null) {
                return Ok(current.clone());
            }
            let next = update_at_path(child, &path[1..], operation)?;
            let mut result = values.clone();
            result[index] = next;
            Ok(VariableValue::Array(result))
        }
        _ => Err(match &path[0] {
            PathPart::Key(_) => "Variable mutation expected an object".to_string(),
            _ => "Variable mutation expected an array".to_string(),
        }),
    }
}

/// Applies compiled variable mutations without modifying the input value.
pub fn apply_variable_operations(
    value: &VariableValue,
    operations: &[VariableMutationOperation],
) -> Result<VariableValue, String> {
    let mut current = value.clone();
    for operation in operations {
        let path = validate(operation)?;
        current = update_at_path(&current, &path, operation)?;
    }
    Ok(current)
}
