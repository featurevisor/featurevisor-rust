use crate::bucketer::{get_bucket_key, get_bucketed_number};
use crate::conditions::{
    normalize_portable_regex, reads_are_matched, value_is_matched, ConditionCache,
};
use crate::diagnostics::{Diagnostic, LogLevel};
use crate::helpers::{context_value, panic_message};
use crate::modules::{
    ConditionReader, ConfigureBucketKeyOptions, ConfigureBucketValueOptions, EvaluationSource,
    FeaturevisorModule, ObserveEvaluationOptions,
};
use crate::mutations::apply_variable_operations;
use crate::supported::Readers;
use crate::types::{
    Allocation, AttributeValue, Context, DatafileContent, EvaluatedFeature, Feature, Force,
    GlobalVariable, Operator, ResolvedVariableSchema, StickyFeatures, StickyVariables, Traffic,
    VariableOverride, VariableOverrideStep, VariableValue, Variation,
};
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
/// The kind of value requested from a feature evaluation.
pub enum EvaluationType {
    /// Evaluate whether the feature is enabled.
    Flag,
    /// Evaluate the feature's variation.
    Variation,
    /// Evaluate one variable from the feature.
    Variable,
    /// An entry of a datafile section, such as a schema, which its package
    /// evaluates through [`crate::ModuleApi::evaluate`]. The entry's kind is the
    /// evaluation's [`Evaluation::type_name`], and its kind and key are in
    /// [`EvaluateOptions::entry`] and, for a dependency's requester,
    /// [`EvaluationDependency::entry`].
    Entry,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
/// The reason recorded for an evaluation result.
pub enum EvaluationReason {
    /// The requested feature was not found.
    FeatureNotFound,
    /// The feature or selected rule is disabled.
    Disabled,
    /// The evaluation was outside the configured traffic range.
    /// The feature has no variations.
    NoVariations,
    /// The selected variation is disabled.
    VariationDisabled,
    /// The requested variable was not found.
    VariableNotFound,
    /// The variable default value was used.
    VariableDefault,
    /// The variable was disabled.
    VariableDisabled,
    /// The root conditions were not satisfied.
    ConditionsUnmet,
    /// The value was assembled from ordinary source getters.
    VariableComposed,
    /// The value came from a variation override.
    VariableOverrideVariation,
    /// The value came from a rule override.
    VariableOverrideRule,
    /// No rule matched the context.
    NoMatch,
    /// A force definition supplied the result.
    Forced,
    /// A sticky evaluation supplied the result.
    Sticky,
    /// A rule supplied the result.
    Rule,
    /// An allocation supplied the result.
    Allocated,
    /// An evaluation error prevented a normal result.
    Error,
    /// A package's own reason, such as a schema validation's `valid`, `invalid`
    /// or `schema_not_found`, which only a package's evaluation, of type
    /// [`EvaluationType::Entry`], has. It is written as its text, as the other
    /// reasons are, and a reason given as `&'static str` is kept without copying.
    #[serde(untagged)]
    Package(Cow<'static, str>),
}

/// Every reason but a package's own, with its text, which `as_str` and
/// `package_reason` read both ways.
const REASONS: [(EvaluationReason, &str); 17] = [
    (EvaluationReason::FeatureNotFound, "feature_not_found"),
    (EvaluationReason::Disabled, "disabled"),
    (EvaluationReason::NoVariations, "no_variations"),
    (EvaluationReason::VariationDisabled, "variation_disabled"),
    (EvaluationReason::VariableNotFound, "variable_not_found"),
    (EvaluationReason::VariableDefault, "variable_default"),
    (EvaluationReason::VariableDisabled, "variable_disabled"),
    (EvaluationReason::ConditionsUnmet, "conditions_unmet"),
    (EvaluationReason::VariableComposed, "variable_composed"),
    (
        EvaluationReason::VariableOverrideVariation,
        "variable_override_variation",
    ),
    (
        EvaluationReason::VariableOverrideRule,
        "variable_override_rule",
    ),
    (EvaluationReason::NoMatch, "no_match"),
    (EvaluationReason::Forced, "forced"),
    (EvaluationReason::Sticky, "sticky"),
    (EvaluationReason::Rule, "rule"),
    (EvaluationReason::Allocated, "allocated"),
    (EvaluationReason::Error, "error"),
];

impl EvaluationReason {
    /// The reason as JSON writes it, such as `feature_not_found`, or a package's
    /// own, such as `valid`.
    pub fn as_str(&self) -> &str {
        if let Self::Package(reason) = self {
            return reason;
        }
        REASONS
            .iter()
            .find(|(known, _)| known == self)
            .map_or("", |(_, text)| text)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
/// Detailed result information for a flag, variation, variable or package
/// evaluation. Every evaluation has a type, a key and a reason, and an error when
/// the reason is [`EvaluationReason::Error`].
#[allow(missing_docs)]
pub struct Evaluation {
    // A package's evaluation writes its own type, from `package_type`, instead.
    #[serde(rename = "type", skip_serializing_if = "is_entry")]
    pub evaluation_type: EvaluationType,
    /// The datafile entry the evaluation read: the feature's key for flags,
    /// variations and a feature's variables, the feature a module's
    /// `before_evaluation` redirected to when one did, a global variable's own
    /// key, and a package entry's key. A global variable's evaluation has an empty
    /// `feature_key`, which tells it from a feature's variable of the same name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub feature_key: String,
    pub reason: EvaluationReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bucket_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bucket_value: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub traffic: Option<Traffic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub force_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub force: Option<Force>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conditions: Option<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sticky_feature: Option<EvaluatedFeature>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variation: Option<Variation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variation_value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variable_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variable_value: Option<VariableValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variable_schema: Option<ResolvedVariableSchema>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variable: Option<GlobalVariable>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variable_override_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variable_override_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variable_override_path: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variable_override_paths: Option<Vec<Vec<String>>>,
    /// A package's answer, such as a schema validation's `{ "valid": true }`.
    /// Only a package's evaluation has it. Shared, so a package can answer the
    /// same details every time without copying them.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_details"
    )]
    pub details: Option<Arc<JsonValue>>,
    // A package's own type, such as `schema`, for every evaluation of type Entry and
    // only for those, written as `type`. A boxed text keeps the evaluation small.
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub(crate) package_type: Option<Box<str>>,
    #[serde(skip)]
    pub(crate) requirement_cycle: bool,
    #[serde(skip)]
    pub(crate) requirement_input_error: bool,
    #[serde(skip)]
    pub(crate) deferred_traffic_index: Option<usize>,
    #[serde(skip)]
    pub(crate) deferred_variation_index: Option<usize>,
    #[serde(skip)]
    pub(crate) shared_composition_value: Option<Arc<VariableValue>>,
}

pub(crate) type SegmentSource =
    Arc<dyn Fn(&str) -> Option<Arc<crate::normalize::NormalizedSegment>> + Send + Sync>;

#[derive(Clone)]
/// Options passed through the module evaluation lifecycle.
#[allow(missing_docs)]
pub struct EvaluateOptions {
    pub evaluation_type: EvaluationType,
    pub feature_key: String,
    pub variable_key: Option<String>,
    pub dependency_of: Option<EvaluationDependency>,
    pub dependency_purpose: Option<DependencyPurpose>,
    pub context: Context,
    pub default_variation_value: Option<String>,
    pub default_variable_value: Option<VariableValue>,
    pub(crate) global_variable: bool,
    pub(crate) plain_getter: bool,
    pub(crate) sticky_features: Arc<StickyFeatures>,
    pub(crate) sticky_variables: Arc<StickyVariables>,
    pub(crate) session: Arc<EvaluationSession>,
    pub(crate) data: Arc<EvaluationData>,
    pub(crate) modules: Arc<Vec<Arc<dyn FeaturevisorModule>>>,
    pub(crate) module_source: Option<crate::instance::WeakFeaturevisor>,
    pub(crate) report: Arc<dyn Fn(Diagnostic) + Send + Sync>,
    pub(crate) should_report: Arc<dyn Fn(LogLevel) -> bool + Send + Sync>,
    pub(crate) live_state: Option<Arc<dyn Fn() -> LiveState + Send + Sync>>,
    pub(crate) segment_source: Option<SegmentSource>,
    pub(crate) seen_generation: u64,
    pub(crate) stored_context_snapshot: Context,
    pub(crate) call_context: Context,
    pub(crate) synthetic_segment_gate: bool,
    pub(crate) entry: Option<DependencyEntry>,
    /// Set for the reads `get_feature_evaluations` and
    /// `get_global_variable_evaluations` make, passed down the call rather than
    /// kept on the instance, since evaluations run on several threads at once.
    pub(crate) bulk: bool,
}

#[derive(Clone)]
pub(crate) struct LiveState {
    pub generation: u64,
    pub stored_context: Context,
    pub sticky_features: Arc<StickyFeatures>,
    pub sticky_variables: Arc<StickyVariables>,
    pub data: Arc<EvaluationData>,
    pub modules: Arc<Vec<Arc<dyn FeaturevisorModule>>>,
}

/// The immediate evaluation which requested an internal prerequisite read,
/// which can gain fields.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct EvaluationDependency {
    /// Kind of the immediate parent evaluation.
    pub evaluation_type: EvaluationType,
    /// Feature key, absent for a global variable parent.
    pub feature_key: Option<String>,
    /// Variable key, present for feature or global variable parents.
    pub variable_key: Option<String>,
    /// The package's entry, such as schema `signUp`, when the requester is one.
    pub entry: Option<DependencyEntry>,
}

/// An entry of a datafile section that requested a read through its conditions,
/// which can gain fields.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DependencyEntry {
    /// The kind of entry, such as `"schema"`.
    pub kind: String,
    /// The entry's key, such as `"signUp"`.
    pub key: Option<String>,
}

/// The reason for an internal getter read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DependencyPurpose {
    /// A comparison used to select eligibility.
    Condition,
    /// A value consumed by a composition.
    Composition,
}

#[derive(Clone)]
struct DependencyKey {
    dependency_of: Option<EvaluationDependency>,
    dependency_purpose: Option<DependencyPurpose>,
    evaluation_type: EvaluationType,
    feature_key: String,
    variable_key: Option<String>,
    global_variable: bool,
    context: Context,
    sticky_features: Arc<StickyFeatures>,
    sticky_variables: Arc<StickyVariables>,
    datafile: usize,
    modules: Vec<usize>,
    generation: u64,
}

impl PartialEq for DependencyKey {
    fn eq(&self, other: &Self) -> bool {
        self.dependency_of == other.dependency_of
            && self.dependency_purpose == other.dependency_purpose
            && self.evaluation_type == other.evaluation_type
            && self.feature_key == other.feature_key
            && self.variable_key == other.variable_key
            && self.global_variable == other.global_variable
            && same_context(&self.context, &other.context)
            && Arc::ptr_eq(&self.sticky_features, &other.sticky_features)
            && Arc::ptr_eq(&self.sticky_variables, &other.sticky_variables)
            && self.datafile == other.datafile
            && self.modules == other.modules
            && self.generation == other.generation
    }
}

#[derive(Default)]
pub(crate) struct EvaluationSession {
    // Ordinary roots need no heap allocated frame table. Dependency reads still
    // check both root identities before entering the shared frame map.
    roots: Mutex<[Option<EvaluationFrameIdentity>; 2]>,
    frames: Mutex<HashMap<EvaluationFrameIdentity, usize>>,
    memo: Mutex<Vec<(DependencyKey, Evaluation)>>,
    segments: Mutex<HashSet<String>>,
    depth: AtomicUsize,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct EvaluationFrameIdentity {
    evaluation_type: EvaluationType,
    feature_key: String,
    variable_key: Option<String>,
    global_variable: bool,
}

impl EvaluationFrameIdentity {
    fn from_options(options: &EvaluateOptions) -> Self {
        Self {
            evaluation_type: options.evaluation_type,
            feature_key: options.feature_key.clone(),
            variable_key: options.variable_key.clone(),
            global_variable: options.global_variable,
        }
    }
}

struct EvaluationFrameGuard {
    session: Arc<EvaluationSession>,
    identities: [Option<EvaluationFrameIdentity>; 2],
    root: bool,
    entered: bool,
}

impl EvaluationFrameGuard {
    fn new(session: Arc<EvaluationSession>) -> Self {
        Self {
            session,
            identities: [None, None],
            root: false,
            entered: false,
        }
    }

