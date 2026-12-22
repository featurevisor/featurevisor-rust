use crate::compare_versions::compare_versions;
#[cfg(test)]
use crate::diagnostics::{Diagnostic, LogLevel};
#[cfg(test)]
use crate::helpers::context_value;
use crate::types::{AttributeValue, Operator};
#[cfg(test)]
use crate::types::{Condition, Context};
use chrono::{DateTime, Datelike, FixedOffset, Timelike};
use regex::Regex;
#[cfg(test)]
use serde::Deserialize;
use serde_json::Value as JsonValue;
#[cfg(test)]
use std::borrow::Cow;
use std::cmp::Ordering;
#[cfg(test)]
use std::collections::HashMap;
#[cfg(test)]
use std::sync::{Arc, RwLock};
use std::sync::{Mutex, OnceLock};

/// Normalized entities belong to an immutable datafile snapshot. Partial updates
/// retain definitions which were not supplied again.
#[derive(Default)]
pub(crate) struct ConditionCache {
    #[cfg(test)]
    parsed: RwLock<HashMap<String, Arc<Result<Condition, String>>>>,
    pub(crate) entities: Mutex<crate::normalize::EntityCache>,
    /// A package's conditions as Core writes them, JSON text, parsed and checked
    /// once per text for the datafile this cache belongs to, and the constructs
    /// it reported.
    pub(crate) package: crate::package_conditions::PackageCache,
}

impl ConditionCache {
    pub(crate) fn partial(
        &self,
        incoming: &crate::types::DatafileContent,
        previous: &crate::types::DatafileContent,
    ) -> Self {
        let mut previous_entities = self.entities.lock().unwrap_or_else(|e| e.into_inner());
        // Cold retained definitions share their eventual normalization too.
        previous_entities.seed(previous);
        let mut entities = previous_entities.clone();
        entities.retain(incoming);
        Self {
            #[cfg(test)]
            parsed: RwLock::default(),
            entities: Mutex::new(entities),
            package: Default::default(),
        }
    }
    #[cfg(test)]
    fn get(&self, value: &str) -> Arc<Result<Condition, String>> {
        if let Some(parsed) = self
            .parsed
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(value)
        {
            return Arc::clone(parsed);
        }
        let parsed = Arc::new(parse_condition(&JsonValue::String(value.to_string())));
        Arc::clone(
            self.parsed
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .entry(value.to_string())
                .or_insert(parsed),
        )
    }

    #[cfg(test)]
    pub(crate) fn matches(
        &self,
        value: &JsonValue,
        context: &Context,
        get_regex: &RegexGetter<'_>,
        report: &dyn Fn(Diagnostic),
    ) -> bool {
        if let Some(value) = value.as_str() {
            if value == "*" {
                return true;
            }
            let parsed = self.get(value);
            return self.match_result(parsed.as_ref(), context, get_regex, report);
        }
        self.match_result(&parse_condition(value), context, get_regex, report)
    }

    #[cfg(test)]
    fn match_result(
        &self,
        parsed: &Result<Condition, String>,
        context: &Context,
        get_regex: &RegexGetter<'_>,
        report: &dyn Fn(Diagnostic),
    ) -> bool {
        match parsed {
            Ok(condition) => self.match_condition(condition, context, get_regex, report),
            Err(error) => {
                let mut diagnostic = Diagnostic::new(
                    LogLevel::Error,
                    "conditions_parse_error",
                    "Error parsing conditions",
                );
                diagnostic.original_error = Some(error.clone());
                report(diagnostic);
                false
            }
        }
    }

    #[cfg(test)]
    fn match_condition(
        &self,
        condition: &Condition,
        context: &Context,
        get_regex: &RegexGetter<'_>,
        report: &dyn Fn(Diagnostic),
    ) -> bool {
        let matches = |item: &Condition| match item {
            // Child expressions may themselves be stringified. Preserve the
            // same decoding boundary without serializing typed groups again.
            Condition::String(value) => self.matches(
                &JsonValue::String(value.clone()),
                context,
                get_regex,
                report,
            ),
            _ => self.match_condition(item, context, get_regex, report),
        };
        match condition {
            Condition::Variable(_) | Condition::Feature(_) => false,
            Condition::String(value) => value == "*",
            Condition::Plain(condition) => {
                match condition_is_matched(condition, context, get_regex) {
                    Ok(value) => value,
                    Err(error) => {
                        let mut diagnostic =
                            Diagnostic::new(LogLevel::Warn, "condition_match_error", error.clone());
                        diagnostic.original_error = Some(error);
                        report(diagnostic);
                        false
                    }
                }
            }
            Condition::And(value) => value.and.iter().all(matches),
            Condition::Or(value) => value.or.iter().any(matches),
            Condition::Not(value) => !value.not.is_empty() && !value.not.iter().all(matches),
            Condition::List(values) => values.iter().all(matches),
        }
    }
}

