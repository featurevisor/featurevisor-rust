//! Issues and what validating finds.

use crate::paths::PathPart;
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fmt;

/// One problem with a value, with what an application needs to word it.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[non_exhaustive]
pub struct SchemaIssue {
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

impl SchemaIssue {
    /// An issue of your own, such as `That email is registered` from a unique index, to
    /// [`order_issues`](crate::order_issues) and [`flatten_issues`] with the ones validating found.
    /// Its schema is empty and its params are too.
    pub fn new(
        path: impl IntoIterator<Item = impl Into<PathPart>>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            message: message.into(),
            path: path.into_iter().map(Into::into).collect(),
            code: code.into(),
            params: Map::new(),
            schema: String::new(),
            mutation: None,
        }
    }

    /// The path as a field name with dots, such as `items.0.name`.
    pub fn field(&self) -> String {
        self.path
            .iter()
            .map(PathPart::to_string)
            .collect::<Vec<_>>()
            .join(".")
    }
}

impl fmt::Display for SchemaIssue {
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
    /// The messages of any list of issues, by field.
    fn of(issues: &[SchemaIssue]) -> Self {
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

/// The messages of any list of issues by field, such as those validating found with your own,
/// in the shape of Zod's flattenError.
pub fn flatten_issues(issues: &[SchemaIssue]) -> FlattenedIssues {
    FlattenedIssues::of(issues)
}

/// The codes of the issues validating reports, as strings on the wire. Your own issues may use others.
pub struct IssueCode;

impl IssueCode {
    /// Every code validating reports.
    pub const ALL: [&'static str; 21] = [
        Self::TYPE,
        Self::CONST,
        Self::ENUM,
        Self::MINIMUM,
        Self::MAXIMUM,
        Self::EXCLUSIVE_MINIMUM,
        Self::EXCLUSIVE_MAXIMUM,
        Self::MULTIPLE_OF,
        Self::MIN_LENGTH,
        Self::MAX_LENGTH,
        Self::PATTERN,
        Self::FORMAT,
        Self::MIN_ITEMS,
        Self::MAX_ITEMS,
        Self::UNIQUE_ITEMS,
        Self::REQUIRED,
        Self::ADDITIONAL_PROPERTIES,
        Self::ONE_OF,
        Self::REFINE,
        Self::REFINE_ERROR,
        Self::SCHEMA_NOT_FOUND,
    ];

    /// The value's type is not the one the schema says.
    pub const TYPE: &'static str = "type";
    /// The value is not the schema's `const`.
    pub const CONST: &'static str = "const";
    /// The value is none of the schema's `enum`.
    pub const ENUM: &'static str = "enum";
    /// The number is under `minimum`.
    pub const MINIMUM: &'static str = "minimum";
    /// The number is over `maximum`.
    pub const MAXIMUM: &'static str = "maximum";
    /// The number is not over `exclusiveMinimum`.
    pub const EXCLUSIVE_MINIMUM: &'static str = "exclusiveMinimum";
    /// The number is not under `exclusiveMaximum`.
    pub const EXCLUSIVE_MAXIMUM: &'static str = "exclusiveMaximum";
    /// The number is not a multiple of `multipleOf`.
    pub const MULTIPLE_OF: &'static str = "multipleOf";
    /// The text is shorter than `minLength`.
    pub const MIN_LENGTH: &'static str = "minLength";
    /// The text is longer than `maxLength`.
    pub const MAX_LENGTH: &'static str = "maxLength";
    /// The text does not match `pattern`.
    pub const PATTERN: &'static str = "pattern";
    /// The text is not in the `format`.
    pub const FORMAT: &'static str = "format";
    /// The list has fewer items than `minItems`.
    pub const MIN_ITEMS: &'static str = "minItems";
    /// The list has more items than `maxItems`.
    pub const MAX_ITEMS: &'static str = "maxItems";
    /// The list repeats an item, under `uniqueItems`.
    pub const UNIQUE_ITEMS: &'static str = "uniqueItems";
    /// The object lacks a required key.
    pub const REQUIRED: &'static str = "required";
    /// The object has a key the schema does not allow.
    pub const ADDITIONAL_PROPERTIES: &'static str = "additionalProperties";
    /// The value matches none of the `oneOf` branches, or more than one.
    pub const ONE_OF: &'static str = "oneOf";
    /// A check in code failed.
    pub const REFINE: &'static str = "refine";
    /// A check in code, a search or a lookup returned an error.
    pub const REFINE_ERROR: &'static str = "refineError";
    /// The datafile has no schema by that key.
    pub const SCHEMA_NOT_FOUND: &'static str = "schemaNotFound";
}

/// What a field renders as, the values [`SchemaHandle::render_as`](crate::SchemaHandle::render_as) answers.
pub struct RenderAs;

impl RenderAs {
    /// Every kind a field renders as.
    pub const ALL: [&'static str; 10] = [
        Self::TEXT,
        Self::DATE,
        Self::DATE_TIME,
        Self::VERSION,
        Self::NUMBER,
        Self::BOOLEAN,
        Self::SELECT,
        Self::MULTISELECT,
        Self::OBJECT,
        Self::LIST,
    ];

    /// A text input.
    pub const TEXT: &'static str = "text";
    /// A date input.
    pub const DATE: &'static str = "date";
    /// A date and time input.
    pub const DATE_TIME: &'static str = "date-time";
    /// A version input.
    pub const VERSION: &'static str = "version";
    /// A number input.
    pub const NUMBER: &'static str = "number";
    /// A checkbox or a switch.
    pub const BOOLEAN: &'static str = "boolean";
    /// One choice of several.
    pub const SELECT: &'static str = "select";
    /// Several choices of several.
    pub const MULTISELECT: &'static str = "multiselect";
    /// A group of fields.
    pub const OBJECT: &'static str = "object";
    /// A list of rows.
    pub const LIST: &'static str = "list";
}

/// What validating a value found: its issues, none when it passes.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct SchemaResult {
    /// The issues found, in the order the rules and checks reported them.
    pub issues: Vec<SchemaIssue>,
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

impl SchemaResult {
    pub(crate) fn new(issues: Vec<SchemaIssue>, read: Read) -> Self {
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
    pub fn flattened(&self) -> FlattenedIssues {
        FlattenedIssues::of(&self.issues)
    }
}

/// A value that failed its schema, with the issues found.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct SchemaError {
    /// The schema's key.
    pub schema: String,
    /// The issues found.
    pub issues: Vec<SchemaIssue>,
}

impl SchemaError {
    /// The issues by field, for showing them next to inputs or in an error response.
    pub fn flattened(&self) -> FlattenedIssues {
        FlattenedIssues::of(&self.issues)
    }
}

impl fmt::Display for SchemaError {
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

impl std::error::Error for SchemaError {}

/// Why [`parse`](crate::SchemaHandle::parse) gave no value: the value failed its schema, or
/// passed it but does not deserialize into the type asked for.
#[derive(Debug)]
#[non_exhaustive]
pub enum ParseError {
    /// The value failed its schema.
    Invalid(SchemaError),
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

impl From<SchemaError> for ParseError {
    fn from(error: SchemaError) -> Self {
        Self::Invalid(error)
    }
}
