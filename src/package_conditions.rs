//! A package's conditions, such as a schema mutation's, as Core writes them.
//! Text is parsed and checked here, and then the instance's one engine answers
//! them, with the package's readers for leaves only the package knows, such as
//! `input`.

use crate::diagnostics::{Diagnostic, LogLevel};
use crate::evaluate::{unified_conditions, EvaluateOptions, EvaluationError};
use crate::supported::{find_unsupported, unsupported_diagnostic, Readers};
use serde_json::Value as JsonValue;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, RwLock};

/// Texts kept parsed per datafile. Past it, new text is parsed and checked on
/// each call. Nothing is cleared, so no check is lost, and reports are kept
/// apart, so nothing is reported twice either way.
const TEXTS_LIMIT: usize = 1000;

/// Sets of reader names one text keeps a check for. Past it, a text with
/// another set is checked on each call.
const CHECKS_LIMIT: usize = 16;

/// A package's conditions text, parsed once, with what the unknown check found
/// for each set of reader names it was matched with.
pub(crate) struct PackageText {
    parsed: JsonValue,
    checks: RwLock<Vec<Check>>,
}

struct Check {
    /// Sorted, so the order a package passes its readers in changes nothing.
    readers: Box<[String]>,
    found: Option<Arc<str>>,
}

/// What a construct is reported once for: the package's entry, its readers and
/// the construct, apart from the text that held it, so the reports kept stay as
/// few as the entries and constructs.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct Report {
    kind: String,
    key: Option<String>,
    readers: String,
    construct: Arc<str>,
}

/// A package's conditions per datafile: parsed texts with their checks, and the
/// constructs already reported.
#[derive(Default)]
pub(crate) struct PackageCache {
    texts: RwLock<std::collections::HashMap<String, Arc<PackageText>>>,
    reports: Mutex<HashSet<Report>>,
}

fn sorted_names(readers: &Readers) -> Box<[String]> {
    let mut names: Vec<String> = readers.keys().cloned().collect();
    names.sort_unstable();
    names.into_boxed_slice()
}

impl PackageText {
    /// What the unknown check finds for these readers, kept after the first
    /// call, so a call after that costs a scan of a few names and no allocation.
    fn unsupported(&self, readers: &Readers) -> Option<Arc<str>> {
        let same = |check: &&Check| {
            check.readers.len() == readers.len()
                && check.readers.iter().all(|name| readers.contains_key(name))
        };
        if let Some(check) = self
            .checks
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .find(same)
        {
            return check.found.clone();
        }
        let found: Option<Arc<str>> = find_unsupported(&self.parsed, Some(readers)).map(Arc::from);
        let mut checks = self
            .checks
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if checks.len() < CHECKS_LIMIT && !checks.iter().any(|check| same(&check)) {
            checks.push(Check {
                readers: sorted_names(readers),
                found: found.clone(),
            });
        }
        found
    }
}

impl PackageCache {
    /// JSON text parsed once per text for the current datafile. Text that does
    /// not parse is reported on every call, as JavaScript does, and never kept.
    fn text(
        &self,
        text: &str,
        trimmed: &str,
        options: &EvaluateOptions,
    ) -> Option<Arc<PackageText>> {
        if let Some(parsed) = self
            .texts
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .get(text)
        {
            return Some(Arc::clone(parsed));
        }
        match serde_json::from_str::<JsonValue>(trimmed) {
            Ok(parsed) => {
                let parsed = Arc::new(PackageText {
                    parsed,
                    checks: RwLock::default(),
                });
                let mut texts = self
                    .texts
                    .write()
                    .unwrap_or_else(|error| error.into_inner());
                // Text a package makes up at run time cannot grow the cache without bound.
                if texts.len() < TEXTS_LIMIT {
                    return Some(Arc::clone(texts.entry(text.to_string()).or_insert(parsed)));
                }
                Some(parsed)
            }
            Err(error) => {
                let mut diagnostic = Diagnostic::new(
                    LogLevel::Error,
                    "conditions_parse_error",
                    "Error parsing conditions",
                );
                diagnostic.original_error = Some(error.to_string());
                diagnostic
                    .details
                    .insert("conditions".into(), JsonValue::String(text.to_string()));
                (options.report)(diagnostic);
                None
            }
        }
    }

    /// Reports a construct once per entry, readers and construct for the datafile.
    fn report(
        &self,
        construct: Arc<str>,
        readers: &Readers,
        kind: &str,
        key: Option<&str>,
        options: &EvaluateOptions,
    ) {
        let report = Report {
            kind: kind.to_string(),
            key: key.map(str::to_string),
            readers: sorted_names(readers).join("\u{0}"),
            construct,
        };
        let first = self
            .reports
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(report.clone());
        // Reported outside the lock, since a handler may match conditions again.
        if first {
            (options.report)(unsupported_diagnostic(
                kind,
                key,
                &report.construct,
                options.data.datafile.featurevisor_version.as_deref(),
            ));
        }
    }

    #[cfg(test)]
    pub(crate) fn sizes(&self) -> (usize, usize) {
        (
            self.texts.read().unwrap().len(),
            self.reports.lock().unwrap().len(),
        )
    }
}

/// Whether a package's conditions match. Conditions holding a construct neither
/// this SDK nor the package's readers know do not match, even under `not`, and
/// report `condition_unsupported`. So does a segment that fails closed.
pub(crate) fn matches(
    conditions: &JsonValue,
    options: &EvaluateOptions,
    readers: &Readers,
    kind: &str,
    key: Option<&str>,
) -> Result<bool, EvaluationError> {
    let cache = &options.data.condition_cache.package;
    let text;
    let conditions = match conditions {
        // Conditions written as JSON text, as Core writes them by default. A bare segment key stays a key.
        JsonValue::String(raw) if raw.trim_start().starts_with(['{', '[', '"']) => {
            let Some(parsed) = cache.text(raw, raw.trim_start(), options) else {
                return Ok(false);
            };
            if let Some(construct) = parsed.unsupported(readers) {
                cache.report(construct, readers, kind, key, options);
                return Ok(false);
            }
            text = parsed;
            &text.parsed
        }
        // Conditions built in code have nothing to keep a check by, so they are checked on each call.
        JsonValue::Object(_) | JsonValue::Array(_) => {
            if let Some(construct) = find_unsupported(conditions, Some(readers)) {
                cache.report(Arc::from(construct), readers, kind, key, options);
                return Ok(false);
            }
            conditions
        }
        _ => conditions,
    };
    match unified_conditions(conditions, options, Some(readers)) {
        Err(EvaluationError::InvalidSelector) => Ok(false),
        result => result,
    }
}