pub(crate) type RegexGetter<'a> = dyn Fn(&str, &str) -> Result<Regex, String> + 'a;

/// JavaScript's whitespace and line terminators, for `\s`.
const PORTABLE_SPACES: &str =
    r"\t\n\x0B\f\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}";
/// Everything else, for `\S` inside a class.
const PORTABLE_NOT_SPACES: &str = r"\x00-\x08\x0E-\x1F\x21-\x{9F}\x{A1}-\x{167F}\x{1681}-\x{1FFF}\x{200B}-\x{2027}\x{202A}-\x{202E}\x{2030}-\x{205E}\x{2060}-\x{2FFF}\x{3001}-\x{FEFE}\x{FF00}-\x{10FFFF}";

/// A portable pattern in the regex crate's syntax, meaning what it means in
/// JavaScript with the same flags: `\d` and `\w` are ASCII, `\s` is
/// JavaScript's whitespace, where the crate's takes U+0085 and misses the BOM,
/// and without `s` a dot refuses only JavaScript's line terminators. The crate
/// already ends `$` at the end of the text.
pub(crate) fn normalize_portable_regex(pattern: &str, flags: &str) -> String {
    let dot_all = flags.contains('s');
    let mut output = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    let mut in_class = false;
    while let Some(current) = chars.next() {
        if current == '\\' {
            if let Some(code) = chars.next() {
                let replacement = match (in_class, code) {
                    (true, 'd') => Some("0-9".to_string()),
                    (true, 'D') => Some(r"\x{0}-\x{2F}\x{3A}-\x{10FFFF}".to_string()),
                    (true, 'w') => Some("A-Za-z0-9_".to_string()),
                    (true, 'W') => Some(
                        r"\x{0}-\x{2F}\x{3A}-\x{40}\x{5B}-\x{5E}\x{60}\x{7B}-\x{10FFFF}"
                            .to_string(),
                    ),
                    (true, 's') => Some(PORTABLE_SPACES.to_string()),
                    (true, 'S') => Some(PORTABLE_NOT_SPACES.to_string()),
                    (false, 'd') => Some("[0-9]".to_string()),
                    (false, 'D') => Some("[^0-9]".to_string()),
                    (false, 'w') => Some("(?-i:[A-Za-z0-9_])".to_string()),
                    (false, 'W') => Some("(?-i:[^A-Za-z0-9_])".to_string()),
                    (false, 's') => Some(format!("[{PORTABLE_SPACES}]")),
                    (false, 'S') => Some(format!("[^{PORTABLE_SPACES}]")),
                    _ => None,
                };
                if let Some(value) = replacement {
                    output.push_str(&value);
                } else {
                    output.push('\\');
                    output.push(code);
                }
            } else {
                output.push('\\');
            }
            continue;
        }
        if current == '[' && !in_class {
            in_class = true;
        } else if current == ']' && in_class {
            in_class = false;
        } else if current == '.' && !in_class && !dot_all {
            output.push_str(r"[^\n\r\x{2028}\x{2029}]");
            continue;
        }
        output.push(current);
    }
    output
}

static ISO_DATE_REGEX: OnceLock<Regex> = OnceLock::new();

fn iso_date_regex() -> &'static Regex {
    ISO_DATE_REGEX.get_or_init(|| {
        Regex::new(r"\A[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(?:\.[0-9]{1,9})?(?:Z|[+-][0-9]{2}:[0-9]{2})\z")
            .expect("valid ISO date regex")
    })
}

/// Milliseconds since the epoch of a portable timestamp, as `before` and
/// `after` read one, such as `2026-01-31T09:00:00Z`, or `None` for a string that is not one.
pub fn get_portable_timestamp(value: &str) -> Option<i64> {
    parse_date(value).map(|date| date.timestamp_millis())
}