    fn enter(&mut self, identity: EvaluationFrameIdentity) -> Result<(), &'static str> {
        self.root = self.session.depth.load(Ordering::Relaxed) == 0;
        if self.root {
            self.session.roots.lock().unwrap_or_else(|e| e.into_inner())[0] = Some(identity);
            self.session.depth.fetch_add(1, Ordering::Relaxed);
            self.entered = true;
            return Ok(());
        }
        let mut frames = self
            .session
            .frames
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if frames.contains_key(&identity)
            || self
                .session
                .roots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .flatten()
                .any(|root| root == &identity)
        {
            return Err("Circular variable requirement");
        }
        if self.session.depth.load(Ordering::Relaxed)
            + self
                .session
                .segments
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len()
            > 256
        {
            return Err("Evaluation dependency depth exceeded");
        }
        frames.insert(identity.clone(), 1);
        self.session.depth.fetch_add(1, Ordering::Relaxed);
        self.identities[0] = Some(identity);
        self.entered = true;
        Ok(())
    }

    fn alias(&mut self, identity: EvaluationFrameIdentity) {
        if self.root {
            self.session.roots.lock().unwrap_or_else(|e| e.into_inner())[1] = Some(identity);
            return;
        }
        let mut frames = self
            .session
            .frames
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *frames.entry(identity.clone()).or_default() += 1;
        self.identities[1] = Some(identity);
    }
}

impl Drop for EvaluationFrameGuard {
    fn drop(&mut self) {
        if self.entered {
            self.session.depth.fetch_sub(1, Ordering::Relaxed);
        }
        if self.root {
            *self.session.roots.lock().unwrap_or_else(|e| e.into_inner()) = [None, None];
            return;
        }
        let mut frames = self
            .session
            .frames
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for identity in self.identities.iter().flatten() {
            if let Some(count) = frames.get_mut(identity) {
                *count -= 1;
                if *count == 0 {
                    frames.remove(identity);
                }
            }
        }
    }
}

impl DependencyKey {
    fn from_options(options: &EvaluateOptions) -> Self {
        Self {
            dependency_of: options.dependency_of.clone(),
            dependency_purpose: options.dependency_purpose,
            evaluation_type: options.evaluation_type,
            feature_key: options.feature_key.clone(),
            variable_key: options.variable_key.clone(),
            global_variable: options.global_variable,
            context: options.context.clone(),
            sticky_features: Arc::clone(&options.sticky_features),
            sticky_variables: Arc::clone(&options.sticky_variables),
            datafile: Arc::as_ptr(&options.data.datafile) as usize,
            modules: options
                .modules
                .iter()
                .map(|module| Arc::as_ptr(module) as *const () as usize)
                .collect(),
            generation: options.seen_generation,
        }
    }
}

/// Whether two context values are the same input, for the memo: doubles by their bits, so
/// `-0` and `0` stay apart and `NaN` is the same as itself, and the memo serves every
/// context whatever it holds, as a session remembers its dependencies.
fn same_value(left: &AttributeValue, right: &AttributeValue) -> bool {
    match (left, right) {
        (AttributeValue::Double(left), AttributeValue::Double(right)) => {
            left.to_bits() == right.to_bits()
        }
        (AttributeValue::Array(left), AttributeValue::Array(right)) => {
            left.len() == right.len() && left.iter().zip(right).all(|(l, r)| same_value(l, r))
        }
        (AttributeValue::Object(left), AttributeValue::Object(right)) => same_context(left, right),
        _ => left == right,
    }
}

fn same_context(
    left: &HashMap<String, AttributeValue>,
    right: &HashMap<String, AttributeValue>,
) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .all(|(key, value)| right.get(key).is_some_and(|other| same_value(value, other)))
}

#[cfg(test)]
mod sticky_key_tests {
    use super::*;

    #[test]
    fn root_frame_tables_allocate_only_on_dependency_handoffs() {
        let session = Arc::new(EvaluationSession::default());
        let identity = |key: &str| EvaluationFrameIdentity {
            evaluation_type: EvaluationType::Flag,
            feature_key: key.into(),
            variable_key: None,
            global_variable: false,
        };
        let mut root = EvaluationFrameGuard::new(Arc::clone(&session));
        root.enter(identity("root")).unwrap();
        root.alias(identity("transformed"));
        assert_eq!(session.frames.lock().unwrap().capacity(), 0);
        assert_eq!(session.memo.lock().unwrap().capacity(), 0);
        assert_eq!(session.segments.lock().unwrap().capacity(), 0);
        for key in ["root", "transformed"] {
            let mut cycle = EvaluationFrameGuard::new(Arc::clone(&session));
            assert!(cycle.enter(identity(key)).is_err());
        }
        assert_eq!(session.frames.lock().unwrap().capacity(), 0);
        {
            let mut child = EvaluationFrameGuard::new(Arc::clone(&session));
            child.enter(identity("child")).unwrap();
            assert!(session.frames.lock().unwrap().capacity() > 0);
            assert_eq!(session.depth.load(Ordering::Relaxed), 2);
        }
        assert!(session.frames.lock().unwrap().is_empty());
        assert_eq!(session.depth.load(Ordering::Relaxed), 1);
        drop(root);
        assert_eq!(session.depth.load(Ordering::Relaxed), 0);
        assert!(session.roots.lock().unwrap().iter().all(Option::is_none));
    }

    #[test]
    fn sticky_keys_share_readonly_maps_without_structural_comparison() {
        for size in [0, 100, 1000, 5000] {
            let features = Arc::new(
                (0..size)
                    .map(|index| {
                        (
                            format!("unrelated{index}"),
                            crate::types::EvaluatedFeature {
                                enabled: true,
                                variation: None,
                                variables: None,
                            },
                        )
                    })
                    .collect(),
            );
            let variables = Arc::new(
                (0..size)
                    .map(|index| (format!("unrelated{index}"), VariableValue::Integer(index)))
                    .collect(),
            );
            let key = DependencyKey {
                dependency_of: None,
                dependency_purpose: None,
                evaluation_type: EvaluationType::Variable,
                feature_key: String::new(),
                variable_key: Some("leaf".into()),
                global_variable: true,
                context: Context::default(),
                sticky_features: Arc::clone(&features),
                sticky_variables: Arc::clone(&variables),
                datafile: 1,
                modules: vec![1],
                generation: 0,
            };
            let same = key.clone();
            assert!(key == same);
            assert!(Arc::ptr_eq(&key.sticky_features, &features));
            assert!(Arc::ptr_eq(&key.sticky_variables, &variables));
            let mut new_owner = key.clone();
            new_owner.sticky_variables = Arc::new((*variables).clone());
            assert!(key != new_owner);
            let mut new_generation = key.clone();
            new_generation.generation += 1;
            assert!(key != new_generation);
            let mut new_context = key.clone();
            new_context
                .context
                .insert("changed".into(), AttributeValue::Boolean(true));
            assert!(key != new_context);
        }
    }
}

#[derive(Clone)]
pub(crate) struct EvaluationData {
    pub datafile: Arc<DatafileContent>,
    pub regex_cache: Arc<RwLock<HashMap<String, regex::Regex>>>,
    pub condition_cache: Arc<ConditionCache>,
}

#[derive(Debug)]
pub(crate) enum EvaluationError {
    Dependency(String),
    Input(String),
    Evaluation(String),
    InvalidSelector,
    /// A comparison written wrongly, which the leaf that meets it answers as
    /// not matching, so it never leaves the conditions it was found in.
    Malformed,
}

impl std::fmt::Display for EvaluationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dependency(message) | Self::Input(message) | Self::Evaluation(message) => {
                formatter.write_str(message)
            }
            Self::InvalidSelector => formatter.write_str("Invalid conditions"),
            Self::Malformed => formatter.write_str("Malformed condition"),
        }
    }
}

type EvaluationResult<T> = Result<T, EvaluationError>;

fn callback<T>(f: impl FnOnce() -> T) -> EvaluationResult<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .map_err(|error| EvaluationError::Evaluation(panic_message(error.as_ref())))
}

fn dependency_result(evaluation: &Evaluation) -> EvaluationResult<()> {
    if evaluation.requirement_cycle {
        Err(EvaluationError::Dependency(
            evaluation.error.clone().unwrap_or_default(),
        ))
    } else if evaluation.requirement_input_error {
        Err(EvaluationError::Input(
            evaluation.error.clone().unwrap_or_default(),
        ))
    } else {
        Ok(())
    }
}

fn error_evaluation(options: &EvaluateOptions, error: EvaluationError) -> Evaluation {
    let mut evaluation = basic(
        options.evaluation_type,
        options.feature_key.clone(),
        EvaluationReason::Error,
    );
    evaluation.key = entry_key(options);
    evaluation.variable_key = options.variable_key.clone();
    evaluation.requirement_cycle = matches!(error, EvaluationError::Dependency(_));
    evaluation.requirement_input_error = matches!(error, EvaluationError::Input(_));
    evaluation.error = Some(match error {
        EvaluationError::Dependency(message)
        | EvaluationError::Input(message)
        | EvaluationError::Evaluation(message) => message,
        EvaluationError::InvalidSelector => "Invalid selector".into(),
        EvaluationError::Malformed => "Malformed condition".into(),
    });
    // A dependency failure fails the complete public call. Nested getters pass it
    // upwards, so only the call that started the session reports it.
    if options.dependency_of.is_some()
        && (evaluation.requirement_cycle || evaluation.requirement_input_error)
    {
        return evaluation;
    }
    if options.global_variable {
        let mut diagnostic = Diagnostic::new(
            LogLevel::Error,
            "evaluation_error",
            "Global variable evaluation failed",
        );
        diagnostic.original_error = evaluation.error.clone();
        diagnostic.details = serde_json::to_value(&evaluation)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .map(|value| value.into_iter().collect())
            .unwrap_or_default();
        (options.report)(diagnostic);
    } else {
        apply_diagnostic(
            options,
            &evaluation,
            LogLevel::Error,
            "evaluation_error",
            "Error during evaluation",
        );
    }
    evaluation
}

impl EvaluationData {
    pub(crate) fn regex(&self, pattern: &str, flags: &str) -> Result<regex::Regex, String> {
        let key = format!("{pattern}\u{0}{flags}");
        if let Ok(cache) = self.regex_cache.read() {
            if let Some(regex) = cache.get(&key) {
                return Ok(regex.clone());
            }
        }
        let mut prefix = String::new();
        for flag in flags.chars() {
            match flag {
                'g' => {}
                'i' | 'm' | 's' => {
                    if !prefix.contains(flag) {
                        prefix.push(flag);
                    }
                }
                other => return Err(format!("invalid regular expression flag '{other}'")),
            }
        }
        let source = if prefix.is_empty() {
            normalize_portable_regex(pattern, flags)
        } else {
            format!("(?{prefix}){}", normalize_portable_regex(pattern, flags))
        };
        let regex = regex::Regex::new(&source).map_err(|error| error.to_string())?;
        if let Ok(mut cache) = self.regex_cache.write() {
            cache.insert(key, regex.clone());
        }
        Ok(regex)
    }

    fn get_feature(&self, key: &str, report: &dyn Fn(Diagnostic)) -> Option<Arc<Feature>> {
        crate::normalize::features(&self.condition_cache.entities, &self.datafile, key, report)
    }

    fn matched_traffic<'a>(
        &self,
        feature: &'a Feature,
        options: &EvaluateOptions,
    ) -> EvaluationResult<Option<(usize, &'a Traffic)>> {
        for (index, traffic) in feature.traffic.iter().enumerate() {
            if let Some(conditions) = &traffic.conditions {
                if selector_matches(conditions, options)? {
                    return Ok(Some((index, traffic)));
                }
            }
        }
        Ok(None)
    }

    fn matched_allocation<'a>(
        &self,
        traffic: &'a Traffic,
        bucket_value: u32,
    ) -> Option<&'a Allocation> {
        traffic.allocation.as_ref()?.iter().find(|allocation| {
            allocation.range[0] <= bucket_value as f64 && allocation.range[1] >= bucket_value as f64
        })
    }

    fn matched_force<'a>(
        &self,
        feature: &'a Feature,
        options: &EvaluateOptions,
    ) -> EvaluationResult<(Option<&'a Force>, Option<usize>)> {
        let Some(forces) = feature.force.as_ref() else {
            return Ok((None, None));
        };
        for (index, force) in forces.iter().enumerate() {
            if let Some(conditions) = &force.conditions {
                if selector_matches(conditions, options)? {
                    return Ok((Some(force), Some(index)));
                }
            }
        }
        Ok((None, None))
    }
}

/// An evaluation as a diagnostic shows it: as a detailed getter returns it, with
/// `key`, which a value getter's evaluation gets only where someone sees it, so it
/// goes into the text here rather than into every evaluation.
fn evaluation_json(evaluation: &Evaluation, options: &EvaluateOptions) -> JsonValue {
    let mut value = serde_json::to_value(evaluation).unwrap_or(JsonValue::Null);
    if evaluation.key.is_empty() {
        if let Some(fields) = value.as_object_mut() {
            fields.insert("key".into(), JsonValue::String(entry_key(options)));
        }
    }
    value
}

