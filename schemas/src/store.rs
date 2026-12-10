//! What a Schemas instance reads through its Featurevisor instance: the module
//! API, and schemas compiled by the entry the datafile holds, so a datafile that
//! changes one compiles it again and references resolve at call time.

use crate::engine::{self, Matcher, Validator};
use crate::messages::Scope;
use crate::paths::Step;
use crate::values;
use featurevisor::{
    ConditionReader, Context, Diagnostic, Evaluation, EventName, Featurevisor, FeaturevisorModule,
    LogLevel, ModuleApi, PackageAnswer, PackageEvaluationRequest, Unsubscribe,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const SECTION: &str = "schemas";
const NAME: &str = "@featurevisor/schemas";

struct SchemasModule {
    named: bool,
    api: Arc<Mutex<Option<ModuleApi>>>,
}

impl FeaturevisorModule for SchemasModule {
    fn name(&self) -> Option<&str> {
        self.named.then_some(NAME)
    }

    fn setup(&self, api: &ModuleApi) {
        *self.api.lock().unwrap_or_else(|error| error.into_inner()) = Some(api.clone());
    }

    // No hooks, so evaluations skip the module and cost what they did without it.
    fn takes_part_in_evaluations(&self) -> bool {
        false
    }
}

struct Compiled {
    entry: Arc<Value>,
    validate: Validator,
    /// What a valid validation of the schema answers modules, the same every time.
    valid: Arc<Value>,
}

pub(crate) struct Store {
    pub(crate) f: Featurevisor,
    pub(crate) api: ModuleApi,
    remove: Mutex<Option<Unsubscribe>>,
    compiled: Mutex<HashMap<String, Compiled>>,
    /// What was reported for the datafile of a revision, dropped for a new one.
    reported: Mutex<(String, HashSet<String>)>,
    /// How often the instance's context or sticky values changed, counted from the first view on.
    context_changes: Arc<AtomicU64>,
    watching: Mutex<Vec<Unsubscribe>>,
    closed: AtomicBool,
}

impl Store {
    pub(crate) fn new(f: &Featurevisor) -> Option<Self> {
        let captured = Arc::new(Mutex::new(None));
        // Only one module on an instance can hold the package's name, so later stores register unnamed.
        let named = !f.has_module(NAME);
        let remove = f
            .add_module(Arc::new(SchemasModule {
                named,
                api: Arc::clone(&captured),
            }))
            .or_else(|| {
                f.add_module(Arc::new(SchemasModule {
                    named: false,
                    api: Arc::clone(&captured),
                }))
            })?;
        let api = captured
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()?;
        Some(Self {
            f: f.clone(),
            api,
            remove: Mutex::new(Some(remove)),
            compiled: Mutex::new(HashMap::new()),
            reported: Mutex::new((String::new(), HashSet::new())),
            context_changes: Arc::new(AtomicU64::new(0)),
            watching: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        })
    }

    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let watching: Vec<Unsubscribe> = self
            .watching
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .drain(..)
            .collect();
        for stop in watching {
            stop();
        }
        if let Some(remove) = self
            .remove
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            remove();
        }
    }

    /// A number that changes when the instance's context or sticky values do, which a view's
    /// conditions read. It listens from the first call on, so an instance without a view never
    /// makes the SDK work out what changed.
    pub(crate) fn context_version(&self) -> u64 {
        let mut watching = self
            .watching
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if watching.is_empty() && !self.closed.load(Ordering::SeqCst) {
            for event in [
                EventName::ContextSet,
                EventName::StickyFeaturesSet,
                EventName::StickyVariablesSet,
            ] {
                let changes = Arc::clone(&self.context_changes);
                watching.push(self.f.on(
                    event,
                    Arc::new(move |_| {
                        changes.fetch_add(1, Ordering::SeqCst);
                    }),
                ));
            }
        }
        self.context_changes.load(Ordering::SeqCst)
    }

    pub(crate) fn entry(&self, key: &str) -> Option<Arc<Value>> {
        self.api
            .get_entry(SECTION, key)
            .filter(|entry| entry.is_object())
    }

    pub(crate) fn keys(&self) -> Vec<String> {
        self.api.get_entry_keys(SECTION)
    }

    /// What changes when the schema does, through the schemas it references too, since its hash covers them.
    pub(crate) fn version(&self, key: &str) -> Option<String> {
        let entry = self.entry(key)?;
        Some(match values::string(&entry, "hash") {
            Some(hash) => format!("hash:{hash}"),
            None => format!("entry:{:p}", Arc::as_ptr(&entry)),
        })
    }

    /// A schema's node, without compiling it, for what reads a node: references, annotations and messages.
    pub(crate) fn node(&self, key: &str) -> Option<Arc<Value>> {
        self.entry(key)
    }

    /// The schema's node and validator, compiled once per entry. Compiling reads
    /// only the nodes of the schemas it references, so a schema that references
    /// itself compiles.
    pub(crate) fn resolve(&self, key: &str) -> Option<(Arc<Value>, Validator)> {
        let entry = self.entry(key)?;
        if let Some(cached) = self
            .compiled
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(key)
        {
            if Arc::ptr_eq(&cached.entry, &entry) {
                return Some((entry, Arc::clone(&cached.validate)));
            }
        }
        let validate = engine::compile_node(&entry, self);
        let mut valid = serde_json::Map::new();
        valid.insert("valid".into(), Value::Bool(true));
        if let Some(hash) = values::string(&entry, "hash") {
            valid.insert("hash".into(), Value::from(hash));
        }
        valid.insert("issues".into(), Value::Array(Vec::new()));
        self.compiled
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(
                key.to_string(),
                Compiled {
                    entry: Arc::clone(&entry),
                    validate: Arc::clone(&validate),
                    valid: Arc::new(Value::Object(valid)),
                },
            );
        Some((entry, validate))
    }

    /// The details a valid validation of the schema answers, shared by every one, as
    /// `resolve` compiled them for this entry.
    pub(crate) fn valid_details(&self, key: &str, entry: &Arc<Value>) -> Option<Arc<Value>> {
        self.compiled
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(key)
            .filter(|compiled| Arc::ptr_eq(&compiled.entry, entry))
            .map(|compiled| Arc::clone(&compiled.valid))
    }

    /// Runs the body in a read of the schema, so modules' `before_evaluation` sees it as it
    /// sees a getter, and its conditions read the context they leave. Conditions read
    /// through the SDK, so a segment means in a schema what it means in a flag. Nothing is
    /// observed, for what answers nothing on its own, such as a field's description.
    pub(crate) fn read<T>(
        &self,
        schema: &str,
        context: Option<&Context>,
        body: impl FnOnce(&Context, Matcher<'_>) -> T,
    ) -> T {
        self.api.read(&request(schema, context), |scope| {
            let matcher = |conditions: &Value, reader: &ConditionReader| {
                scope.match_conditions(conditions, &input_reader(reader))
            };
            body(scope.context(), &matcher)
        })
    }

    /// Runs the body in the schema's evaluation, through every module phase, as `read`
    /// does and then `after_evaluation` and `observe_evaluation`, so modules see the
    /// validation. The body answers the reason and details, and its third argument
    /// says whether the evaluation has failed, a condition such as one reading a
    /// dependency cycle having failed, which makes the answer `error`: the body stops
    /// wording issues then. A panic of the application's own code in the body, such as
    /// a translator's, reaches the caller once modules have seen the evaluation fail,
    /// unless a condition had already failed it, as JavaScript's does.
    pub(crate) fn evaluate(
        &self,
        schema: &str,
        context: Option<&Context>,
        body: impl FnOnce(&Context, Matcher<'_>, &dyn Fn() -> bool) -> PackageAnswer,
    ) -> Evaluation {
        let mut thrown = None;
        let evaluation = self.api.evaluate(&request(schema, context), |scope| {
            let matcher = |conditions: &Value, reader: &ConditionReader| {
                scope.match_conditions(conditions, &input_reader(reader))
            };
            let failed = || scope.failed();
            match catch_unwind(AssertUnwindSafe(|| {
                body(scope.context(), &matcher, &failed)
            })) {
                Ok(answer) => answer,
                Err(panic) => {
                    let failure = panic_text(panic.as_ref());
                    if !scope.failed() {
                        thrown = Some(panic);
                    }
                    PackageAnswer::failed(failure)
                }
            }
        });
        if let Some(panic) = thrown {
            resume_unwind(panic);
        }
        evaluation
    }

    /// Whether this is the first time of an id for the current datafile revision.
    fn once(&self, id: String) -> bool {
        let revision = self.api.get_revision();
        let mut reported = self
            .reported
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if reported.0 != revision {
            *reported = (revision, HashSet::new());
        }
        reported.1.insert(id)
    }

    fn report(
        &self,
        level: LogLevel,
        code: &str,
        message: String,
        details: Value,
        original_error: Option<&str>,
    ) {
        let mut diagnostic = Diagnostic::new(level, code, message);
        diagnostic.details = details
            .as_object()
            .map(|details| details.clone().into_iter().collect())
            .unwrap_or_default();
        diagnostic.original_error = original_error.map(str::to_string);
        self.api.report_diagnostic(diagnostic);
    }

    pub(crate) fn unsupported_pattern(&self, pattern: &str) {
        if self.once(format!("pattern {pattern}")) {
            let message = format!(
                "Pattern {} does not compile in Rust, so it fails every value.",
                values::quote(pattern)
            );
            self.report(
                LogLevel::Error,
                "schema_pattern_unsupported",
                message,
                json!({ "pattern": pattern }),
                None,
            );
        }
    }

    pub(crate) fn mutation_failed(&self, schema: &str, error: &str) {
        if self.once(format!("mutation {schema}")) {
            let message = format!(
                "A mutation of schema {} cannot be applied, so the rules it changes fail every value.",
                values::quote(schema)
            );
            self.report(
                LogLevel::Error,
                "schema_mutation_error",
                message,
                json!({ "schemaKey": schema }),
                Some(error),
            );
        }
    }

    pub(crate) fn reference_too_deep(&self, schema: &str) {
        if self.once(format!("depth {schema}")) {
            let message = format!(
                "Schema {} fails the value closed, since the value is nested more than 128 references deep.",
                values::quote(schema)
            );
            self.report(
                LogLevel::Error,
                "schema_reference_depth",
                message,
                json!({ "schemaKey": schema }),
                None,
            );
        }
    }

    /// A check in code, or an option source's lookup, that returned an error or panicked, so
    /// the value it checks fails closed. Reported once per schema and check key.
    pub(crate) fn check_failed(&self, schema: &str, check: &str, path: &str, error: &str) {
        if self.once(format!("check {schema}\u{0}{check}")) {
            let message = format!(
                "Check {} of schema {} threw or rejected, so the value it checks fails closed.",
                values::quote(check),
                values::quote(schema)
            );
            self.report(
                LogLevel::Error,
                "schema_check_error",
                message,
                json!({ "schemaKey": schema, "check": check, "path": path }),
                Some(error),
            );
        }
    }

    /// Reports schema_not_found once per key and datafile revision.
    pub(crate) fn report_missing(&self, key: &str) {
        if self.once(format!("missing {key}")) {
            let message = format!(
                "Schema \"{key}\" is not in the datafile. Check that a target delivers it."
            );
            self.report(
                LogLevel::Warn,
                "schema_not_found",
                message,
                json!({ "schemaKey": key }),
                None,
            );
        }
    }
}

fn request(schema: &str, context: Option<&Context>) -> PackageEvaluationRequest {
    let request = PackageEvaluationRequest::new("schema", schema);
    match context {
        Some(context) => request.with_context(context.clone()),
        None => request,
    }
}

/// The readers a schema's conditions read with: `input`, the value at the node they sit on.
fn input_reader(reader: &ConditionReader) -> HashMap<String, ConditionReader> {
    HashMap::from([("input".to_string(), Arc::clone(reader))])
}

/// A panic's message, as the SDK reports a module's.
fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|text| text.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "the validation panicked".to_string())
}