/// A date as `before` and `after` read one: a date alone, such as `2026-12-24`,
/// is midnight UTC of that day.
fn parse_condition_date(value: &str) -> Option<DateTime<FixedOffset>> {
    if value.len() == 10 {
        parse_date(&format!("{value}T00:00:00Z"))
    } else {
        parse_date(value)
    }
}

fn parse_date(value: &str) -> Option<DateTime<FixedOffset>> {
    if !iso_date_regex().is_match(value) {
        return None;
    }
    if &value[..4] == "0000" {
        return None;
    }
    if &value[11..13] > "23" || &value[14..16] > "59" || &value[17..19] > "59" {
        return None;
    }
    if !value.ends_with('Z') {
        let hour = value[value.len() - 5..value.len() - 3].parse::<u8>().ok()?;
        let minute = value[value.len() - 2..].parse::<u8>().ok()?;
        if hour > 14 || minute > 59 || (hour == 14 && minute != 0) {
            return None;
        }
    }
    normalized_date(DateTime::parse_from_rfc3339(value).ok()?)
}

fn normalized_date(parsed: DateTime<FixedOffset>) -> Option<DateTime<FixedOffset>> {
    let utc = parsed.naive_utc();
    if !(1..=9999).contains(&parsed.year())
        || !(1..=9999).contains(&utc.year())
        || parsed.offset().local_minus_utc().abs() > 14 * 3600
        || parsed.nanosecond() >= 1_000_000_000
    {
        return None;
    }
    parsed.with_nanosecond((parsed.nanosecond() / 1_000_000) * 1_000_000)
}

fn primitive(value: &AttributeValue) -> Option<JsonValue> {
    match value {
        AttributeValue::String(value) => Some(JsonValue::String(value.clone())),
        AttributeValue::Integer(value) => Some(JsonValue::Number((*value).into())),
        AttributeValue::Double(value) => {
            serde_json::Number::from_f64(*value).map(JsonValue::Number)
        }
        AttributeValue::Boolean(value) => Some(JsonValue::Bool(*value)),
        AttributeValue::Null => Some(JsonValue::Null),
        _ => None,
    }
}

fn js_equals(left: &AttributeValue, right: &JsonValue) -> bool {
    match (left, right) {
        (AttributeValue::Integer(left), JsonValue::Number(right)) => {
            right.as_i64() == Some(*left) || right.as_f64() == Some(*left as f64)
        }
        (AttributeValue::Double(left), JsonValue::Number(right)) => right.as_f64() == Some(*left),
        _ => primitive(left).as_ref() == Some(right),
    }
}

/// The other side of a comparison: a literal `value` as the datafile writes it,
/// or what a `valueFrom` read. Both compare through one operator table.
pub(crate) trait Operand: Sized {
    /// A literal keeps the answers comparisons with one gave before `valueFrom`,
    /// where a read answers as JavaScript does. They differ only for a literal
    /// lint refuses: `notIn` with a value that is not a list, and `includes` or
    /// `notIncludes` with a list or an object.
    const LITERAL: bool;
    fn text(&self) -> Option<&str>;
    fn number(&self) -> Option<f64>;
    fn list(&self) -> Option<&[Self]>;
    /// Null, text, a number or a boolean, which membership compares.
    fn scalar(&self) -> bool;
    fn date(&self) -> Option<DateTime<FixedOffset>>;
    /// Strict equality with what the left side read.
    fn equals(&self, left: &AttributeValue) -> bool;
}

impl Operand for JsonValue {
    const LITERAL: bool = true;

    fn text(&self) -> Option<&str> {
        self.as_str()
    }

    fn number(&self) -> Option<f64> {
        self.as_f64()
    }

    fn list(&self) -> Option<&[Self]> {
        self.as_array().map(Vec::as_slice)
    }

    fn scalar(&self) -> bool {
        !self.is_array() && !self.is_object()
    }

    fn date(&self) -> Option<DateTime<FixedOffset>> {
        self.as_str().and_then(parse_condition_date)
    }

    fn equals(&self, left: &AttributeValue) -> bool {
        js_equals(left, self)
    }
}

impl Operand for AttributeValue {
    const LITERAL: bool = false;