fn diag_for(
    evaluation: &Evaluation,
    options: &EvaluateOptions,
    level: LogLevel,
    code: &str,
    message: &str,
) -> Diagnostic {
    let mut diagnostic = Diagnostic::new(level, code, message);
    diagnostic.details.insert(
        "featureKey".to_string(),
        JsonValue::String(evaluation.feature_key.clone()),
    );
    diagnostic.details.insert(
        "reason".to_string(),
        serde_json::to_value(&evaluation.reason).unwrap_or(JsonValue::Null),
    );
    if let Some(variable_key) = &evaluation.variable_key {
        diagnostic.details.insert(
            "variableKey".to_string(),
            JsonValue::String(variable_key.clone()),
        );
    }
    if let Some(error) = &evaluation.error {
        diagnostic.original_error = Some(error.clone());
    }
    diagnostic.details.insert(
        "evaluation".to_string(),
        evaluation_json(evaluation, options),
    );
    diagnostic
}

fn apply_diagnostic(
    options: &EvaluateOptions,
    evaluation: &Evaluation,
    level: LogLevel,
    code: &str,
    message: &str,
) {
    if (options.should_report)(level) {
        if evaluation.deferred_traffic_index.is_some()
            || evaluation.deferred_variation_index.is_some()
        {
            let mut detailed = evaluation.clone();
            materialize_details(&mut detailed, options);
            (options.report)(diag_for(&detailed, options, level, code, message));
        } else {
            (options.report)(diag_for(evaluation, options, level, code, message));
        }
    }
}

fn materialize_details(evaluation: &mut Evaluation, options: &EvaluateOptions) {
    if options.global_variable && evaluation.variable.is_none() {
        evaluation.variable = evaluation.variable_key.as_deref().and_then(|key| {
            crate::normalize::variables(
                &options.data.condition_cache.entities,
                &options.data.datafile,
                key,
                options.report.as_ref(),
            )
            .map(|variable| crate::normalize::public_variable(&variable))
        });
    }
    if let Some(index) = evaluation.deferred_traffic_index.take() {
        evaluation.traffic = options
            .data
            .get_feature(&evaluation.feature_key, options.report.as_ref())
            .and_then(|feature| feature.traffic.get(index).cloned());
    }
    if let Some(index) = evaluation.deferred_variation_index.take() {
        evaluation.variation = options
            .data
            .get_feature(&evaluation.feature_key, options.report.as_ref())
            .and_then(|feature| {
                feature
                    .variations
                    .as_ref()
                    .and_then(|variations| variations.get(index))
                    .cloned()
            });
        evaluation.variation_value = None;
    }
}

fn set_traffic(
    evaluation: &mut Evaluation,
    options: &EvaluateOptions,
    index: Option<usize>,
    traffic: &Traffic,
) {
    if options.plain_getter && options.modules.is_empty() {
        evaluation.deferred_traffic_index = index;
    } else {
        evaluation.traffic = Some(traffic.clone());
    }
}

fn set_variation(
    evaluation: &mut Evaluation,
    options: &EvaluateOptions,
    index: usize,
    variation: &Variation,
) {
    if options.plain_getter && options.modules.is_empty() {
        evaluation.variation_value = Some(variation.value.clone());
        evaluation.deferred_variation_index = Some(index);
    } else {
        evaluation.variation = Some(variation.clone());
    }
}

fn refresh_live_state(options: &mut EvaluateOptions) {
    let Some(refresh) = &options.live_state else {
        return;
    };
    let live = refresh();
    if live.generation == options.seen_generation {
        return;
    }
    // State setters invalidate memo entries without replacing effective context.
    options.stored_context_snapshot = live.stored_context;
    options.sticky_features = live.sticky_features;
    options.sticky_variables = live.sticky_variables;
    options.data = live.data;
    options.modules = live.modules;
    options.seen_generation = live.generation;
}

pub(crate) fn module_options(options: &EvaluateOptions) -> EvaluateOptions {
    let mut public = options.clone();
    public.session = Arc::new(EvaluationSession::default());
    public.live_state = None;
    public.segment_source = None;
    public.modules = Arc::new(Vec::new());
    public.module_source = None;
    public.report = Arc::new(|_| {});
    public.should_report = Arc::new(|_| false);
    public
}

/// Runs every module's `before_evaluation` in registration order, each on what the one
/// before it returned, and applies what the last returned only once every module has: the
/// phase applies whole or not at all, so a module that panics leaves none of the changes
/// before it, and the failed evaluation is named and observed as the application asked.
/// Modules see a copy without the SDK's own fields, made once for the phase, and only the
/// fields a module can set come back. A package's type and entry stay its own.
fn before_phase(
    modules: &[Arc<dyn FeaturevisorModule>],
    options: &mut EvaluateOptions,
    package: bool,
) -> EvaluationResult<()> {
    if modules.is_empty() {
        return Ok(());
    }
    let mut phase = module_options(options);
    for module in modules {
        phase = callback(|| module.before_evaluation(phase))?;
    }
    if !package {
        options.evaluation_type = phase.evaluation_type;
    }
    options.feature_key = phase.feature_key;
    options.variable_key = phase.variable_key;
    options.context = phase.context;
    options.default_variation_value = phase.default_variation_value;
    options.default_variable_value = phase.default_variable_value;
    Ok(())
}

impl EvaluateOptions {
    /// The package's entry, such as schema `signUp`, when the evaluation is a
    /// package's own, made by [`crate::ModuleApi::evaluate`] or
    /// [`crate::ModuleApi::read`], with an [`EvaluationType::Entry`] type.
    pub fn entry(&self) -> Option<&DependencyEntry> {
        self.entry.as_ref()
    }
}

fn serialize_details<S: serde::Serializer>(
    details: &Option<Arc<JsonValue>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    details.as_deref().serialize(serializer)
}

fn is_entry(evaluation_type: &EvaluationType) -> bool {
    *evaluation_type == EvaluationType::Entry
}

/// Read by hand, so a package's own type, such as `schema`, reads back as
/// [`EvaluationType::Entry`] with that type kept, and a round trip is equal. Every
/// other field reads as a derived reader would, an absent text as empty and an
/// absent option as `None`.
impl<'de> Deserialize<'de> for Evaluation {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        type Fields = serde_json::Map<String, JsonValue>;
        fn field<T: serde::de::DeserializeOwned + Default, E: Error>(
            fields: &mut Fields,
            key: &'static str,
        ) -> Result<T, E> {
            fields
                .remove(key)
                .map_or_else(|| Ok(T::default()), |value| serde_json::from_value(value))
                .map_err(E::custom)
        }
        let mut fields = Fields::deserialize(deserializer)?;
        let (evaluation_type, package_type) = match fields.remove("type") {
            Some(JsonValue::String(text)) => match text.as_str() {
                "flag" => (EvaluationType::Flag, None),
                "variation" => (EvaluationType::Variation, None),
                "variable" => (EvaluationType::Variable, None),
                _ => (EvaluationType::Entry, Some(text.into_boxed_str())),
            },
            Some(other) => return Err(D::Error::custom(format!("invalid type {other}"))),
            None => return Err(D::Error::missing_field("type")),
        };
        let reason = match fields.remove("reason") {
            Some(value) => serde_json::from_value(value).map_err(D::Error::custom)?,
            None => return Err(D::Error::missing_field("reason")),
        };
        let mut evaluation = basic(evaluation_type, field(&mut fields, "featureKey")?, reason);
        evaluation.package_type = package_type;
        evaluation.key = field(&mut fields, "key")?;
        evaluation.bucket_key = field(&mut fields, "bucketKey")?;
        evaluation.bucket_value = field(&mut fields, "bucketValue")?;
        evaluation.rule_key = field(&mut fields, "ruleKey")?;
        evaluation.error = field(&mut fields, "error")?;
        evaluation.enabled = field(&mut fields, "enabled")?;
        evaluation.traffic = field(&mut fields, "traffic")?;
        evaluation.force_index = field(&mut fields, "forceIndex")?;
        evaluation.force = field(&mut fields, "force")?;
        evaluation.conditions = field(&mut fields, "conditions")?;
        evaluation.sticky_feature = field(&mut fields, "stickyFeature")?;
        evaluation.variation = field(&mut fields, "variation")?;
        evaluation.variation_value = field(&mut fields, "variationValue")?;
        evaluation.variable_key = field(&mut fields, "variableKey")?;
        evaluation.variable_value = field(&mut fields, "variableValue")?;
        evaluation.variable_schema = field(&mut fields, "variableSchema")?;
        evaluation.variable = field(&mut fields, "variable")?;
        evaluation.variable_override_index = field(&mut fields, "variableOverrideIndex")?;
        evaluation.variable_override_key = field(&mut fields, "variableOverrideKey")?;
        evaluation.variable_override_path = field(&mut fields, "variableOverridePath")?;
        evaluation.variable_override_paths = field(&mut fields, "variableOverridePaths")?;
        evaluation.details = field::<Option<JsonValue>, _>(&mut fields, "details")?.map(Arc::new);
        Ok(evaluation)
    }
}

impl Evaluation {
    /// The evaluation's type as text, as JavaScript names it and JSON writes it:
    /// `flag`, `variation` or `variable`, or for a package's evaluation, of type
    /// [`EvaluationType::Entry`], the package's own type, such as `schema`, the
    /// kind its request named. A module that reports evaluations of every type
    /// names them by it.
    pub fn type_name(&self) -> &str {
        if let Some(package_type) = &self.package_type {
            return package_type;
        }
        match self.evaluation_type {
            EvaluationType::Flag => "flag",
            EvaluationType::Variation => "variation",
            EvaluationType::Variable => "variable",
            EvaluationType::Entry => "entry",
        }
    }
}

/// The datafile entry an evaluation reads, its `key`: the feature's key, after
/// every `before_evaluation`, or a global variable's own.
fn entry_key(options: &EvaluateOptions) -> String {
    if options.global_variable {
        options.variable_key.clone().unwrap_or_default()
    } else {
        options.feature_key.clone()
    }
}

/// A package's evaluation of its entry, its type and key moved in: the answer's
/// reason and details, or `error` with the failure.
pub(crate) fn package_evaluation(
    package_type: String,
    key: String,
    reason: EvaluationReason,
    details: Option<Arc<JsonValue>>,
    error: Option<String>,
) -> Evaluation {
    let mut evaluation = basic(EvaluationType::Entry, String::new(), reason);
    evaluation.key = key;
    evaluation.details = details;
    evaluation.error = error;
    evaluation.package_type = Some(package_type.into_boxed_str());
    evaluation
}

/// A package's reason from its text, `error` meaning what it means in every type.
/// A package's reason from its text: a text another reason has, such as
/// `feature_not_found`, is that reason, as reading it from JSON gives it.
pub(crate) fn package_reason(reason: Cow<'static, str>) -> EvaluationReason {
    REASONS
        .iter()
        .find(|(_, text)| *text == reason)
        .map_or(EvaluationReason::Package(reason), |(known, _)| {
            known.clone()
        })
}

/// Hands an evaluation the caller gets to every module in `observers`, with where it
/// came from: `dependency` when another evaluation asked for it, `bulk` for the reads
/// the bulk getters make, and `application` otherwise. A dependency that failed is
/// not handed on, since its failure reaches the evaluation that asked for it. An
/// observer that panics changes nothing, and is reported once per module and
/// datafile revision.
pub(crate) fn observe(
    observers: &[Arc<dyn FeaturevisorModule>],
    evaluation: &Evaluation,
    options: &EvaluateOptions,
) {
    if options.dependency_of.is_some()
        && (evaluation.requirement_cycle || evaluation.requirement_input_error)
    {
        return;
    }
    let source = if options.dependency_of.is_some() {
        EvaluationSource::Dependency
    } else if options.bulk {
        EvaluationSource::Bulk
    } else {
        EvaluationSource::Application
    };
    let observed = ObserveEvaluationOptions::new(source, &options.context);
    for module in observers {
        let Err(error) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            module.observe_evaluation(evaluation, &observed)
        })) else {
            continue;
        };
        let first = options
            .module_source
            .as_ref()
            .map_or(true, |source| source.first_observer_failure(module));
        if !first {
            continue;
        }
        let mut diagnostic = Diagnostic::new(
            LogLevel::Error,
            "module_observer_error",
            "observeEvaluation failed",
        );
        diagnostic.module_name = module.name().map(str::to_string);
        diagnostic.original_error = Some(panic_message(error.as_ref()));
        diagnostic
            .details
            .insert("type".into(), evaluation.type_name().into());
        diagnostic
            .details
            .insert("key".into(), JsonValue::String(evaluation.key.clone()));
        (options.report)(diagnostic);
    }
}

