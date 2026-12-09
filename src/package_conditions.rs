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

/// Texts kept parsed and checked per datafile. Past it the cache starts over,
/// as JavaScript's does. Reports are kept apart, so starting over checks text
/// again but never reports a construct twice.
const TEXTS_LIMIT: usize = 1000;

/// Sets of reader names one text keeps a check for. Past it, a text with
/// another set is checked on each call.
const CHECKS_LIMIT: usize = 16;

/// Entries one check remembers reporting its construct for. Past it, an entry
/// asks the reports kept apart.
const ENTRIES_LIMIT: usize = 16;

/// Reports kept per datafile, since entry keys and constructs a package makes
/// up at run time could grow them. Past it they start over, as the texts do, so
/// a construct is reported again at most once for each 1,000 reports, never on
/// every call.
const REPORTS_LIMIT: usize = 1000;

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
    /// The entries, by type and key, that reported `found`.
    reported: Vec<(Box<str>, Option<Box<str>>)>,
}

impl Check {
    fn same(&self, readers: &Readers) -> bool {
        self.readers.len() == readers.len()
            && self.readers.iter().all(|name| readers.contains_key(name))
    }

    fn reported_by(&self, kind: &str, key: Option<&str>) -> bool {
        self.reported
            .iter()
            .any(|(reported, entry)| &**reported == kind && entry.as_deref() == key)
    }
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
    /// The construct the unknown check finds for these readers, if any, and
    /// whether this entry has yet to report it. The check is kept after the
    /// first call, and so is each entry that reported it, so a call after that
    /// costs a scan of a few names, with no allocation.
    fn unsupported(
        &self,
        readers: &Readers,
        kind: &str,
        key: Option<&str>,
    ) -> Option<(Arc<str>, bool)> {
        {
            let checks = self
                .checks
                .read()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(check) = checks.iter().find(|check| check.same(readers)) {
                let found = check.found.clone()?;
                let report = !check.reported_by(kind, key);
                return Some((found, report));
            }
        }
        let found: Option<Arc<str>> = find_unsupported(&self.parsed, Some(readers)).map(Arc::from);
        let mut checks = self
            .checks
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if checks.len() < CHECKS_LIMIT && !checks.iter().any(|check| check.same(readers)) {
            checks.push(Check {
                readers: sorted_names(readers),
                found: found.clone(),
                reported: Vec::new(),
            });
        }
        found.map(|found| (found, true))
    }

    /// Remembers that an entry reported this text's construct for these readers.
    fn reported(&self, readers: &Readers, kind: &str, key: Option<&str>) {
        let mut checks = self
            .checks
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(check) = checks.iter_mut().find(|check| check.same(readers)) {
            if check.reported.len() < ENTRIES_LIMIT && !check.reported_by(kind, key) {
                check.reported.push((kind.into(), key.map(Into::into)));
            }
        }
    }
}

impl PackageCache {
    /// JSON text parsed once per text for the current datafile, until the cache
    /// holds its bound of texts and starts over. Text that does not parse is
    /// reported on every call, as JavaScript does, and never kept.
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
                if texts.len() >= TEXTS_LIMIT && !texts.contains_key(text) {
                    texts.clear();
                }
                Some(Arc::clone(texts.entry(text.to_string()).or_insert(parsed)))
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

    /// Reports a construct once per entry, readers and construct for the
    /// datafile, or once more after the reports kept start over at their bound.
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
        let first = {
            let mut reports = self
                .reports
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if reports.contains(&report) {
                false
            } else {
                if reports.len() >= REPORTS_LIMIT {
                    reports.clear();
                }
                reports.insert(report.clone())
            }
        };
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
            if let Some((construct, report)) = parsed.unsupported(readers, kind, key) {
                if report {
                    cache.report(construct, readers, kind, key, options);
                    parsed.reported(readers, kind, key);
                }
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
