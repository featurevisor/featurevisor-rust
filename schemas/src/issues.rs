//! Issues and what validating finds.

use crate::paths::PathPart;
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fmt;

/// One problem with a value, with what an application needs to word it.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[non_exhaustive]
pub struct Issue {
    /// The issue worded, such as `Value at "email" is required.`.
    pub message: String,
    /// Where the issue is in the value: keys and indexes.
    pub path: Vec<PathPart>,
    /// What went wrong, such as `required`, `minLength` or `refine`.
    pub code: String,
    /// What the message is filled from, such as `{"minLength": 8, "length": 3}`.
    pub params: Map<String, Value>,
    /// The schema's key.
    pub schema: String,
    /// The key of the mutation that set the rule this issue reports, if one did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mutation: Option<String>,
}

impl Issue {
    /// The path as a field name with dots, such as `items.0.name`.
    pub fn field(&self) -> String {
        self.path
            .iter()
            .map(PathPart::to_string)
            .collect::<Vec<_>>()
            .join(".")
    }
}

impl fmt::Display for Issue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.path.is_empty() {
            write!(formatter, "{}: ", self.field())?;
        }
        write!(formatter, "{} ({})", self.message, self.code)
    }
}

/// Issues' messages grouped by field, in the shape of Zod's flattenError.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct FlattenedIssues {
    /// Messages about the value as a whole.
    pub form_errors: Vec<String>,
    /// Messages by field name, such as `email` or `items.0.name`.
    pub field_errors: BTreeMap<String, Vec<String>>,
}

impl FlattenedIssues {
    fn of(issues: &[Issue]) -> Self {
        let mut flattened = Self::default();
        for issue in issues {
            if issue.path.is_empty() {
                flattened.form_errors.push(issue.message.clone());
            } else {
                flattened
                    .field_errors
                    .entry(issue.field())
                    .or_default()
                    .push(issue.message.clone());
            }
        }
        flattened
    }
}

/// What validating a value found: its issues, none when it passes.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct ValidationResult {
    /// The issues found, in the order the rules and checks reported them.
    pub issues: Vec<Issue>,
    read: Read,
}

/// What judging a value made of it.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum Read {
    /// The value as it was given, which the rules changed nothing in.
    #[default]
    Given,
    /// The value as the rules read it, which is not the one given.
    Changed(serde_json::Value),
    /// A field that is not there.
    Absent,
}

impl ValidationResult {
    pub(crate) fn new(issues: Vec<Issue>, read: Read) -> Self {
        Self { issues, read }
    }

    /// The value as the rules read it, when it has no issues: without what is excluded or blank,
    /// with text trimmed where they say so, and as the variant it says it is. Give it the value
    /// that was validated, which it answers with, never copied, where the rules change nothing.
    /// None when the value has issues, or for a field that is not there.
    pub fn value<'a>(&'a self, given: &'a serde_json::Value) -> Option<&'a serde_json::Value> {
        if !self.is_valid() {
            return None;
        }
        match &self.read {
            Read::Given => Some(given),
            Read::Changed(read) => Some(read),
            Read::Absent => None,
        }
    }

    /// Whether the value passed.
    pub fn is_valid(&self) -> bool {
        self.issues.is_empty()
    }

    /// The issues by field, for showing them next to inputs or in an error response.
    pub fn flatten(&self) -> FlattenedIssues {
        FlattenedIssues::of(&self.issues)
    }
}

/// A value that failed its schema, with the issues found.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ValidationError {
    /// The schema's key.
    pub schema: String,
    /// The issues found.
    pub issues: Vec<Issue>,
}

impl ValidationError {
    /// The issues by field, for showing them next to inputs or in an error response.
    pub fn flatten(&self) -> FlattenedIssues {
        FlattenedIssues::of(&self.issues)
    }
}

impl fmt::Display for ValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = if self.issues.len() == 1 {
            "1 issue".to_string()
        } else {
            format!("{} issues", self.issues.len())
        };
        write!(formatter, "{}: {count}.", self.schema)?;
        if let Some(first) = self.issues.first() {
            write!(formatter, " {}", first.message)?;
        }
        Ok(())
    }
}

impl std::error::Error for ValidationError {}

/// Why [`parse`](crate::SchemaHandle::parse) gave no value: the value failed its schema, or
/// passed it but does not deserialize into the type asked for.
#[derive(Debug)]
#[non_exhaustive]
pub enum ParseError {
    /// The value failed its schema.
    Invalid(ValidationError),
    /// The value passed its schema but is not the type asked for.
    Deserialize(serde_json::Error),
}

impl fmt::Display for ParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(error) => error.fmt(formatter),
            Self::Deserialize(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for ParseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Invalid(error) => Some(error),
            Self::Deserialize(error) => Some(error),
        }
    }
}

impl From<ValidationError> for ParseError {
    fn from(error: ValidationError) -> Self {
        Self::Invalid(error)
    }
}