/// Every module's `before_evaluation` in registration order, as a getter runs them,
/// for a package's own entry, keeping what each module's options would otherwise lose.
pub(crate) fn before_modules(mut options: EvaluateOptions) -> Result<EvaluateOptions, String> {
    let modules = Arc::clone(&options.modules);
    before_phase(&modules, &mut options, true).map_err(|error| error.to_string())?;
    if !modules.is_empty() {
        if let Some(refresh) = &options.live_state {
            let current = refresh();
            options.sticky_features = current.sticky_features;
            options.sticky_variables = current.sticky_variables;
            options.data = current.data;
        }
    }
    Ok(options)
}

pub(crate) fn evaluate_with_modules(options: EvaluateOptions) -> Evaluation {
    // Grow only when needed, without moving callbacks off the calling thread.
    stacker::maybe_grow(256 * 1024, 4 * 1024 * 1024, || {
        evaluate_with_modules_on_stack(options)
    })
}

fn evaluate_with_modules_on_stack(mut options: EvaluateOptions) -> Evaluation {
    if options.dependency_of.is_some() {
        refresh_live_state(&mut options);
    }
    let mut frames = EvaluationFrameGuard::new(Arc::clone(&options.session));
    let original_frame = EvaluationFrameIdentity::from_options(&options);
    let module_frame = (!options.modules.is_empty()).then(|| original_frame.clone());
    if let Err(message) = frames.enter(original_frame) {
        let mut cycle = basic(
            options.evaluation_type,
            options.feature_key.clone(),
            EvaluationReason::Error,
        );
        cycle.key = entry_key(&options);
        cycle.variable_key = options.variable_key.clone();
        cycle.error = Some(message.to_string());
        cycle.requirement_cycle = true;
        return cycle;
    }
    let start_generation = options.seen_generation;
    let dependency_key = options
        .dependency_of
        .as_ref()
        .map(|_| DependencyKey::from_options(&options));
    if let Some(key) = &dependency_key {
        if let Some(cached) = options
            .session
            .memo
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, evaluation)| evaluation.clone())
        {
            return cached;
        }
    }
    // The membership the after phase read, which says whether the observe phase reads it again.
    let mut observers = None;
    let result = (|| -> EvaluationResult<Evaluation> {
        let modules = Arc::clone(&options.modules);
        before_phase(&modules, &mut options, false)?;
        if let Some(original_frame) = &module_frame {
            let transformed_frame = EvaluationFrameIdentity::from_options(&options);
            if &transformed_frame != original_frame {
                frames.alias(transformed_frame);
            }
        }
        if !modules.is_empty() {
            if options.dependency_of.is_some() {
                refresh_live_state(&mut options);
            } else {
                if let Some(refresh) = &options.live_state {
                    let current = refresh();
                    options.sticky_features = current.sticky_features;
                    options.sticky_variables = current.sticky_variables;
                    options.data = current.data;
                }
            }
        }
        let mut evaluation = evaluate(&options)?;
        let after_modules = options
            .module_source
            .as_ref()
            .map(|source| source.modules())
            .unwrap_or_else(|| Arc::clone(&options.modules));
        // `key` goes on what someone sees: a detailed getter's caller, a module or an
        // observer. A value getter's evaluation is seen by nobody.
        if !options.plain_getter || !after_modules.is_empty() {
            evaluation.key = entry_key(&options);
        }
        if !after_modules.is_empty() {
            materialize_details(&mut evaluation, &options);
        }
        apply_defaults(&mut evaluation, &options);
        if !after_modules.is_empty() {
            // One copy for the phase, which every module reads.
            let view = module_options(&options);
            for module in after_modules.iter() {
                evaluation = callback(|| module.after_evaluation(evaluation, &view))?;
                // A new evaluation without a key keeps the one it replaced, before the next
                // module or an observer sees it. It is the key set above.
                if evaluation.key.is_empty() {
                    evaluation.key = entry_key(&options);
                }
            }
        }
        observers = Some(after_modules);
        if options.global_variable {
            if evaluation.reason != EvaluationReason::Sticky
                && evaluation
                    .variable
                    .as_ref()
                    .is_some_and(|variable| variable.deprecated == Some(true))
            {
                // Its handlers may add a module, so the observe phase reads the membership.
                observers = None;
                let variable_key = evaluation.variable_key.clone().unwrap_or_default();
                let mut diagnostic = Diagnostic::new(
                    LogLevel::Warn,
                    "deprecated_variable",
                    format!("Variable \"{variable_key}\" is deprecated"),
                );
                diagnostic
                    .details
                    .insert("variableKey".to_string(), JsonValue::String(variable_key));
                diagnostic.details.insert(
                    "evaluation".to_string(),
                    evaluation_json(&evaluation, &options),
                );
                options.report.as_ref()(diagnostic);
            }
            if (options.should_report)(LogLevel::Debug) {
                observers = None;
                let mut diagnostic = Diagnostic::new(
                    LogLevel::Debug,
                    format_reason(&evaluation.reason),
                    "Global variable evaluated",
                );
                let missing_variable = if evaluation.variable.is_none()
                    && options.plain_getter
                    && options.modules.is_empty()
                {
                    evaluation
                        .variable_key
                        .as_ref()
                        .and_then(|key| options.data.datafile.variables.get(key))
                } else {
                    None
                };
                let enriched = missing_variable.map(|variable| {
                    let mut detailed = evaluation.clone();
                    detailed.variable = Some(variable.clone());
                    detailed
                });
                let diagnostic_evaluation = enriched.as_ref().unwrap_or(&evaluation);
                diagnostic.details = match evaluation_json(diagnostic_evaluation, &options) {
                    JsonValue::Object(fields) => fields.into_iter().collect(),
                    _ => HashMap::new(),
                };
                options.report.as_ref()(diagnostic);
            }
        }
        if !options.plain_getter {
            materialize_details(&mut evaluation, &options);
        }
        Ok(evaluation)
    })();
    let mut outcome = match result {
        Ok(evaluation) => evaluation,
        // Named as a successful evaluation would be: by the options after every
        // before_evaluation that ran, so the feature a module redirected to is the one
        // named, and observers get the context those modules left.
        Err(error) => {
            let mut evaluation = error_evaluation(&options, error);
            // The call's default applies whatever failed: a module's phase, the evaluation
            // itself or its dependencies. A dependency read for another evaluation runs
            // without the caller's defaults, so it never gets them.
            apply_defaults(&mut evaluation, &options);
            evaluation
        }
    };
    // Observed once the evaluation's session has ended, on what the caller gets, so an
    // observer that evaluates starts a session of its own.
    drop(frames);
    // The observe phase uses the membership installed when it starts, as every phase
    // does, so a module the after phase removed and closed no longer observes. It is
    // read again unless the after phase had no modules and nothing of the application's
    // ran since, such as a diagnostic's handler: then nothing could have installed one,
    // and a getter without modules reads nothing more.
    let observers = match observers {
        Some(after) if after.is_empty() => after,
        _ => options
            .module_source
            .as_ref()
            .map(|source| source.modules())
            .unwrap_or_else(|| Arc::clone(&options.modules)),
    };
    if !observers.is_empty() {
        // A module that joined after the after phase, with none before it, sees a value
        // getter's evaluation, which has no key until someone sees it.
        if outcome.key.is_empty() {
            outcome.key = entry_key(&options);
        }
        observe(&observers, &outcome, &options);
    }
    if options.dependency_of.is_some() && options.evaluation_type == EvaluationType::Variable {
        // Memoize ordinary getter values, including failed JSON reads, rather
        // than decoding the raw evaluation again on every dependency hit.
        let value = outcome
            .variable_value
            .take()
            .and_then(|value| normalize_owned_variable(value, &outcome, options.report.as_ref()));
        if options.dependency_purpose == Some(DependencyPurpose::Composition) {
            // Composition borrows the getter value; condition snapshots remain owned.
            outcome.shared_composition_value = value.map(Arc::new);
        } else {
            outcome.variable_value = value;
        }
        outcome.variable = None;
        outcome.variable_schema = None;
    }
    if let Some(key) = dependency_key {
        let stable = options
            .live_state
            .as_ref()
            .map_or(true, |refresh| refresh().generation == start_generation);
        if stable && !outcome.requirement_cycle && !outcome.requirement_input_error {
            options
                .session
                .memo
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push((key, minimal_dependency_evaluation(&outcome)));
        }
    }
    outcome
}

/// The call's default variation or variable value, for an evaluation that found none.
fn apply_defaults(evaluation: &mut Evaluation, options: &EvaluateOptions) {
    if let Some(default) = &options.default_variation_value {
        if evaluation.evaluation_type == EvaluationType::Variation
            && evaluation.variation_value.is_none()
            && evaluation.variation.is_none()
        {
            evaluation.variation_value = Some(default.clone());
        }
    }
    if let Some(default) = &options.default_variable_value {
        if evaluation.evaluation_type == EvaluationType::Variable
            && evaluation.variable_value.is_none()
        {
            evaluation.variable_value = Some(default.clone());
        }
    }
}

fn minimal_dependency_evaluation(evaluation: &Evaluation) -> Evaluation {
    let mut result = basic(
        evaluation.evaluation_type,
        evaluation.feature_key.clone(),
        evaluation.reason.clone(),
    );
    result.variable_key = evaluation.variable_key.clone();
    result.enabled = evaluation.enabled;
    result.variation_value = evaluation.variation_value.clone().or_else(|| {
        evaluation
            .variation
            .as_ref()
            .map(|variation| variation.value.clone())
    });
    result.variable_value = evaluation.variable_value.clone();
    result.variable_schema = evaluation.variable_schema.clone();
    result.variable = evaluation.variable.clone();
    result.shared_composition_value = evaluation.shared_composition_value.clone();
    result.error = evaluation.error.clone();
    result.requirement_cycle = evaluation.requirement_cycle;
    result.requirement_input_error = evaluation.requirement_input_error;
    result
}

fn evaluate(options: &EvaluateOptions) -> EvaluationResult<Evaluation> {
    if options.global_variable {
        return evaluate_global_variable(options);
    }
    evaluate_feature(options, false)
}

