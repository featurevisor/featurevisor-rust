use crate::child::FeaturevisorChild;
use crate::conditions::ConditionCache;
use crate::diagnostics::{Diagnostic, DiagnosticHandler, LogLevel};
use crate::emitter::Emitter;
use crate::evaluate::{
    evaluate_all, evaluate_with_modules, module_options, normalized_variable_value, observe,
    package_evaluation, package_reason, DependencyEntry, EvaluateOptions, Evaluation,
    EvaluationData, EvaluationReason, EvaluationType, LiveState,
};
use crate::events::{
    ContextSetDetails, DatafileSetDetails, EventDetails, EventHandler, EventName,
    StickyFeaturesSetDetails,
};
use crate::helpers::panic_message;
use crate::modules::{
    ConditionReader, FeaturevisorModule, MatchConditionsOptions, ModuleApi, ModuleSubscription,
    PackageAnswer, PackageEvaluationRequest, PackageEvaluationScope,
};
use crate::sections::Sections;
use crate::types::{
    Context, DatafileContent, DatafileInput, EvaluatedFeatures, EvaluatedVariables, Feature,
    GlobalVariable, RequiredFeature, Segment, StickyFeatures, StickyVariables, VariableOverride,
    VariableValue,
};
use serde_json::Value as JsonValue;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};

const EMPTY_REVISION: &str = "unknown";

#[derive(Clone, Debug, Default)]
/// Options that override defaults for a variation or variable evaluation.
#[allow(missing_docs)]
pub struct OverrideOptions {
    pub default_variation_value: Option<String>,
    pub default_variable_value: Option<VariableValue>,
}

pub(crate) struct ChildEvaluationState {
    pub sticky_features: Arc<StickyFeatures>,
    pub sticky_variables: Arc<StickyVariables>,
    pub live: Arc<dyn Fn() -> LiveState + Send + Sync>,
    pub call_context: Context,
    pub plain_getter: bool,
    pub bulk: bool,
}

#[derive(Clone, Debug, Default)]
/// Options used when creating a child evaluator.
#[allow(missing_docs)]
pub struct SpawnOptions {
    pub sticky_features: Option<StickyFeatures>,
    pub sticky_variables: Option<StickyVariables>,
}

#[derive(Default)]
/// Configuration for a [`Featurevisor`] instance.
#[allow(missing_docs)]
pub struct FeaturevisorOptions {
    pub datafile: Option<DatafileInput>,
    pub context: Option<Context>,
    pub log_level: Option<LogLevel>,
    pub on_diagnostic: Option<DiagnosticHandler>,
    pub sticky_features: Option<StickyFeatures>,
    pub sticky_variables: Option<StickyVariables>,
    pub modules: Vec<Arc<dyn FeaturevisorModule>>,
}

struct ModuleRecord {
    id: u64,
    name: Option<String>,
    module: Arc<dyn FeaturevisorModule>,
}

#[derive(Clone)]
struct Callbacks {
    report: Arc<dyn Fn(Diagnostic) + Send + Sync>,
    should_report: Arc<dyn Fn(LogLevel) -> bool + Send + Sync>,
    live_state: Arc<dyn Fn() -> LiveState + Send + Sync>,
    segment_source: crate::evaluate::SegmentSource,
}

struct Inner {
    datafile: Arc<DatafileContent>,
    sections: Arc<Sections>,
    dependency_index: Option<DatafileDependencyIndex>,
    context: Context,
    sticky_features: Arc<StickyFeatures>,
    sticky_variables: Arc<StickyVariables>,
    log_level: LogLevel,
    on_diagnostic: Option<DiagnosticHandler>,
    modules: Vec<ModuleRecord>,
    // Names of modules being set up, so two threads adding one name cannot both add it.
    pending_names: Vec<String>,
    // Phases share membership without allocating another callback list. Observers
    // are these modules too, read with the after phase's membership.
    module_snapshot: Arc<Vec<Arc<dyn FeaturevisorModule>>>,
    // Modules whose observer panicked, reported once per datafile revision. Weak, so
    // an address stays theirs while listed.
    failed_observers: Vec<Weak<dyn FeaturevisorModule>>,
    subscriptions: Vec<ModuleSubscription>,
    emitter: Emitter,
    regex_cache: Arc<RwLock<HashMap<String, regex::Regex>>>,
    condition_cache: Arc<ConditionCache>,
    /// What evaluations read, shared until the datafile or the caches change.
    data: Option<Arc<EvaluationData>>,
    /// The callbacks every evaluation's options carry, made once.
    callbacks: Option<Callbacks>,
    closed: bool,
    next_module_id: u64,
    /// Shared with module APIs, which read it without the lock.
    state_generation: Arc<AtomicU64>,
}

impl Inner {
    /// Whether a diagnostic of the level reaches anyone: `on_diagnostic` or a module's handler.
    fn receives_diagnostic(&self, level: LogLevel) -> bool {
        (self.on_diagnostic.is_some() && self.log_level.allows(level))
            || self
                .subscriptions
                .iter()
                .any(|subscription| subscription.log_level.allows(level))
    }

    /// Whether an event's details reach anyone: a listener, or a receiver of the diagnostic
    /// the SDK reports with them, at its level.
    fn receives_event(&self, event: EventName, level: LogLevel) -> bool {
        self.emitter.has_listeners(event) || self.receives_diagnostic(level)
    }
}

type Snapshot = (
    Arc<DatafileContent>,
    Context,
    StickyFeatures,
    StickyVariables,
    LogLevel,
    Vec<Arc<dyn FeaturevisorModule>>,
    Arc<RwLock<HashMap<String, regex::Regex>>>,
    Arc<ConditionCache>,
);

#[derive(Clone)]
/// A thread safe Featurevisor datafile evaluator.
pub struct Featurevisor {
    inner: Arc<Mutex<Inner>>,
    next_subscription_id: Arc<AtomicU64>,
}

// Lifecycle helpers must not keep the instance alive through a module's
// stored subscription token or callback API.
#[derive(Clone)]
pub(crate) struct WeakFeaturevisor {
    inner: Weak<Mutex<Inner>>,
    next_subscription_id: Weak<AtomicU64>,
}

impl WeakFeaturevisor {
    pub(crate) fn modules(&self) -> Arc<Vec<Arc<dyn FeaturevisorModule>>> {
        self.inner
            .upgrade()
            .map(|inner| {
                Arc::clone(
                    &inner
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .module_snapshot,
                )
            })
            .unwrap_or_default()
    }

    /// Whether this is the first panic of a module's observer for the current
    /// datafile revision, which is reported, or a later one, which is not.
    pub(crate) fn first_observer_failure(&self, module: &Arc<dyn FeaturevisorModule>) -> bool {
        let Some(inner) = self.inner.upgrade() else {
            return true;
        };
        let mut inner = inner.lock().unwrap_or_else(|error| error.into_inner());
        let address = Arc::as_ptr(module) as *const ();
        if inner
            .failed_observers
            .iter()
            .any(|failed| failed.as_ptr() as *const () == address)
        {
            return false;
        }
        inner.failed_observers.push(Arc::downgrade(module));
        true
    }

    fn upgrade(&self) -> Option<Featurevisor> {
        Some(Featurevisor {
            inner: self.inner.upgrade()?,
            next_subscription_id: self.next_subscription_id.upgrade()?,
        })
    }
}

/// Creates a Featurevisor evaluator from the supplied options.
pub fn create_featurevisor(options: FeaturevisorOptions) -> Featurevisor {
    let instance = Featurevisor {
        inner: Arc::new(Mutex::new(Inner {
            datafile: Arc::new(DatafileContent::default()),
            sections: Arc::new(Sections::default()),
            context: options.context.unwrap_or_default(),
            sticky_features: Arc::new(options.sticky_features.unwrap_or_default()),
            sticky_variables: Arc::new(options.sticky_variables.unwrap_or_default()),
            log_level: options.log_level.unwrap_or_default(),
            on_diagnostic: options.on_diagnostic,
            dependency_index: None,
            modules: Vec::new(),
            pending_names: Vec::new(),
            module_snapshot: Arc::new(Vec::new()),
            failed_observers: Vec::new(),
            subscriptions: Vec::new(),
            emitter: Emitter::default(),
            regex_cache: Arc::new(RwLock::new(HashMap::new())),
            condition_cache: Arc::new(ConditionCache::default()),
            data: None,
            callbacks: None,
            closed: false,
            next_module_id: 1,
            state_generation: Arc::default(),
        })),
        next_subscription_id: Arc::new(AtomicU64::new(1)),
    };
    for module in options.modules {
        instance.add_module(module);
    }
    if let Some(datafile) = options.datafile {
        instance.set_datafile(datafile, true);
    }
    instance.report_diagnostic(
        Diagnostic::new(LogLevel::Info, "sdk_initialized", "SDK initialized"),
        None,
    );
    instance
}

impl Featurevisor {
    fn downgrade(&self) -> WeakFeaturevisor {
        WeakFeaturevisor {
            inner: Arc::downgrade(&self.inner),
            next_subscription_id: Arc::downgrade(&self.next_subscription_id),
        }
    }

    fn snapshot(&self) -> Snapshot {
        let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        (
            Arc::clone(&inner.datafile),
            inner.context.clone(),
            (*inner.sticky_features).clone(),
            (*inner.sticky_variables).clone(),
            inner.log_level,
            inner
                .modules
                .iter()
                .map(|record| Arc::clone(&record.module))
                .collect(),
            Arc::clone(&inner.regex_cache),
            Arc::clone(&inner.condition_cache),
        )
    }

    pub(crate) fn live_state(&self) -> LiveState {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        let data = match &inner.data {
            Some(data) => Arc::clone(data),
            None => {
                let data = Arc::new(EvaluationData {
                    datafile: Arc::clone(&inner.datafile),
                    regex_cache: Arc::clone(&inner.regex_cache),
                    condition_cache: Arc::clone(&inner.condition_cache),
                });
                inner.data = Some(Arc::clone(&data));
                data
            }
        };
        LiveState {
            generation: inner.state_generation.load(Ordering::SeqCst),
            stored_context: inner.context.clone(),
            sticky_features: Arc::clone(&inner.sticky_features),
            sticky_variables: Arc::clone(&inner.sticky_variables),
            data,
            modules: Arc::clone(&inner.module_snapshot),
        }
    }

    /// The callbacks an evaluation's options carry, made once. They hold the instance weakly, so
    /// keeping them in it forms no cycle.
    fn callbacks(&self) -> Callbacks {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(callbacks) = &inner.callbacks {
            return callbacks.clone();
        }
        let weak = self.downgrade();
        let callbacks = Callbacks {
            report: Arc::new({
                let weak = weak.clone();
                move |diagnostic| {
                    if let Some(instance) = weak.upgrade() {
                        instance.report_diagnostic(diagnostic, None)
                    }
                }
            }),
            should_report: Arc::new({
                let weak = weak.clone();
                move |level| {
                    weak.upgrade()
                        .is_some_and(|instance| instance.should_report_diagnostic(level))
                }
            }),
            live_state: Arc::new({
                let weak = weak.clone();
                move || {
                    weak.upgrade()
                        .map(|instance| instance.live_state())
                        .unwrap_or_else(|| LiveState {
                            generation: 0,
                            stored_context: Context::new(),
                            sticky_features: Arc::default(),
                            sticky_variables: Arc::default(),
                            data: Arc::new(EvaluationData {
                                datafile: Arc::default(),
                                regex_cache: Arc::default(),
                                condition_cache: Arc::default(),
                            }),
                            modules: Arc::default(),
                        })
                }
            }),
            segment_source: Arc::new(move |key| {
                weak.upgrade()
                    .and_then(|instance| instance.read_segment(key))
            }),
        };
        inner.callbacks = Some(callbacks.clone());
        callbacks
    }

    fn module_api(&self, id: u64, name: Option<String>) -> ModuleApi {
        let instance_for_revision = self.downgrade();
        let instance_for_subscribe = self.downgrade();
        let instance_for_report = self.downgrade();
        let instance_for_entry = self.downgrade();
        let instance_for_keys = self.downgrade();
        let instance_for_conditions = self.downgrade();
        let instance_for_evaluate = self.downgrade();
        let module_name = name.clone();
        let conditions_module_name = name.clone();
        let generation = Arc::clone(
            &self
                .inner
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .state_generation,
        );
        ModuleApi {
            get_generation: Arc::new(move || generation.load(Ordering::SeqCst)),
            evaluate: Arc::new(move |request, body, strict| {
                match instance_for_evaluate.upgrade() {
                    Some(instance) => instance.evaluate_package(request, body, strict),
                    // A closed instance's modules are gone, so the callback answers alone.
                    None => {
                        let context = request.context.clone().unwrap_or_default();
                        let scope = PackageEvaluationScope::new(
                            &context,
                            &|_, _| false,
                            &|_| None,
                            &|| false,
                        );
                        if !strict {
                            body(&scope);
                            return None;
                        }
                        Some(match catch_unwind(AssertUnwindSafe(|| body(&scope))) {
                            Ok(Some(answer)) => match answer_failure(request, &answer) {
                                Some(error) => failed(request, error),
                                None => answered(request, answer),
                            },
                            Ok(None) => failed(request, "evaluate's callback did not run".into()),
                            Err(error) => failed(request, panic_message(error.as_ref())),
                        })
                    }
                }
            }),
            get_entry: Arc::new(move |section, key| {
                instance_for_entry
                    .upgrade()
                    .and_then(|instance| instance.sections().entry(section, key))
            }),
            get_entry_keys: Arc::new(move |section| {
                instance_for_keys
                    .upgrade()
                    .map(|instance| instance.sections().keys(section))
                    .unwrap_or_default()
            }),
            match_conditions: Arc::new(move |conditions, context, options| {
                instance_for_conditions.upgrade().is_some_and(|instance| {
                    instance.match_package_conditions(
                        conditions,
                        context,
                        options,
                        conditions_module_name.clone(),
                    )
                })
            }),
            get_revision: Arc::new(move || {
                instance_for_revision
                    .upgrade()
                    .map(|instance| instance.get_revision())
                    .unwrap_or_else(|| EMPTY_REVISION.into())
            }),
            on_diagnostic: Arc::new(move |handler, log_level| {
                match instance_for_subscribe.upgrade() {
                    Some(instance) => instance.subscribe_module(id, handler, log_level),
                    None => Box::new(|| {}),
                }
            }),
            report_diagnostic: Arc::new(move |mut diagnostic| {
                diagnostic.module = module_name.clone();
                if let Some(instance) = instance_for_report.upgrade() {
                    instance.report_diagnostic(diagnostic, Some(id));
                }
            }),
        }
    }

