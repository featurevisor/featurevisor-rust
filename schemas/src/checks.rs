//! Checks in code: refinements, and choices from the application.

use crate::derived::SchemaOption;
use crate::paths::{self, Step};
use crate::CheckError;
use featurevisor::Context;
use serde_json::{Map, Value};
use std::sync::Arc;

/// What a check in code gets besides the value at its path: the whole input and the context.
#[non_exhaustive]
pub struct CheckInfo {
    /// The whole input, or nothing for a field's handle outside a view.
    pub input: Value,
    /// The instance's context, with any given to the validation merged over it.
    pub context: Context,
}

impl CheckInfo {
    /// What a check gets, for calling a check of your own in a test.
    pub fn new(input: Value, context: Context) -> Self {
        Self { input, context }
    }

    /// The value at a path in the input, such as `password` or `items.0.name`.
    pub fn read(&self, path: &str) -> Option<&Value> {
        let mut current = &self.input;
        for step in paths::parse(path) {
            current = match step {
                Step::Key(key) => current.as_object()?.get(&key)?,
                Step::Index(index) => current.as_array()?.get(index)?,
                _ => return None,
            };
        }
        Some(current)
    }
}

/// What a check in code answers: that the value passes, or fails, with params its message fills
/// in, such as the slug that is taken. `true` and `false` convert into it.
#[derive(Clone, Debug, PartialEq)]
pub enum CheckAnswer {
    /// The value passes.
    Pass,
    /// The value fails.
    Fail,
    /// The value fails, and these params join its issue's, never over `refine` or `title`.
    FailWith(Map<String, Value>),
}

impl From<bool> for CheckAnswer {
    fn from(passes: bool) -> Self {
        if passes {
            Self::Pass
        } else {
            Self::Fail
        }
    }
}

/// A refinement's check: the value at its path and the [`CheckInfo`] to what it answers.
pub type CheckFn = Arc<dyn Fn(&Value, &CheckInfo) -> Result<CheckAnswer, CheckError> + Send + Sync>;
/// An option source's search: a query and the [`CheckInfo`] to suggestions.
pub type SearchFn =
    Arc<dyn Fn(&str, &CheckInfo) -> Result<Vec<SchemaOption>, CheckError> + Send + Sync>;
/// An option source's lookup: a value and the [`CheckInfo`] to what the source says about it, or None for no choice.
pub type LookupFn =
    Arc<dyn Fn(&Value, &CheckInfo) -> Result<Option<Map<String, Value>>, CheckError> + Send + Sync>;

/// A check in code that rules cannot express, such as whether a username is
/// taken. It runs after the rules, and only where they found no issue at or
/// inside its path, nor in a field it reads. A check that returns an error, or
/// panics, reports `refineError`.
///
/// ```
/// use featurevisor_schemas::Refinement;
///
/// let passwords_match = Refinement::new("passwordsMatch", "confirm", |value, info| {
///     Ok(Some(value) == info.read("password"))
/// })
/// .reads(["password"])
/// .message("Passwords must match");
/// ```
#[derive(Clone)]
#[non_exhaustive]
pub struct Refinement {
    /// The refinement's key, which its issue names in `params.refine`.
    pub key: String,
    /// The field it checks, such as `confirm` or `items[].name`, or empty for the whole value.
    pub path: String,
    /// The fields it reads besides its own.
    pub read_paths: Vec<String>,
    /// Its own message, over every other.
    pub message: Option<String>,
    /// The check, which passes with true, and fails with false or [`CheckAnswer::FailWith`].
    pub check: CheckFn,
}

impl Refinement {
    /// A refinement of the field at a path.
    pub fn new(
        key: impl Into<String>,
        path: impl Into<String>,
        check: impl Fn(&Value, &CheckInfo) -> Result<bool, CheckError> + Send + Sync + 'static,
    ) -> Self {
        Self::answering(key, path, move |value, info| {
            check(value, info).map(CheckAnswer::from)
        })
    }

    /// A refinement whose check can fail with params for its message, as
    /// `Ok(CheckAnswer::FailWith(params))`, such as the slug that is taken.
    pub fn answering(
        key: impl Into<String>,
        path: impl Into<String>,
        check: impl Fn(&Value, &CheckInfo) -> Result<CheckAnswer, CheckError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            key: key.into(),
            path: path.into(),
            read_paths: Vec::new(),
            message: None,
            check: Arc::new(check),
        }
    }

    /// The fields it reads besides its own, whose issues hold it back.
    pub fn reads<I: IntoIterator<Item = S>, S: Into<String>>(mut self, paths: I) -> Self {
        self.read_paths = paths.into_iter().map(Into::into).collect();
        self
    }

    /// Its own message.
    pub fn message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }
}

/// Choices for a field that come from the application, such as cities from a
/// service: search suggests them as a person types, and lookup checks a value
/// when validating, reporting `enum` when it finds nothing.
#[derive(Clone)]
#[non_exhaustive]
pub struct OptionSource {
    /// The source's key, which its issue names in `params.optionSource`.
    pub key: String,
    /// The field it gives choices for, such as `city` or `items[].city`.
    pub path: String,
    /// Suggests choices for a query.
    pub search: Option<SearchFn>,
    /// Finds the choice for a value.
    pub lookup: Option<LookupFn>,
    /// The fields its lookup reads besides its own.
    pub read_paths: Vec<String>,
    /// Its own message for a value it does not find.
    pub message: Option<String>,
}

impl OptionSource {
    /// A source of choices for the field at a path.
    pub fn new(key: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            path: path.into(),
            search: None,
            lookup: None,
            read_paths: Vec::new(),
            message: None,
        }
    }

    /// Suggests choices for a query.
    pub fn search(
        mut self,
        search: impl Fn(&str, &CheckInfo) -> Result<Vec<SchemaOption>, CheckError>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        self.search = Some(Arc::new(search));
        self
    }

    /// Finds the choice for a value, None for no choice.
    pub fn lookup(
        mut self,
        lookup: impl Fn(&Value, &CheckInfo) -> Result<Option<Map<String, Value>>, CheckError>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        self.lookup = Some(Arc::new(lookup));
        self
    }

    /// The fields its lookup reads besides its own.
    pub fn reads<I: IntoIterator<Item = S>, S: Into<String>>(mut self, paths: I) -> Self {
        self.read_paths = paths.into_iter().map(Into::into).collect();
        self
    }

    /// Its own message for a value it does not find.
    pub fn message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }
}