fn evaluate_feature(options: &EvaluateOptions, flag_only: bool) -> EvaluationResult<Evaluation> {
    let type_ = if flag_only {
        EvaluationType::Flag
    } else {
        options.evaluation_type
    };
    let key = options.feature_key.clone();
    let variable_key = options.variable_key.clone();
    let data = &options.data;
    let report = options.report.as_ref();

    if type_ != EvaluationType::Flag {
        // Preserve the outer getter identity for all dependency callbacks. A flag that fails
        // fails this evaluation, which reports it once: every failure is an `Err` here.
        let flag = evaluate_feature(options, true)?;
        if flag.enabled == Some(false) {
            let mut evaluation = Evaluation {
                evaluation_type: type_,
                key: String::new(),
                feature_key: key.clone(),
                reason: EvaluationReason::Disabled,
                bucket_key: None,
                bucket_value: None,
                rule_key: None,
                error: None,
                enabled: Some(false),
                traffic: None,
                force_index: None,
                force: None,
                conditions: None,
                sticky_feature: None,
                variation: None,
                variation_value: None,
                variable_key: variable_key.clone(),
                variable_value: None,
                variable_schema: None,
                variable: None,
                variable_override_index: None,
                variable_override_key: None,
                variable_override_path: None,
                variable_override_paths: None,
                details: None,
                package_type: None,
                requirement_cycle: false,
                requirement_input_error: false,
                deferred_traffic_index: None,
                deferred_variation_index: None,
                shared_composition_value: None,
            };
            if let (EvaluationType::Variable, Some(variable_key)) = (type_, variable_key.as_ref()) {
                if let Some(feature) = data.get_feature(&key, report) {
                    if let Some(schema) = feature
                        .variables_schema
                        .as_ref()
                        .and_then(|schemas| schemas.get(variable_key))
                    {
                        if let Some(value) = &schema.disabled_value {
                            evaluation.reason = EvaluationReason::VariableDisabled;
                            evaluation.variable_value = Some(value.clone());
                            evaluation.variable_schema = Some(schema.clone());
                        } else if schema.use_default_when_disabled == Some(true) {
                            evaluation.reason = EvaluationReason::VariableDefault;
                            evaluation.variable_value = Some(schema.default_value.clone());
                            evaluation.variable_schema = Some(schema.clone());
                        }
                    }
                }
            }
            if type_ == EvaluationType::Variation {
                if let Some(value) = data
                    .get_feature(&key, report)
                    .and_then(|feature| feature.disabled_variation_value.clone())
                {
                    evaluation.reason = EvaluationReason::VariationDisabled;
                    evaluation.variation_value = Some(value);
                }
            }
            apply_diagnostic(
                options,
                &evaluation,
                LogLevel::Debug,
                &format_reason(&evaluation.reason),
                "feature is disabled",
            );
            return Ok(evaluation);
        }
    }

    if let Some(sticky_feature) = options.sticky_features.get(&key) {
        if type_ == EvaluationType::Flag {
            let evaluation = Evaluation {
                evaluation_type: type_,
                key: String::new(),
                feature_key: key.clone(),
                reason: EvaluationReason::Sticky,
                bucket_key: None,
                bucket_value: None,
                rule_key: None,
                error: None,
                enabled: Some(sticky_feature.enabled),
                traffic: None,
                force_index: None,
                force: None,
                conditions: None,
                sticky_feature: Some(sticky_feature.clone()),
                variation: None,
                variation_value: None,
                variable_key: None,
                variable_value: None,
                variable_schema: None,
                variable: None,
                variable_override_index: None,
                variable_override_key: None,
                variable_override_path: None,
                variable_override_paths: None,
                details: None,
                package_type: None,
                requirement_cycle: false,
                requirement_input_error: false,
                deferred_traffic_index: None,
                deferred_variation_index: None,
                shared_composition_value: None,
            };
            apply_diagnostic(
                options,
                &evaluation,
                LogLevel::Debug,
                "sticky",
                "using sticky enabled",
            );
            return Ok(evaluation);
        }
        if type_ == EvaluationType::Variation {
            if let Some(value) = &sticky_feature.variation {
                let evaluation =
                    basic_variation(key.clone(), EvaluationReason::Sticky, Some(value.clone()));
                apply_diagnostic(
                    options,
                    &evaluation,
                    LogLevel::Debug,
                    "sticky",
                    "using sticky variation",
                );
                return Ok(evaluation);
            }
        }
        if let (EvaluationType::Variable, Some(variable_key)) = (type_, variable_key.as_ref()) {
            if let Some(value) = sticky_feature
                .variables
                .as_ref()
                .and_then(|values| values.get(variable_key))
            {
                let evaluation = variable_evaluation(
                    key.clone(),
                    EvaluationReason::Sticky,
                    variable_key.clone(),
                    value.clone(),
                    None,
                );
                apply_diagnostic(
                    options,
                    &evaluation,
                    LogLevel::Debug,
                    "sticky",
                    "using sticky variable",
                );
                return Ok(evaluation);
            }
        }
    }

    let Some(feature) = data.get_feature(&key, report) else {
        let evaluation = basic(type_, key.clone(), EvaluationReason::FeatureNotFound);
        apply_diagnostic(
            options,
            &evaluation,
            LogLevel::Warn,
            "feature_not_found",
            "Feature not found",
        );
        return Ok(evaluation);
    };

    if type_ == EvaluationType::Flag && feature.deprecated == Some(true) {
        let mut diagnostic = Diagnostic::new(
            LogLevel::Warn,
            "deprecated_feature",
            "Feature is deprecated",
        );
        diagnostic
            .details
            .insert("featureKey".to_string(), JsonValue::String(key.clone()));
        report(diagnostic);
    }
    let schema = variable_key.as_ref().and_then(|variable_key| {
        feature
            .variables_schema
            .as_ref()
            .and_then(|schemas| schemas.get(variable_key).cloned())
    });
    if let Some(variable_key) = &variable_key {
        if schema.is_none() {
            let evaluation = variable_evaluation(
                key.clone(),
                EvaluationReason::VariableNotFound,
                variable_key.clone(),
                VariableValue::Null,
                None,
            );
            let mut evaluation = evaluation;
            evaluation.variable_value = None;
            apply_diagnostic(
                options,
                &evaluation,
                LogLevel::Warn,
                "variable_not_found",
                "Variable schema not found",
            );
            return Ok(evaluation);
        }
        if schema
            .as_ref()
            .and_then(|schema| schema.deprecated)
            .unwrap_or(false)
        {
            let mut diagnostic = Diagnostic::new(
                LogLevel::Warn,
                "deprecated_variable",
                "Variable is deprecated",
            );
            diagnostic
                .details
                .insert("featureKey".to_string(), JsonValue::String(key.clone()));
            diagnostic.details.insert(
                "variableKey".to_string(),
                JsonValue::String(variable_key.clone()),
            );
            report(diagnostic);
        }
    }
    if type_ == EvaluationType::Variation
        && feature
            .variations
            .as_ref()
            .map(Vec::is_empty)
            .unwrap_or(true)
    {
        let evaluation = basic(type_, key.clone(), EvaluationReason::NoVariations);
        apply_diagnostic(
            options,
            &evaluation,
            LogLevel::Warn,
            "no_variations",
            "No variations",
        );
        return Ok(evaluation);
    }

    let (force, force_index) = data.matched_force(&feature, options)?;
    if let Some(force_value) = force {
        if type_ == EvaluationType::Flag {
            if let Some(enabled) = force_value.enabled {
                let mut evaluation = basic(type_, key.clone(), EvaluationReason::Forced);
                evaluation.enabled = Some(enabled);
                evaluation.force = Some(force_value.clone());
                evaluation.force_index = force_index;
                apply_diagnostic(
                    options,
                    &evaluation,
                    LogLevel::Debug,
                    "forced",
                    "forced enabled found",
                );
                return Ok(evaluation);
            }
        }
        if type_ == EvaluationType::Variation {
            if let (Some(value), Some(variations)) = (&force_value.variation, &feature.variations) {
                if let Some(variation) = variations
                    .iter()
                    .enumerate()
                    .find(|(_, variation)| &variation.value == value)
                {
                    let mut evaluation = basic(type_, key.clone(), EvaluationReason::Forced);
                    evaluation.force = Some(force_value.clone());
                    evaluation.force_index = force_index;
                    set_variation(&mut evaluation, options, variation.0, variation.1);
                    apply_diagnostic(
                        options,
                        &evaluation,
                        LogLevel::Debug,
                        "forced",
                        "forced variation found",
                    );
                    return Ok(evaluation);
                }
            }
        }
        if let (Some(variable_key), Some(variables)) = (&variable_key, &force_value.variables) {
            if let Some(value) = variables.get(variable_key) {
                let mut evaluation = variable_evaluation(
                    key.clone(),
                    EvaluationReason::Forced,
                    variable_key.clone(),
                    value.clone(),
                    schema.clone(),
                );
                evaluation.force = Some(force_value.clone());
                evaluation.force_index = force_index;
                apply_diagnostic(
                    options,
                    &evaluation,
                    LogLevel::Debug,
                    "forced",
                    "forced variable",
                );
                return Ok(evaluation);
            }
        }
    }

    if type_ == EvaluationType::Flag
        && !variable_selector_matches(feature.conditions.as_ref(), options)?
    {
        let mut evaluation = basic(type_, key.clone(), EvaluationReason::ConditionsUnmet);
        evaluation.conditions = feature
            .conditions
            .as_ref()
            .map(crate::normalize::public_conditions);
        evaluation.enabled = Some(false);
        apply_diagnostic(
            options,
            &evaluation,
            LogLevel::Debug,
            "conditions_unmet",
            "Root conditions did not match",
        );
        return Ok(evaluation);
    }

    // A failure while evaluating fails the evaluation, as a bucket key hook's panic does: it
    // skips after_evaluation, and a variation or variable whose flag failed reports it once.
    let mut bucket_key = get_bucket_key(&key, &feature.bucket_by, &options.context, report)
        .map_err(EvaluationError::Evaluation)?;
    let bucket_key_modules = options
        .module_source
        .as_ref()
        .map(|source| source.modules())
        .unwrap_or_else(|| Arc::clone(&options.modules));
    for module in bucket_key_modules.iter() {
        bucket_key = callback(|| {
            module.bucket_key(ConfigureBucketKeyOptions {
                feature_key: key.clone(),
                context: options.context.clone(),
                bucket_by: feature.bucket_by.clone(),
                bucket_key,
            })
        })?;
    }
    let mut bucket_value = get_bucketed_number(&bucket_key);
    let bucket_value_modules = options
        .module_source
        .as_ref()
        .map(|source| source.modules())
        .unwrap_or_else(|| Arc::clone(&options.modules));
    for module in bucket_value_modules.iter() {
        bucket_value = callback(|| {
            module.bucket_value(ConfigureBucketValueOptions {
                feature_key: key.clone(),
                bucket_key: bucket_key.clone(),
                context: options.context.clone(),
                bucket_value,
            })
        })?;
    }
    let matched = data.matched_traffic(&feature, options)?;
    let traffic_index = matched.map(|(index, _)| index);
    let matched_traffic = matched.map(|(_, traffic)| traffic);
    let matched_allocation = matched_traffic
        .as_ref()
        .and_then(|traffic| data.matched_allocation(traffic, bucket_value));

    if let Some(traffic) = matched_traffic {
        if traffic.percentage == 0.0 {
            let mut evaluation = basic(type_, key.clone(), EvaluationReason::Rule);
            evaluation.bucket_key = Some(bucket_key);
            evaluation.bucket_value = Some(bucket_value);
            evaluation.rule_key = Some(traffic.key.clone());
            set_traffic(&mut evaluation, options, traffic_index, traffic);
            evaluation.enabled = Some(false);
            apply_diagnostic(
                options,
                &evaluation,
                LogLevel::Debug,
                "rule",
                "matched rule with 0 percentage",
            );
            return Ok(evaluation);
        }
        if type_ == EvaluationType::Flag {
            if let Some(enabled) = traffic.enabled {
                let mut evaluation = basic(type_, key.clone(), EvaluationReason::Rule);
                evaluation.bucket_key = Some(bucket_key);
                evaluation.bucket_value = Some(bucket_value);
                evaluation.rule_key = Some(traffic.key.clone());
                set_traffic(&mut evaluation, options, traffic_index, traffic);
                evaluation.enabled = Some(enabled);
                apply_diagnostic(
                    options,
                    &evaluation,
                    LogLevel::Debug,
                    "rule",
                    "override from rule",
                );
                return Ok(evaluation);
            }
            if bucket_value as f64 <= traffic.percentage {
                let mut evaluation = basic(type_, key.clone(), EvaluationReason::Rule);
                evaluation.bucket_key = Some(bucket_key);
                evaluation.bucket_value = Some(bucket_value);
                evaluation.rule_key = Some(traffic.key.clone());
                set_traffic(&mut evaluation, options, traffic_index, traffic);
                evaluation.enabled = Some(true);
                apply_diagnostic(
                    options,
                    &evaluation,
                    LogLevel::Debug,
                    "rule",
                    "matched traffic",
                );
                return Ok(evaluation);
            }
        }
        if type_ == EvaluationType::Variation {
            if let (Some(value), Some(variations)) = (&traffic.variation, &feature.variations) {
                if let Some(variation) = variations
                    .iter()
                    .enumerate()
                    .find(|(_, variation)| &variation.value == value)
                {
                    let mut evaluation = basic(type_, key.clone(), EvaluationReason::Rule);
                    evaluation.bucket_key = Some(bucket_key);
                    evaluation.bucket_value = Some(bucket_value);
                    evaluation.rule_key = Some(traffic.key.clone());
                    set_traffic(&mut evaluation, options, traffic_index, traffic);
                    set_variation(&mut evaluation, options, variation.0, variation.1);
                    apply_diagnostic(
                        options,
                        &evaluation,
                        LogLevel::Debug,
                        "rule",
                        "override from rule",
                    );
                    return Ok(evaluation);
                }
            }
            if let (Some(allocation), Some(variations)) =
                (matched_allocation.as_ref(), &feature.variations)
            {
                if let Some(variation) = variations
                    .iter()
                    .enumerate()
                    .find(|(_, variation)| variation.value == allocation.variation)
                {
                    let mut evaluation = basic(type_, key.clone(), EvaluationReason::Allocated);
                    evaluation.bucket_key = Some(bucket_key);
                    evaluation.bucket_value = Some(bucket_value);
                    evaluation.rule_key = Some(traffic.key.clone());
                    set_traffic(&mut evaluation, options, traffic_index, traffic);
                    set_variation(&mut evaluation, options, variation.0, variation.1);
                    apply_diagnostic(
                        options,
                        &evaluation,
                        LogLevel::Debug,
                        "allocated",
                        "allocated variation",
                    );
                    return Ok(evaluation);
                }
            }
        }
    }

    if type_ == EvaluationType::Variable {
        if let Some(variable_key) = &variable_key {
            if let Some(traffic) = matched_traffic {
                if let Some(overrides) = traffic
                    .variable_overrides
                    .as_ref()
                    .and_then(|values| values.get(variable_key))
                {
                    if let Some((index, override_value)) = matched_override(overrides, options)? {
                        let mut evaluation = variable_evaluation(
                            key.clone(),
                            EvaluationReason::VariableOverrideRule,
                            variable_key.clone(),
                            override_value.value.clone(),
                            schema.clone(),
                        );
                        evaluation.bucket_key = Some(bucket_key.clone());
                        evaluation.bucket_value = Some(bucket_value);
                        evaluation.rule_key = Some(traffic.key.clone());
                        set_traffic(&mut evaluation, options, traffic_index, traffic);
                        evaluation.variable_override_index = Some(index);
                        evaluation.variable_override_key = override_value.key.clone();
                        evaluation.variable_override_path = override_value.key_path.clone();
                        apply_diagnostic(
                            options,
                            &evaluation,
                            LogLevel::Debug,
                            "variable_override_rule",
                            "variable override from rule",
                        );
                        return Ok(evaluation);
                    }
                }
                if let Some(value) = traffic
                    .variables
                    .as_ref()
                    .and_then(|values| values.get(variable_key))
                {
                    let mut evaluation = variable_evaluation(
                        key.clone(),
                        EvaluationReason::Rule,
                        variable_key.clone(),
                        value.clone(),
                        schema.clone(),
                    );
                    evaluation.bucket_key = Some(bucket_key.clone());
                    evaluation.bucket_value = Some(bucket_value);
                    evaluation.rule_key = Some(traffic.key.clone());
                    set_traffic(&mut evaluation, options, traffic_index, traffic);
                    apply_diagnostic(
                        options,
                        &evaluation,
                        LogLevel::Debug,
                        "rule",
                        "override from rule",
                    );
                    return Ok(evaluation);
                }
            }
            let variation_value = force
                .as_ref()
                .and_then(|force| force.variation.clone())
                .or_else(|| {
                    matched_traffic
                        .as_ref()
                        .and_then(|traffic| traffic.variation.clone())
                })
                .or_else(|| {
                    matched_allocation
                        .as_ref()
                        .map(|allocation| allocation.variation.clone())
                });
            if let (Some(variation_value), Some(variations)) =
                (variation_value, &feature.variations)
            {
                if let Some(variation) = variations
                    .iter()
                    .find(|variation| variation.value == variation_value)
                {
                    if let Some(overrides) = variation
                        .variable_overrides
                        .as_ref()
                        .and_then(|values| values.get(variable_key))
                    {
                        if let Some((index, override_value)) = matched_override(overrides, options)?
                        {
                            let mut evaluation = variable_evaluation(
                                key.clone(),
                                EvaluationReason::VariableOverrideVariation,
                                variable_key.clone(),
                                override_value.value.clone(),
                                schema.clone(),
                            );
                            evaluation.bucket_key = Some(bucket_key.clone());
                            evaluation.bucket_value = Some(bucket_value);
                            evaluation.rule_key =
                                matched_traffic.as_ref().map(|traffic| traffic.key.clone());
                            if let Some(traffic) = matched_traffic {
                                set_traffic(&mut evaluation, options, traffic_index, traffic);
                            }
                            evaluation.variable_override_index = Some(index);
                            evaluation.variable_override_key = override_value.key.clone();
                            evaluation.variable_override_path = override_value.key_path.clone();
                            apply_diagnostic(
                                options,
                                &evaluation,
                                LogLevel::Debug,
                                "variable_override_variation",
                                "variable override from variation",
                            );
                            return Ok(evaluation);
                        }
                    }
                    if let Some(value) = variation
                        .variables
                        .as_ref()
                        .and_then(|values| values.get(variable_key))
                    {
                        let mut evaluation = variable_evaluation(
                            key.clone(),
                            EvaluationReason::Allocated,
                            variable_key.clone(),
                            value.clone(),
                            schema.clone(),
                        );
                        evaluation.bucket_key = Some(bucket_key.clone());
                        evaluation.bucket_value = Some(bucket_value);
                        evaluation.rule_key =
                            matched_traffic.as_ref().map(|traffic| traffic.key.clone());
                        if let Some(traffic) = matched_traffic {
                            set_traffic(&mut evaluation, options, traffic_index, traffic);
                        }
                        apply_diagnostic(
                            options,
                            &evaluation,
                            LogLevel::Debug,
                            "allocated",
                            "allocated variable",
                        );
                        return Ok(evaluation);
                    }
                }
            }
        }
    }
    if type_ == EvaluationType::Variation {
        let mut evaluation = basic(type_, key.clone(), EvaluationReason::NoMatch);
        evaluation.bucket_key = Some(bucket_key);
        evaluation.bucket_value = Some(bucket_value);
        apply_diagnostic(
            options,
            &evaluation,
            LogLevel::Debug,
            "no_match",
            "no matched variation",
        );
        return Ok(evaluation);
    }
    if type_ == EvaluationType::Variable {
        if let (Some(variable_key), Some(schema)) = (variable_key, schema) {
            let mut evaluation = variable_evaluation(
                key.clone(),
                EvaluationReason::VariableDefault,
                variable_key,
                schema.default_value.clone(),
                Some(schema),
            );
            evaluation.bucket_key = Some(bucket_key);
            evaluation.bucket_value = Some(bucket_value);
            apply_diagnostic(
                options,
                &evaluation,
                LogLevel::Debug,
                "variable_default",
                "using default value",
            );
            return Ok(evaluation);
        }
    }
    let mut evaluation = basic(type_, key.clone(), EvaluationReason::NoMatch);
    evaluation.bucket_key = Some(bucket_key);
    evaluation.bucket_value = Some(bucket_value);
    evaluation.enabled = Some(false);
    apply_diagnostic(
        options,
        &evaluation,
        LogLevel::Debug,
        "no_match",
        "nothing matched",
    );
    Ok(evaluation)
}

