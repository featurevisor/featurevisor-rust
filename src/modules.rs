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

/// What [`ModuleApi::evaluate`] evaluates: a package's own entry, such as
/// schema `signUp`, and a context merged over the instance's, as a getter's is.
/// It can gain fields.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct PackageEvaluationRequest {
    /// The kind of the package's entry, such as `"schema"`, which modules see in
    /// [`EvaluateOptions::entry`].
    pub kind: String,
    /// The entry's key, such as `"signUp"`.
    pub key: String,
    /// Merged over the instance's context.
    pub context: Option<Context>,
}

impl PackageEvaluationRequest {
    /// A request for a package's entry, such as `PackageEvaluationRequest::new("schema", "signUp")`.
    pub fn new(kind: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            key: key.into(),
            context: None,
        }
    }

    /// The same request with a context merged over the instance's.
    pub fn with_context(mut self, context: Context) -> Self {
        self.context = Some(context);
        self
    }
}

/// What a package evaluation's body reads with.
pub struct PackageEvaluationScope<'a> {
    context: Context,
    matcher: &'a dyn Fn(&JsonValue, &HashMap<String, ConditionReader>) -> bool,
}

impl<'a> PackageEvaluationScope<'a> {
    pub(crate) fn new(
        context: Context,
        matcher: &'a dyn Fn(&JsonValue, &HashMap<String, ConditionReader>) -> bool,
    ) -> Self {
        Self { context, matcher }
    }

    /// The context after every module's `before_evaluation`, as a getter's conditions see it.
    pub fn context(&self) -> &Context {
        &self.context
    }

    /// Answers conditions with that context, in the evaluation's one dependency
    /// session, as [`ModuleApi::match_conditions`] does otherwise. Readers answer
    /// leaves only the package knows, such as `input`.
    pub fn match_conditions(
        &self,
        conditions: &JsonValue,
        readers: &HashMap<String, ConditionReader>,
    ) -> bool {
        (self.matcher)(conditions, readers)
    }
}

pub(crate) type EntryGetter = Arc<dyn Fn(&str, &str) -> Option<Arc<JsonValue>> + Send + Sync>;
pub(crate) type EntryKeys = Arc<dyn Fn(&str) -> Vec<String> + Send + Sync>;
pub(crate) type MatchConditions =
    Arc<dyn Fn(&JsonValue, Option<&Context>, &MatchConditionsOptions) -> bool + Send + Sync>;
pub(crate) type Evaluate = Arc<
    dyn Fn(&PackageEvaluationRequest, &mut dyn FnMut(&PackageEvaluationScope<'_>)) + Send + Sync,
>;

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

    /// Whether evaluations run the module's hooks. A module that implements none,
    /// such as a package that only reads the datafile in `setup`, returns `false`,
    /// so evaluations skip it and cost what they cost without it. The default is
    /// `true`, since an implementation cannot see which hooks it overrides.
    fn takes_part_in_evaluations(&self) -> bool {
        true
    }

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
    pub(crate) evaluate: Evaluate,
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

    /// Evaluates a package's own entry as a getter evaluates a feature: the
    /// request's context is merged over the instance's, and every module's
    /// `before_evaluation` runs in registration order with options whose
    /// [`EvaluateOptions::entry`] names the request's kind and key. The body reads
    /// with the context that results, and every condition it matches answers in
    /// this one dependency session, with the entry as the requester of feature and
    /// variable leaves. A module that panics reports `evaluation_error`, and the
    /// evaluation goes on with the options before the modules. The body's result
    /// is returned as it is.
    pub fn evaluate<T>(
        &self,
        request: &PackageEvaluationRequest,
        body: impl FnOnce(&PackageEvaluationScope<'_>) -> T,
    ) -> T {
        let mut body = Some(body);
        let mut result = None;
        (self.evaluate)(request, &mut |scope| {
            if let Some(body) = body.take() {
                result = Some(body(scope));
            }
        });
        result.expect("a package evaluation runs its body once")
    }
}

pub(crate) struct ModuleSubscription {
    pub id: u64,
    pub module_id: u64,
    pub handler: DiagnosticHandler,
    pub log_level: LogLevel,
}