    fn sections(&self) -> Arc<Sections> {
        self.inner
            .lock()
            .map(|inner| Arc::clone(&inner.sections))
            .unwrap_or_default()
    }

    /// A package's own entry, for the module API's `read` and, `strict`, its
    /// `evaluate`. The request's context is merged over the instance's and every
    /// module's `before_evaluation` runs, then the callback runs with the scope, its
    /// conditions answering in one dependency session. `read` returns nothing here,
    /// its callback keeping its own result. `evaluate` keeps the first failure, a
    /// module's or a condition's, fails every condition after it, and answers
    /// through `after_evaluation` and `observe_evaluation`, with `error` after any
    /// failure. The failure is a local, not a record of closures per evaluation.
    fn evaluate_package(
        &self,
        request: &PackageEvaluationRequest,
        body: &mut dyn FnMut(&PackageEvaluationScope<'_>) -> Option<PackageAnswer>,
        strict: bool,
    ) -> Option<Evaluation> {
        // The options of the evaluation, made when something needs them: a module to run, a
        // condition or a read. Without modules the context is all the callback starts with, so a
        // validation of a schema with no condition builds none.
        let made = |this: &Self| {
            let mut options =
                this.evaluate_options(EvaluationType::Entry, "", request.context.as_ref(), None);
            options.entry = Some(DependencyEntry {
                kind: request.kind.clone(),
                key: Some(request.key.clone()),
            });
            options
        };
        let failure: RefCell<Option<String>> = RefCell::new(None);
        let mut modules_at_start = true;
        let mut context = Context::new();
        let mut early: Option<EvaluateOptions> = None;
        {
            let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            if inner.module_snapshot.is_empty() {
                modules_at_start = false;
                context = inner.context.clone();
                if let Some(given) = &request.context {
                    context.extend(given.clone());
                }
            }
        }
        if modules_at_start {
            let options = made(self);
            early = Some(match crate::evaluate::before_modules(options.clone()) {
                Ok(evaluated) => evaluated,
                Err(error) => {
                    if strict {
                        *failure.borrow_mut() = Some(error);
                    } else {
                        self.report_package_error("beforeEvaluation failed", error, request);
                    }
                    options
                }
            });
        }
        let mut lazy: std::cell::OnceCell<EvaluateOptions> = std::cell::OnceCell::new();
        if let Some(options) = early {
            let _ = lazy.set(options);
        }
        let evaluated = || lazy.get_or_init(|| made(self));
        let scope_context = match lazy.get() {
            Some(options) if modules_at_start => options.context.clone(),
            _ => context,
        };
        let matcher = |conditions: &JsonValue, readers: &HashMap<String, ConditionReader>| {
            if failure.borrow().is_some() {
                return false;
            }
            let error = match catch_unwind(AssertUnwindSafe(|| {
                crate::package_conditions::matches(
                    conditions,
                    evaluated(),
                    readers,
                    &request.kind,
                    Some(&request.key),
                )
            })) {
                Ok(Ok(matched)) => return matched,
                Ok(Err(error)) => error.to_string(),
                Err(error) => panic_message(error.as_ref()),
            };
            if strict {
                // Kept, so every later condition fails too and the answer is an error.
                *failure.borrow_mut() = Some(error);
            } else {
                self.report_package_error("matchConditions failed", error, request);
            }
            false
        };
        let reader = |source: &JsonValue| {
            if failure.borrow().is_some() {
                return None;
            }
            let error = match catch_unwind(AssertUnwindSafe(|| {
                // A feature's own conditions and a variable's never see a package's readers.
                crate::evaluate::read_source(source, evaluated())
            })) {
                Ok(Ok(value)) => return value,
                Ok(Err(error)) => error.to_string(),
                Err(error) => panic_message(error.as_ref()),
            };
            if strict {
                *failure.borrow_mut() = Some(error);
            } else {
                self.report_package_error("read failed", error, request);
            }
            None
        };
        let has_failed = || failure.borrow().is_some();
        let scope = PackageEvaluationScope::new(&scope_context, &matcher, &reader, &has_failed);
        if !strict {
            body(&scope);
            return None;
        }
        let answer = if failure.borrow().is_some() {
            None
        } else {
            match catch_unwind(AssertUnwindSafe(|| body(&scope))) {
                Ok(answer) => answer,
                Err(error) => {
                    *failure.borrow_mut() = Some(panic_message(error.as_ref()));
                    None
                }
            }
        };
        // The membership at the after phase, which observes too. A module added while the
        // callback ran takes part from here.
        let modules = self.modules_now();
        // The evaluation is a new value, built once, with the text the options hold.
        let answer = match (failure.into_inner(), answer) {
            (Some(error), _) => Err(error),
            (None, None) => Err("evaluate's callback did not run".to_string()),
            (None, Some(answer)) => match answer_failure(request, &answer) {
                Some(error) => Err(error),
                None => Ok(answer),
            },
        };
        let failure = match answer {
            Err(error) => error,
            Ok(answer) => {
                if modules.is_empty() {
                    // Nothing sees the options, which were never made unless a condition read them.
                    return Some(package_evaluation(
                        request.kind.clone(),
                        request.key.clone(),
                        package_reason(answer.reason),
                        answer.details,
                        None,
                    ));
                }
                let mut evaluated = lazy.take().unwrap_or_else(|| made(self));
                // What modules see of the request, before its entry moves into the evaluation.
                let options = module_options(&evaluated);
                // Moved, so the evaluation copies no text.
                let (package_type, key) = match evaluated.entry.take() {
                    Some(DependencyEntry {
                        kind,
                        key: Some(key),
                    }) => (kind, key),
                    _ => (request.kind.clone(), request.key.clone()),
                };
                let evaluation = package_evaluation(
                    package_type,
                    key,
                    package_reason(answer.reason),
                    answer.details,
                    None,
                );
                match after_phase(&modules, evaluation, &options, &request.key) {
                    Ok(evaluation) => {
                        observe(&self.observers(&evaluated), &evaluation, &evaluated);
                        return Some(evaluation);
                    }
                    Err(error) => error,
                }
            }
        };
        let error = failure;
        self.report_package_error("Package evaluation failed", error.clone(), request);
        let evaluation = failed(request, error);
        // Read when the observe phase starts, after the report, whose handlers may have
        // added a module, as every phase reads the membership when it starts.
        let observers = self.modules_now();
        if !observers.is_empty() {
            let evaluated = lazy.take().unwrap_or_else(|| made(self));
            observe(&observers, &evaluation, &evaluated);
        }
        Some(evaluation)
    }

    fn modules_now(&self) -> Arc<Vec<Arc<dyn FeaturevisorModule>>> {
        Arc::clone(
            &self
                .inner
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .module_snapshot,
        )
    }

    /// The membership the observe phase uses, read when it starts.
    fn observers(&self, options: &EvaluateOptions) -> Arc<Vec<Arc<dyn FeaturevisorModule>>> {
        options
            .module_source
            .as_ref()
            .map(|source| source.modules())
            .unwrap_or_default()
    }

    fn report_package_error(
        &self,
        message: &str,
        failure: String,
        request: &PackageEvaluationRequest,
    ) {
        let mut diagnostic = Diagnostic::new(LogLevel::Error, "evaluation_error", message);
        diagnostic.original_error = Some(failure);
        diagnostic
            .details
            .insert("type".into(), JsonValue::String(request.kind.clone()));
        diagnostic
            .details
            .insert("key".into(), JsonValue::String(request.key.clone()));
        // Every subscriber gets it, the calling module's own included, as a getter's failure
        // reaches everyone: it is the SDK's report, not one the module made.
        self.report_diagnostic(diagnostic, None);
    }

    /// Answers a package's conditions for a module, in one dependency session whose root is the package's entry.
    fn match_package_conditions(
        &self,
        conditions: &JsonValue,
        context: Option<&Context>,
        options: &MatchConditionsOptions,
        module_name: Option<String>,
    ) -> bool {
        let kind = options
            .kind
            .clone()
            .or_else(|| module_name.clone())
            .unwrap_or_else(|| "package".to_string());
        let mut evaluate_options = self.evaluate_options(EvaluationType::Entry, "", context, None);
        evaluate_options.entry = Some(crate::evaluate::DependencyEntry {
            kind: kind.clone(),
            key: options.key.clone(),
        });
        let failure = match catch_unwind(AssertUnwindSafe(|| {
            crate::package_conditions::matches(
                conditions,
                &evaluate_options,
                &options.readers,
                &kind,
                options.key.as_deref(),
            )
        })) {
            Ok(Ok(matched)) => return matched,
            Ok(Err(error)) => error.to_string(),
            Err(error) => panic_message(error.as_ref()),
        };
        let mut diagnostic = Diagnostic::new(
            LogLevel::Error,
            "evaluation_error",
            "matchConditions failed",
        );
        diagnostic.original_error = Some(failure);
        diagnostic
            .details
            .insert("type".into(), JsonValue::String(kind));
        if let Some(key) = &options.key {
            diagnostic
                .details
                .insert("key".into(), JsonValue::String(key.clone()));
        }
        self.report_diagnostic(diagnostic, None);
        false
    }

    fn subscribe_module(
        &self,
        module_id: u64,
        handler: DiagnosticHandler,
        log_level: LogLevel,
    ) -> crate::Unsubscribe {
        let subscription_id = self.next_subscription_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut inner) = self.inner.lock() {
            if !inner.closed {
                inner.subscriptions.push(ModuleSubscription {
                    id: subscription_id,
                    module_id,
                    handler,
                    log_level,
                });
            }
        }
        let instance = self.downgrade();
        let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let active_for_closure = Arc::clone(&active);
        Box::new(move || {
            if !active_for_closure.swap(false, Ordering::AcqRel) {
                return;
            }
            if let Some(instance) = instance.upgrade() {
                instance.remove_subscriptions(|s| s.id == subscription_id);
            }
        })
    }

    fn clear_module_subscriptions(&self, module_id: u64) {
        self.remove_subscriptions(|s| s.module_id == module_id);
    }

    fn remove_subscriptions(&self, matches: impl Fn(&ModuleSubscription) -> bool) {
        let removed = self.inner.lock().ok().map(|mut inner| {
            let (removed, retained): (Vec<_>, Vec<_>) = std::mem::take(&mut inner.subscriptions)
                .into_iter()
                .partition(matches);
            inner.subscriptions = retained;
            removed
        });
        // Dropping a captured value can execute user code too.
        drop(removed);
    }

    fn report_diagnostic(&self, diagnostic: Diagnostic, source_module: Option<u64>) {
        let (subscriptions, handler, log_level, emitter) = match self.inner.lock() {
            Ok(inner) => (
                inner
                    .subscriptions
                    .iter()
                    .filter(|subscription| Some(subscription.module_id) != source_module)
                    .map(|subscription| {
                        (
                            subscription.module_id,
                            Arc::clone(&subscription.handler),
                            subscription.log_level,
                        )
                    })
                    .collect::<Vec<_>>(),
                inner.on_diagnostic.clone(),
                inner.log_level,
                inner.emitter.clone(),
            ),
            Err(_) => return,
        };
        for (_, handler, subscription_level) in subscriptions {
            if subscription_level.allows(diagnostic.level) {
                let _ = catch_unwind(AssertUnwindSafe(|| handler(&diagnostic)));
            }
        }
        if log_level.allows(diagnostic.level) {
            if let Some(handler) = handler {
                let _ = catch_unwind(AssertUnwindSafe(|| handler(&diagnostic)));
            }
        }
        if diagnostic.level == LogLevel::Error {
            emitter.emit(EventName::Error, EventDetails::Error { diagnostic });
        }
    }

    fn should_report_diagnostic(&self, level: LogLevel) -> bool {
        // Errors also feed the error event, independently of diagnostic levels.
        // Check current subscriptions, since callbacks can change them during
        // an evaluation. No lock is held while constructing or delivering it.
        level == LogLevel::Error
            || self
                .inner
                .lock()
                .is_ok_and(|inner| inner.receives_diagnostic(level))
    }

    pub(crate) fn normalized_getter_value(&self, evaluation: &Evaluation) -> Option<VariableValue> {
        normalized_variable_value(evaluation, &|diagnostic| {
            self.report_diagnostic(diagnostic, None)
        })
    }

