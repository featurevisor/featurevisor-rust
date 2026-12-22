use crate::diagnostics::{Diagnostic, DiagnosticHandler, LogLevel};
use crate::evaluate::{EvaluateOptions, Evaluation};
use crate::types::{BucketBy, Context};
use crate::Unsubscribe;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::borrow::Cow;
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

/// What [`ModuleApi::evaluate`] and [`ModuleApi::read`] evaluate: a package's own
/// entry, such as schema `signUp`, and a context merged over the instance's, as a
/// getter's is. It can gain fields.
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

/// What a package's callback reads with, for [`ModuleApi::evaluate`] and
/// [`ModuleApi::read`]: the evaluation's context and its conditions, inside the
/// one dependency session the SDK opens around the callback.
pub struct PackageEvaluationScope<'a> {
    context: &'a Context,
    matcher: &'a dyn Fn(&JsonValue, &HashMap<String, ConditionReader>) -> bool,
    reader: &'a dyn Fn(&JsonValue) -> Option<JsonValue>,
    failed: &'a dyn Fn() -> bool,
}

impl<'a> PackageEvaluationScope<'a> {
    pub(crate) fn new(
        context: &'a Context,
        matcher: &'a dyn Fn(&JsonValue, &HashMap<String, ConditionReader>) -> bool,
        reader: &'a dyn Fn(&JsonValue) -> Option<JsonValue>,
        failed: &'a dyn Fn() -> bool,
    ) -> Self {
        Self {
            context,
            matcher,
            reader,
            failed,
        }
    }

    /// Whether the evaluation has failed, so the callback can stop rather than
    /// answer in vain: in [`ModuleApi::evaluate`], once a condition could not be
    /// answered, the answer is `error` whatever the callback returns. Always `false`
    /// in [`ModuleApi::read`], where a condition that fails fails only itself.
    pub fn failed(&self) -> bool {
        (self.failed)()
    }

    /// The context after every module's `before_evaluation`, as a getter's conditions see it.
    pub fn context(&self) -> &Context {
        self.context
    }

    /// Answers conditions with that context, in the evaluation's one dependency
    /// session, as [`ModuleApi::match_conditions`] does otherwise. Readers answer
    /// leaves only the package knows, such as `input`. In [`ModuleApi::evaluate`]
    /// a condition that cannot be answered, such as one reading a dependency
    /// cycle, fails the whole answer: it and every call after it answer `false`,
    /// and the evaluation answers `error` whatever the callback returns. In
    /// [`ModuleApi::read`] it fails only itself, with an `evaluation_error`.
    pub fn match_conditions(
        &self,
        conditions: &JsonValue,
        readers: &HashMap<String, ConditionReader>,
    ) -> bool {
        (self.matcher)(conditions, readers)
    }

    /// Reads what a condition's `valueFrom` reads, in the evaluation's one
    /// dependency session, with the entry as what asked for it: an attribute of
    /// the scope's context (`{"attribute": "country"}`), or a global variable
    /// (`{"variable": "limit"}`) or a feature's (`{"feature": "checkout",
    /// "variable": "limits"}`), each with an optional `path` list. `None` is no
    /// value, which differs from a null one. A read that fails, such as a
    /// variable that reads itself, fails the whole of [`ModuleApi::evaluate`] and
    /// every read and condition after it, and only itself in [`ModuleApi::read`],
    /// with an `evaluation_error`.
    pub fn read(&self, source: &JsonValue) -> Option<JsonValue> {
        (self.reader)(source)
    }
}

/// What a package's callback answers for [`ModuleApi::evaluate`]: its own reason,
/// such as `"valid"`, and its details, or a failure. The SDK builds the evaluation
/// from it, so an answer can be shared or built in advance.
#[derive(Clone, Debug, PartialEq)]
pub struct PackageAnswer {
    pub(crate) reason: Cow<'static, str>,
    pub(crate) details: Option<Arc<JsonValue>>,
    pub(crate) failure: Option<String>,
}

impl PackageAnswer {
    /// An answer with the package's own reason, such as `PackageAnswer::new("valid")`.
    /// Answer [`PackageAnswer::failed`] for a failure, since an answer of reason
    /// `error` fails as one with an error of the SDK's own.
    pub fn new(reason: impl Into<Cow<'static, str>>) -> Self {
        Self {
            reason: reason.into(),
            details: None,
            failure: None,
        }
    }

    /// The same answer with the package's details, which modules read in
    /// [`Evaluation::details`], such as a validation's `{ "valid": true }`. Pass an
    /// `Arc` to share details a package answers again and again.
    pub fn with_details(mut self, details: impl Into<Arc<JsonValue>>) -> Self {
        self.details = Some(details.into());
        self
    }

