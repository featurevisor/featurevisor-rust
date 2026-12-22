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
                // A key in quotes in brackets is that key, whatever it holds.
                if let Some((quoted, after)) = read_quoted(&rest[1..]) {
                    steps.push(Step::Key(quoted));
                    rest = after;
                    continue;
                }
                let (inside, after) = match rest[1..].find(']') {
                    Some(finish) => (&rest[1..=finish], &rest[finish + 2..]),
                    None => (&rest[1..], ""),
                };
                steps.push(if inside.is_empty() {
                    Step::Items
                } else {
                    // Classified before the quotes come off, so ["0"] stays the key 0. One quote of
                    // either kind goes at each end.
                    let unquoted = inside.strip_prefix(['"', '\'']).unwrap_or(inside);
                    let unquoted = unquoted.strip_suffix(['"', '\'']).unwrap_or(unquoted);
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

/// The text of a key quoted in brackets, from the quote at the start of `text`, and what follows
/// the bracket after it, or none where no bracket follows the closing quote. A backslash escapes
/// the next character, and double quotes read as JSON reads them.
fn read_quoted(text: &str) -> Option<(String, &str)> {
    let quote = text
        .chars()
        .next()
        .filter(|quote| matches!(quote, '"' | '\''))?;
    let mut chars = text.char_indices().skip(1);
    while let Some((index, character)) = chars.next() {
        if character == '\\' {
            chars.next();
            continue;
        }
        if character != quote {
            continue;
        }
        let after = text[index + 1..].strip_prefix(']')?;
        let inside = &text[1..index];
        let mut key = String::new();
        let mut escaped = inside.chars();
        while let Some(character) = escaped.next() {
            if character == '\\' {
                if let Some(next) = escaped.next() {
                    key.push(next);
                }
            } else {
                key.push(character);
            }
        }
        if quote == '"' {
            if let Ok(decoded) = serde_json::from_str::<String>(&format!("\"{inside}\"")) {
                key = decoded;
            }
        }
        return Some((key, after));
    }
    None
}

/// Whether a path reads a key as that one key, so `2fa` does and `2`, `*` and `a.b` do not.
pub(crate) fn reads_as_key(key: &str) -> bool {
    !key.is_empty() && key != "*" && index_of(key).is_none() && !key.contains(['.', '[', ']'])
}

/// A path with a key after it: by a dot, or quoted in brackets where a path would read the key otherwise.
pub(crate) fn join_key(at: &str, key: &str) -> String {
    if !reads_as_key(key) {
        return format!("{at}[{}]", serde_json::Value::from(key));
    }
    if at.is_empty() {
        key.to_string()
    } else {
        format!("{at}.{key}")
    }
}

/// A path as a handle writes it, the one writer of paths: keys by dots, each quoted in brackets
/// where a path would read it otherwise, such as `labels["member.joined"]`, indexes by dots, `[]`
/// for every item and `*` for every value.
pub(crate) fn format(steps: &[Step]) -> String {
    let mut text = String::new();
    for step in steps {
        match step {
            Step::Key(key) => text = join_key(&text, key),
            Step::Index(index) => {
                if text.is_empty() {
                    text = index.to_string();
                } else {
                    text = format!("{text}.{index}");
                }
            }
            Step::Items => text.push_str("[]"),
            Step::Values => {
                if text.is_empty() {
                    text = "*".to_string();
                } else {
                    text.push_str(".*");
                }
            }
        }
    }
    text
}

/// An issue's path as a field name, the names forms give their inputs: indexes by dots, and keys
/// as `format` writes them.
pub(crate) fn format_parts(path: &[PathPart]) -> String {
    let mut text = String::new();
    for part in path {
        match part {
            PathPart::Index(index) if text.is_empty() => text = index.to_string(),
            PathPart::Index(index) => text = format!("{text}.{index}"),
            PathPart::Key(key) => text = join_key(&text, key),
        }
    }
    text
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

/// The most steps a field's path or a form's name can have, so what a request names costs no more.
pub(crate) const MAX_PATH_STEPS: usize = 256;

/// Paths by their parts, so whether any sits at or inside one is asked without looking at each.
#[derive(Default)]
pub(crate) struct PathTree {
    found: bool,
    inside: std::collections::HashMap<PathPart, PathTree>,
}

impl PathTree {
    pub(crate) fn add(&mut self, path: &[PathPart]) {
        let mut at = self;
        for part in path {
            at = at.inside.entry(part.clone()).or_default();
        }
        at.found = true;
    }

    /// Whether a path added sits at or inside this one.
    pub(crate) fn reaches(&self, path: &[PathPart]) -> bool {
        let mut at = self;
        for part in path {
            let Some(next) = at.inside.get(part) else {
                return false;
            };
            at = next;
        }
        at.found || !at.inside.is_empty()
    }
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