fn basic(
    evaluation_type: EvaluationType,
    feature_key: String,
    reason: EvaluationReason,
) -> Evaluation {
    Evaluation {
        evaluation_type,
        key: String::new(),
        feature_key,
        reason,
        bucket_key: None,
        bucket_value: None,
        rule_key: None,
        error: None,
        enabled: None,
        traffic: None,
        force_index: None,
        force: None,
        conditions: None,
        sticky_feature: None,
        variation: None,
        variation_value: None,
        variable_key: None,
        variable_value: None,
        variable_schema: None,
        variable: None,
        variable_override_index: None,
        variable_override_key: None,
        variable_override_path: None,
        variable_override_paths: None,
        details: None,
        package_type: None,
        requirement_cycle: false,
        requirement_input_error: false,
        deferred_traffic_index: None,
        deferred_variation_index: None,
        shared_composition_value: None,
    }
}
fn basic_variation(
    feature_key: String,
    reason: EvaluationReason,
    value: Option<String>,
) -> Evaluation {
    let mut evaluation = basic(EvaluationType::Variation, feature_key, reason);
    evaluation.variation_value = value;
    evaluation
}
fn variable_evaluation(
    feature_key: String,
    reason: EvaluationReason,
    variable_key: String,
    value: VariableValue,
    schema: Option<ResolvedVariableSchema>,
) -> Evaluation {
    let mut evaluation = basic(EvaluationType::Variable, feature_key, reason);
    evaluation.variable_key = Some(variable_key);
    evaluation.variable_value = Some(value);
    evaluation.variable_schema = schema;
    evaluation
}
fn format_reason(reason: &EvaluationReason) -> String {
    reason.as_str().to_string()
}

fn variable_selector_matches(
    conditions: Option<&JsonValue>,
    options: &EvaluateOptions,
) -> EvaluationResult<bool> {
    match conditions {
        Some(conditions) => selector_matches(conditions, options),
        None => Ok(true),
    }
}

fn selector_matches(value: &JsonValue, options: &EvaluateOptions) -> EvaluationResult<bool> {
    match unified_conditions(value, options, None) {
        Err(EvaluationError::InvalidSelector) => Ok(false),
        result => result,
    }
}

fn condition_children(
    values: &[JsonValue],
    options: &EvaluateOptions,
    readers: Option<&Readers>,
    any: bool,
) -> EvaluationResult<bool> {
    if values.is_empty() {
        return Ok(false);
    }
    for value in values {
        let matches = unified_conditions(value, options, readers)?;
        if matches == any {
            return Ok(any);
        }
    }
    Ok(!any)
}

/// Whether conditions read attributes only, on both sides of every comparison,
/// which needs no dependency session. A segment works it out once, when it is
/// normalized.
pub(crate) fn attribute_only(value: &JsonValue) -> bool {
    if let Some(values) = value.as_array() {
        return values.iter().all(attribute_only);
    }
    let Some(object) = value.as_object() else {
        return false;
    };
    if object.contains_key("attribute") {
        // A comparison whose other side reads a variable or a feature needs the session.
        return object
            .get("valueFrom")
            .map_or(true, |from| from.get("attribute").is_some());
    }
    ["and", "or", "not"].iter().any(|key| {
        object
            .get(*key)
            .and_then(JsonValue::as_array)
            .is_some_and(|values| values.iter().all(attribute_only))
    })
}

/// A comparison's answer. One written wrongly, such as with no operator, an
/// operator or attribute that is not text, or a feature leaf whose `enabled` is
/// not true or false, which lint refuses and no build writes, does not match. It
/// never fails the evaluation, so the next rule is tried and `not` around it
/// matches.
fn answered(result: EvaluationResult<bool>) -> EvaluationResult<bool> {
    match result {
        Err(EvaluationError::Malformed) => Ok(false),
        result => result,
    }
}

fn text<'a>(
    object: &'a serde_json::Map<String, JsonValue>,
    key: &str,
) -> EvaluationResult<&'a str> {
    object
        .get(key)
        .and_then(JsonValue::as_str)
        .ok_or(EvaluationError::Malformed)
}

/// An optional text field, absent when missing or null, as serde reads `Option<String>`.
fn optional_text<'a>(
    object: &'a serde_json::Map<String, JsonValue>,
    key: &str,
) -> EvaluationResult<Option<&'a str>> {
    match object.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(value)) => Ok(Some(value)),
        Some(_) => Err(EvaluationError::Malformed),
    }
}

/// A comparison's `regexFlags`, which only patterns read.
fn regex_flags<'a>(
    object: &'a serde_json::Map<String, JsonValue>,
    operator: &Operator,
) -> EvaluationResult<Option<&'a str>> {
    if matches!(operator, Operator::Matches | Operator::NotMatches) {
        optional_text(object, "regexFlags")
    } else {
        Ok(None)
    }
}

fn operator_of(object: &serde_json::Map<String, JsonValue>) -> EvaluationResult<Operator> {
    let name = text(object, "operator")?;
    Ok(Operator::known(name).unwrap_or_else(|| Operator::Unknown(name.to_string())))
}

/// What one side of a comparison read: nothing, an attribute in the context, or
/// a value read through a variable or a package's reader.
enum Read<'a> {
    Missing,
    Context(&'a AttributeValue),
    Value(AttributeValue),
}

impl Read<'_> {
    fn get(&self) -> Option<&AttributeValue> {
        match self {
            Self::Missing => None,
            Self::Context(value) => Some(value),
            Self::Value(value) => Some(value),
        }
    }
}

/// The path a reader reads, borrowed when it is text, as Core writes it.
fn reader_path(value: &JsonValue) -> Cow<'_, str> {
    match value {
        JsonValue::String(text) => Cow::Borrowed(text),
        JsonValue::Number(number) => Cow::Owned(number.to_string()),
        JsonValue::Bool(value) => Cow::Owned(value.to_string()),
        _ => Cow::Borrowed(""),
    }
}

/// The reader a leaf or a `valueFrom` names, found by walking a package's
/// readers, of which there are few. The unknown check leaves one per object.
fn reader_for<'a>(
    object: &'a serde_json::Map<String, JsonValue>,
    readers: Option<&'a Readers>,
) -> Option<(&'a JsonValue, &'a ConditionReader)> {
    readers?
        .iter()
        .find_map(|(name, reader)| object.get(name).map(|path| (path, reader)))
}

/// What one side of a comparison reads: an attribute from the context, a key a
/// package's reader answers, or a global or feature's variable through the
/// dependency session with its compiled path, missing when it has no value.
fn read<'a>(
    source: &serde_json::Map<String, JsonValue>,
    options: &'a EvaluateOptions,
    readers: Option<&Readers>,
) -> EvaluationResult<Read<'a>> {
    if source.contains_key("attribute") {
        let name = text(source, "attribute")?;
        return Ok(context_value(&options.context, name).map_or(Read::Missing, Read::Context));
    }
    if let Some((path, reader)) = reader_for(source, readers) {
        return Ok(reader(&reader_path(path)).map_or(Read::Missing, |value| {
            Read::Value(AttributeValue::from_json(value))
        }));
    }
    if !source.contains_key("variable") {
        return Ok(Read::Missing);
    }
    let value = required_variable(
        optional_text(source, "feature")?,
        text(source, "variable")?,
        options,
    )?;
    let path = source.get("path").filter(|path| !path.is_null());
    let Some(value) = value else {
        // A variable with no value is missing, through a path too, whose shape still counts.
        if path.is_some_and(|path| !path.is_array()) {
            return Err(compiled_path_error());
        }
        return Ok(Read::Missing);
    };
    let (exists, value) = required_path_value(value, path)?;
    Ok(if exists {
        Read::Value(AttributeValue::from_variable(value))
    } else {
        Read::Missing
    })
}