    /// Sets the minimum diagnostic level delivered to the instance handler.
    pub fn set_log_level(&self, level: LogLevel) {
        if let Ok(mut inner) = self.inner.lock() {
            if !inner.closed {
                inner.log_level = level;
            }
        }
    }

    /// Merges a datafile into the current one, or replaces it when `replace` is true.
    /// Returns true when accepted, including unchanged input, or false when rejected or closed.
    pub fn set_datafile(&self, input: DatafileInput, replace: bool) -> bool {
        let parsed = match input {
            DatafileInput::Content(content) => Some(content),
            DatafileInput::Json(json) => match serde_json::from_str::<DatafileContent>(&json) {
                Ok(content) => Some(content),
                Err(error) => {
                    let mut diagnostic = Diagnostic::new(
                        LogLevel::Error,
                        "invalid_datafile",
                        "Could not parse datafile",
                    );
                    diagnostic.original_error = Some(error.to_string());
                    self.report_diagnostic(diagnostic, None);
                    return false;
                }
            },
        };
        let Some(mut incoming) = parsed.filter(|datafile| !datafile.revision.is_empty()) else {
            let diagnostic = Diagnostic::new(
                LogLevel::Error,
                "invalid_datafile",
                "Could not parse datafile",
            );
            self.report_diagnostic(diagnostic, None);
            return false;
        };
        let errors = if incoming.schema_version == "2" {
            crate::normalize::datafile(&mut incoming)
        } else {
            Vec::new()
        };
        let (details, emitter) = {
            let mut inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return false,
            };
            if inner.closed {
                return false;
            }
            let previous = Arc::clone(&inner.datafile);
            let cache = if replace {
                ConditionCache::default()
            } else {
                inner.condition_cache.partial(&incoming, &previous)
            };
            // Only a datafile_set listener or an info diagnostic receiver reads the details,
            // so only then are they and the dependency closure worked out. Without them the
            // index is dropped, and the next update that is read builds it again from the
            // datafile it has.
            let wants_details = inner.receives_event(EventName::DatafileSet, LogLevel::Info);
            let touched = if wants_details {
                incoming_entities(&incoming)
            } else {
                Vec::new()
            };
            // Sections live beside the datafile, by entry, so modules read them without copying.
            let incoming_sections = std::mem::take(&mut incoming.sections);
            let sections = Arc::new(if replace {
                Sections::from_map(incoming_sections)
            } else {
                inner.sections.merged(incoming_sections)
            });
            let next = if replace {
                incoming
            } else {
                merge_datafile(&previous, incoming)
            };
            let details = if wants_details {
                let mut details = datafile_details(
                    &previous,
                    &next,
                    replace,
                    &touched,
                    &mut inner.dependency_index,
                );
                details.sections = Sections::changed(&inner.sections, &sections);
                Some(details)
            } else {
                inner.dependency_index = None;
                None
            };
            inner.sections = sections;
            inner.datafile = Arc::new(next);
            inner.state_generation.fetch_add(1, Ordering::SeqCst);
            // An observer that panicked is reported again for the next revision.
            inner.failed_observers.clear();
            // Old evaluations retain their own cache and immutable snapshot.
            // New definitions cannot repopulate a previous generation's cache.
            inner.condition_cache = Arc::new(cache);
            inner.data = None;
            if let Ok(mut cache) = inner.regex_cache.write() {
                cache.clear();
            }
            (details, inner.emitter.clone())
        };
        for error in errors {
            self.report_diagnostic(error, None);
        }
        if let Some(details) = details {
            let mut diagnostic = Diagnostic::new(LogLevel::Info, "datafile_set", "Datafile set");
            diagnostic.details = serde_json::to_value(&details)
                .ok()
                .and_then(|value| value.as_object().cloned())
                .map(|value| value.into_iter().collect())
                .unwrap_or_default();
            self.report_diagnostic(diagnostic, None);
            emitter.emit(EventName::DatafileSet, EventDetails::DatafileSet(details));
        }
        true
    }

    /// Returns the current datafile revision.
    pub fn get_revision(&self) -> String {
        self.inner
            .lock()
            .map(|inner| inner.datafile.revision.clone())
            .unwrap_or_else(|_| EMPTY_REVISION.to_string())
    }
    /// Returns the current datafile schema version.
    pub fn get_schema_version(&self) -> String {
        self.inner
            .lock()
            .map(|inner| inner.datafile.schema_version.clone())
            .unwrap_or_else(|_| "2".to_string())
    }
    /// Returns a feature definition by key.
    pub fn get_feature(&self, feature_key: &str) -> Option<Feature> {
        let state = self.live_state();
        crate::normalize::features(
            &state.data.condition_cache.entities,
            &state.data.datafile,
            feature_key,
            &|error| self.report_diagnostic(error, None),
        )
        .map(|value| crate::normalize::public_feature(&value))
    }
    /// Returns a segment definition by key.
    pub fn get_segment(&self, segment_key: &str) -> Option<Segment> {
        self.read_segment(segment_key).map(|value| {
            let mut value = value.segment.clone();
            value.conditions = crate::normalize::public_conditions(&value.conditions);
            value
        })
    }

    fn read_segment(&self, segment_key: &str) -> Option<Arc<crate::normalize::NormalizedSegment>> {
        let (datafile, cache) = {
            let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            (
                Arc::clone(&inner.datafile),
                Arc::clone(&inner.condition_cache),
            )
        };
        crate::normalize::segments(&cache.entities, &datafile, segment_key, &|error| {
            self.report_diagnostic(error, None)
        })
    }
    /// Returns the keys of all features in the current datafile.
    pub fn get_feature_keys(&self) -> Vec<String> {
        self.inner
            .lock()
            .map(|inner| inner.datafile.features.keys().cloned().collect())
            .unwrap_or_default()
    }
    /// Returns the variable keys defined for a feature.
    pub fn get_variable_keys(&self, feature_key: &str) -> Vec<String> {
        self.get_feature(feature_key)
            .and_then(|feature| {
                feature
                    .variables_schema
                    .map(|schema| schema.keys().cloned().collect())
            })
            .unwrap_or_default()
    }
    /// Returns the keys of all global variables in the current datafile.
    pub fn get_global_variable_keys(&self) -> Vec<String> {
        self.inner
            .lock()
            .map(|inner| inner.datafile.variables.keys().cloned().collect())
            .unwrap_or_default()
    }
    /// Returns whether a feature defines at least one variation.
    pub fn has_variations(&self, feature_key: &str) -> bool {
        self.get_feature(feature_key)
            .and_then(|feature| feature.variations.map(|variations| !variations.is_empty()))
            .unwrap_or(false)
    }

    #[cfg(feature = "cli")]
    pub(crate) fn segment_matches(
        &self,
        segment_key: &str,
        fallback: &HashMap<String, Segment>,
        context: &Context,
        child: Option<ChildEvaluationState>,
    ) -> Result<bool, String> {
        let mut options = self.evaluate_options(EvaluationType::Flag, "", Some(context), None);
        if let Some(child) = child {
            self.apply_child_state(&mut options, child);
        }
        let mut datafile = (*options.data.datafile).clone();
        for (key, segment) in fallback {
            datafile
                .segments
                .entry(key.clone())
                .or_insert_with(|| segment.clone());
        }
        if !datafile.segments.contains_key(segment_key) {
            return Err(format!("Segment {segment_key:?} is missing"));
        }
        let mut key = format!("__featurevisor_segment_test__{segment_key}");
        while datafile.features.contains_key(&key) {
            key.push('_');
        }
        datafile.features.insert(
            key.clone(),
            serde_json::from_value(serde_json::json!({
                "bucketBy":"__segment_test__", "conditions":segment_key,
                "traffic":[{"key":"segment","conditions":"*","percentage":100000}]
            }))
            .expect("segment gate"),
        );
        options.feature_key = key;
        options.synthetic_segment_gate = true;
        options.data = Arc::new(EvaluationData {
            datafile: Arc::new(datafile),
            regex_cache: Arc::clone(&options.data.regex_cache),
            condition_cache: Arc::new(ConditionCache::default()),
        });
        // The temporary snapshot must not be replaced by a live refresh during dependencies.
        options.live_state = None;
        options.segment_source = None;
        let evaluation = evaluate_with_modules(options);
        if evaluation.reason == crate::EvaluationReason::Error {
            return Err(evaluation
                .error
                .unwrap_or_else(|| "Segment evaluation failed".into()));
        }
        Ok(evaluation.enabled.unwrap_or(false))
    }

    /// Updates the stored context, either merging with or replacing it.
    pub fn set_context(&self, context: Context, replace: bool) {
        let (context, keys, emitter) = {
            let mut inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return,
            };
            if inner.closed {
                return;
            }
            // Only a listener or a debug diagnostic receiver reads the changed keys, so only
            // then are they worked out.
            let keys = if inner.receives_event(EventName::ContextSet, LogLevel::Debug) {
                crate::events::changed_context_keys(&inner.context, &context, !replace)
            } else {
                Vec::new()
            };
            if replace {
                inner.context = context;
            } else {
                inner.context.extend(context);
            }
            inner.state_generation.fetch_add(1, Ordering::SeqCst);
            (inner.context.clone(), keys, inner.emitter.clone())
        };
        let keys_value = JsonValue::Array(keys.iter().cloned().map(JsonValue::String).collect());
        emitter.emit(
            EventName::ContextSet,
            EventDetails::ContextSet(ContextSetDetails {
                context: context.clone(),
                replaced: replace,
                keys,
            }),
        );
        let mut diagnostic = Diagnostic::new(
            LogLevel::Debug,
            "context_set",
            if replace {
                "Context replaced"
            } else {
                "Context updated"
            },
        );
        diagnostic.details.insert(
            "context".to_string(),
            serde_json::to_value(&context).unwrap_or(JsonValue::Null),
        );
        diagnostic
            .details
            .insert("replaced".to_string(), JsonValue::Bool(replace));
        diagnostic.details.insert("keys".to_string(), keys_value);
        self.report_diagnostic(diagnostic, None);
    }

    /// Returns the stored context merged with an optional per evaluation context.
    pub fn get_context(&self, context: Option<&Context>) -> Context {
        let (_, stored, _, _, _, _, _, _) = self.snapshot();
        let mut result = stored;
        if let Some(context) = context {
            result.extend(context.clone());
        }
        result
    }
    /// Updates sticky feature evaluations, either merging with or replacing them.
    pub fn set_sticky_features(&self, sticky: StickyFeatures, replace: bool) {
        let (features, emitter) = {
            let mut inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return,
            };
            if inner.closed {
                return;
            }
            let mut features: Vec<String> = inner.sticky_features.keys().cloned().collect();
            if replace {
                inner.sticky_features = Arc::new(sticky);
            } else {
                Arc::make_mut(&mut inner.sticky_features).extend(sticky);
            }
            inner.state_generation.fetch_add(1, Ordering::SeqCst);
            for key in inner.sticky_features.keys() {
                if !features.contains(key) {
                    features.push(key.clone());
                }
            }
            (features, inner.emitter.clone())
        };
        let details = StickyFeaturesSetDetails {
            features,
            replaced: replace,
        };
        let mut diagnostic =
            Diagnostic::new(LogLevel::Info, "sticky_features_set", "Sticky features set");
        diagnostic.details = serde_json::to_value(&details)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .map(|value| value.into_iter().collect())
            .unwrap_or_default();
        self.report_diagnostic(diagnostic, None);
        emitter.emit(
            EventName::StickyFeaturesSet,
            EventDetails::StickyFeaturesSet(details),
        );
    }

    /// Updates sticky global variables, either merging with or replacing them.
    pub fn set_sticky_variables(&self, sticky: StickyVariables, replace: bool) {
        let (variables, emitter) = {
            let mut inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return,
            };
            if inner.closed {
                return;
            }
            let mut variables: Vec<String> = inner.sticky_variables.keys().cloned().collect();
            if replace {
                inner.sticky_variables = Arc::new(sticky);
            } else {
                Arc::make_mut(&mut inner.sticky_variables).extend(sticky);
            }
            inner.state_generation.fetch_add(1, Ordering::SeqCst);
            for key in inner.sticky_variables.keys() {
                if !variables.contains(key) {
                    variables.push(key.clone());
                }
            }
            (variables, inner.emitter.clone())
        };
        let details = crate::events::StickyVariablesSetDetails {
            variables,
            replaced: replace,
        };
        let mut diagnostic = Diagnostic::new(
            LogLevel::Info,
            "sticky_variables_set",
            "Sticky variables set",
        );
        diagnostic.details = serde_json::to_value(&details)
            .ok()
            .and_then(|value| value.as_object().cloned())
            .map(|value| value.into_iter().collect())
            .unwrap_or_default();
        self.report_diagnostic(diagnostic, None);
        emitter.emit(
            EventName::StickyVariablesSet,
            EventDetails::StickyVariablesSet(details),
        );
    }

    /// Registers a module and returns an idempotent cleanup function.
    pub fn add_module(&self, module: Arc<dyn FeaturevisorModule>) -> Option<crate::Unsubscribe> {
        let name = module.name().map(str::to_string);
        let (id, name) = {
            let mut inner = self.inner.lock().ok()?;
            if inner.closed {
                return None;
            }
            // A name is checked and kept in one critical section, so a module another thread
            // is still setting up holds its name too.
            if name.as_ref().is_some_and(|name| {
                inner.pending_names.contains(name)
                    || inner
                        .modules
                        .iter()
                        .any(|existing| existing.name.as_ref() == Some(name))
            }) {
                let mut diagnostic =
                    Diagnostic::new(LogLevel::Error, "duplicate_module", "Duplicate module name");
                diagnostic.module_name = name;
                drop(inner);
                self.report_diagnostic(diagnostic, None);
                return None;
            }
            if let Some(name) = &name {
                inner.pending_names.push(name.clone());
            }
            let id = inner.next_module_id;
            inner.next_module_id += 1;
            (id, name)
        };
        let api = self.module_api(id, name.clone());
        let setup = catch_unwind(AssertUnwindSafe(|| module.setup(&api)));
        if let Err(error) = setup {
            self.release_name(name.as_deref());
            self.clear_module_subscriptions(id);
            let mut diagnostic =
                Diagnostic::new(LogLevel::Error, "module_setup_error", "Module setup failed");
            diagnostic.module_name = name.clone();
            diagnostic.original_error = Some(panic_message(error.as_ref()));
            self.report_diagnostic(diagnostic, None);
            self.close_module(module, name);
            return None;
        }
        if let Ok(mut inner) = self.inner.lock() {
            if let Some(name) = &name {
                inner.pending_names.retain(|pending| pending != name);
            }
            if inner.closed {
                drop(inner);
                self.clear_module_subscriptions(id);
                self.close_module(module, name);
                return None;
            }
            inner.modules.push(ModuleRecord {
                id,
                name,
                module: Arc::clone(&module),
            });
            // Evaluations run only the modules that take part in them.
            if module.takes_part_in_evaluations() {
                Arc::make_mut(&mut inner.module_snapshot).push(Arc::clone(&module));
            }
            inner.state_generation.fetch_add(1, Ordering::SeqCst);
        }
        let instance = self.downgrade();
        let active = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let active_for_closure = Arc::clone(&active);
        Some(Box::new(move || {
            if !active_for_closure.swap(false, std::sync::atomic::Ordering::AcqRel) {
                return;
            }
            if let Some(instance) = instance.upgrade() {
                instance.remove_module_by_id(id);
            }
        }))
    }

    /// Gives up the name of a module whose setup failed.
    fn release_name(&self, name: Option<&str>) {
        let Some(name) = name else {
            return;
        };
        if let Ok(mut inner) = self.inner.lock() {
            inner.pending_names.retain(|pending| pending != name);
        }
    }

    fn remove_module_by_id(&self, id: u64) {
        let module = self.inner.lock().ok().and_then(|mut inner| {
            let index = inner.modules.iter().position(|module| module.id == id)?;
            let record = inner.modules.remove(index);
            Arc::make_mut(&mut inner.module_snapshot)
                .retain(|module| !Arc::ptr_eq(module, &record.module));
            inner.state_generation.fetch_add(1, Ordering::SeqCst);
            Some((record.module, record.name))
        });
        self.clear_module_subscriptions(id);
        if let Some((module, name)) = module {
            self.close_module(module, name);
        }
    }
    /// Whether a module with the supplied name is registered, as a package
    /// that registers under its own name checks before adding a second.
    pub fn has_module(&self, name: &str) -> bool {
        self.inner.lock().is_ok_and(|inner| {
            inner
                .modules
                .iter()
                .any(|module| module.name.as_deref() == Some(name))
        })
    }

    /// Removes and closes all modules with the supplied name.
    pub fn remove_module(&self, name: &str) {
        let modules = self
            .inner
            .lock()
            .ok()
            .map(|mut inner| {
                let mut removed = Vec::new();
                let mut remaining = Vec::new();
                for record in inner.modules.drain(..) {
                    if record.name.as_deref() == Some(name) {
                        removed.push(record);
                    } else {
                        remaining.push(record);
                    }
                }
                inner.modules = remaining;
                if !removed.is_empty() {
                    inner.module_snapshot = Arc::new(
                        inner
                            .modules
                            .iter()
                            .filter(|record| record.module.takes_part_in_evaluations())
                            .map(|record| Arc::clone(&record.module))
                            .collect(),
                    );
                    inner.state_generation.fetch_add(1, Ordering::SeqCst);
                }
                removed
            })
            .unwrap_or_default();
        for record in modules {
            self.clear_module_subscriptions(record.id);
            self.close_module(record.module, record.name);
        }
    }
    fn close_module(&self, module: Arc<dyn FeaturevisorModule>, name: Option<String>) {
        if let Err(error) = catch_unwind(AssertUnwindSafe(|| module.close())) {
            let mut diagnostic =
                Diagnostic::new(LogLevel::Error, "module_close_error", "Module close failed");
            diagnostic.module_name = name;
            diagnostic.original_error = Some(panic_message(error.as_ref()));
            self.report_diagnostic(diagnostic, None);
        }
    }

    /// Subscribes to an instance event and returns an idempotent cleanup function.
    pub fn on(&self, event: EventName, callback: EventHandler) -> crate::Unsubscribe {
        let inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(_) => return Box::new(|| {}),
        };
        if inner.closed {
            drop(inner);
            return Box::new(|| {});
        }
        inner.emitter.on(event, callback)
    }

    fn evaluate_options(
        &self,
        evaluation_type: EvaluationType,
        feature_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> EvaluateOptions {
        let live = self.live_state();
        let callbacks = self.callbacks();
        let mut evaluation_context = live.stored_context.clone();
        if let Some(context) = context {
            evaluation_context.extend(context.clone());
        }
        let options = options.cloned().unwrap_or_default();
        EvaluateOptions {
            evaluation_type,
            feature_key: feature_key.to_string(),
            variable_key: None,
            context: evaluation_context,
            default_variation_value: options.default_variation_value,
            default_variable_value: options.default_variable_value,
            global_variable: false,
            plain_getter: false,
            sticky_features: live.sticky_features,
            sticky_variables: live.sticky_variables,
            dependency_of: None,
            dependency_purpose: None,
            synthetic_segment_gate: false,
            entry: None,
            bulk: false,
            session: Arc::new(crate::evaluate::EvaluationSession::default()),
            data: live.data,
            modules: live.modules,
            module_source: Some(self.downgrade()),
            report: callbacks.report,
            should_report: callbacks.should_report,
            live_state: Some(callbacks.live_state),
            segment_source: Some(callbacks.segment_source),
            seen_generation: live.generation,
            stored_context_snapshot: live.stored_context,
            call_context: context.cloned().unwrap_or_default(),
        }
    }
    fn evaluate_options_variable(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> EvaluateOptions {
        let mut options =
            self.evaluate_options(EvaluationType::Variable, feature_key, context, options);
        options.variable_key = Some(variable_key.to_string());
        options
    }
    /// Evaluates a feature as a flag and returns evaluation details.
    pub fn evaluate_flag(&self, feature_key: &str, context: Option<&Context>) -> Evaluation {
        evaluate_with_modules(self.evaluate_options(
            EvaluationType::Flag,
            feature_key,
            context,
            None,
        ))
    }
    /// Returns whether a feature is enabled for the supplied context.
    pub fn is_enabled(&self, feature_key: &str, context: Option<&Context>) -> bool {
        let mut options = self.evaluate_options(EvaluationType::Flag, feature_key, context, None);
        options.plain_getter = true;
        evaluate_with_modules(options).enabled == Some(true)
    }
    /// Evaluates a feature variation and returns evaluation details.
    pub fn evaluate_variation(
        &self,
        feature_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Evaluation {
        evaluate_with_modules(self.evaluate_options(
            EvaluationType::Variation,
            feature_key,
            context,
            options,
        ))
    }
    /// Returns the selected variation value, if one is available.
    pub fn get_variation(
        &self,
        feature_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<String> {
        let mut evaluate_options =
            self.evaluate_options(EvaluationType::Variation, feature_key, context, options);
        evaluate_options.plain_getter = true;
        let evaluation = evaluate_with_modules(evaluate_options);
        evaluation
            .variation_value
            .or_else(|| evaluation.variation.map(|variation| variation.value))
    }
    /// Evaluates a feature variable and returns evaluation details.
    pub fn evaluate_variable(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Evaluation {
        evaluate_with_modules(self.evaluate_options_variable(
            feature_key,
            variable_key,
            context,
            options,
        ))
    }
    /// Returns a feature variable value, if one is available.
    pub fn get_variable(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<VariableValue> {
        let mut evaluate_options =
            self.evaluate_options_variable(feature_key, variable_key, context, options);
        evaluate_options.plain_getter = true;
        let evaluation = evaluate_with_modules(evaluate_options);
        self.normalized_getter_value(&evaluation)
    }
    /// Returns a variable as a boolean when its value has that type.
    pub fn get_variable_boolean(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<bool> {
        match self.get_variable(feature_key, variable_key, context, options)? {
            VariableValue::Boolean(value) => Some(value),
            _ => None,
        }
    }
    /// Returns a variable as a string when its value has that type.
    pub fn get_variable_string(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<String> {
        match self.get_variable(feature_key, variable_key, context, options)? {
            VariableValue::String(value) => Some(value),
            _ => None,
        }
    }
    /// Returns a variable as an integer when its value has that type.
    pub fn get_variable_integer(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<i64> {
        match self.get_variable(feature_key, variable_key, context, options)? {
            VariableValue::Integer(value) => Some(value),
            VariableValue::Double(value) if value.is_finite() && value.fract() == 0.0 => {
                Some(value as i64)
            }
            _ => None,
        }
    }
    /// Returns a variable as a double when its value has that type.
    pub fn get_variable_double(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<f64> {
        match self.get_variable(feature_key, variable_key, context, options)? {
            VariableValue::Integer(value) => Some(value as f64),
            VariableValue::Double(value) if value.is_finite() => Some(value),
            _ => None,
        }
    }
    /// Returns a variable as an array when its value has that type.
    pub fn get_variable_array(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<Vec<VariableValue>> {
        match self.get_variable(feature_key, variable_key, context, options)? {
            VariableValue::Array(value) => Some(value),
            _ => None,
        }
    }
    /// Returns a variable as an object when its value has that type.
    pub fn get_variable_object(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<HashMap<String, VariableValue>> {
        match self.get_variable(feature_key, variable_key, context, options)? {
            VariableValue::Object(value) => Some(value),
            _ => None,
        }
    }
    /// Returns a variable value without imposing a more specific Rust type.
    pub fn get_variable_json(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<VariableValue> {
        self.get_variable(feature_key, variable_key, context, options)
    }
    /// Evaluates a global variable and returns evaluation details.
    pub fn evaluate_global_variable(
        &self,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Evaluation {
        let mut evaluate_options =
            self.evaluate_options(EvaluationType::Variable, "", context, options);
        evaluate_options.global_variable = true;
        evaluate_options.variable_key = Some(variable_key.to_string());
        evaluate_with_modules(evaluate_options)
    }

    pub(crate) fn evaluate_global_variable_with_sticky(
        &self,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
        child: ChildEvaluationState,
    ) -> Evaluation {
        let mut evaluate_options =
            self.evaluate_options(EvaluationType::Variable, "", context, options);
        evaluate_options.global_variable = true;
        evaluate_options.variable_key = Some(variable_key.to_string());
        self.apply_child_state(&mut evaluate_options, child);
        evaluate_with_modules(evaluate_options)
    }

    /// Returns a global variable value, if one is available.
    pub fn get_global_variable(
        &self,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<VariableValue> {
        self.global_variable_value(variable_key, context, options, false)
    }

    /// A global variable's value, for the application or, `bulk`, for the bulk getter.
    fn global_variable_value(
        &self,
        variable_key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
        bulk: bool,
    ) -> Option<VariableValue> {
        let mut evaluate_options =
            self.evaluate_options(EvaluationType::Variable, "", context, options);
        evaluate_options.global_variable = true;
        evaluate_options.variable_key = Some(variable_key.to_string());
        evaluate_options.plain_getter = true;
        evaluate_options.bulk = bulk;
        let evaluation = evaluate_with_modules(evaluate_options);
        self.normalized_getter_value(&evaluation)
    }
    /// Returns a global variable as a boolean when its value has that type.
    pub fn get_global_variable_boolean(
        &self,
        key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<bool> {
        match self.get_global_variable(key, context, options)? {
            VariableValue::Boolean(value) => Some(value),
            _ => None,
        }
    }
    /// Returns a global variable as a string when its value has that type.
    pub fn get_global_variable_string(
        &self,
        key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<String> {
        match self.get_global_variable(key, context, options)? {
            VariableValue::String(value) => Some(value),
            _ => None,
        }
    }
    /// Returns a global variable as an integer when its value has that type.
    pub fn get_global_variable_integer(
        &self,
        key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<i64> {
        match self.get_global_variable(key, context, options)? {
            VariableValue::Integer(value) => Some(value),
            VariableValue::Double(value) if value.is_finite() && value.fract() == 0.0 => {
                Some(value as i64)
            }
            _ => None,
        }
    }
    /// Returns a global variable as a double when its value has that type.
    pub fn get_global_variable_double(
        &self,
        key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<f64> {
        match self.get_global_variable(key, context, options)? {
            VariableValue::Integer(value) => Some(value as f64),
            VariableValue::Double(value) if value.is_finite() => Some(value),
            _ => None,
        }
    }
    /// Returns a global variable as an array when its value has that type.
    pub fn get_global_variable_array(
        &self,
        key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<Vec<VariableValue>> {
        match self.get_global_variable(key, context, options)? {
            VariableValue::Array(value) => Some(value),
            _ => None,
        }
    }
    /// Returns a global variable as an object when its value has that type.
    pub fn get_global_variable_object(
        &self,
        key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<HashMap<String, VariableValue>> {
        match self.get_global_variable(key, context, options)? {
            VariableValue::Object(value) => Some(value),
            _ => None,
        }
    }
    /// Returns a global variable value without imposing a more specific Rust type.
    pub fn get_global_variable_json(
        &self,
        key: &str,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
    ) -> Option<VariableValue> {
        self.get_global_variable(key, context, options)
    }

    /// Evaluates requested global variables, or every global variable when no keys are supplied.
    pub fn get_global_variable_evaluations(
        &self,
        context: Option<&Context>,
        variable_keys: &[String],
        options: Option<&OverrideOptions>,
    ) -> EvaluatedVariables {
        let keys = if variable_keys.is_empty() {
            self.get_global_variable_keys()
        } else {
            variable_keys.to_vec()
        };
        keys.into_iter()
            .filter_map(|key| {
                self.global_variable_value(&key, context, options, true)
                    .map(|value| (key, value))
            })
            .collect()
    }
    /// Evaluates all requested features, or every feature when no keys are supplied.
    pub fn get_feature_evaluations(
        &self,
        context: Option<&Context>,
        feature_keys: &[String],
        options: Option<&OverrideOptions>,
    ) -> EvaluatedFeatures {
        let mut eval_options = self.evaluate_options(EvaluationType::Flag, "", context, options);
        eval_options.bulk = true;
        let keys = if feature_keys.is_empty() {
            self.get_feature_keys()
        } else {
            feature_keys.to_vec()
        };
        evaluate_all(&eval_options, &keys)
    }
    /// Creates a child evaluator with its own context and sticky state.
    pub fn spawn(&self, context: Context, options: SpawnOptions) -> FeaturevisorChild {
        FeaturevisorChild::new(
            self.clone(),
            self.get_context(Some(&context)),
            options.sticky_features.unwrap_or_default(),
            options.sticky_variables.unwrap_or_default(),
        )
    }
    /// Closes the instance, modules, subscriptions, and event listeners.
    pub fn close(&self) {
        let (modules, subscriptions, emitter) = {
            let mut inner = match self.inner.lock() {
                Ok(inner) => inner,
                Err(_) => return,
            };
            if inner.closed {
                return;
            }
            inner.closed = true;
            inner.module_snapshot = Arc::new(Vec::new());
            inner.dependency_index = None;
            inner.state_generation.fetch_add(1, Ordering::SeqCst);
            inner.condition_cache = Arc::new(ConditionCache::default());
            inner.regex_cache = Arc::new(RwLock::new(HashMap::new()));
            inner.data = None;
            (
                std::mem::take(&mut inner.modules),
                std::mem::take(&mut inner.subscriptions),
                inner.emitter.clone(),
            )
        };
        emitter.clear();
        drop(subscriptions);
        for record in modules {
            self.close_module(record.module, record.name);
        }
        // Keep the handler until module shutdown diagnostics have been sent,
        // then release it outside the mutex to break captured instance cycles.
        let handler = self
            .inner
            .lock()
            .ok()
            .and_then(|mut inner| inner.on_diagnostic.take());
        drop(handler);
    }

    pub(crate) fn parent_on(&self, event: EventName, callback: EventHandler) -> crate::Unsubscribe {
        self.on(event, callback)
    }

    fn apply_child_state(&self, options: &mut EvaluateOptions, child: ChildEvaluationState) {
        let current = (child.live)();
        options.sticky_features = child.sticky_features;
        options.sticky_variables = child.sticky_variables;
        options.live_state = Some(child.live);
        options.seen_generation = current.generation;
        options.stored_context_snapshot = current.stored_context;
        options.call_context = child.call_context;
        options.plain_getter = child.plain_getter;
        options.bulk = child.bulk;
    }

    pub(crate) fn evaluate_child(
        &self,
        evaluation_type: EvaluationType,
        feature_key: &str,
        variable_key: Option<&str>,
        context: Option<&Context>,
        options: Option<&OverrideOptions>,
        child: ChildEvaluationState,
    ) -> Evaluation {
        let mut evaluate_options =
            self.evaluate_options(evaluation_type, feature_key, context, options);
        evaluate_options.variable_key = variable_key.map(str::to_string);
        self.apply_child_state(&mut evaluate_options, child);
        evaluate_with_modules(evaluate_options)
    }

    pub(crate) fn get_variable_with_sticky(
        &self,
        feature_key: &str,
        variable_key: &str,
        context: Context,
        options: Option<&OverrideOptions>,
        mut child: ChildEvaluationState,
    ) -> Option<VariableValue> {
        child.plain_getter = true;
        let evaluation = self.evaluate_child(
            EvaluationType::Variable,
            feature_key,
            Some(variable_key),
            Some(&context),
            options,
            child,
        );
        self.normalized_getter_value(&evaluation)
    }

    pub(crate) fn get_feature_evaluations_with_sticky(
        &self,
        context: Option<&Context>,
        feature_keys: &[String],
        options: Option<&OverrideOptions>,
        sticky_features: Arc<StickyFeatures>,
        sticky_variables: Arc<StickyVariables>,
    ) -> EvaluatedFeatures {
        let mut evaluate_options =
            self.evaluate_options(EvaluationType::Flag, "", context, options);
        evaluate_options.sticky_features = sticky_features;
        evaluate_options.sticky_variables = sticky_variables;
        evaluate_options.bulk = true;
        let keys = if feature_keys.is_empty() {
            self.get_feature_keys()
        } else {
            feature_keys.to_vec()
        };
        evaluate_all(&evaluate_options, &keys)
    }
}

/// Every module's `after_evaluation` on a package's evaluation, in order, or the
/// first panic's message. A new evaluation a module returns without a key keeps the
/// entry's, the request's key, before the next module or an observer sees it.
fn after_phase(
    modules: &[Arc<dyn FeaturevisorModule>],
    mut evaluation: Evaluation,
    options: &EvaluateOptions,
    key: &str,
) -> Result<Evaluation, String> {
    for module in modules {
        evaluation = catch_unwind(AssertUnwindSafe(|| {
            module.after_evaluation(evaluation, options)
        }))
        .map_err(|error| panic_message(error.as_ref()))?;
        if evaluation.key.is_empty() {
            evaluation.key = key.to_string();
        }
    }
    Ok(evaluation)
}

/// The failure an answer is: its own, or an answer of reason `error`, which fails as
/// one so every `error` evaluation has its error, its diagnostic and no after phase.
fn answer_failure(request: &PackageEvaluationRequest, answer: &PackageAnswer) -> Option<String> {
    if let Some(error) = &answer.failure {
        return Some(error.clone());
    }
    (answer.reason == "error").then(|| {
        format!(
            "The callback of evaluate for {} \"{}\" answered error. Answer PackageAnswer::failed with the error instead.",
            request.kind, request.key
        )
    })
}

/// A package's evaluation built from its callback's answer, a new value.
fn answered(request: &PackageEvaluationRequest, answer: PackageAnswer) -> Evaluation {
    package_evaluation(
        request.kind.clone(),
        request.key.clone(),
        package_reason(answer.reason),
        answer.details,
        None,
    )
}

/// A package's evaluation that failed.
fn failed(request: &PackageEvaluationRequest, error: String) -> Evaluation {
    package_evaluation(
        request.kind.clone(),
        request.key.clone(),
        EvaluationReason::Error,
        None,
        Some(error),
    )
}

fn merge_datafile(previous: &DatafileContent, incoming: DatafileContent) -> DatafileContent {
    DatafileContent {
        schema_version: incoming.schema_version,
        revision: incoming.revision,
        featurevisor_version: incoming.featurevisor_version,
        segments: merge_entities(&previous.segments, incoming.segments),
        features: merge_entities(&previous.features, incoming.features),
        variables: merge_entities(&previous.variables, incoming.variables),
        // Sections live beside the datafile, in the instance's section store.
        sections: serde_json::Map::new(),
    }
}

fn merge_entities<T: Clone>(
    previous: &HashMap<String, T>,
    mut incoming: HashMap<String, T>,
) -> HashMap<String, T> {
    // Sparse updates keep the existing table layout instead of hashing every
    // retained key again to rebuild it from a small incoming map.
    if incoming.len() < previous.len() {
        let mut merged = previous.clone();
        merged.extend(incoming);
        return merged;
    }
    // Incoming definitions already have owned storage. Only retained definitions
    // need copying so old evaluation snapshots remain immutable.
    for (key, value) in previous {
        if !incoming.contains_key(key) {
            incoming.insert(key.clone(), value.clone());
        }
    }
    incoming
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum EntityKind {
    Feature,
    Variable,
    Segment,
}
type Entity = (EntityKind, String);

#[derive(Default)]
struct DatafileDependencyIndex {
    owners: HashMap<Entity, HashSet<Entity>>,
    reverse: HashMap<Entity, HashSet<Entity>>,
    #[cfg(test)]
    extractions: usize,
}

fn incoming_entities(data: &DatafileContent) -> Vec<Entity> {
    data.features
        .keys()
        .map(|key| (EntityKind::Feature, key.clone()))
        .chain(
            data.variables
                .keys()
                .map(|key| (EntityKind::Variable, key.clone())),
        )
        .chain(
            data.segments
                .keys()
                .map(|key| (EntityKind::Segment, key.clone())),
        )
        .collect()
}

impl DatafileDependencyIndex {
    fn remove(&mut self, owner: &Entity) {
        if let Some(dependencies) = self.owners.remove(owner) {
            for dependency in dependencies {
                if let Some(owners) = self.reverse.get_mut(&dependency) {
                    owners.remove(owner);
                    if owners.is_empty() {
                        self.reverse.remove(&dependency);
                    }
                }
            }
        }
    }

    fn add(&mut self, owner: Entity, data: &DatafileContent) {
        let dependencies = match owner.0 {
            EntityKind::Feature => feature_dependencies(&data.features[&owner.1]),
            EntityKind::Variable => variable_dependencies(&data.variables[&owner.1]),
            EntityKind::Segment => {
                let mut output = EntityDependencies::default();
                visit_conditions(&data.segments[&owner.1].conditions, &mut output);
                output
            }
        };
        #[cfg(test)]
        {
            self.extractions += 1;
        }
        let edges: HashSet<_> = dependencies
            .features
            .into_iter()
            .map(|key| (EntityKind::Feature, key))
            .chain(
                dependencies
                    .variables
                    .into_iter()
                    .map(|key| (EntityKind::Variable, key)),
            )
            .chain(
                dependencies
                    .segments
                    .into_iter()
                    .map(|key| (EntityKind::Segment, key)),
            )
            .collect();
        for edge in &edges {
            self.reverse
                .entry(edge.clone())
                .or_default()
                .insert(owner.clone());
        }
        self.owners.insert(owner, edges);
    }

    fn build(data: &DatafileContent) -> Self {
        let mut index = Self::default();
        for owner in incoming_entities(data) {
            index.add(owner, data);
        }
        index
    }

    fn propagate(
        &self,
        features: &mut HashSet<String>,
        variables: &mut HashSet<String>,
        segments: &HashSet<String>,
    ) {
        let mut queue: Vec<_> = features
            .iter()
            .map(|key| (EntityKind::Feature, key.clone()))
            .chain(
                variables
                    .iter()
                    .map(|key| (EntityKind::Variable, key.clone())),
            )
            .chain(
                segments
                    .iter()
                    .map(|key| (EntityKind::Segment, key.clone())),
            )
            .collect();
        let mut seen: HashSet<_> = queue.iter().cloned().collect();
        let mut cursor = 0;
        while cursor < queue.len() {
            for owner in self.reverse.get(&queue[cursor]).into_iter().flatten() {
                if seen.insert(owner.clone()) {
                    match owner.0 {
                        EntityKind::Feature => {
                            features.insert(owner.1.clone());
                        }
                        EntityKind::Variable => {
                            variables.insert(owner.1.clone());
                        }
                        EntityKind::Segment => {}
                    }
                    queue.push(owner.clone());
                }
            }
            cursor += 1;
        }
    }
}

fn datafile_details(
    previous: &DatafileContent,
    next: &DatafileContent,
    replaced: bool,
    touched: &[Entity],
    cached: &mut Option<DatafileDependencyIndex>,
) -> DatafileSetDetails {
    fn hash_is_missing(hash: &Option<String>) -> bool {
        hash.as_deref().map_or(true, str::is_empty)
    }
    let mut features = HashSet::new();
    for (key, old) in &previous.features {
        match next.features.get(key) {
            None => {
                features.insert(key.clone());
            }
            Some(new)
                if hash_is_missing(&old.hash)
                    || hash_is_missing(&new.hash)
                    || old.hash != new.hash =>
            {
                features.insert(key.clone());
            }
            _ => {}
        }
    }
    features.extend(
        next.features
            .keys()
            .filter(|key| !previous.features.contains_key(*key))
            .cloned(),
    );
    let mut variables = HashSet::new();
    for (key, old) in &previous.variables {
        match next.variables.get(key) {
            None => {
                variables.insert(key.clone());
            }
            Some(new)
                if hash_is_missing(&old.hash)
                    || hash_is_missing(&new.hash)
                    || old.hash != new.hash =>
            {
                variables.insert(key.clone());
            }
            _ => {}
        }
    }
    variables.extend(
        next.variables
            .keys()
            .filter(|key| !previous.variables.contains_key(*key))
            .cloned(),
    );
    let mut segments: HashSet<_> = touched
        .iter()
        .filter(|(kind, key)| {
            *kind == EntityKind::Segment && previous.segments.get(key) != next.segments.get(key)
        })
        .map(|(_, key)| key.clone())
        .collect();
    if replaced {
        segments.extend(
            previous
                .segments
                .keys()
                .filter(|key| previous.segments.get(*key) != next.segments.get(*key))
                .cloned(),
        );
    }
    if previous.features.is_empty() && previous.variables.is_empty() && previous.segments.is_empty()
    {
        // Do not move the first update's graph work into construction.
        *cached = None;
    } else {
        let index = cached.get_or_insert_with(|| DatafileDependencyIndex::build(previous));
        index.propagate(&mut features, &mut variables, &segments);
        if replaced {
            // Missing owners must disappear even when all retained definitions
            // compare equal. Incoming reader slots are reset independently.
            for owner in incoming_entities(previous) {
                let present = match owner.0 {
                    EntityKind::Feature => next.features.contains_key(&owner.1),
                    EntityKind::Variable => next.variables.contains_key(&owner.1),
                    EntityKind::Segment => next.segments.contains_key(&owner.1),
                };
                if !present {
                    index.remove(&owner);
                }
            }
        }
        for owner in touched {
            // Hashes control notifications, not the actual dependency graph.
            // Compare only incoming owners so sparse updates stay sparse.
            let unchanged = match owner.0 {
                EntityKind::Feature => {
                    previous.features.get(&owner.1) == next.features.get(&owner.1)
                }
                EntityKind::Variable => {
                    previous.variables.get(&owner.1) == next.variables.get(&owner.1)
                }
                EntityKind::Segment => {
                    previous.segments.get(&owner.1) == next.segments.get(&owner.1)
                }
            };
            if !unchanged {
                index.remove(owner);
                index.add(owner.clone(), next);
            }
        }
        // Only feature and variable reachability carries from the old graph.
        index.propagate(&mut features, &mut variables, &segments);
    }
    let mut features: Vec<_> = features.into_iter().collect();
    let mut variables: Vec<_> = variables.into_iter().collect();
    // Propagation adds features and variables only, so these are the changed definitions.
    let mut segments: Vec<_> = segments.into_iter().collect();
    features.sort();
    variables.sort();
    segments.sort();
    DatafileSetDetails {
        revision: next.revision.clone(),
        previous_revision: previous.revision.clone(),
        revision_changed: previous.revision != next.revision,
        features,
        variables,
        segments,
        replaced,
        sections: HashMap::new(),
    }
}

#[derive(Debug, Default, PartialEq)]
struct EntityDependencies {
    segments: HashSet<String>,
    features: HashSet<String>,
    variables: HashSet<String>,
}

fn visit_conditions(value: &JsonValue, output: &mut EntityDependencies) {
    match value {
        JsonValue::String(raw) if raw != "*" => {
            if crate::helpers::is_json_text(raw) {
                if let Ok(value) = serde_json::from_str::<JsonValue>(raw) {
                    visit_conditions(&value, output);
                }
            } else {
                output.segments.insert(raw.clone());
            }
        }
        JsonValue::Array(values) => {
            for value in values {
                visit_conditions(value, output);
            }
        }
        JsonValue::Object(object) => {
            if !visit_read(object, output) && !object.contains_key("attribute") {
                for group in ["and", "or", "not"] {
                    if let Some(value) = object.get(group) {
                        visit_conditions(value, output);
                    }
                }
            }
            // What a comparison reads on its other side, such as a feature's variable.
            if let Some(from) = object.get("valueFrom").and_then(JsonValue::as_object) {
                visit_read(from, output);
            }
        }
        _ => {}
    }
}

/// The feature or global variable a comparison or a `valueFrom` reads, if any.
fn visit_read(
    object: &serde_json::Map<String, JsonValue>,
    output: &mut EntityDependencies,
) -> bool {
    if let Some(feature) = object.get("feature").and_then(JsonValue::as_str) {
        output.features.insert(feature.to_string());
    } else if let Some(variable) = object.get("variable").and_then(JsonValue::as_str) {
        output.variables.insert(variable.to_string());
    } else {
        return false;
    }
    true
}

fn collect_typed_selectors(
    conditions: Option<&JsonValue>,
    segments: Option<&JsonValue>,
    required_features: Option<&[RequiredFeature]>,
    output: &mut EntityDependencies,
) {
    for selector in conditions.into_iter().chain(segments) {
        visit_conditions(selector, output);
    }
    fn visit_required(required: &RequiredFeature, output: &mut EntityDependencies) {
        match required {
            RequiredFeature::Feature(key) | RequiredFeature::Details { feature: key, .. } => {
                output.features.insert(key.clone());
            }
            RequiredFeature::And { and: entries }
            | RequiredFeature::Or { or: entries }
            | RequiredFeature::Not { not: entries } => {
                for entry in entries {
                    visit_required(entry, output);
                }
            }
        }
    }
    for required in required_features.into_iter().flatten() {
        visit_required(required, output);
    }
}

fn collect_variable_overrides(
    overrides: Option<&HashMap<String, Vec<VariableOverride>>>,
    output: &mut EntityDependencies,
) {
    for entry in overrides.into_iter().flat_map(|v| v.values()).flatten() {
        collect_typed_selectors(
            entry.conditions.as_ref(),
            entry.segments.as_ref(),
            entry.required_features.as_deref(),
            output,
        );
    }
}

fn feature_dependencies(feature: &Feature) -> EntityDependencies {
    let mut output = EntityDependencies::default();
    collect_typed_selectors(
        feature.conditions.as_ref(),
        None,
        feature.required_features.as_deref(),
        &mut output,
    );
    for entry in &feature.traffic {
        collect_typed_selectors(
            entry.conditions.as_ref(),
            Some(&entry.segments),
            None,
            &mut output,
        );
        collect_variable_overrides(entry.variable_overrides.as_ref(), &mut output);
    }
    for entry in feature.force.iter().flatten() {
        collect_typed_selectors(
            entry.conditions.as_ref(),
            entry.segments.as_ref(),
            None,
            &mut output,
        );
    }
    for entry in feature.variations.iter().flatten() {
        collect_variable_overrides(entry.variable_overrides.as_ref(), &mut output);
    }
    output
}

fn variable_dependencies(variable: &GlobalVariable) -> EntityDependencies {
    let mut output = EntityDependencies::default();
    collect_typed_selectors(
        variable.conditions.as_ref(),
        None,
        variable.required_features.as_deref(),
        &mut output,
    );
    if let Some(key) = variable.compose.as_ref().and_then(JsonValue::as_str) {
        output.variables.insert(key.to_string());
    } else {
        for entry in variable
            .compose
            .as_ref()
            .and_then(JsonValue::as_array)
            .into_iter()
            .flatten()
        {
            visit_conditions(entry, &mut output);
        }
    }
    if let Some(program) = &variable.override_program {
        for entry in program {
            collect_typed_selectors(
                entry.conditions.as_ref(),
                entry.segments.as_ref(),
                entry.required_features.as_deref(),
                &mut output,
            );
        }
    } else {
        for entry in &variable.overrides {
            collect_typed_selectors(
                entry.conditions.as_ref(),
                entry.segments.as_ref(),
                entry.required_features.as_deref(),
                &mut output,
            );
        }
    }
    output
}

#[cfg(test)]
fn collect_selectors(value: &JsonValue, output: &mut EntityDependencies) {
    if let Some(conditions) = value.get("conditions") {
        visit_conditions(conditions, output);
    }
    if let Some(segments) = value.get("segments") {
        visit_conditions(segments, output);
    }
    fn features(value: &JsonValue, output: &mut EntityDependencies) {
        match value {
            JsonValue::String(key) => {
                output.features.insert(key.clone());
            }
            JsonValue::Array(values) => {
                for value in values {
                    features(value, output);
                }
            }
            JsonValue::Object(object) => {
                if let Some(key) = object.get("feature").and_then(JsonValue::as_str) {
                    output.features.insert(key.to_string());
                } else {
                    for group in ["and", "or", "not"] {
                        if let Some(value) = object.get(group) {
                            features(value, output);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(required) = value.get("requiredFeatures") {
        features(required, output);
    }
}

#[cfg(test)]
fn serialized_feature_dependencies(feature: &Feature) -> EntityDependencies {
    let value = serde_json::to_value(feature).expect("feature");
    let mut output = EntityDependencies::default();
    collect_selectors(&value, &mut output);
    for name in ["traffic", "force", "variations"] {
        for entry in value[name].as_array().into_iter().flatten() {
            collect_selectors(entry, &mut output);
            for entries in entry["variableOverrides"]
                .as_object()
                .into_iter()
                .flat_map(|v| v.values())
            {
                for entry in entries.as_array().into_iter().flatten() {
                    collect_selectors(entry, &mut output);
                }
            }
        }
    }
    output
}

#[cfg(test)]
fn serialized_variable_dependencies(variable: &GlobalVariable) -> EntityDependencies {
    let value = serde_json::to_value(variable).expect("variable");
    let mut output = EntityDependencies::default();
    collect_selectors(&value, &mut output);
    if let Some(key) = value["compose"].as_str() {
        output.variables.insert(key.to_string());
    } else {
        for entry in value["compose"].as_array().into_iter().flatten() {
            visit_conditions(entry, &mut output);
        }
    }
    let entries = value
        .get("overrideProgram")
        .or_else(|| value.get("overrides"));
    for entry in entries.and_then(JsonValue::as_array).into_iter().flatten() {
        collect_selectors(entry, &mut output);
    }
    output
}

#[cfg(test)]
mod tests {
    const EMPTY: &str =
        r#"{"schemaVersion":"2","revision":"2","segments":{},"features":{},"variables":{}}"#;

    use super::*;

    #[test]
    fn reused_edges_match_full_rebuild_across_refreshes_and_removals() {
        for schema in ["2", "4"] {
            for replaced in [false, true] {
                let mut data: DatafileContent = serde_json::from_value(serde_json::json!({
                    "schemaVersion":schema,"revision":"initial",
                    "segments":{"gate":{"conditions":{"variable":"source"}},"removed":{"conditions":"gate"}},
                    "features":{
                        "owner":{"hash":"fixed","bucketBy":"userId","conditions":"gate","traffic":[]},
                        "removed":{"hash":"fixed","bucketBy":"userId","conditions":"removed","traffic":[]}},
                    "variables":{
                        "source":{"hash":"fixed","type":"string","defaultValue":"initial"},
                        "alias":{"hash":"fixed","type":"string","compose":"source"},
                        "hashless":{"type":"object","defaultValue":{"conditions":"ignored"}},
                        "removed":{"hash":"fixed","type":"string","compose":"source"}}
                })).unwrap();
                if schema == "2" {
                    crate::normalize::datafile(&mut data);
                }
                let mut index = Some(DatafileDependencyIndex::build(&data));
                for step in 0..6 {
                    let mut next = data.clone();
                    next.revision = step.to_string();
                    match step {
                        1 => {
                            next.features.get_mut("owner").unwrap().conditions =
                                Some(serde_json::json!({"variable":"alias"}))
                        }
                        2 => {
                            next.variables.get_mut("source").unwrap().default_value =
                                Some("changed".into())
                        }
                        3 => {
                            next.variables.get_mut("alias").unwrap().compose =
                                Some(serde_json::json!("other"))
                        }
                        4 if replaced => {
                            next.features.remove("removed");
                            next.variables.remove("removed");
                            next.segments.remove("removed");
                        }
                        _ => {}
                    }
                    let touched = incoming_entities(&next);
                    let before_count = index.as_ref().unwrap().extractions;
                    let mut oracle = Some(DatafileDependencyIndex::build(&data));
                    let expected = datafile_details(&data, &next, replaced, &touched, &mut oracle);
                    let actual = datafile_details(&data, &next, replaced, &touched, &mut index);
                    assert_eq!(actual.features, expected.features);
                    assert_eq!(actual.variables, expected.variables);
                    assert!(actual.variables.contains(&"hashless".to_string()));
                    let index = index.as_ref().unwrap();
                    let rebuilt = DatafileDependencyIndex::build(&next);
                    assert_eq!(index.owners, rebuilt.owners);
                    assert_eq!(index.reverse, rebuilt.reverse);
                    assert_eq!(
                        index.extractions - before_count,
                        usize::from((1..=3).contains(&step))
                    );
                    // Compare exact affected keys for every possible seed against
                    // a freshly extracted graph, including removed sources.
                    for key in ["source", "alias", "other", "removed", "ignored"] {
                        let mut features = HashSet::new();
                        let mut variables = HashSet::from([key.to_string()]);
                        let segments = HashSet::from([key.to_string()]);
                        let mut expected_features = features.clone();
                        let mut expected_variables = variables.clone();
                        index.propagate(&mut features, &mut variables, &segments);
                        rebuilt.propagate(
                            &mut expected_features,
                            &mut expected_variables,
                            &segments,
                        );
                        assert_eq!(features, expected_features);
                        assert_eq!(variables, expected_variables);
                    }
                    data = next;
                }
            }
        }
    }

    #[test]
    fn datafile_set_details_nobody_reads_drop_the_index() {
        let datafile = |revision: &str, hash: &str| {
            DatafileInput::Json(
                serde_json::json!({
                    "schemaVersion": "4", "revision": revision,
                    "segments": {"nl": {"conditions": {"attribute": "country", "operator": "equals", "value": "nl"}}},
                    "features": {"flag": {"hash": hash, "bucketBy": "userId", "conditions": "nl", "traffic": []}}
                })
                .to_string(),
            )
        };
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(datafile("1", "a")),
            log_level: Some(LogLevel::Fatal),
            ..Default::default()
        });
        let listener = f.on(EventName::DatafileSet, Arc::new(|_: &EventDetails| {}));
        assert!(f.set_datafile(datafile("2", "b"), false));
        assert!(f.inner.lock().unwrap().dependency_index.is_some());
        listener();
        assert!(f.set_datafile(datafile("3", "c"), false));
        assert!(f.inner.lock().unwrap().dependency_index.is_none());
    }

    #[test]
    fn equal_incoming_definitions_reset_diagnostics_but_retain_edges() {
        for schema in ["2", "4"] {
            for replaced in [false, true] {
                let errors = Arc::new(AtomicU64::new(0));
                let make = |revision: &str| {
                    DatafileInput::Json(serde_json::json!({
                    "schemaVersion":schema,"revision":revision,"segments":{},"variables":{},
                    "features":{"broken":{"hash":"fixed","bucketBy":"userId","conditions":"[broken","traffic":[]}}
                }).to_string())
                };
                let f = create_featurevisor(FeaturevisorOptions {
                    on_diagnostic: Some(Arc::new({
                        let errors = Arc::clone(&errors);
                        move |d| {
                            if d.code == "conditions_parse_error" {
                                errors.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                    })),
                    log_level: Some(LogLevel::Error),
                    ..Default::default()
                });
                // The index exists for datafile_set details, which a listener reads.
                let _listener = f.on(EventName::DatafileSet, Arc::new(|_: &EventDetails| {}));
                assert!(f.set_datafile(make("initial"), replaced));
                assert!(f.inner.lock().unwrap().dependency_index.is_none());
                for revision in ["one", "two", "three"] {
                    assert!(!f.is_enabled("broken", None));
                    assert!(!f.is_enabled("broken", None));
                    assert!(f.set_datafile(make(revision), replaced));
                    assert_eq!(
                        f.inner
                            .lock()
                            .unwrap()
                            .dependency_index
                            .as_ref()
                            .unwrap()
                            .extractions,
                        1
                    );
                }
                assert!(!f.is_enabled("broken", None));
                assert_eq!(errors.load(Ordering::SeqCst), 4);
                assert!(f.set_datafile(DatafileInput::Json(serde_json::json!({"schemaVersion":schema,"revision":"empty","features":{},"segments":{},"variables":{}}).to_string()), true));
                assert!(f
                    .inner
                    .lock()
                    .unwrap()
                    .dependency_index
                    .as_ref()
                    .unwrap()
                    .owners
                    .is_empty());
                assert!(!f.is_enabled("broken", None));
                assert_eq!(errors.load(Ordering::SeqCst), 4);
                f.close();
            }
        }
    }

    #[test]
    fn merge_reuses_full_incoming_maps_and_keeps_sparse_table_cloning() {
        struct Tracked(Arc<AtomicU64>);
        impl Clone for Tracked {
            fn clone(&self) -> Self {
                self.0.fetch_add(1, Ordering::Relaxed);
                Self(Arc::clone(&self.0))
            }
        }
        for touched in [0, 1, 2, 3] {
            let copies = Arc::new(AtomicU64::new(0));
            let previous: HashMap<_, _> = (0..3)
                .map(|i| (i.to_string(), Tracked(Arc::clone(&copies))))
                .collect();
            let incoming = (0..touched)
                .map(|i| (i.to_string(), Tracked(Arc::new(AtomicU64::new(0)))))
                .chain([("added".into(), Tracked(Arc::new(AtomicU64::new(0))))])
                .collect();
            let merged = merge_entities(&previous, incoming);
            let expected_copies = if touched + 1 < 3 { 3 } else { 3 - touched };
            assert_eq!(copies.load(Ordering::Relaxed), expected_copies);
            assert_eq!(merged.len(), 4);
            assert_eq!(previous.len(), 3);
            for (key, value) in &previous {
                assert_eq!(
                    Arc::ptr_eq(&value.0, &merged[key].0),
                    key.parse::<u64>().unwrap() >= touched
                );
            }
        }
    }

    #[test]
    fn merge_keeps_previous_snapshot_and_uses_incoming_metadata_and_definitions() {
        let make = |revision: &str, keys: &[&str]| {
            let mut data = serde_json::json!({"schemaVersion":"4", "revision":revision,
                "featurevisorVersion":revision, "segments":{}, "features":{}, "variables":{}});
            for key in keys {
                data["features"][key] = serde_json::json!({"hash":revision, "bucketBy":"userId", "conditions":revision, "traffic":[]});
                data["segments"][key] = serde_json::json!({"conditions":revision});
                data["variables"][key] = serde_json::json!({"hash":revision, "type":"object", "defaultValue":{"value":[revision]}});
            }
            serde_json::from_value::<DatafileContent>(data).unwrap()
        };
        let previous = make("before", &["retained", "updated"]);
        let saved = previous.clone();
        for keys in [
            vec![],
            vec!["added"],
            vec!["updated"],
            vec!["updated", "added"],
            vec!["retained", "updated", "added"],
        ] {
            let incoming = make("after", &keys);
            let mut expected = previous.clone();
            expected.schema_version = incoming.schema_version.clone();
            expected.revision = incoming.revision.clone();
            expected.featurevisor_version = incoming.featurevisor_version.clone();
            expected.features.extend(incoming.features.clone());
            expected.segments.extend(incoming.segments.clone());
            expected.variables.extend(incoming.variables.clone());
            let mut merged = merge_datafile(&previous, incoming);
            assert_eq!(merged, expected);
            merged.features.clear();
            merged.segments.clear();
            merged.variables.clear();
            assert_eq!(previous, saved);
        }
    }

    #[test]
    fn typed_dependency_walk_matches_serialized_selectors_without_payload_edges() {
        let data: DatafileContent = serde_json::from_value(serde_json::json!({
            "schemaVersion":"4", "revision":"selectors", "segments":{},
            "features":{"owner":{
                "bucketBy":"userId", "conditions":"{\"variable\":\"rootVariable\"}",
                "requiredFeatures":["rootFeature", {"and":[{"or":[{"not":[{"feature":"nestedFeature", "enabled":false}]}]}]}],
                "variablesSchema":{"value":{"type":"object", "defaultValue":{"conditions":"ignoredSchema"}}},
                "traffic":[{"key":"rule", "percentage":100000,
                    "conditions":{"and":["trafficSegment", {"attribute":"country", "value":{"feature":"ignoredAttribute"}}]},
                    "segments":"legacyTrafficSegment",
                    "variables":{"payload":{"conditions":"ignoredTraffic"}},
                    "variableOverrides":{"value":[{"value":{"conditions":"ignoredOverrideValue"},
                        "conditions":{"variable":"trafficVariable"}, "segments":"overrideSegment", "requiredFeatures":["overrideFeature"]}]}
                }],
                "force":[{"conditions":"[\"forceSegment\",{\"feature\":\"forceFeature\"}]", "segments":"legacyForceSegment", "variables":{"payload":{"conditions":"ignoredForce"}}}],
                "variations":[{"value":"treatment", "variables":{"payload":{"conditions":"ignoredVariation"}},
                    "variableOverrides":{"value":[{"value":null, "conditions":{"variable":"variationVariable"}, "segments":"variationSegment", "requiredFeatures":["variationFeature"]}]}
                }]
            }},
            "variables":{
                "map":{"type":"object", "conditions":"{\"variable\":\"gateVariable\"}", "requiredFeatures":["gateFeature"],
                    "compose":[{"key":"feature", "feature":"composedFeature", "variable":"featureVariable"}, {"key":"global", "variable":"composedVariable"}],
                    "defaultValue":{"conditions":"ignoredDefault"}, "disabledValue":{"feature":"ignoredDisabled"},
                    "overrides":[{"value":{"conditions":"ignoredValue"}, "conditions":"overrideSegment", "segments":"legacyOverrideSegment", "requiredFeatures":[{"not":["overrideFeature"]}]}]
                },
                "alias":{"type":"string", "compose":"literal.source/key"},
                "program":{"type":"object", "overrides":[{"value":null, "conditions":"ignoredShadowedOverride"}],
                    "overrideProgram":[{"key":"step", "conditions":{"not":{"variable":"programVariable"}}, "segments":"programSegment", "requiredFeatures":["programFeature"],
                        "operations":[{"op":"set", "value":{"feature":"ignoredOperation", "conditions":"ignoredOperation"}}], "onMatch":"end", "onMiss":"end"}]
                },
                "emptyProgram":{"type":"string", "overrideProgram":[], "overrides":[{"value":null, "conditions":"ignoredShadowedOverride"}]},
                "broken":{"type":"string", "conditions":"[broken"}
            }
        })).unwrap();
        for normalize in [false, true] {
            let mut data = data.clone();
            if normalize {
                data.schema_version = "2".into();
                crate::normalize::datafile(&mut data);
            }
            for feature in data.features.values() {
                assert_eq!(
                    feature_dependencies(feature),
                    serialized_feature_dependencies(feature)
                );
            }
            for variable in data.variables.values() {
                assert_eq!(
                    variable_dependencies(variable),
                    serialized_variable_dependencies(variable)
                );
            }
        }
        let strings = |items: &[&str]| items.iter().map(|s| s.to_string()).collect();
        assert_eq!(
            feature_dependencies(&data.features["owner"]),
            EntityDependencies {
                features: strings(&[
                    "rootFeature",
                    "nestedFeature",
                    "overrideFeature",
                    "forceFeature",
                    "variationFeature"
                ]),
                variables: strings(&["rootVariable", "trafficVariable", "variationVariable"]),
                segments: strings(&[
                    "trafficSegment",
                    "legacyTrafficSegment",
                    "overrideSegment",
                    "forceSegment",
                    "legacyForceSegment",
                    "variationSegment"
                ]),
            }
        );
        assert_eq!(
            variable_dependencies(&data.variables["map"]),
            EntityDependencies {
                features: strings(&["gateFeature", "composedFeature", "overrideFeature"]),
                variables: strings(&["gateVariable", "composedVariable"]),
                segments: strings(&["overrideSegment", "legacyOverrideSegment"]),
            }
        );
        assert_eq!(
            variable_dependencies(&data.variables["program"]),
            EntityDependencies {
                features: strings(&["programFeature"]),
                variables: strings(&["programVariable"]),
                segments: strings(&["programSegment"]),
            }
        );
        assert_eq!(
            variable_dependencies(&data.variables["emptyProgram"]),
            EntityDependencies::default()
        );
        assert_eq!(
            variable_dependencies(&data.variables["broken"]),
            EntityDependencies::default()
        );
        assert_eq!(
            variable_dependencies(&data.variables["alias"]).variables,
            strings(&["literal.source/key"])
        );
    }

    #[test]
    fn incremental_index_extracts_only_incoming_owners() {
        for size in [1, 64, 512] {
            let mut data = serde_json::json!({"schemaVersion":"4","revision":"initial","features":{},"variables":{
                "source":{"hash":"source","type":"string","defaultValue":"initial"}
            },"segments":{}});
            for n in 0..size {
                let key = n.to_string();
                data["features"][&key] = serde_json::json!({"hash":key,"bucketBy":"userId","conditions":"{\"variable\":\"source\",\"operator\":\"notNull\"}","traffic":[]});
                data["segments"][&key] =
                    serde_json::json!({"conditions":format!("{{\"feature\":\"{key}\"}}")});
            }
            let f = create_featurevisor(FeaturevisorOptions {
                datafile: Some(DatafileInput::Json(data.to_string())),
                log_level: Some(LogLevel::Error),
                ..Default::default()
            });
            // The index exists for datafile_set details, which a listener reads.
            let _listener = f.on(EventName::DatafileSet, Arc::new(|_: &EventDetails| {}));
            assert!(f.inner.lock().unwrap().dependency_index.is_none());
            for n in 0..5 {
                assert!(f.set_datafile(DatafileInput::Json(serde_json::json!({"schemaVersion":"4","revision":n.to_string(),"features":{},"segments":{},"variables":{
                    "source":{"hash":n.to_string(),"type":"string","defaultValue":"next"}
                }}).to_string()),false));
                let inner = f.inner.lock().unwrap();
                assert_eq!(
                    inner.dependency_index.as_ref().unwrap().extractions,
                    2 * size + 1 + n + 1
                );
            }
            f.close();
        }
    }

    #[test]
    fn event_traversal_does_not_merge_graph_generations() {
        let before: DatafileContent = serde_json::from_value(serde_json::json!({"schemaVersion":"4","revision":"before","segments":{
            "oldOnly":{"conditions":{"variable":"seed","operator":"notNull"}},
            "middle":{"conditions":"oldOnly"}},
            "features":{"impossible":{"hash":"same","bucketBy":"userId","conditions":"*","traffic":[]}},
            "variables":{"seed":{"hash":"old","type":"string","defaultValue":"old"}}})).unwrap();
        let mut after = before.clone();
        after.segments.get_mut("oldOnly").unwrap().conditions = serde_json::json!("*");
        after.segments.get_mut("middle").unwrap().conditions = serde_json::json!("*");
        after.features.get_mut("impossible").unwrap().conditions =
            Some(serde_json::json!("middle"));
        let mut index = DatafileDependencyIndex::build(&before);
        let mut features = HashSet::new();
        let mut variables = HashSet::from(["seed".into()]);
        let segments = HashSet::new();
        index.propagate(&mut features, &mut variables, &segments);
        index = DatafileDependencyIndex::build(&after);
        index.propagate(&mut features, &mut variables, &segments);
        assert!(!features.contains("impossible"));
    }

    #[test]
    fn concurrent_writers_retain_cold_slots_and_graph() {
        let errors = Arc::new(AtomicU64::new(0));
        let f = create_featurevisor(FeaturevisorOptions{
            datafile:Some(DatafileInput::Json(serde_json::json!({"schemaVersion":"4","revision":"initial","segments":{},
                "features":{"broken":{"hash":"broken","bucketBy":"userId","conditions":"[broken","traffic":[]}},"variables":{}}).to_string())),
            log_level:Some(LogLevel::Error),
            on_diagnostic:Some(Arc::new({
                let errors = errors.clone();
                move |d:&Diagnostic| {if d.code=="conditions_parse_error" {errors.fetch_add(1,Ordering::SeqCst);}}
            })),..Default::default()});
        // The index exists for datafile_set details, which a listener reads.
        let _listener = f.on(EventName::DatafileSet, Arc::new(|_: &EventDetails| {}));
        let old = f.live_state();
        let mut writers = Vec::new();
        for n in 0..20 {
            let f = f.clone();
            let old = old.clone();
            writers.push(std::thread::spawn(move || {
                let key = n.to_string();
                assert!(f.set_datafile(DatafileInput::Json(serde_json::json!({"schemaVersion":"4","revision":key,"segments":{},"features":{},"variables":{
                    key.clone():{"hash":key,"type":"string","defaultValue":"value"}
                }}).to_string()),false));
                crate::normalize::features(&old.data.condition_cache.entities,&old.data.datafile,"broken",&|d| f.report_diagnostic(d,None));
                assert!(!f.is_enabled("broken",None));
            }));
        }
        for writer in writers {
            writer.join().unwrap();
        }
        assert_eq!(errors.load(Ordering::SeqCst), 1);
        assert_eq!(f.get_global_variable_keys().len(), 20);
        assert_eq!(
            f.inner
                .lock()
                .unwrap()
                .dependency_index
                .as_ref()
                .unwrap()
                .owners
                .len(),
            21
        );
        f.close();
    }

    struct DropProbe {
        instance: WeakFeaturevisor,
        drops: Arc<AtomicU64>,
    }

    impl Drop for DropProbe {
        fn drop(&mut self) {
            if let Some(f) = self.instance.upgrade() {
                assert!(
                    f.inner.try_lock().is_ok(),
                    "captured destructor held the instance lock"
                );
                let _ = f.get_revision();
            }
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn close_breaks_the_top_level_diagnostic_capture_cycle() {
        for _ in 0..100 {
            let holder = Arc::new(Mutex::new(None::<Featurevisor>));
            let captured = Arc::clone(&holder);
            let f = create_featurevisor(FeaturevisorOptions {
                on_diagnostic: Some(Arc::new(move |_| {
                    let _ = &captured;
                })),
                ..Default::default()
            });
            *holder.lock().unwrap() = Some(f.clone());
            let weak = Arc::downgrade(&f.inner);
            f.close();
            f.close();
            drop(holder);
            drop(f);
            assert!(weak.upgrade().is_none());
        }
    }

    struct TokenModule(Mutex<Option<crate::Unsubscribe>>);
    impl FeaturevisorModule for TokenModule {
        fn setup(&self, api: &ModuleApi) {
            *self.0.lock().unwrap() = Some(api.on_diagnostic(Arc::new(|_| {}), None));
        }
    }

    #[test]
    fn the_module_api_counts_every_change_before_a_listener_hears_of_it() {
        let f = create_featurevisor(FeaturevisorOptions::default());
        let api = Arc::new(f.module_api(100, None));
        let heard = Arc::new(Mutex::new(Vec::new()));
        for event in [
            EventName::DatafileSet,
            EventName::ContextSet,
            EventName::StickyFeaturesSet,
            EventName::StickyVariablesSet,
        ] {
            let (api, heard) = (Arc::clone(&api), Arc::clone(&heard));
            let _ = f.on(
                event,
                Arc::new(move |_| heard.lock().unwrap().push(api.get_generation())),
            );
        }
        let mut before = api.get_generation();
        let changes: [&dyn Fn(); 4] = [
            &|| {
                f.set_datafile(DatafileInput::Json(EMPTY.into()), false);
            },
            &|| f.set_context(Context::new(), false),
            &|| f.set_sticky_features(Default::default(), false),
            &|| f.set_sticky_variables(Default::default(), false),
        ];
        for (index, change) in changes.iter().enumerate() {
            change();
            let after = api.get_generation();
            assert!(after > before);
            assert_eq!(heard.lock().unwrap()[index], after);
            before = after;
        }
        struct Idle;
        impl crate::FeaturevisorModule for Idle {}
        let remove = f.add_module(Arc::new(Idle)).unwrap();
        assert!(api.get_generation() > before);
        before = api.get_generation();
        remove();
        assert!(api.get_generation() > before);
    }

    #[test]
    fn module_cleanup_tokens_and_apis_do_not_own_the_instance() {
        let f = create_featurevisor(FeaturevisorOptions::default());
        let weak = Arc::downgrade(&f.inner);
        let api = f.module_api(100, None);
        let module = Arc::new(TokenModule(Mutex::new(None)));
        let cleanup = f.add_module(module.clone()).unwrap();
        drop(f);
        assert!(weak.upgrade().is_none());
        cleanup();
        module.0.lock().unwrap().take().unwrap()();
        assert_eq!(api.get_revision(), EMPTY_REVISION);
        let unsubscribe = api.on_diagnostic(Arc::new(|_| {}), None);
        unsubscribe();
        api.report_diagnostic(Diagnostic::new(LogLevel::Info, "after_drop", "ignored"));
    }

    #[test]
    fn captured_subscription_values_drop_outside_the_instance_mutex() {
        for operation in ["unsubscribe", "remove", "close"] {
            let f = create_featurevisor(FeaturevisorOptions::default());
            let drops = Arc::new(AtomicU64::new(0));
            let probe = DropProbe {
                instance: f.downgrade(),
                drops: Arc::clone(&drops),
            };
            let mut unsubscribe = Some(f.subscribe_module(
                1,
                Arc::new(move |_| {
                    let _ = &probe;
                }),
                LogLevel::Info,
            ));
            match operation {
                "unsubscribe" => unsubscribe.take().unwrap()(),
                "remove" => f.clear_module_subscriptions(1),
                _ => f.close(),
            }
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            if let Some(unsubscribe) = unsubscribe {
                unsubscribe();
            }
        }
    }

    struct FailingClose;
    impl FeaturevisorModule for FailingClose {
        fn close(&self) {
            panic!("shutdown failure");
        }
    }

    #[test]
    fn close_reports_module_errors_before_releasing_the_handler_and_caches() {
        let f = create_featurevisor(FeaturevisorOptions::default());
        let drops = Arc::new(AtomicU64::new(0));
        let probe = DropProbe {
            instance: f.downgrade(),
            drops: Arc::clone(&drops),
        };
        let codes = Arc::new(Mutex::new(Vec::new()));
        let observed = Arc::clone(&codes);
        f.inner.lock().unwrap().on_diagnostic = Some(Arc::new(move |d| {
            let _ = &probe;
            observed.lock().unwrap().push(d.code.clone());
        }));
        let _cleanup = f.add_module(Arc::new(FailingClose));
        let regex_cache = Arc::downgrade(&f.inner.lock().unwrap().regex_cache);
        f.close();
        assert!(codes
            .lock()
            .unwrap()
            .iter()
            .any(|code| code == "module_close_error"));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert!(regex_cache.upgrade().is_none());
        assert!(f.inner.lock().unwrap().on_diagnostic.is_none());
        assert!(f.inner.lock().unwrap().modules.is_empty());
    }

    #[test]
    fn event_callbacks_drop_outside_instance_lock_and_closed_instances_reject_listeners() {
        let f = create_featurevisor(FeaturevisorOptions::default());
        let drops = Arc::new(AtomicU64::new(0));
        let callback = || {
            let probe = DropProbe {
                instance: f.downgrade(),
                drops: Arc::clone(&drops),
            };
            Arc::new(move |_: &EventDetails| {
                let _ = &probe;
            }) as EventHandler
        };
        let cleanup = f.on(EventName::DatafileSet, callback());
        f.close();
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        let _ = f.on(EventName::Error, callback());
        assert_eq!(drops.load(Ordering::SeqCst), 2);
        cleanup();
    }

    struct ReentrantName(Featurevisor);
    impl FeaturevisorModule for ReentrantName {
        fn name(&self) -> Option<&str> {
            assert!(self.0.inner.try_lock().is_ok());
            let _ = self.0.get_revision();
            Some("reentrant")
        }
    }

    #[test]
    fn module_names_are_read_outside_the_instance_lock() {
        let f = create_featurevisor(FeaturevisorOptions::default());
        let cleanup = f.add_module(Arc::new(ReentrantName(f.clone()))).unwrap();
        cleanup();
        assert!(f.inner.lock().unwrap().modules.is_empty());
    }

    #[test]
    fn condition_cache_lifetime_follows_datafile_snapshots() {
        let f = create_featurevisor(FeaturevisorOptions::default());
        for replace in [false, true] {
            let previous = f.evaluate_options(EvaluationType::Flag, "flag", None, None);
            let cache = Arc::downgrade(&previous.data.condition_cache);
            f.set_datafile(DatafileInput::Json("invalid".into()), replace);
            assert!(Arc::ptr_eq(
                &previous.data.condition_cache,
                &f.inner.lock().unwrap().condition_cache
            ));
            f.set_datafile(
                DatafileInput::Content(DatafileContent {
                    revision: "next".into(),
                    ..Default::default()
                }),
                replace,
            );
            assert!(!Arc::ptr_eq(
                &previous.data.condition_cache,
                &f.inner.lock().unwrap().condition_cache
            ));
            assert!(cache.upgrade().is_some());
            drop(previous);
            assert!(cache.upgrade().is_none());
        }
        let cache = Arc::downgrade(&f.inner.lock().unwrap().condition_cache);
        f.close();
        assert!(cache.upgrade().is_none());
    }

    #[test]
    fn package_texts_stay_bounded_and_reports_stay_one_per_construct() {
        let f = create_featurevisor(FeaturevisorOptions::default());
        let api = f.module_api(100, None);
        let reader: ConditionReader = Arc::new(|_| Some(JsonValue::from("a")));
        let options = MatchConditionsOptions {
            kind: Some("schema".into()),
            key: Some("signUp".into()),
            readers: HashMap::from([("input".to_string(), reader)]),
        };
        let reported = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&reported);
        let _unsubscribe = (api.on_diagnostic)(
            Arc::new(move |diagnostic: &Diagnostic| {
                if diagnostic.code == "condition_unsupported" {
                    count.fetch_add(1, Ordering::SeqCst);
                }
            }),
            LogLevel::Warn,
        );
        for index in 0..1500 {
            // Text a package makes up at run time, each with the same unknown operator.
            let known = serde_json::json!({"input": "x", "operator": "notEquals", "value": index});
            let unknown = serde_json::json!({"input": "x", "operator": "sameAs", "value": index});
            for _ in 0..2 {
                assert!(api.match_conditions(
                    &JsonValue::String(known.to_string()),
                    None,
                    &options
                ));
                assert!(!api.match_conditions(
                    &JsonValue::String(unknown.to_string()),
                    None,
                    &options
                ));
            }
        }
        let cache = Arc::clone(&f.inner.lock().unwrap().condition_cache);
        // The texts started over at their bound, and the construct still reported once.
        let (texts, reports) = cache.package.sizes();
        assert!(texts > 0 && texts <= 1000, "{texts}");
        assert_eq!(reports, 1);
        assert_eq!(reported.load(Ordering::SeqCst), 1);
        // Entries a package makes up at run time report each, and the reports kept
        // start over at their bound: 999 entries fill it, and the 1,000th clears it.
        let unknown = JsonValue::String(
            serde_json::json!({"input": "x", "operator": "sameAs", "value": 1}).to_string(),
        );
        for index in 0..1100 {
            let entry = MatchConditionsOptions {
                key: Some(format!("entry{index}")),
                ..options.clone()
            };
            assert!(!api.match_conditions(&unknown, None, &entry));
            assert!(!api.match_conditions(&unknown, None, &entry));
        }
        assert_eq!(cache.package.sizes().1, 101);
        // Every entry reported once, none on every call, past the bound too.
        assert_eq!(reported.load(Ordering::SeqCst), 1 + 1100);
        // The first entry's report went when they started over, so it reports
        // once more, and then no more until they start over again.
        for _ in 0..3 {
            assert!(!api.match_conditions(&unknown, None, &options));
        }
        assert_eq!(reported.load(Ordering::SeqCst), 1 + 1100 + 1);
        assert_eq!(cache.package.sizes().1, 102);
    }
}