    fn text(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    fn number(&self) -> Option<f64> {
        match self {
            Self::Integer(value) => Some(*value as f64),
            Self::Double(value) => Some(*value),
            _ => None,
        }
    }

    fn list(&self) -> Option<&[Self]> {
        match self {
            Self::Array(values) => Some(values),
            _ => None,
        }
    }

    fn scalar(&self) -> bool {
        matches!(
            self,
            Self::String(_) | Self::Integer(_) | Self::Double(_) | Self::Boolean(_) | Self::Null
        )
    }

    fn date(&self) -> Option<DateTime<FixedOffset>> {
        match self {
            Self::Date(date) => normalized_date(*date),
            Self::String(value) => parse_condition_date(value),
            _ => None,
        }
    }

    fn equals(&self, left: &AttributeValue) -> bool {
        match (left, self) {
            // Numbers compare as doubles, as JavaScript reads them.
            (
                AttributeValue::Integer(_) | AttributeValue::Double(_),
                Self::Integer(_) | Self::Double(_),
            ) => left.number() == self.number(),
            (AttributeValue::String(left), Self::String(right)) => left == right,
            (AttributeValue::Boolean(left), Self::Boolean(right)) => left == right,
            (AttributeValue::Null, Self::Null) => true,
            // Dates, lists and objects compare by reference in JavaScript, so two reads never do.
            _ => false,
        }
    }
}

#[cfg(test)]
pub(crate) fn condition_is_matched(
    condition: &crate::types::PlainCondition,
    context: &Context,
    get_regex: &RegexGetter<'_>,
) -> Result<bool, String> {
    value_is_matched(
        context_value(context, &condition.attribute),
        &condition.operator,
        condition.value.as_ref(),
        condition.regex_flags.as_deref(),
        get_regex,
    )
}

/// Compares what a comparison's left side read, `None` when it read nothing,
/// with its other side, `None` when it has no `value`.
pub(crate) fn value_is_matched<R: Operand>(
    context_value: Option<&AttributeValue>,
    operator: &Operator,
    value: Option<&R>,
    regex_flags: Option<&str>,
    get_regex: &RegexGetter<'_>,
) -> Result<bool, String> {
    if matches!(operator, Operator::Empty | Operator::NotEmpty) {
        let is_empty = match context_value {
            Some(AttributeValue::String(value)) => Some(value.is_empty()),
            Some(AttributeValue::Array(value)) => Some(value.is_empty()),
            Some(AttributeValue::Object(value)) => Some(value.is_empty()),
            _ => None,
        };
        return Ok(match (operator, is_empty) {
            (Operator::Empty, Some(is_empty)) => is_empty,
            (Operator::NotEmpty, Some(is_empty)) => !is_empty,
            _ => false,
        });
    }
    let Some(value) = value else {
        return Ok(match operator {
            Operator::Exists => context_value.is_some(),
            Operator::NotExists => context_value.is_none(),
            Operator::IsNull => matches!(context_value, Some(AttributeValue::Null)),
            Operator::NotNull => {
                matches!(context_value, Some(value) if !matches!(value, AttributeValue::Null))
            }
            _ => false,
        });
    };

    let result = match operator {
        Operator::Equals => context_value.map(|v| value.equals(v)).unwrap_or(false),
        Operator::NotEquals => context_value.map(|v| !value.equals(v)).unwrap_or(true),
        Operator::Before | Operator::After => {
            let left = context_value.and_then(|v| match v {
                AttributeValue::Date(date) => normalized_date(*date),
                AttributeValue::String(value) => parse_condition_date(value),
                _ => None,
            });
            match (left, value.date()) {
                (Some(left), Some(right)) => {
                    if matches!(*operator, Operator::Before) {
                        left < right
                    } else {
                        left > right
                    }
                }
                _ => false,
            }
        }
        Operator::In | Operator::NotIn => {
            let Some(context_value) = context_value else {
                return Ok(false);
            };
            if !matches!(
                context_value,
                AttributeValue::String(_)
                    | AttributeValue::Integer(_)
                    | AttributeValue::Double(_)
                    | AttributeValue::Null
            ) {
                return Ok(false);
            }
            let matches = match value.list() {
                Some(values) => values.iter().any(|item| item.equals(context_value)),
                None if R::LITERAL => false,
                None => return Ok(false),
            };
            if matches!(*operator, Operator::In) {
                matches
            } else {
                !matches
            }
        }
        Operator::Contains
        | Operator::NotContains
        | Operator::StartsWith
        | Operator::EndsWith
        | Operator::Matches
        | Operator::NotMatches
        | Operator::SemverEquals
        | Operator::SemverNotEquals
        | Operator::SemverGreaterThan
        | Operator::SemverGreaterThanOrEquals
        | Operator::SemverLessThan
        | Operator::SemverLessThanOrEquals => {
            let (left, right) = match (context_value, value.text()) {
                (Some(AttributeValue::String(left)), Some(right)) => (left, right),
                _ => return Ok(false),
            };
            match operator {
                Operator::Contains => left.contains(right),
                Operator::NotContains => !left.contains(right),
                Operator::StartsWith => left.starts_with(right),
                Operator::EndsWith => left.ends_with(right),
                Operator::Matches | Operator::NotMatches => {
                    let regex = get_regex(right, regex_flags.unwrap_or(""))?;
                    let matches = regex.is_match(left);
                    if matches!(*operator, Operator::Matches) {
                        matches
                    } else {
                        !matches
                    }
                }
                Operator::SemverEquals
                | Operator::SemverNotEquals
                | Operator::SemverGreaterThan
                | Operator::SemverGreaterThanOrEquals
                | Operator::SemverLessThan
                | Operator::SemverLessThanOrEquals => {
                    let ordering = compare_versions(left, right)?;
                    match operator {
                        Operator::SemverEquals => ordering == Ordering::Equal,
                        Operator::SemverNotEquals => ordering != Ordering::Equal,
                        Operator::SemverGreaterThan => ordering == Ordering::Greater,
                        Operator::SemverGreaterThanOrEquals => ordering != Ordering::Less,
                        Operator::SemverLessThan => ordering == Ordering::Less,
                        Operator::SemverLessThanOrEquals => ordering != Ordering::Greater,
                        _ => false,
                    }
                }
                _ => false,
            }
        }
        Operator::GreaterThan
        | Operator::GreaterThanOrEquals
        | Operator::LessThan
        | Operator::LessThanOrEquals => {
            let (left, right) = match (context_value, value.number()) {
                (Some(AttributeValue::Integer(left)), Some(right)) => (*left as f64, right),
                (Some(AttributeValue::Double(left)), Some(right)) => (*left, right),
                _ => return Ok(false),
            };
            match operator {
                Operator::GreaterThan => left > right,
                Operator::GreaterThanOrEquals => left >= right,
                Operator::LessThan => left < right,
                Operator::LessThanOrEquals => left <= right,
                _ => false,
            }
        }
        Operator::Exists => context_value.is_some(),
        Operator::NotExists => context_value.is_none(),
        Operator::IsNull => matches!(context_value, Some(AttributeValue::Null)),
        Operator::NotNull => {
            matches!(context_value, Some(value) if !matches!(value, AttributeValue::Null))
        }
        Operator::Empty | Operator::NotEmpty => unreachable!(),
        Operator::Includes | Operator::NotIncludes => {
            let Some(AttributeValue::Array(values)) = context_value else {
                return Ok(false);
            };
            if !R::LITERAL && !value.scalar() {
                return Ok(false);
            }
            let matches = values.iter().any(|item| value.equals(item));
            if matches!(*operator, Operator::Includes) {
                matches
            } else {
                !matches
            }
        }
        Operator::IncludesAny | Operator::NotIncludesAny => {
            let (Some(AttributeValue::Array(actual)), Some(candidates)) =
                (context_value, value.list())
            else {
                return Ok(false);
            };
            if !candidates.iter().all(Operand::scalar) {
                return Ok(false);
            }
            let found = candidates
                .iter()
                .any(|candidate| actual.iter().any(|item| candidate.equals(item)));
            if matches!(operator, Operator::IncludesAny) {
                found
            } else {
                !found
            }
        }
        Operator::Unknown(_) => false,
    };
    Ok(result)
}

/// Compares two reads, the left side and what `valueFrom` read, with one safe
/// rule for a missing side: nothing matches a missing left side, and with only
/// the other side missing each negative operator matches, as the complement of
/// its positive one. Patterns never read their pattern, and operators that take
/// no value never compare with a read.
pub(crate) fn reads_are_matched(
    left: Option<&AttributeValue>,
    other: Option<&AttributeValue>,
    operator: &Operator,
) -> Result<bool, String> {
    let Some(left) = left else {
        return Ok(false);
    };
    if matches!(
        operator,
        Operator::Matches
            | Operator::NotMatches
            | Operator::Exists
            | Operator::NotExists
            | Operator::IsNull
            | Operator::NotNull
            | Operator::Empty
            | Operator::NotEmpty
    ) {
        return Ok(false);
    }
    let Some(other) = other else {
        return Ok(matches!(
            operator,
            Operator::NotEquals
                | Operator::NotIn
                | Operator::NotIncludes
                | Operator::NotIncludesAny
                | Operator::NotContains
                | Operator::SemverNotEquals
        ));
    };
    // Patterns returned above, so no regular expression is ever asked for here.
    value_is_matched(Some(left), operator, Some(other), None, &|_, _| {
        Err("A pattern is never read from a value".into())
    })
}

#[cfg(test)]
pub(crate) fn parse_condition(value: &JsonValue) -> Result<Condition, String> {
    if let JsonValue::String(value) = value {
        if value == "*" {
            return Ok(Condition::String(value.clone()));
        }
        let decoded: JsonValue = serde_json::from_str(value).map_err(|e| e.to_string())?;
        return serde_json::from_value(decoded).map_err(|e| e.to_string());
    }
    Condition::deserialize(value).map_err(|e| e.to_string())
}

#[cfg(test)]
pub(crate) fn parse_segments(value: &JsonValue) -> Result<Cow<'_, JsonValue>, String> {
    if let JsonValue::String(encoded) = value {
        if encoded.starts_with('{') || encoded.starts_with('[') {
            return serde_json::from_str(encoded)
                .map(Cow::Owned)
                .map_err(|e| e.to_string());
        }
    }
    Ok(Cow::Borrowed(value))
}