/// What a package's evaluation reads, as a `valueFrom` does: an attribute of the
/// context, or a global or feature's variable with its path. Nothing is `None`,
/// which a null value is not. A source written wrongly reads nothing.
pub(crate) fn read_source(
    source: &JsonValue,
    options: &EvaluateOptions,
) -> EvaluationResult<Option<JsonValue>> {
    let Some(source) = source.as_object() else {
        return Ok(None);
    };
    match read(source, options, None) {
        Ok(read) => Ok(read.get().map(AttributeValue::to_json)),
        Err(EvaluationError::Malformed) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Two reads compared, the other side read only when the left side has a value,
/// since nothing can match a missing one.
fn compare_reads(
    left: Read<'_>,
    from: &JsonValue,
    operator: &Operator,
    options: &EvaluateOptions,
    readers: Option<&Readers>,
) -> EvaluationResult<Result<bool, String>> {
    let Some(from) = from.as_object() else {
        return Ok(Ok(false));
    };
    let other = match left {
        Read::Missing => Read::Missing,
        _ => read(from, options, readers)?,
    };
    Ok(reads_are_matched(left.get(), other.get(), operator))
}

/// An attribute comparison, with a literal `value` or what its `valueFrom` reads.
fn attribute_leaf(
    object: &serde_json::Map<String, JsonValue>,
    attribute: &JsonValue,
    options: &EvaluateOptions,
    readers: Option<&Readers>,
) -> EvaluationResult<bool> {
    // Written wrongly, it does not match, as `answered` says.
    let (Some(attribute), Ok(operator)) = (attribute.as_str(), operator_of(object)) else {
        return Ok(false);
    };
    let left = context_value(&options.context, attribute);
    let result = match object.get("valueFrom") {
        None => {
            let Ok(flags) = regex_flags(object, &operator) else {
                return Ok(false);
            };
            value_is_matched(
                left,
                &operator,
                object.get("value"),
                flags,
                &|pattern, flags| options.data.regex(pattern, flags),
            )
        }
        Some(from) => {
            let left = left.map_or(Read::Missing, Read::Context);
            let compared = match compare_reads(left, from, &operator, options, readers) {
                Err(EvaluationError::Malformed) => return Ok(false),
                result => result?,
            };
            // Only two attributes compare without the session, and report as a literal does.
            if from.get("attribute").is_none() {
                return compared.map_err(EvaluationError::Input);
            }
            compared
        }
    };
    Ok(result.unwrap_or_else(|error| {
        let mut diagnostic =
            Diagnostic::new(LogLevel::Warn, "condition_match_error", error.clone());
        diagnostic.original_error = Some(error);
        (options.report)(diagnostic);
        false
    }))
}

/// A global or feature's variable compared, with a literal `value` or what its
/// `valueFrom` reads.
fn variable_leaf(
    object: &serde_json::Map<String, JsonValue>,
    options: &EvaluateOptions,
    readers: Option<&Readers>,
) -> EvaluationResult<bool> {
    let operator = operator_of(object)?;
    if let Some(from) = object.get("valueFrom") {
        let left = read(object, options, readers)?;
        return compare_reads(left, from, &operator, options, readers)?
            .map_err(EvaluationError::Input);
    }
    let regex_flags = regex_flags(object, &operator)?;
    // A variable with no value has always compared as null with a literal, read whole.
    let value = required_variable(
        optional_text(object, "feature")?,
        text(object, "variable")?,
        options,
    )?
    .unwrap_or(VariableValue::Null);
    let path = object.get("path").filter(|path| !path.is_null());
    let (exists, value) = required_path_value(value, path)?;
    let left = exists.then(|| AttributeValue::from_variable(value));
    value_is_matched(
        left.as_ref(),
        &operator,
        object.get("value"),
        regex_flags,
        &|pattern, flags| options.data.regex(pattern, flags),
    )
    .map_err(EvaluationError::Input)
}

fn feature_leaf(
    object: &serde_json::Map<String, JsonValue>,
    options: &EvaluateOptions,
) -> EvaluationResult<bool> {
    let enabled = match object.get("enabled") {
        None | Some(JsonValue::Null) => true,
        Some(JsonValue::Bool(enabled)) => *enabled,
        Some(_) => return Err(EvaluationError::Malformed),
    };
    required_feature_leaf(
        text(object, "feature")?,
        enabled,
        optional_text(object, "variation")?,
        options,
    )
}

/// A leaf a package's reader answers, compared with a literal `value`, another of
/// the package's reads, or an attribute, a global variable or a feature's variable.
fn reader_leaf(
    object: &serde_json::Map<String, JsonValue>,
    path: &JsonValue,
    reader: &ConditionReader,
    options: &EvaluateOptions,
    readers: &Readers,
) -> EvaluationResult<bool> {
    let Some(operator) = object.get("operator").and_then(JsonValue::as_str) else {
        return Ok(false);
    };
    let operator = Operator::known(operator).unwrap_or_else(|| Operator::Unknown(operator.into()));
    let read = reader(&reader_path(path)).map(AttributeValue::from_json);
    let regex = |pattern: &str, flags: &str| options.data.regex(pattern, flags);
    // `value` is always a value. `valueFrom` reads the other side, such as another input.
    let Some(from) = object.get("valueFrom") else {
        let value = object.get("value");
        if value.is_none() {
            if let Some(answer) = compared_with_nothing(&operator, read.as_ref()) {
                return Ok(answer);
            }
        }
        let flags = if matches!(operator, Operator::Matches | Operator::NotMatches) {
            object.get("regexFlags").and_then(JsonValue::as_str)
        } else {
            None
        };
        return value_is_matched(read.as_ref(), &operator, value, flags, &regex)
            .map_err(EvaluationError::Input);
    };
    match from
        .as_object()
        .and_then(|from| reader_for(from, Some(readers)))
    {
        // An attribute, a variable or a feature's variable is read as any
        // comparison reads them, with the safe rule for a missing side.
        None => {
            let left = read.map_or(Read::Missing, Read::Value);
            compare_reads(left, from, &operator, options, Some(readers))?
                .map_err(EvaluationError::Input)
        }
        // A pattern read from a value is one nobody reviewed, so it never runs.
        Some(_) if matches!(operator, Operator::Matches | Operator::NotMatches) => Ok(false),
        // Two of a package's reads compare as reads, whatever their shapes, as
        // JavaScript compares them. A missing other side keeps the answers it
        // has had since 4.14, with no safe rule.
        Some((other, reader)) => {
            let other = reader(&reader_path(other)).map(AttributeValue::from_json);
            if other.is_none() {
                if let Some(answer) = compared_with_nothing(&operator, read.as_ref()) {
                    return Ok(answer);
                }
            }
            value_is_matched(read.as_ref(), &operator, other.as_ref(), None, &regex)
                .map_err(EvaluationError::Input)
        }
    }
}

/// Without a value to compare, JavaScript compares with undefined, which only
/// an absent read equals.
fn compared_with_nothing(operator: &Operator, read: Option<&AttributeValue>) -> Option<bool> {
    match operator {
        Operator::Equals => Some(read.is_none()),
        Operator::NotEquals => Some(read.is_some()),
        _ => None,
    }
}

fn segment_matches(key: &str, options: &EvaluateOptions) -> EvaluationResult<bool> {
    if key == "*" {
        return Ok(true);
    }
    let segment = if let Some(read) = &options.segment_source {
        read(key)
    } else {
        crate::normalize::segments(
            &options.data.condition_cache.entities,
            &options.data.datafile,
            key,
            options.report.as_ref(),
        )
    };
    let Some(segment) = segment else {
        return Ok(false);
    };
    // A segment's conditions passed the unknown check without a package's
    // readers, so no reader leaf is left in them.
    let conditions = &segment.segment.conditions;
    if segment.attribute_only {
        return unified_conditions(conditions, options, None);
    }
    {
        let mut segments = options
            .session
            .segments
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !segments.insert(key.to_string()) {
            return Err(EvaluationError::Dependency(
                "Circular variable requirement".into(),
            ));
        }
        if segments.len() + options.session.depth.load(Ordering::Relaxed) > 257 {
            segments.remove(key);
            return Err(EvaluationError::Dependency(
                "Evaluation dependency depth exceeded".into(),
            ));
        }
    }
    struct SegmentGuard(Arc<EvaluationSession>, String);
    impl Drop for SegmentGuard {
        fn drop(&mut self) {
            self.0
                .segments
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.1);
        }
    }
    let _guard = SegmentGuard(Arc::clone(&options.session), key.to_string());
    stacker::maybe_grow(256 * 1024, 4 * 1024 * 1024, || {
        unified_conditions(conditions, options, None)
    })
}

/// The one engine for every selector: a flag's, a variable's and a package's.
/// `readers` answer leaves only a package knows, such as `input`, and are given
/// only to the package's own conditions, never to what they evaluate.
pub(crate) fn unified_conditions(
    value: &JsonValue,
    options: &EvaluateOptions,
    readers: Option<&Readers>,
) -> EvaluationResult<bool> {
    let object = match value {
        JsonValue::Object(object) => object,
        JsonValue::String(key) => return segment_matches(key, options),
        JsonValue::Array(values) => return condition_children(values, options, readers, false),
        _ => return Ok(false),
    };
    // After the unknown check nothing sits beside an attribute, so it is tested first.
    if let Some(attribute) = object.get("attribute") {
        return attribute_leaf(object, attribute, options, readers);
    }
    if crate::normalize::invalid(value) {
        return Err(EvaluationError::InvalidSelector);
    }
    for group in ["and", "or", "not"] {
        if let Some(values) = object.get(group) {
            let Some(values) = values.as_array().filter(|v| !v.is_empty()) else {
                return Ok(false);
            };
            let result = condition_children(values, options, readers, group == "or")?;
            return Ok(if group == "not" { !result } else { result });
        }
    }
    // Feature variable leaves must be dispatched before feature flag leaves.
    if object.contains_key("variable") {
        return answered(variable_leaf(object, options, readers));
    }
    if object.contains_key("feature") {
        return answered(feature_leaf(object, options));
    }
    // A leaf only a package knows, such as `input`, is read through the package's reader.
    if let Some(readers) = readers {
        if let Some((path, reader)) = reader_for(object, Some(readers)) {
            return answered(reader_leaf(object, path, reader, options, readers));
        }
    }
    Ok(false)
}

fn composed_value(
    compose: &JsonValue,
    options: &EvaluateOptions,
) -> EvaluationResult<VariableValue> {
    if let Some(key) = compose.as_str().filter(|s| !s.is_empty()) {
        return composition_source(None, Some(key), false, options);
    }
    let values = compose
        .as_array()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| EvaluationError::Dependency("Invalid compose definition".into()))?;
    let mut result = HashMap::new();
    for value in values {
        let key = value
            .get("key")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty() && !["__proto__", "constructor", "prototype"].contains(s))
            .ok_or_else(|| EvaluationError::Dependency("Invalid composition property".into()))?;
        let feature = value.get("feature").and_then(JsonValue::as_str);
        let variable = value.get("variable").and_then(JsonValue::as_str);
        let variation = value
            .get("variation")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        if feature.is_none() && variable.is_none() {
            return Err(EvaluationError::Dependency(
                "Invalid composition source".into(),
            ));
        }
        result.insert(
            key.to_string(),
            composition_source(feature, variable, variation, options)?,
        );
    }
    Ok(VariableValue::Object(result))
}

fn composition_source(
    feature: Option<&str>,
    variable: Option<&str>,
    variation: bool,
    options: &EvaluateOptions,
) -> EvaluationResult<VariableValue> {
    let mut clean = clean_requirement_options(options);
    clean.dependency_purpose = Some(DependencyPurpose::Composition);
    let evaluation_type = if variable.is_some() {
        EvaluationType::Variable
    } else if variation {
        EvaluationType::Variation
    } else {
        EvaluationType::Flag
    };
    let evaluation = evaluate_with_modules(EvaluateOptions {
        evaluation_type,
        global_variable: feature.is_none(),
        feature_key: feature.unwrap_or_default().to_string(),
        variable_key: variable.map(str::to_string),
        ..clean
    });
    dependency_result(&evaluation)?;
    Ok(match evaluation_type {
        EvaluationType::Flag => VariableValue::Boolean(evaluation.enabled.unwrap_or(false)),
        EvaluationType::Variation => evaluation
            .variation_value
            .or_else(|| evaluation.variation.map(|v| v.value))
            .map(VariableValue::String)
            .unwrap_or(VariableValue::Null),
        EvaluationType::Variable | EvaluationType::Entry => {
            normalized_variable_value(&evaluation, options.report.as_ref())
                .unwrap_or(VariableValue::Null)
        }
    })
}