/// Where a path leads in a schema.
pub(crate) struct Location {
    pub node: Value,
    pub mpath: Vec<String>,
    pub scopes: Vec<Scope>,
    pub value: Option<Value>,
    pub required: bool,
}

pub(crate) type Adjust<'a> = std::rc::Rc<dyn Fn(&Value, Option<&Value>) -> Value + 'a>;

/// A walk through a schema for a value: the value, the step a view starts at, and how each node there is adjusted for it.
pub(crate) struct Walk<'a> {
    pub value: Option<Value>,
    pub start: usize,
    pub adjust: Adjust<'a>,
}

/// Follows a path from a node, through references, properties, array items
/// and the values an open object allows. It stops at oneOf, and gives None for
/// a path the schema does not describe. In a view, each node on the way, and
/// each schema it references, has its matching mutations applied for the value there.
pub(crate) fn locate(
    store: &Store,
    root: &Value,
    steps: &[Step],
    mpath: &[String],
    scopes: &[Scope],
    walk: Option<&Walk>,
) -> Option<Location> {
    let mut node = root.clone();
    let mut value = walk.and_then(|walk| walk.value.clone());
    let mut required = false;
    let mut mpath = mpath.to_vec();
    let mut scopes = scopes.to_vec();
    for (index, step) in steps.iter().enumerate() {
        let in_view = walk.is_some_and(|walk| index >= walk.start);
        let adjust = walk.filter(|_| in_view).map(|walk| &walk.adjust);
        // The node's messages, then those of each schema it references, at the same depth.
        let mut seen: Vec<String> = Vec::new();
        let mut resolved = match adjust {
            Some(adjust) => adjust(&node, value.as_ref()),
            None => node.clone(),
        };
        loop {
            if !resolved.is_object() {
                return None;
            }
            if let Some(messages) = values::map(&resolved, "messages") {
                scopes.push(Scope {
                    messages: Arc::new(messages.clone()),
                    base: mpath.len(),
                });
            }
            let Some(key) = values::string(&resolved, "schema").map(str::to_string) else {
                break;
            };
            if seen.contains(&key) {
                return None;
            }
            let target = store.node(&key)?;
            seen.push(key);
            resolved = match adjust {
                Some(adjust) => adjust(&target, value.as_ref()),
                None => (*target).clone(),
            };
        }
        if values::list(&resolved, "oneOf").is_some() {
            return None;
        }
        required = false;
        match step {
            Step::Key(key) => {
                // A key `required` lists is required whatever `properties` holds.
                required = values::list(&resolved, "required")
                    .is_some_and(|listed| listed.iter().any(|item| item.as_str() == Some(key)));
                if let Some(property) =
                    values::map(&resolved, "properties").and_then(|properties| properties.get(key))
                {
                    node = property.clone();
                    mpath.push(key.clone());
                } else {
                    node = values::child(&resolved, "additionalProperties")
                        .filter(|additional| additional.is_object())?
                        .clone();
                    mpath.push("*".into());
                }
                if in_view {
                    value = value
                        .as_ref()
                        .and_then(|value| values::child(value, key))
                        .cloned();
                }
            }
            Step::Values => {
                node = values::child(&resolved, "additionalProperties")
                    .filter(|additional| additional.is_object())?
                    .clone();
                mpath.push("*".into());
                // * names no one value.
                if in_view {
                    value = None;
                }
            }
            Step::Index(_) | Step::Items => {
                // An index or []: every item of an array is described alike.
                if values::string(&resolved, "type") != Some("array") {
                    return None;
                }
                node = values::child(&resolved, "items")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "string" }));
                mpath.push("[]".into());
                if in_view {
                    value = match step {
                        Step::Index(at) => value
                            .as_ref()
                            .and_then(Value::as_array)
                            .and_then(|list| list.get(*at))
                            .cloned(),
                        _ => None,
                    };
                }
            }
        }
    }
    Some(Location {
        node,
        mpath,
        scopes,
        value,
        required,
    })
}