    /// The callback's own failure, as a value: the evaluation answers `error` with
    /// it and reports one `evaluation_error`, as a panic in the callback would.
    pub fn failed(error: impl std::fmt::Display) -> Self {
        Self {
            reason: Cow::Borrowed("error"),
            details: None,
            failure: Some(error.to_string()),
        }
    }
}

/// Where an evaluation [`FeaturevisorModule::observe_evaluation`] sees came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EvaluationSource {
    /// The application asked, through a getter, a child's or a package's method.
    Application,
    /// Another evaluation asked for it, through a feature or variable leaf, a
    /// composition or a package's conditions. Its options name the requester in
    /// [`EvaluateOptions::dependency_of`].
    Dependency,
    /// `get_feature_evaluations` or `get_global_variable_evaluations` asked for it,
    /// usually to hand evaluations to a client.
    Bulk,
}

/// What [`FeaturevisorModule::observe_evaluation`] gets beside the evaluation. It can gain fields.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct ObserveEvaluationOptions<'a> {
    /// Where the evaluation came from.
    pub source: EvaluationSource,
    /// The context after every module's `before_evaluation`.
    pub context: &'a Context,
}

impl<'a> ObserveEvaluationOptions<'a> {
    /// The options an observer gets, for calling an observer of your own in a test.
    pub fn new(source: EvaluationSource, context: &'a Context) -> Self {
        Self { source, context }
    }
}

pub(crate) type EntryGetter = Arc<dyn Fn(&str, &str) -> Option<Arc<JsonValue>> + Send + Sync>;
pub(crate) type EntryKeys = Arc<dyn Fn(&str) -> Vec<String> + Send + Sync>;
pub(crate) type MatchConditions =
    Arc<dyn Fn(&JsonValue, Option<&Context>, &MatchConditionsOptions) -> bool + Send + Sync>;
/// A package evaluation, for both of the module API's methods: `read`, whose callback
/// answers `None`, and, strict, `evaluate`, whose callback answers and which
/// returns the evaluation.
pub(crate) type Evaluate = Arc<
    dyn Fn(
            &PackageEvaluationRequest,
            &mut dyn FnMut(&PackageEvaluationScope<'_>) -> Option<PackageAnswer>,
            bool,
        ) -> Option<Evaluation>
        + Send
        + Sync,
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

    /// Whether evaluations run the module's hooks, `observe_evaluation` included. A
    /// module that implements none, such as a package that only reads the datafile
    /// in `setup`, returns `false`, so evaluations skip it and cost what they cost
    /// without it. The default is `true`, since an implementation cannot see which
    /// hooks it overrides.
    fn takes_part_in_evaluations(&self) -> bool {
        true
    }

    /// Transforms options before every evaluation: a flag's, a variation's, a
    /// variable's and a package's, whose options name its entry in
    /// [`EvaluateOptions::entry`]. The options are the module's own, a copy the SDK
    /// makes once for the phase, so a module changes them, its context included, and
    /// returns them. The phase applies whole or not at all: when a module panics, none
    /// of the changes the modules returned apply. A change kept anywhere else, such as
    /// in a context the module holds, is not undone, so return every change.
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

    /// Transforms the result of every evaluation that completes, a package's
    /// included, whose type is [`crate::EvaluationType::Entry`] and whose
    /// [`Evaluation::type_name`] is the package's own, such as `schema`. Check the
    /// type before changing one. An evaluation that failed in any phase skips it, one
    /// that failed while evaluating included, such as when a bucket key hook panicked.
    /// The evaluation is the module's own, and what it returns replaces it. A
    /// package's [`Evaluation::details`] may be shared between evaluations and are
    /// read only: give new details, since a write through `Arc::make_mut` copies them.
    fn after_evaluation(&self, evaluation: Evaluation, options: &EvaluateOptions) -> Evaluation {
        let _ = options;
        evaluation
    }

    /// Sees every evaluation the caller gets, errors included, once each, after
    /// `after_evaluation` and once the evaluation's dependency session has ended,
    /// so a getter called here starts a session of its own. It cannot change the
    /// answer. A panic is caught and reported once per module and datafile
    /// revision as `module_observer_error`, and the modules after it still observe.
    /// A dependency that failed is not observed: its failure reaches the evaluation
    /// that asked for it.
    fn observe_evaluation(&self, evaluation: &Evaluation, options: &ObserveEvaluationOptions<'_>) {
        let _ = (evaluation, options);
    }

    /// Releases module resources when the module is removed or the instance closes.
    fn close(&self) {}
}