fn evaluate_global_variable(options: &EvaluateOptions) -> EvaluationResult<Evaluation> {
    let variable_key = options.variable_key.clone().unwrap_or_default();
    let mut evaluation = basic(
        EvaluationType::Variable,
        String::new(),
        EvaluationReason::VariableNotFound,
    );
    evaluation.variable_key = Some(variable_key.clone());
    let variable = crate::normalize::variables(
        &options.data.condition_cache.entities,
        &options.data.datafile,
        &variable_key,
        options.report.as_ref(),
    );
    if let Some(value) = options.sticky_variables.get(&variable_key) {
        evaluation.reason = EvaluationReason::Sticky;
        evaluation.variable_value = Some(value.clone());
        if !options.plain_getter
            || !options.modules.is_empty()
            || (options.should_report)(LogLevel::Debug)
            || options
                .data
                .datafile
                .variables
                .get(&variable_key)
                .is_some_and(|variable| variable.variable_type == "json")
        {
            evaluation.variable = variable
                .as_ref()
                .map(|v| crate::normalize::public_variable(v));
        }
        return Ok(evaluation);
    }
    let Some(variable) = variable else {
        return Ok(evaluation);
    };
    if !options.plain_getter
        || !options.modules.is_empty()
        || variable.deprecated == Some(true)
        || variable.variable_type == "json"
        || (options.should_report)(LogLevel::Debug)
    {
        evaluation.variable = Some(crate::normalize::public_variable(&variable));
    }
    if !variable_selector_matches(variable.conditions.as_ref(), options)? {
        evaluation.reason = EvaluationReason::ConditionsUnmet;
        evaluation.conditions = variable
            .conditions
            .as_ref()
            .map(crate::normalize::public_conditions);
        evaluation.variable_value = if variable.compose.is_some() {
            Some(
                variable
                    .disabled_value
                    .clone()
                    .unwrap_or(VariableValue::Null),
            )
        } else if variable.use_default_when_disabled == Some(true) {
            variable.default_value.clone()
        } else {
            variable.disabled_value.clone()
        };
        return Ok(evaluation);
    }
    let initial = if let Some(compose) = &variable.compose {
        Some(composed_value(compose, options)?)
    } else {
        variable.default_value.clone()
    };
    if let Some(program) = &variable.override_program {
        let mut value = initial.clone();
        let mut index = 0usize;
        let mut paths = Vec::new();
        let mut last_match = None;
        while index < program.len() {
            let step = &program[index];
            let matched = program_step_matches(step, options)?;
            if matched {
                value = Some(
                    apply_variable_operations(
                        value.as_ref().unwrap_or(&VariableValue::Null),
                        &step.operations,
                    )
                    .map_err(EvaluationError::Evaluation)?,
                );
                let path = if step.key_path.is_empty() {
                    vec![step.key.clone()]
                } else {
                    step.key_path.clone()
                };
                paths.push(path);
                last_match = Some(index);
            }
            let next = mutation_index(if matched {
                &step.on_match
            } else {
                &step.on_miss
            })
            .filter(|next| *next > index && *next <= program.len())
            .ok_or_else(|| {
                EvaluationError::Evaluation("Invalid variable override program jump".into())
            })?;
            index = next;
        }
        if let Some(index) = last_match {
            let step = &program[index];
            evaluation.reason = EvaluationReason::VariableOverrideRule;
            evaluation.variable_value = value;
            evaluation.variable_override_index = Some(index);
            evaluation.variable_override_key = Some(step.key.clone());
            evaluation.variable_override_path =
                (!step.key_path.is_empty()).then(|| step.key_path.clone());
            evaluation.variable_override_paths = Some(paths);
            return Ok(evaluation);
        }
    } else if variable.compose.is_none() {
        for (index, item) in variable.overrides.iter().enumerate() {
            if variable_selector_matches(item.conditions.as_ref(), options)? {
                evaluation.reason = EvaluationReason::VariableOverrideRule;
                evaluation.variable_value = Some(item.value.clone());
                evaluation.variable_override_index = Some(index);
                evaluation.variable_override_key = item.key.clone();
                evaluation.variable_override_path = item.key_path.clone();
                return Ok(evaluation);
            }
        }
    }
    evaluation.reason = if variable.compose.is_some() {
        EvaluationReason::VariableComposed
    } else {
        EvaluationReason::VariableDefault
    };
    evaluation.variable_value = initial;
    Ok(evaluation)
}

fn program_step_matches(
    step: &VariableOverrideStep,
    options: &EvaluateOptions,
) -> EvaluationResult<bool> {
    variable_selector_matches(step.conditions.as_ref(), options)
}

fn clean_requirement_options(options: &EvaluateOptions) -> EvaluateOptions {
    let mut clean = options.clone();
    refresh_live_state(&mut clean);
    clean.default_variation_value = None;
    clean.default_variable_value = None;
    clean.synthetic_segment_gate = false;
    clean.dependency_of = Some(EvaluationDependency {
        evaluation_type: options.evaluation_type,
        feature_key: (!options.feature_key.is_empty()).then(|| options.feature_key.clone()),
        variable_key: options.variable_key.clone(),
        entry: clean.entry.take(),
    });
    clean.dependency_purpose = Some(DependencyPurpose::Condition);
    clean
}

fn required_feature_leaf(
    key: &str,
    expected_enabled: bool,
    expected_variation: Option<&str>,
    options: &EvaluateOptions,
) -> EvaluationResult<bool> {
    let clean = clean_requirement_options(options);
    let flag = evaluate_with_modules(EvaluateOptions {
        global_variable: false,
        evaluation_type: EvaluationType::Flag,
        feature_key: key.to_string(),
        variable_key: None,
        ..clean.clone()
    });
    dependency_result(&flag)?;
    if (flag.enabled == Some(true)) != expected_enabled {
        return Ok(false);
    }
    let Some(expected) = expected_variation else {
        return Ok(true);
    };
    let variation = evaluate_with_modules(EvaluateOptions {
        global_variable: false,
        evaluation_type: EvaluationType::Variation,
        feature_key: key.to_string(),
        variable_key: None,
        ..clean
    });
    dependency_result(&variation)?;
    Ok(variation.variation_value.as_deref().or_else(|| {
        variation
            .variation
            .as_ref()
            .map(|value| value.value.as_str())
    }) == Some(expected))
}

/// A variable a comparison reads, through its getter as a dependency, `None`
/// when it has no value, such as a disabled feature's without `disabledValue`.
fn required_variable(
    feature: Option<&str>,
    variable: &str,
    options: &EvaluateOptions,
) -> EvaluationResult<Option<VariableValue>> {
    let clean = clean_requirement_options(options);
    let evaluation = evaluate_with_modules(EvaluateOptions {
        global_variable: feature.is_none(),
        evaluation_type: EvaluationType::Variable,
        feature_key: feature.unwrap_or_default().to_string(),
        variable_key: Some(variable.to_string()),
        ..clean
    });
    dependency_result(&evaluation)?;
    Ok(normalized_variable_value(
        &evaluation,
        options.report.as_ref(),
    ))
}

pub(crate) fn normalized_variable_value(
    evaluation: &Evaluation,
    report: &dyn Fn(Diagnostic),
) -> Option<VariableValue> {
    if let Some(value) = &evaluation.shared_composition_value {
        return Some((**value).clone());
    }
    let value = evaluation.variable_value.clone()?;
    normalize_owned_variable(value, evaluation, report)
}

fn normalize_owned_variable(
    value: VariableValue,
    evaluation: &Evaluation,
    report: &dyn Fn(Diagnostic),
) -> Option<VariableValue> {
    let variable_type = evaluation
        .variable
        .as_ref()
        .map(|variable| variable.variable_type.as_str())
        .or_else(|| {
            evaluation
                .variable_schema
                .as_ref()
                .map(|schema| schema.variable_type.as_str())
        });
    if variable_type == Some("json")
        && !evaluation
            .variable
            .as_ref()
            .is_some_and(|v| v.compose.is_some())
    {
        if let VariableValue::String(raw) = value {
            return match serde_json::from_str::<JsonValue>(&raw) {
                Ok(value) => Some(VariableValue::from_json(value)),
                Err(error) => {
                    let mut diagnostic =
                        Diagnostic::new(LogLevel::Error, "evaluation_error", "getVariable failed");
                    diagnostic.original_error = Some(error.to_string());
                    if !evaluation.feature_key.is_empty() {
                        diagnostic.details.insert(
                            "featureKey".to_string(),
                            JsonValue::String(evaluation.feature_key.clone()),
                        );
                    }
                    if let Some(variable_key) = &evaluation.variable_key {
                        diagnostic.details.insert(
                            "variableKey".to_string(),
                            JsonValue::String(variable_key.clone()),
                        );
                    }
                    report(diagnostic);
                    None
                }
            };
        }
    }
    Some(value)
}

fn compiled_path_error() -> EvaluationError {
    EvaluationError::Input("Variable requirement path must be compiled".into())
}

fn required_path_value(
    mut value: VariableValue,
    path: Option<&JsonValue>,
) -> EvaluationResult<(bool, VariableValue)> {
    let Some(path) = path else {
        return Ok((true, value));
    };
    let values = path.as_array().ok_or_else(compiled_path_error)?;
    for part in values {
        if let Some(key) = part.as_str() {
            if ["__proto__", "prototype", "constructor"].contains(&key) {
                return Err(EvaluationError::Input(
                    "Unsafe variable requirement path".into(),
                ));
            }
            match value {
                VariableValue::Object(mut object) => {
                    let Some(next) = object.remove(key) else {
                        return Ok((false, VariableValue::Null));
                    };
                    value = next;
                }
                VariableValue::Array(values) if key == "length" => {
                    value = VariableValue::Integer(values.len() as i64);
                }
                VariableValue::Array(mut values) => {
                    let Ok(index) = key.parse::<usize>() else {
                        return Ok((false, VariableValue::Null));
                    };
                    if index.to_string() != key || index >= values.len() {
                        return Ok((false, VariableValue::Null));
                    }
                    value = values.remove(index);
                }
                _ => return Ok((false, VariableValue::Null)),
            }
            continue;
        }
        // Any other part, such as a negative number or a fraction, finds nothing.
        let Some(index) = mutation_index(part) else {
            return Ok((false, VariableValue::Null));
        };
        let VariableValue::Array(mut values) = value else {
            return Ok((false, VariableValue::Null));
        };
        if index >= values.len() {
            return Ok((false, VariableValue::Null));
        }
        value = values.remove(index);
    }
    Ok((true, value))
}

fn mutation_index(value: &JsonValue) -> Option<usize> {
    let JsonValue::Number(number) = value else {
        return None;
    };
    if let Some(value) = number.as_u64() {
        return usize::try_from(value).ok();
    }
    let value = number.as_f64()?;
    (value.is_finite() && value >= 0.0 && value.fract() == 0.0).then_some(value as usize)
}

fn matched_override<'a>(
    overrides: &'a [VariableOverride],
    options: &EvaluateOptions,
) -> EvaluationResult<Option<(usize, &'a VariableOverride)>> {
    for (index, item) in overrides.iter().enumerate() {
        if let Some(conditions) = &item.conditions {
            if selector_matches(conditions, options)? {
                return Ok(Some((index, item)));
            }
        }
    }
    Ok(None)
}

pub(crate) fn evaluate_all(
    options: &EvaluateOptions,
    feature_keys: &[String],
) -> HashMap<String, EvaluatedFeature> {
    feature_keys
        .iter()
        .map(|key| {
            let flag = evaluate_with_modules(EvaluateOptions {
                evaluation_type: EvaluationType::Flag,
                feature_key: key.clone(),
                ..options.clone()
            });
            let feature = options.data.datafile.features.get(key);
            // A variation only for a feature that has some, as JavaScript reads it, so
            // modules and observers see no evaluation nobody asked for.
            let variation = feature
                .and_then(|feature| feature.variations.as_ref())
                .is_some_and(|variations| !variations.is_empty())
                .then(|| {
                    evaluate_with_modules(EvaluateOptions {
                        evaluation_type: EvaluationType::Variation,
                        feature_key: key.clone(),
                        ..options.clone()
                    })
                });
            let variables = feature
                .and_then(|feature| feature.variables_schema.as_ref())
                .map(|schemas| {
                    schemas
                        .keys()
                        .filter_map(|variable_key| {
                            let evaluation = evaluate_with_modules(EvaluateOptions {
                                evaluation_type: EvaluationType::Variable,
                                feature_key: key.clone(),
                                variable_key: Some(variable_key.clone()),
                                ..options.clone()
                            });
                            evaluation
                                .variable_value
                                .map(|value| (variable_key.clone(), value))
                        })
                        .collect()
                });
            (
                key.clone(),
                EvaluatedFeature {
                    enabled: flag.enabled.unwrap_or(false),
                    variation: variation.and_then(|variation| {
                        variation
                            .variation_value
                            .or_else(|| variation.variation.map(|value| value.value))
                    }),
                    variables,
                },
            )
        })
        .collect()
}
