//! Values as JSON has them, the way the JavaScript package reads them.

use serde_json::{Map, Number, Value};

pub(crate) fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// A finite number with no fraction, so 2.0 is an integer, as in JavaScript.
pub(crate) fn is_integer(number: &Number) -> bool {
    number.is_i64()
        || number.is_u64()
        || number
            .as_f64()
            .is_some_and(|value| value.is_finite() && value.fract() == 0.0)
}

pub(crate) fn is_primitive(value: &Value) -> bool {
    !matches!(value, Value::Array(_) | Value::Object(_))
}

/// Deep equality of JSON values: arrays item by item, objects key by key, numbers as doubles.
pub(crate) fn same(first: &Value, second: &Value) -> bool {
    match (first, second) {
        (Value::Number(first), Value::Number(second)) => first.as_f64() == second.as_f64(),
        (Value::Array(first), Value::Array(second)) => {
            first.len() == second.len()
                && first
                    .iter()
                    .zip(second)
                    .all(|(first, second)| same(first, second))
        }
        (Value::Object(first), Value::Object(second)) => {
            first.len() == second.len()
                && first
                    .iter()
                    .all(|(key, item)| second.get(key).is_some_and(|other| same(item, other)))
        }
        _ => first == second,
    }
}

/// A number as JavaScript writes it: 2 for 2.0, 0.0001, 1e+21.
pub(crate) fn number_text(number: &Number) -> String {
    if number.is_i64() || number.is_u64() {
        return number.to_string();
    }
    let value = number.as_f64().unwrap_or(0.0);
    if value == 0.0 {
        return "0".to_string();
    }
    // Rust writes the shortest digits that read back as the same double.
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let point = exponent.parse::<i64>().unwrap_or(0) + 1;
    let count = digits.len() as i64;
    let sign = if value < 0.0 { "-" } else { "" };
    let text = if count <= point && point <= 21 {
        format!("{digits}{}", "0".repeat((point - count) as usize))
    } else if 0 < point && point <= 21 {
        format!(
            "{}.{}",
            &digits[..point as usize],
            &digits[point as usize..]
        )
    } else if -6 < point && point <= 0 {
        format!("0.{}{digits}", "0".repeat((-point) as usize))
    } else {
        let exponent = point - 1;
        let mantissa = if count == 1 {
            digits.to_string()
        } else {
            format!("{}.{}", &digits[..1], &digits[1..])
        };
        format!(
            "{mantissa}e{}{}",
            if exponent < 0 { '-' } else { '+' },
            exponent.abs()
        )
    };
    format!("{sign}{text}")
}

/// JSON text as JavaScript's JSON.stringify writes it, for messages.
pub(crate) fn stringify(value: &Value) -> String {
    match value {
        Value::Number(number) => number_text(number),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(stringify).collect::<Vec<_>>().join(",")
        ),
        Value::Object(entries) => format!(
            "{{{}}}",
            entries
                .iter()
                .map(|(key, item)| format!("{}:{}", quote(key), stringify(item)))
                .collect::<Vec<_>>()
                .join(",")
        ),
        other => other.to_string(),
    }
}

pub(crate) fn quote(text: &str) -> String {
    Value::String(text.to_string()).to_string()
}

/// A key of a node, or None.
pub(crate) fn child<'a>(node: &'a Value, key: &str) -> Option<&'a Value> {
    node.as_object()?.get(key)
}

pub(crate) fn has(node: &Value, key: &str) -> bool {
    node.as_object().is_some_and(|node| node.contains_key(key))
}

pub(crate) fn string<'a>(node: &'a Value, key: &str) -> Option<&'a str> {
    child(node, key)?.as_str()
}

pub(crate) fn number<'a>(node: &'a Value, key: &str) -> Option<&'a Number> {
    match child(node, key)? {
        Value::Number(number) => Some(number),
        _ => None,
    }
}

pub(crate) fn list<'a>(node: &'a Value, key: &str) -> Option<&'a Vec<Value>> {
    child(node, key)?.as_array()
}

pub(crate) fn map<'a>(node: &'a Value, key: &str) -> Option<&'a Map<String, Value>> {
    child(node, key)?.as_object()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_are_written_as_javascript_writes_them() {
        for (value, text) in [
            (json!(2.0), "2"),
            (json!(0.1), "0.1"),
            (json!(1e21), "1e+21"),
            (json!(1.2345678901234568e20), "123456789012345680000"),
            (json!(1e-7), "1e-7"),
            (json!(0.000001), "0.000001"),
            (json!(-5.5), "-5.5"),
            (json!(1.5e-10), "1.5e-10"),
            (json!(-1e100), "-1e+100"),
            (json!(100.0), "100"),
            (json!(12), "12"),
        ] {
            assert_eq!(number_text(value.as_number().unwrap()), text);
        }
    }
}
