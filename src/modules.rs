use crate::diagnostics::{Diagnostic, DiagnosticHandler, LogLevel};
use crate::evaluate::{EvaluateOptions, Evaluation};
use crate::types::{BucketBy, Context};
use crate::Unsubscribe;
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::sync::Arc;

/// Reads a leaf only a package knows, such as `input`, by its path: `None`
/// for no value, which differs from `Some(Value::Null)`.
pub type ConditionReader = Arc<dyn Fn(&str) -> Option<JsonValue> + Send + Sync>;

#[derive(Clone, Default)]
/// How [`ModuleApi::match_conditions`] answers a package's conditions.
pub struct MatchConditionsOptions {
    /// The kind of the package's entry, such as `"schema"`, which feature and variable leaves name as their requester.
    pub kind: Option<String>,
    /// The entry's key, such as `"signUp"`.
    pub key: Option<String>,
    /// Readers for leaves only the package knows, by leaf name, such as `"input"`.
    /// A leaf's `valueFrom`, such as `{ "input": "password" }`, is read the same way.
    pub readers: HashMap<String, ConditionReader>,
}

pub(crate) type EntryGetter = Arc<dyn Fn(&str, &str) -> Option<Arc<JsonValue>> + Send + Sync>;
pub(crate) type EntryKeys = Arc<dyn Fn(&str) -> Vec<String> + Send + Sync>;
pub(crate) type MatchConditions =
    Arc<dyn Fn(&JsonValue, Option<&Context>, &MatchConditionsOptions) -> bool + Send + Sync>;

#[derive(Clone, Debug)]
/// Input and current value supplied to a module's bucket key callback.
#[allow(missing_docs)]
pub struct ConfigureBucketKeyOptions {
    pub feature_key: String,
    pub context: Context,
    pub bucket_by: BucketBy,
    pub bucket_key: String,
}

#[derive(Clone, Debug)]
/// Input and current value supplied to a module's bucket value callback.
#[allow(missing_docs)]
pub struct ConfigureBucketValueOptions {
    pub feature_key: String,
    pub bucket_key: String,
    pub context: Context,
    pub bucket_value: u32,
}

/// Extension point for setup, diagnostics, bucketing, and evaluation lifecycle hooks.
pub trait FeaturevisorModule: Send + Sync {
    /// Returns the optional unique module name.
    fn name(&self) -> Option<&str> {
        None
    }

    /// Sets up the module and optionally registers diagnostic subscriptions.
    fn setup(&self, _api: &ModuleApi) {}

    /// Transforms options before any feature or global variable evaluation.
    fn before_evaluation(&self, options: EvaluateOptions) -> EvaluateOptions {
        options
    }

    /// Transforms the bucket key used for an evaluation.
    fn bucket_key(&self, options: ConfigureBucketKeyOptions) -> String {
        options.bucket_key
    }

    /// Transforms the bucket value used for an evaluation.
    fn bucket_value(&self, options: ConfigureBucketValueOptions) -> u32 {
        options.bucket_value
    }

    /// Transforms a result after any feature or global variable evaluation.
    fn after_evaluation(&self, evaluation: Evaluation, options: &EvaluateOptions) -> Evaluation {
        let _ = options;
        evaluation
    }

    /// Releases module resources when the module is removed or the instance closes.
    fn close(&self) {}
}

/// API exposed to a module during setup. A module may keep a clone for its own use.
#[derive(Clone)]
pub struct ModuleApi {
    pub(crate) get_revision: Arc<dyn Fn() -> String + Send + Sync>,
    pub(crate) on_diagnostic: Arc<dyn Fn(DiagnosticHandler, LogLevel) -> Unsubscribe + Send + Sync>,
    pub(crate) report_diagnostic: Arc<dyn Fn(Diagnostic) + Send + Sync>,
    pub(crate) get_entry: EntryGetter,
    pub(crate) get_entry_keys: EntryKeys,
    pub(crate) match_conditions: MatchConditions,
}

impl ModuleApi {
    /// Returns the current datafile revision.
    pub fn get_revision(&self) -> String {
        (self.get_revision)()
    }

    /// Subscribes the module to diagnostics at the requested level.
    pub fn on_diagnostic(
        &self,
        handler: DiagnosticHandler,
        log_level: Option<LogLevel>,
    ) -> Unsubscribe {
        (self.on_diagnostic)(handler, log_level.unwrap_or(LogLevel::Info))
    }

    /// Reports a diagnostic through the instance pipeline.
    pub fn report_diagnostic(&self, diagnostic: Diagnostic) {
        (self.report_diagnostic)(diagnostic)
    }

    /// An entry of a datafile section, such as `("schemas", "signUp")`, as the
    /// datafile holds it. Sections are top level keys besides the SDK's own
    /// whose values are objects. The entry is shared, not copied.
    pub fn get_entry(&self, section: &str, key: &str) -> Option<Arc<JsonValue>> {
        (self.get_entry)(section, key)
    }

    /// The keys of a section's entries, sorted, or none for a missing section.
    pub fn get_entry_keys(&self, section: &str) -> Vec<String> {
        (self.get_entry_keys)(section)
    }

    /// Answers a package's conditions with the instance's engine, segments and
    /// feature and variable leaves included, in one dependency session whose
    /// leaves name the package's entry as their requester. Conditions may be
    /// JSON text, as Core writes them. A failure reports `evaluation_error` and
    /// answers false.
    pub fn match_conditions(
        &self,
        conditions: &JsonValue,
        context: Option<&Context>,
        options: &MatchConditionsOptions,
    ) -> bool {
        (self.match_conditions)(conditions, context, options)
    }
}

pub(crate) struct ModuleSubscription {
    pub id: u64,
    pub module_id: u64,
    pub handler: DiagnosticHandler,
    pub log_level: LogLevel,
}
