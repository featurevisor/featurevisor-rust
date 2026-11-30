//! Field paths as form libraries write them: address.city, items.0.name, items[].name, labels.*.

use serde::Serialize;
use std::fmt;

/// One part of an issue's path: an object's key or an array's index.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(untagged)]
pub enum PathPart {
    /// An object's key.
    Key(String),
    /// An array's index.
    Index(usize),
}

impl fmt::Display for PathPart {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Key(key) => formatter.write_str(key),
            Self::Index(index) => write!(formatter, "{index}"),
        }
    }
}

impl From<&str> for PathPart {
    fn from(key: &str) -> Self {
        Self::Key(key.to_string())
    }
}

impl From<usize> for PathPart {
    fn from(index: usize) -> Self {
        Self::Index(index)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Key(String),
    Index(usize),
    Items,
    Values,
}

impl Step {
    pub(crate) fn part(&self) -> String {
        match self {
            Self::Key(key) => key.clone(),
            Self::Index(index) => index.to_string(),
            Self::Items => "[]".to_string(),
            Self::Values => "*".to_string(),
        }
    }
}

pub(crate) fn index_of(text: &str) -> Option<usize> {
    let valid = !text.is_empty()
        && text.len() <= 9
        && text.bytes().all(|byte| byte.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'));
    valid.then(|| text.parse().ok()).flatten()
}

/// What a token of a path means: every value, an index, or else the key, which is the token without its quotes in brackets.
fn step(text: &str, key: &str) -> Step {
    if text == "*" {
        return Step::Values;
    }
    index_of(text).map_or_else(|| Step::Key(key.to_string()), Step::Index)
}

/// A number after a dot or in brackets is an index, so items.0 and items[0] are the same.
pub(crate) fn parse(path: &str) -> Vec<Step> {
    let mut steps = Vec::new();
    let mut key = String::new();
    let mut rest = path;
    while let Some(character) = rest.chars().next() {
        match character {
            '.' => {
                if !key.is_empty() {
                    steps.push(step(&key, &key));
                }
                key.clear();
                rest = &rest[1..];
            }
            '[' => {
                if !key.is_empty() {
                    steps.push(step(&key, &key));
                }
                key.clear();
                let (inside, after) = match rest[1..].find(']') {
                    Some(finish) => (&rest[1..=finish], &rest[finish + 2..]),
                    None => (&rest[1..], ""),
                };
                steps.push(if inside.is_empty() {
                    Step::Items
                } else {
                    // Classified before the quotes come off, so ["0"] stays the key 0.
                    let unquoted = inside.strip_prefix('"').unwrap_or(inside);
                    let unquoted = unquoted.strip_prefix('\'').unwrap_or(unquoted);
                    let unquoted = unquoted.strip_suffix('"').unwrap_or(unquoted);
                    let unquoted = unquoted.strip_suffix('\'').unwrap_or(unquoted);
                    step(inside, unquoted)
                });
                rest = after;
            }
            _ => {
                key.push(character);
                rest = &rest[character.len_utf8()..];
            }
        }
    }
    if !key.is_empty() {
        steps.push(step(&key, &key));
    }
    steps
}

pub(crate) fn format(steps: &[Step]) -> String {
    steps
        .iter()
        .map(Step::part)
        .collect::<Vec<_>>()
        .join(".")
        .replace(".[]", "[]")
}

/// A field's message path: keys, [] for items and * for an open object's values.
pub(crate) fn message_path(field: &str) -> Vec<String> {
    parse(field)
        .into_iter()
        .map(|step| match step {
            Step::Key(key) => key,
            Step::Values => "*".to_string(),
            _ => "[]".to_string(),
        })
        .collect()
}

pub(crate) fn is_at_or_inside(inner: &[PathPart], outer: &[PathPart]) -> bool {
    inner.len() >= outer.len() && inner.iter().zip(outer).all(|(inner, outer)| inner == outer)
}

pub(crate) fn matches_steps(path: &[PathPart], steps: &[Step]) -> bool {
    path.len() >= steps.len()
        && path.iter().zip(steps).all(|(part, step)| match step {
            Step::Index(index) => part == &PathPart::Index(*index),
            Step::Key(key) => matches!(part, PathPart::Key(own) if own == key),
            _ => true,
        })
}

pub(crate) fn steps_of(path: &[PathPart]) -> Vec<Step> {
    path.iter()
        .map(|part| match part {
            PathPart::Key(key) => Step::Key(key.clone()),
            PathPart::Index(index) => Step::Index(*index),
        })
        .collect()
}