/// API exposed to a module during setup. A module may keep a clone for its own use.
#[derive(Clone)]
pub struct ModuleApi {
    pub(crate) get_generation: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub(crate) get_revision: Arc<dyn Fn() -> String + Send + Sync>,
    pub(crate) on_diagnostic: Arc<dyn Fn(DiagnosticHandler, LogLevel) -> Unsubscribe + Send + Sync>,
    pub(crate) report_diagnostic: Arc<dyn Fn(Diagnostic) + Send + Sync>,
    pub(crate) get_entry: EntryGetter,
    pub(crate) get_entry_keys: EntryKeys,
    pub(crate) match_conditions: MatchConditions,
    pub(crate) evaluate: Evaluate,
}

impl ModuleApi {
    /// The first construct in conditions this SDK does not know, such as an operator from a newer
    /// release, in words, or `None` when it knows them all, with the leaves `readers` name known
    /// too. Conditions given as text are parsed. It reports nothing. `match_conditions` answers
    /// such conditions as not matching, so a package whose conditions tighten what it accepts
    /// asks this first, to fail closed instead.
    pub fn find_unsupported_condition(
        &self,
        conditions: &JsonValue,
        readers: &HashMap<String, ConditionReader>,
    ) -> Option<String> {
        let parsed;
        let conditions = match conditions {
            JsonValue::String(text) if crate::helpers::is_json_text(text) => {
                parsed = serde_json::from_str::<JsonValue>(text).ok()?;
                &parsed
            }
            other => other,
        };
        crate::supported::find_unsupported(conditions, Some(readers))
    }

    /// A count that moves on every change to what evaluations read: the datafile, the context,
    /// sticky values and modules. It moves before any listener hears of the change, so what a
    /// package keeps under it is never older than what a listener sees. Read it before working
    /// out what is kept, never after.
    pub fn get_generation(&self) -> u64 {
        (self.get_generation)()
    }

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

    /// Evaluates a package's own entry as a getter evaluates a feature, through
    /// every phase. The request's context is merged over the instance's, then
    /// every module's `before_evaluation` runs in registration order with options
    /// whose [`EvaluateOptions::entry`] names the request's kind and key. The
    /// callback reads with the context that results, and every condition it
    /// matches answers in this one dependency session, with the entry as the
    /// requester of feature and variable leaves. It answers a [`PackageAnswer`],
    /// and the evaluation, of type [`crate::EvaluationType::Entry`] with the
    /// request's key, the answer's reason and details, goes through every
    /// module's `after_evaluation` and is observed. Build the package's public
    /// result from what comes back, since a module may change it.
    ///
    /// The first failure, a module's panic in `before_evaluation` or
    /// `after_evaluation`, the callback's own panic or [`PackageAnswer::failed`], or
    /// a condition that cannot be answered, gives reason `error` with the error and
    /// one `evaluation_error`, and `after_evaluation` never sees it. Once a
    /// condition has failed, every later one answers `false`,
    /// [`PackageEvaluationScope::failed`] says so, and the answer is `error`
    /// whatever the callback returns, so it can never answer in part. An answer of
    /// reason `error` fails too, with an error saying to answer
    /// [`PackageAnswer::failed`] instead, so every `error` evaluation has its error.
    pub fn evaluate(
        &self,
        request: &PackageEvaluationRequest,
        callback: impl FnOnce(&PackageEvaluationScope<'_>) -> PackageAnswer,
    ) -> Evaluation {
        let mut callback = Some(callback);
        (self.evaluate)(
            request,
            &mut |scope| callback.take().map(|callback| callback(scope)),
            true,
        )
        .expect("a package evaluation answers")
    }

    /// Reads a package's own entry without answering for it, such as a field's
    /// description: the context and `before_evaluation` as [`ModuleApi::evaluate`]
    /// has them, and the callback's result returned as it is. No
    /// `after_evaluation` runs and nothing is observed. A module that panics
    /// reports `evaluation_error`, and the read goes on with the options before
    /// the modules. A condition that cannot be answered fails only itself, with an
    /// `evaluation_error`, as [`ModuleApi::match_conditions`] does. This is the
    /// method released as `evaluate` before the evaluation contract.
    pub fn read<T>(
        &self,
        request: &PackageEvaluationRequest,
        callback: impl FnOnce(&PackageEvaluationScope<'_>) -> T,
    ) -> T {
        let mut callback = Some(callback);
        let mut result = None;
        (self.evaluate)(
            request,
            &mut |scope| {
                if let Some(callback) = callback.take() {
                    result = Some(callback(scope));
                }
                None
            },
            false,
        );
        result.expect("a package read runs its callback once")
    }
}

pub(crate) struct ModuleSubscription {
    pub id: u64,
    pub module_id: u64,
    pub handler: DiagnosticHandler,
    pub log_level: LogLevel,
}