#[cfg(test)]
pub(crate) fn all_segments_are_matched(
    value: &JsonValue,
    match_segment: &dyn Fn(&str) -> bool,
) -> bool {
    let value = match parse_segments(value) {
        Ok(value) => value,
        Err(_) => return false,
    };
    if value.as_str() == Some("*") {
        return true;
    }
    if let Some(key) = value.as_str() {
        return match_segment(key);
    }
    if let Some(values) = value.as_array() {
        return values
            .iter()
            .all(|item| all_segments_are_matched(item, match_segment));
    }
    if let Some(object) = value.as_object() {
        if let Some(values) = object.get("and").and_then(JsonValue::as_array) {
            return values
                .iter()
                .all(|item| all_segments_are_matched(item, match_segment));
        }
        if let Some(values) = object.get("or").and_then(JsonValue::as_array) {
            return values
                .iter()
                .any(|item| all_segments_are_matched(item, match_segment));
        }
        if let Some(values) = object.get("not").and_then(JsonValue::as_array) {
            return !values.is_empty()
                && !values
                    .iter()
                    .all(|item| all_segments_are_matched(item, match_segment));
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    #[test]
    fn parsed_conditions_and_failures_are_shared_but_results_are_not() {
        let cache = ConditionCache::default();
        let source =
            json!({"attribute": "country", "operator": "equals", "value": "nl"}).to_string();
        assert!(Arc::ptr_eq(&cache.get(&source), &cache.get(&source)));
        assert!(Arc::ptr_eq(&cache.get("bad JSON"), &cache.get("bad JSON")));
        let regex = |_: &str, _: &str| unreachable!();
        let errors = Mutex::new(Vec::new());
        let report = |d: Diagnostic| {
            // Read the cache again to catch a lock held across a callback.
            assert!(cache.get("bad JSON").is_err());
            errors.lock().unwrap().push(d);
        };
        for _ in 0..3 {
            for (country, expected) in [("nl", true), ("de", false)] {
                let context = [("country".to_string(), country.into())]
                    .into_iter()
                    .collect();
                assert_eq!(
                    cache.matches(&json!(source), &context, &regex, &report),
                    expected
                );
            }
            assert!(!cache.matches(&json!("bad JSON"), &Context::new(), &regex, &report));
        }
        assert_eq!(errors.lock().unwrap().len(), 3);
        assert_eq!(cache.parsed.read().unwrap().len(), 2);
    }

    #[test]
    fn nested_typed_and_stringified_conditions_keep_short_circuit_semantics() {
        let cache = ConditionCache::default();
        let context = [("country".to_string(), "nl".into())].into_iter().collect();
        let regex = |_: &str, _: &str| unreachable!();
        let report = |_: Diagnostic| panic!("unreachable expressions must not be evaluated");
        let leaf = json!({"attribute": "country", "operator": "equals", "value": "nl"});
        let expr = json!({"and": [leaf.to_string(), {"or": ["*", "bad JSON"]}, {"not": [leaf, {"not": ["*"]}]}]});
        for value in [expr.clone(), json!(expr.to_string())] {
            assert!(cache.matches(&value, &context, &regex, &report));
        }
        assert!(!cache.matches(&json!({"not": []}), &context, &regex, &report));
    }

    #[test]
    fn segment_trees_borrow_plain_values_and_decode_only_strings() {
        let plain = json!({"and": ["a", {"or": ["b", "c"]}]});
        assert!(matches!(parse_segments(&plain).unwrap(), Cow::Borrowed(_)));
        let encoded = json!(plain.to_string());
        assert!(matches!(parse_segments(&encoded).unwrap(), Cow::Owned(_)));
        for value in [&plain, &encoded] {
            assert!(all_segments_are_matched(value, &|key| key == "a" || key == "c"));
            assert!(!all_segments_are_matched(value, &|_| false));
        }
    }

    #[test]
    fn host_dates_floor_pre_epoch_milliseconds_and_bound_offsets() {
        let host = DateTime::parse_from_rfc3339("1969-12-31T23:59:59.9995Z").unwrap();
        let parsed = normalized_date(host).unwrap();
        assert_eq!(parsed.timestamp_millis(), -1);
        assert_eq!(parsed.nanosecond(), 999_000_000);
        let wide = DateTime::parse_from_rfc3339("2024-01-01T15:00:00+15:00").unwrap();
        assert!(normalized_date(wide).is_none());
        assert!(parse_date("2024-01-01T15:00:00+15:00").is_none());
    }

    #[test]
    fn native_timestamp_comparisons_and_bounds() {
        let cache = ConditionCache::default();
        let regex = |_: &str, _: &str| unreachable!();
        let report = |_: Diagnostic| panic!("dates must not produce diagnostics");
        let matches = |actual: AttributeValue, op: &str, expected: &str| {
            let context = [("date".to_string(), actual)].into_iter().collect();
            cache.matches(
                &json!({"attribute": "date", "operator": op, "value": expected}),
                &context,
                &regex,
                &report,
            )
        };
        for stamp in ["2026-01-01T00:00:00Z", "1969-12-31T23:59:59.999Z"] {
            let boundary = DateTime::parse_from_rfc3339(stamp).unwrap();
            for seconds in [-50400, 0, 50400] {
                let host = (boundary + chrono::Duration::nanoseconds(999_999))
                    .with_timezone(&FixedOffset::east_opt(seconds).unwrap());
                for op in ["before", "after"] {
                    assert!(!matches(AttributeValue::Date(host), op, stamp));
                    assert_eq!(
                        matches(
                            AttributeValue::Date(host),
                            op,
                            &(boundary + chrono::Duration::milliseconds(1)).to_rfc3339()
                        ),
                        op == "before"
                    );
                    assert_eq!(
                        matches(
                            AttributeValue::Date(host),
                            op,
                            &(boundary - chrono::Duration::milliseconds(1)).to_rfc3339()
                        ),
                        op == "after"
                    );
                }
            }
        }
        for (stamp, op) in [
            ("0001-01-01T00:00:00Z", "before"),
            ("9999-12-31T23:59:59.999999999Z", "after"),
        ] {
            assert!(matches(
                AttributeValue::Date(DateTime::parse_from_rfc3339(stamp).unwrap()),
                op,
                "2026-01-01T00:00:00Z"
            ));
        }
        for stamp in [
            "0000-12-31T23:00:00-01:00",
            "0001-01-01T00:00:00+01:00",
            "9999-12-31T23:59:59-01:00",
            "2026-01-01T00:00:00+14:01",
            "2026-01-01T00:00:00-15:00",
            "2016-12-31T23:59:60Z",
        ] {
            let host = DateTime::parse_from_rfc3339(stamp).unwrap();
            for op in ["before", "after"] {
                assert!(!matches(
                    AttributeValue::Date(host),
                    op,
                    "2026-01-01T00:00:00Z"
                ));
                assert!(!matches(
                    AttributeValue::Date(
                        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap()
                    ),
                    op,
                    stamp
                ));
            }
        }
        let utc_valid_local_invalid = DateTime::parse_from_rfc3339("9999-12-31T23:59:59Z")
            .unwrap()
            .with_timezone(&FixedOffset::east_opt(3600).unwrap());
        for op in ["before", "after"] {
            assert!(!matches(
                AttributeValue::Date(utc_valid_local_invalid),
                op,
                "2026-01-01T00:00:00Z"
            ));
            for actual in [
                AttributeValue::Null,
                AttributeValue::Integer(1767225600000),
                AttributeValue::String("2026-01-01".into()),
                AttributeValue::String("2026-01-01T00:00:00".into()),
            ] {
                assert!(!matches(actual, op, "2026-01-01T00:00:00Z"));
            }
        }
    }

    #[test]
    fn literals_keep_todays_answers_where_reads_answer_as_javascript_does() {
        let regex = |_: &str, _: &str| unreachable!();
        let text = AttributeValue::String("nl".into());
        let list = AttributeValue::Array(vec![AttributeValue::String("nl".into())]);
        // A literal lint refuses keeps the answer it had before valueFrom, which
        // differs from JavaScript's false. A read answers as JavaScript does.
        for (left, operator, literal, read) in [
            (
                &text,
                Operator::NotIn,
                json!("de"),
                AttributeValue::String("de".into()),
            ),
            (
                &list,
                Operator::NotIncludes,
                json!(["de"]),
                AttributeValue::Array(vec![]),
            ),
            (
                &list,
                Operator::NotIncludes,
                json!({"a": 1}),
                AttributeValue::Object(HashMap::new()),
            ),
        ] {
            let today = value_is_matched(Some(left), &operator, Some(&literal), None, &regex);
            assert_eq!(today, Ok(true), "{operator:?} {literal}");
            let read = value_is_matched(Some(left), &operator, Some(&read), None, &regex);
            assert_eq!(read, Ok(false), "{operator:?} {literal}");
        }
        // Two reads compare numbers as doubles, and dates, lists and objects never equal.
        let big = AttributeValue::Integer(9_007_199_254_740_993);
        let near = AttributeValue::Integer(9_007_199_254_740_992);
        assert_eq!(
            reads_are_matched(Some(&big), Some(&near), &Operator::Equals),
            Ok(true)
        );
        assert_eq!(
            reads_are_matched(Some(&list), Some(&list), &Operator::Equals),
            Ok(false)
        );
        // A missing side follows the safe rule, and patterns and checks of presence never read.
        assert_eq!(
            reads_are_matched(None, Some(&text), &Operator::NotEquals),
            Ok(false)
        );
        assert_eq!(
            reads_are_matched(Some(&text), None, &Operator::NotEquals),
            Ok(true)
        );
        assert_eq!(
            reads_are_matched(Some(&text), None, &Operator::Equals),
            Ok(false)
        );
        for operator in [
            Operator::Matches,
            Operator::NotMatches,
            Operator::Exists,
            Operator::NotEmpty,
        ] {
            assert_eq!(
                reads_are_matched(Some(&text), Some(&text), &operator),
                Ok(false)
            );
        }
    }

    #[test]
    fn string_dates_truncate_up_to_nine_fractional_digits() {
        for digits in ["1239", "123999", "1239999", "123999999"] {
            let date = parse_date(&format!("2024-01-01T00:00:00.{digits}Z")).unwrap();
            assert_eq!(date.nanosecond(), 123_000_000);
        }
        assert!(parse_date("2024-01-01T00:00:00.1239999999Z").is_none());
        let before_epoch = parse_date("1969-12-31T23:59:59.999999999Z").unwrap();
        assert_eq!(before_epoch.timestamp_millis(), -1);
        assert_eq!(before_epoch.nanosecond(), 999_000_000);
    }
}
