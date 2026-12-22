//! Values as JSON has them, the way the JavaScript package reads them.

use serde_json::{Map, Number, Value};
use std::collections::hash_map::{DefaultHasher, RandomState};
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::OnceLock;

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
    // Integers past what a double holds are written as the double they read as.
    if (number.is_i64() || number.is_u64())
        && number
            .as_f64()
            .is_some_and(|value| value.abs() < 9_007_199_254_740_992.0)
    {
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

/// Runs a step of a walk that goes deeper, on a new stack where the one it has is nearly used, so
/// a value as deep as validating allows needs no more of a small thread's stack than a shallow one.
pub(crate) fn deeper<T>(step: impl FnOnce() -> T) -> T {
    stacker::maybe_grow(128 * 1024, 1024 * 1024, step)
}

/// Whether a character is white space as JavaScript's `\s` and `trim` read it.
pub(crate) fn is_space(character: char) -> bool {
    matches!(character,
        '\u{9}'..='\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
        | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

/// Text without the white space around it, as the contract names it.
pub(crate) fn trim(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// How deep `text_of` reads a value, past which two values are the same to it.
const MAX_TEXT_DEPTH: usize = 1024;

/// A value as text that two values share when `same` calls them the same, so a repeat in a
/// long list is found in one pass over it. Keys are sorted, numbers are written by value.
/// Whether two values are the same, as `same` says, with any past what a schema reads taken as the
/// same, as `text_of` takes them, so a hostile value cannot run the stack out.
pub(crate) fn same_to(first: &Value, second: &Value, depth: usize) -> bool {
    if depth > MAX_TEXT_DEPTH {
        return true;
    }
    match (first, second) {
        (Value::Array(first), Value::Array(second)) => {
            first.len() == second.len()
                && first
                    .iter()
                    .zip(second)
                    .all(|(first, second)| same_to(first, second, depth + 1))
        }
        (Value::Object(first), Value::Object(second)) => {
            first.len() == second.len()
                && first.iter().all(|(key, item)| {
                    second
                        .get(key)
                        .is_some_and(|other| same_to(item, other, depth + 1))
                })
        }
        _ => same(first, second),
    }
}

pub(crate) fn text_of(value: &Value, depth: usize, out: &mut String) {
    if depth > MAX_TEXT_DEPTH {
        out.push('…');
        return;
    }
    match value {
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                text_of(item, depth + 1, out);
            }
            out.push(']');
        }
        Value::Object(entries) => {
            out.push('{');
            let mut sorted: Vec<(&String, &Value)> = entries.iter().collect();
            sorted.sort_by(|first, second| first.0.cmp(second.0));
            for (index, (key, item)) in sorted.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&quote(key));
                out.push(':');
                text_of(item, depth + 1, out);
            }
            out.push('}');
        }
        // Numbers are doubles, so two integers a double cannot tell apart are the same.
        Value::Number(number) => match number.as_f64().and_then(Number::from_f64) {
            Some(number) => out.push_str(&number_text(&number)),
            None => out.push_str(&number.to_string()),
        },
        Value::String(text) => out.push_str(&quote(text)),
        other => out.push_str(&other.to_string()),
    }
}

/// A fingerprint of a value by what it holds, for keeping what was worked out for it without a
/// copy of it. Two values that differ never share one: a value's kind comes before what it holds
/// and a length before parts, whole numbers are read as they are, past what a double tells apart,
/// and the key is random, so no request can be written to make two meet. The walk takes no stack,
/// however deep the value.
pub(crate) fn fingerprint(value: &Value) -> u128 {
    let mut print = Print::new();
    print.value(value);
    print.finish()
}

/// A fingerprint as it is made, for one made of parts.
pub(crate) struct Print {
    state: DefaultHasher,
    /// Whether keys in another order make another fingerprint.
    ordered: bool,
}

impl Print {
    pub(crate) fn new() -> Self {
        static KEY: OnceLock<RandomState> = OnceLock::new();
        Self {
            state: KEY.get_or_init(RandomState::new).build_hasher(),
            ordered: false,
        }
    }

    /// One that tells two orders of the same keys apart, which a build can keep.
    pub(crate) fn ordered() -> Self {
        Self {
            ordered: true,
            ..Self::new()
        }
    }

    /// Starts what holds so many nodes, told apart from any value by what a value starts with.
    pub(crate) fn nodes(&mut self, count: usize) {
        self.state.write_u8(9);
        self.state.write_usize(count);
    }

    pub(crate) fn text(&mut self, text: &str) {
        text.hash(&mut self.state);
    }

    /// Adds another fingerprint, which stands for what it was made of.
    pub(crate) fn print(&mut self, print: u128) {
        self.state.write_u128(print);
    }

    pub(crate) fn value(&mut self, value: &Value) {
        let state = &mut self.state;
        let mut left = vec![value];
        while let Some(value) = left.pop() {
            match value {
                Value::Null => state.write_u8(0),
                Value::Bool(flag) => state.write_u8(1 + u8::from(*flag)),
                Value::Number(number) => match (number.as_u64(), number.as_i64()) {
                    (Some(whole), _) => {
                        state.write_u8(3);
                        state.write_u64(whole);
                    }
                    (None, Some(negative)) => {
                        state.write_u8(4);
                        state.write_i64(negative);
                    }
                    (None, None) => {
                        state.write_u8(5);
                        number.to_string().hash(state);
                    }
                },
                Value::String(text) => {
                    state.write_u8(6);
                    text.hash(state);
                }
                Value::Array(items) => {
                    state.write_u8(7);
                    state.write_usize(items.len());
                    left.extend(items);
                }
                Value::Object(entries) => {
                    state.write_u8(8);
                    state.write_usize(entries.len());
                    // In name order already for the map serde_json uses, unless a build keeps insertion
                    // order, so nothing is sorted for the common map.
                    let ordered = self.ordered
                        || entries
                            .keys()
                            .zip(entries.keys().skip(1))
                            .all(|(first, second)| first < second);
                    if ordered {
                        for (key, item) in entries {
                            key.hash(state);
                            left.push(item);
                        }
                    } else {
                        let mut sorted: Vec<(&String, &Value)> = entries.iter().collect();
                        sorted.sort_by(|first, second| first.0.cmp(second.0));
                        for (key, item) in sorted {
                            key.hash(state);
                            left.push(item);
                        }
                    }
                }
            }
        }
    }

    /// Two answers of one keyed hash, the second after one more byte.
    pub(crate) fn finish(mut self) -> u128 {
        let first = self.state.finish();
        self.state.write_u8(u8::MAX);
        u128::from(first) << 64 | u128::from(self.state.finish())
    }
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
