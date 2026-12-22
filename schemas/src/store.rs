//! What a Schemas instance reads through its Featurevisor instance: the module
//! API, and schemas compiled by the entry the datafile holds, so a datafile that
//! changes one compiles it again and references resolve at call time.

use crate::derived;
use crate::engine::{self, Followed, Matcher, Validator};
use crate::keywords::Reader;
use crate::messages::Scope;
use crate::paths::Step;
use crate::values;
use crate::variants;
use crate::views::{self, Adjust};
use featurevisor::{
    ConditionReader, Context, Diagnostic, Evaluation, EventName, Featurevisor, FeaturevisorModule,
    LogLevel, ModuleApi, PackageAnswer, PackageEvaluationRequest, Unsubscribe,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

/// How many things the store remembers reporting, before it starts again.
const REPORTED_LIMIT: usize = 1024;

/// How many applications of mutations the store keeps, before it starts again.
const MUTATED_LIMIT: usize = 256;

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

/// Rules with mutations applied, by the node's address and the ids, with the node they were made from.
type Mutated = HashMap<(usize, String), (Value, Result<Arc<Value>, String>)>;

/// The schemas facts were worked out from, numbered anew when any of them differs.
#[derive(Default)]
struct Edition {
    /// The SDK's count they were last compared at.
    seen: u64,
    entries: Vec<(String, Option<Arc<Value>>)>,
    number: u64,
}

/// Facts about schemas, by what they are and the schema's key, and the edition they are of.
type Facts = (u64, HashMap<&'static str, HashMap<String, bool>>);

/// What a validation asks of a schema before it starts.
#[derive(Clone, Copy, Default)]
pub(crate) struct Shape {
    /// Whether it can read a value otherwise than as given.
    pub reads_input: bool,
    /// Whether it has mutations that always apply.
    pub always_changes: bool,
    /// Whether it has mutations whose conditions read the context alone.
    pub context_mutates: bool,
    /// Whether it has mutations, which can change how its form data reads.
    pub holds_mutations: bool,
    /// Whether it has `issues` entries, which a view's field judges on the whole input.
    pub holds_entries: bool,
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
    /// What a schema's rules say of it, worked out once per edition, by what it is and the schema's key.
    edition: RwLock<Edition>,
    facts: RwLock<Facts>,
    shapes: RwLock<(u64, HashMap<String, Shape>)>,
    /// A node's rules with the mutations an id names applied, kept by the node's address and the id
    /// with the node itself, which a hit is checked against since an address can be given again.
    mutated: Mutex<Mutated>,
    /// How many datafiles the instance has taken, which the facts about schemas are kept for.
    generation: Arc<AtomicU64>,
    datafile_watch: Mutex<Option<Unsubscribe>>,
    /// What was reported for the current datafile, by the count of datafiles taken, dropped for a new one.
    reported: Mutex<(u64, HashSet<String>)>,
    /// The version each schema last made, by its key: what it was made from and what it made.
    versions: Mutex<HashMap<String, (String, String)>>,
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
        let generation = Arc::new(AtomicU64::new(1));
        let counted = Arc::clone(&generation);
        let datafile_watch = f.on(
            EventName::DatafileSet,
            Arc::new(move |_| {
                counted.fetch_add(1, Ordering::SeqCst);
            }),
        );
        Some(Self {
            f: f.clone(),
            api,
            remove: Mutex::new(Some(remove)),
            compiled: Mutex::new(HashMap::new()),
            edition: RwLock::default(),
            facts: RwLock::new((0, HashMap::new())),
            shapes: RwLock::new((0, HashMap::new())),
            mutated: Mutex::new(HashMap::new()),
            generation,
            datafile_watch: Mutex::new(Some(datafile_watch)),
            reported: Mutex::new((0, HashSet::new())),
            versions: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn close(&self) {
        if let Some(stop) = self
            .datafile_watch
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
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

    /// The SDK's count of what evaluations read: the datafile, the context, sticky values and
    /// modules. It moves before any listener hears of a change, so what is kept under it is never
    /// older than what a listener sees. Read it before what is kept, never after.
    pub(crate) fn changes(&self) -> u64 {
        self.api.get_generation()
    }

    /// A number that changes when any schema does, whatever revision the datafile keeps, so what
    /// rests on the schemas is kept while only the context or sticky values change. Read it before
    /// what is kept, never after.
    pub(crate) fn edition(&self) -> u64 {
        let changes = self.changes();
        {
            let edition = self
                .edition
                .read()
                .unwrap_or_else(|error| error.into_inner());
            if edition.seen == changes {
                return edition.number;
            }
        }
        // Read outside the lock, after the count, so they are never older than it says.
        let entries: Vec<(String, Option<Arc<Value>>)> = self
            .keys()
            .into_iter()
            .map(|key| {
                let entry = self.entry(&key);
                (key, entry)
            })
            .collect();
        let mut edition = self
            .edition
            .write()
            .unwrap_or_else(|error| error.into_inner());
        // Another thread may have compared at a later count, whose schemas these must not replace.
        if edition.seen < changes {
            let same = edition.entries.len() == entries.len()
                && edition.entries.iter().zip(&entries).all(|(old, new)| {
                    old.0 == new.0
                        && match (&old.1, &new.1) {
                            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
                            (None, None) => true,
                            _ => false,
                        }
                });
            if !same {
                edition.number += 1;
                edition.entries = entries;
            }
            edition.seen = changes;
        }
        edition.number
    }

    pub(crate) fn entry(&self, key: &str) -> Option<Arc<Value>> {
        self.api
            .get_entry(SECTION, key)
            .filter(|entry| entry.is_object())
    }

    pub(crate) fn keys(&self) -> Vec<String> {
        self.api.get_entry_keys(SECTION)
    }

    /// Counts a datafile, for what is reported once for each.
    pub(crate) fn touch(&self, event: &EventName) {
        if matches!(event, EventName::DatafileSet) {
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// How many datafiles the instance has taken.
    fn datafiles(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub(crate) fn reads_values(&self, key: &str) -> bool {
        self.fact("values", key, |entry| views::reads_values(entry, self))
    }

    /// Whether a schema can read a value otherwise than as given: an excluded field, a blank one or trimmed text.
    pub(crate) fn reads_input(&self, key: &str) -> bool {
        self.shape(key).reads_input
    }

    /// Whether a schema has mutations that always apply, which a handle outside a view describes it with.
    pub(crate) fn context_mutates(&self, key: &str) -> bool {
        self.shape(key).context_mutates
    }

    pub(crate) fn holds_entries(&self, key: &str) -> bool {
        self.shape(key).holds_entries
    }

    pub(crate) fn holds_mutations(&self, key: &str) -> bool {
        self.shape(key).holds_mutations
    }

    pub(crate) fn always_changes(&self, key: &str) -> bool {
        self.shape(key).always_changes
    }

    /// What every validation asks of a schema, worked out once and kept until a schema changes,
    /// so asking costs one shared lock and one lookup.
    pub(crate) fn shape(&self, key: &str) -> Shape {
        let current = self.edition();
        {
            let shapes = self
                .shapes
                .read()
                .unwrap_or_else(|error| error.into_inner());
            if shapes.0 == current {
                if let Some(found) = shapes.1.get(key) {
                    return *found;
                }
            }
        }
        // A key the datafile lacks is asked of again, so asking for keys keeps nothing.
        let Some(entry) = self.entry(key) else {
            return Shape::default();
        };
        let found = Shape {
            reads_input: views::reads_input(&entry, self),
            always_changes: views::always_changes(&entry, self),
            context_mutates: views::context_mutates(&entry, self),
            holds_mutations: views::holds_mutations(&entry, self),
            holds_entries: views::holds_entries(&entry, self),
        };
        let mut shapes = self
            .shapes
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if shapes.0 != current {
            *shapes = (current, HashMap::new());
        }
        shapes.1.insert(key.to_string(), found);
        found
    }

    /// A node's rules with the mutations an id names applied, which applying costs far more than
    /// the validation they are for, so each node and id is applied once.
    pub(crate) fn mutated_rules(&self, node: &Value, id: &str) -> Result<Arc<Value>, String> {
        let key = (node as *const Value as usize, id.to_string());
        if let Some((known, rules)) = self
            .mutated
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&key)
        {
            if known == node {
                return rules.clone();
            }
        }
        let rules = crate::mutations::mutated_rules(node, id).map(Arc::new);
        let mut mutated = self
            .mutated
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if mutated.len() >= MUTATED_LIMIT {
            mutated.clear();
        }
        mutated.insert(key, (node.clone(), rules.clone()));
        rules
    }

    /// A schema's hash with a digest of what its rules read answers in the context, merged over
    /// the instance's, so a change to an attribute nothing reads changes nothing, and no context is
    /// held in clear. It is worked out again only after a context, sticky or datafile change.
    pub(crate) fn contextual_version(
        &self,
        key: &str,
        hash: &str,
        context: Option<&Context>,
    ) -> String {
        let mut stamp = format!("{hash} {}", self.changes());
        if let Some(context) = context {
            let mut sorted: Vec<(&String, &featurevisor::AttributeValue)> =
                context.iter().collect();
            sorted.sort_by(|first, second| first.0.cmp(second.0));
            for (name, value) in sorted {
                stamp.push_str(&format!(" {name}={:?}", value));
            }
        }
        if let Some((kept, made)) = self
            .versions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(key)
        {
            if *kept == stamp {
                return made.clone();
            }
        }
        let Some(entry) = self.entry(key) else {
            return hash.to_string();
        };
        let reads = views::outside_reads_of(&entry, self);
        let no_input: featurevisor::ConditionReader = Arc::new(|_: &str| None);
        let answers = self.read(key, context, |_, matcher, reader| {
            let mut found: Vec<Value> = Vec::new();
            for conditions in &reads.conditions {
                found.push(Value::Bool(matcher(conditions, &no_input)));
            }
            for source in &reads.sources {
                found.push(reader(source).unwrap_or(Value::Null));
            }
            found
        });
        let mut text = String::new();
        values::text_of(&Value::Array(answers), 0, &mut text);
        let mut digest: u32 = 0x811c_9dc5;
        for unit in text.encode_utf16() {
            digest ^= u32::from(unit);
            digest = digest.wrapping_mul(0x0100_0193);
        }
        let made = format!("{hash} {}", base36(digest));
        let mut versions = self
            .versions
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if versions.len() >= REPORTED_LIMIT {
            versions.clear();
        }
        versions.insert(key.to_string(), (stamp, made.clone()));
        made
    }

    /// Whether what a schema says or accepts follows the context, through what its rules read.
    pub(crate) fn follows_context(&self, key: &str) -> bool {
        self.fact("context", key, |entry| views::follows_context(entry, self))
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
        body: impl FnOnce(&Context, Matcher<'_>, Reader<'_>) -> T,
    ) -> T {
        self.api.read(&request(schema, context), |scope| {
            let matcher = |conditions: &Value, reader: &ConditionReader| {
                scope.match_conditions(conditions, &input_reader(reader))
            };
            let reader = |source: &Value| scope.read(source);
            body(scope.context(), &matcher, &reader)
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
        body: impl FnOnce(&Context, Matcher<'_>, Reader<'_>, &dyn Fn() -> bool) -> PackageAnswer,
    ) -> Evaluation {
        let mut thrown = None;
        let evaluation = self.api.evaluate(&request(schema, context), |scope| {
            let matcher = |conditions: &Value, reader: &ConditionReader| {
                scope.match_conditions(conditions, &input_reader(reader))
            };
            let reader = |source: &Value| scope.read(source);
            let failed = || scope.failed();
            match catch_unwind(AssertUnwindSafe(|| {
                body(scope.context(), &matcher, &reader, &failed)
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

    /// A fact about a schema's rules, worked out once and kept until a schema changes.
    /// Read from many threads at once, so a lookup takes no more than a shared lock.
    pub(crate) fn fact(
        &self,
        name: &'static str,
        key: &str,
        work: impl FnOnce(&Value) -> bool,
    ) -> bool {
        let current = self.edition();
        {
            let facts = self.facts.read().unwrap_or_else(|error| error.into_inner());
            if facts.0 == current {
                if let Some(found) = facts.1.get(name).and_then(|by_key| by_key.get(key)) {
                    return *found;
                }
            }
        }
        let Some(entry) = self.entry(key) else {
            return false;
        };
        let found = work(&entry);
        let mut facts = self
            .facts
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if facts.0 != current {
            *facts = (current, HashMap::new());
        }
        facts
            .1
            .entry(name)
            .or_default()
            .insert(key.to_string(), found);
        found
    }

    /// Whether this is the first time of an id for the current datafile revision.
    fn once(&self, id: String) -> bool {
        let revision = self.datafiles();
        let mut reported = self
            .reported
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if reported.0 != revision {
            *reported = (revision, HashSet::new());
        }
        // What a request names, such as a key the datafile lacks, never grows this without bound.
        if reported.1.len() >= REPORTED_LIMIT && !reported.1.contains(&id) {
            reported.1.clear();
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

    /// Says why a schema fails values closed, once per datafile and cause, as an error.
    pub(crate) fn fail(&self, schema: &str, failure: Failure) {
        let name = values::quote(schema);
        // Every validation that runs without a limit says so, for telemetry that counts them.
        if let Failure::Skipped { keyword, read } = &failure {
            let message =
                format!("Schema {name} validated without {keyword}, since {read} has no value.");
            self.report(
                LogLevel::Debug,
                "schema_read_skipped",
                message,
                json!({ "schemaKey": schema, "keyword": keyword, "read": read }),
                None,
            );
            return;
        }
        let (code, id, message, details, error) = match failure {
            // A pattern fails alike in every schema, so it is reported once whichever carries it.
            Failure::Pattern { pattern } => (
                "schema_pattern_unsupported",
                format!("pattern {pattern}"),
                format!(
                    "Pattern {} does not compile in Rust, so it fails every value.",
                    values::quote(&pattern)
                ),
                json!({ "pattern": pattern }),
                None,
            ),
            Failure::Mutation { error } => (
                "schema_mutation_error",
                format!("mutation {schema}"),
                format!("A mutation of schema {name} cannot be applied, so the rules it changes fail every value."),
                json!({ "schemaKey": schema }),
                Some(error),
            ),
            Failure::Depth => (
                "schema_reference_depth",
                format!("depth {schema}"),
                format!("Schema {name} fails the value closed, since its references nest more than 128 deep in the value, or come back to it at the same value."),
                json!({ "schemaKey": schema }),
                None,
            ),
            Failure::Check { check, path, error } => (
                "schema_check_error",
                format!("check {schema}\u{0}{check}"),
                format!(
                    "Check {} of schema {name} threw or rejected, so the value it checks fails closed.",
                    values::quote(&check)
                ),
                json!({ "schemaKey": schema, "check": check, "path": path }),
                Some(error),
            ),
            Failure::Keyword {
                keyword,
                format,
                construct,
            } => {
                let what = match (&format, &construct) {
                    (_, Some(construct)) => format!("conditions that hold {}", values::quote(construct)),
                    (Some(format), _) => format!("format {}", values::quote(format)),
                    (None, None) => format!("keyword {}", values::quote(&keyword)),
                };
                let mut details = json!({ "schemaKey": schema, "keyword": keyword });
                if let Some(format) = &format {
                    details["format"] = json!(format);
                }
                if let Some(construct) = &construct {
                    details["construct"] = json!(construct);
                }
                (
                    "schema_keyword_unsupported",
                    format!("keyword {schema}\u{0}{keyword}\u{0}{}\u{0}{}", format.unwrap_or_default(), construct.unwrap_or_default()),
                    format!("Schema {name} uses {what}, which this release of featurevisor-schemas does not read, so the values it applies to fail closed. Upgrade the package, or keep the keyword out of what this application's target delivers."),
                    details,
                    None,
                )
            }
            Failure::Read { code, keyword, read } => (
                code,
                format!("{code} {schema}\u{0}{keyword}\u{0}{read}"),
                if code == "schema_read_missing" {
                    format!("Keyword {keyword} of schema {name} reads {read}, which has no value, so the values it applies to fail closed. Give it one, or say what the keyword does without it with ifMissing.")
                } else {
                    format!("Keyword {keyword} of schema {name} reads {read}, whose value it cannot use, so the values it applies to fail closed.")
                },
                json!({ "schemaKey": schema, "keyword": keyword, "read": read }),
                None,
            ),
            Failure::Skipped { .. } => return,
        };
        if self.once(id) {
            self.report(LogLevel::Error, code, message, details, error.as_deref());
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

/// Why a schema fails values closed, which is reported once per datafile as an error.
pub(crate) enum Failure {
    Pattern {
        pattern: String,
    },
    Mutation {
        error: String,
    },
    Depth,
    /// A check in code, or an option source's lookup, that returned an error or panicked.
    Check {
        check: String,
        path: String,
        error: String,
    },
    /// A key or a `format` this release does not read, from a newer release.
    Keyword {
        keyword: String,
        format: Option<String>,
        /// For `keyword: "conditions"`, the construct the SDK does not know.
        construct: Option<String>,
    },
    /// A keyword's value that has none, or one the keyword cannot use.
    Read {
        code: &'static str,
        keyword: String,
        read: String,
    },
    /// What `ifMissing: skip` left out, which is said each time.
    Skipped {
        keyword: String,
        read: String,
    },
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
pub(crate) struct Location<'w> {
    pub node: Value,
    pub mpath: Vec<String>,
    pub scopes: Vec<Scope>,
    /// The field's value in a view's values.
    pub value: Option<&'w Value>,
    /// Whether the object the field sits in requires it, after that object's mutations in a view.
    pub required: bool,
    /// The key beside the field, in a view's values, that brings it along through `dependentRequired`.
    pub dependent_on: Option<String>,
    /// Where the object the field sits in ends among the steps, in a view's values, so it is
    /// found there rather than copied.
    pub around: Option<usize>,
    /// Whether the field, or one it sits in, is excluded.
    pub excluded: bool,
    /// Whether an object the field sits in is read only, which makes the field read only too.
    pub read_only: bool,
    /// Whether the path names no one value, outside a view or past `[]` or `*`, so any variant can be there.
    pub open: bool,
}

/// How a view walks: its values, from which step they apply, and what applies a node's matching mutations.
pub(crate) struct Walk<'a> {
    pub value: Option<&'a Value>,
    pub start: usize,
    pub adjust: Adjust<'a>,
    /// Whether it has no values, and only applies the mutations that always do.
    pub open: bool,
}

/// Whether an object lists a field.
fn has_field(node: &Value, key: &str) -> bool {
    values::map(node, "properties").is_some_and(|properties| properties.contains_key(key))
}

/// A field of a node's `properties`, borrowed from it.
fn property_of<'r>(node: &'r Value, name: &str) -> Option<&'r Value> {
    values::map(node, "properties")?.get(name)
}

/// The node with its matching mutations applied, borrowed where none matched.
fn adjust_node<'r>(
    adjust: Option<Adjust<'_>>,
    node: &Followed<'r>,
    value: Option<&Value>,
) -> Followed<'r> {
    let Some(adjust) = adjust else {
        return node.clone();
    };
    match node {
        Followed::Own(own) => match adjust(own, value).rules {
            Followed::Own(_) => Followed::Own(own),
            changed => changed.into_shared(),
        },
        Followed::Shared(shared) => match adjust(shared, value).rules {
            Followed::Own(_) => Followed::Shared(Arc::clone(shared)),
            changed => changed.into_shared(),
        },
    }
}

/// Follows a path from a node, through references, properties, array items and the values an
/// open object allows. It stops at oneOf, and gives None for a path the schema does not describe.
/// In a view, each node on the way, and each schema it references, has its matching mutations
/// applied for the value there. What it walks is borrowed, and only the field it finds is copied.
pub(crate) fn locate<'r, 'w>(
    store: &Store,
    root: &'r Value,
    steps: &[Step],
    start: Option<(&[String], &[Scope])>,
    walk: Option<&Walk<'w>>,
) -> Option<Location<'w>> {
    let mut node: Followed<'r> = Followed::Own(root);
    let mut value: Option<&'w Value> = walk.and_then(|walk| walk.value);
    let mut required = false;
    let mut dependent_on: Option<String> = None;
    let mut around: Option<usize> = None;
    let mut excluded = false;
    let mut read_only = false;
    let mut open = walk.map_or(true, |walk| walk.open);
    let (mpath, scopes) = start.unwrap_or((&[], &[]));
    let mut mpath = mpath.to_vec();
    let mut scopes = scopes.to_vec();
    for (index, step) in steps.iter().enumerate() {
        let in_view = walk.is_some_and(|walk| index >= walk.start);
        let adjust = walk.filter(|_| in_view).map(|walk| walk.adjust);
        let adjusted =
            |node: &Followed<'r>, value: Option<&Value>| adjust_node(adjust, node, value);
        required = false;
        dependent_on = None;
        // The node's messages, then those of each schema it references, at the same depth.
        let mut seen: Vec<String> = Vec::new();
        let mut resolved = adjusted(&node, value);
        // An object that is read only makes every field inside it read only, as `excluded` reaches them.
        read_only = read_only
            || engine::annotations_of(&node, store, &mut Vec::new())
                .is_some_and(|annotations| annotations.get("readOnly") == Some(&Value::Bool(true)))
            || values::child(&resolved, "annotations")
                .and_then(|annotations| annotations.get("readOnly"))
                == Some(&Value::Bool(true));
        // A nullable branch can lead back to the node it is in, which no path goes through.
        for hops in 0.. {
            if !resolved.is_object() || hops > 2 * engine::MAX_REFERENCE_DEPTH {
                return None;
            }
            if let Some(messages) = values::map(&resolved, "messages") {
                scopes.push(Scope {
                    messages: Arc::new(messages.clone()),
                    base: mpath.len(),
                });
            }
            let key = values::string(&resolved, "schema").map(str::to_string);
            let mut variant = key
                .is_none()
                .then(|| variants::variant_for(&resolved, value, store))
                .flatten();
            if let (Some(chosen), Step::Key(name)) = (&variant, step) {
                if !has_field(chosen, name) {
                    // In a view, a field of a variant the value does not say it is does not apply.
                    if let Some(other) = variants::variant_with(&resolved, name, store)
                        .filter(|other| has_field(other, name))
                    {
                        variant = Some(other);
                        excluded = excluded || (in_view && !open);
                    }
                }
            }
            // An object that can be null has the fields of its other branch.
            let inner = variant.or_else(|| {
                key.is_none()
                    .then(|| derived::nullable_of(&resolved, store))
                    .flatten()
            });
            if let Some(inner) = inner {
                resolved = adjusted(&Followed::Shared(Arc::new(inner)), value);
                continue;
            }
            if values::list(&resolved, "oneOf").is_some() {
                return None;
            }
            let Some(key) = key else {
                break;
            };
            if seen.contains(&key) {
                return None;
            }
            seen.push(key);
            let target = engine::reference_of(&resolved, store)?;
            resolved = adjusted(&Followed::Shared(target), value);
        }
        // What the walk goes on from: a field of the node as it stands, borrowed where it can be.
        let child = |found: &Value| -> Followed<'r> { Followed::Shared(Arc::new(found.clone())) };
        match step {
            Step::Key(name) => {
                // A key the object requires is required whatever `properties` holds.
                required = values::list(&resolved, "required")
                    .is_some_and(|listed| listed.iter().any(|item| item.as_str() == Some(name)));
                if !required
                    && values::child(&resolved, "dependentRequired").is_some_and(Value::is_object)
                {
                    let keys = engine::required_keys(&resolved, value.unwrap_or(&Value::Null));
                    if let Some((_, trigger)) = keys.into_iter().find(|(key, _)| key == name) {
                        required = true;
                        dependent_on = trigger;
                    }
                }
                if let Some(property) =
                    values::map(&resolved, "properties").and_then(|properties| properties.get(name))
                {
                    node = match &resolved {
                        Followed::Own(own) => Followed::Own(property_of(own, name)?),
                        Followed::Shared(_) => child(property),
                    };
                    // A view that starts at a field has no input for what is around it, so only what is
                    // inside it can say the field does not apply, and it is judged rather than let through.
                    excluded =
                        excluded || (engine::is_excluded(&node) && (walk.is_none() || in_view));
                    mpath.push(name.clone());
                } else if values::child(&resolved, "additionalProperties")
                    .is_some_and(Value::is_object)
                {
                    let additional = values::child(&resolved, "additionalProperties")?;
                    node = match &resolved {
                        Followed::Own(own) => {
                            Followed::Own(values::child(own, "additionalProperties")?)
                        }
                        Followed::Shared(_) => child(additional),
                    };
                    mpath.push("*".into());
                } else if values::child(&resolved, "additionalProperties")
                    == Some(&Value::Bool(true))
                    && !values::has(&resolved, variants::UNCHOSEN)
                {
                    // An open object that allows any value, which no rule judges.
                    node = Followed::Shared(Arc::new(json!({ "\u{0}any": true })));
                    mpath.push("*".into());
                } else {
                    return None;
                }
                if in_view {
                    around = value.map(|_| index);
                    value = value.and_then(|value| values::child(value, name));
                }
            }
            Step::Values => {
                let additional = values::child(&resolved, "additionalProperties")
                    .filter(|additional| additional.is_object())?;
                node = match &resolved {
                    Followed::Own(own) => {
                        Followed::Own(values::child(own, "additionalProperties")?)
                    }
                    Followed::Shared(_) => child(additional),
                };
                mpath.push("*".into());
                // * names no one value.
                open = true;
                if in_view {
                    around = value.map(|_| index);
                    value = None;
                }
            }
            Step::Index(_) | Step::Items => {
                // An index or []: every item of an array is described alike.
                if values::string(&resolved, "type") != Some("array") {
                    return None;
                }
                node = match (&resolved, values::child(&resolved, "items")) {
                    (Followed::Own(own), Some(_)) => Followed::Own(values::child(own, "items")?),
                    (Followed::Shared(_), Some(items)) => child(items),
                    (_, None) => Followed::Shared(Arc::new(json!({ "type": "string" }))),
                };
                mpath.push("[]".into());
                open = open || matches!(step, Step::Items);
                if in_view {
                    value = match step {
                        Step::Index(at) => value
                            .and_then(Value::as_array)
                            .and_then(|list| list.get(*at)),
                        _ => None,
                    };
                }
            }
        }
    }
    Some(Location {
        node: (*node).clone(),
        mpath,
        scopes,
        value,
        required,
        dependent_on,
        around,
        excluded,
        read_only,
        open,
    })
}

/// A number as base 36 digits, as a version writes its digest.
fn base36(mut number: u32) -> String {
    if number == 0 {
        return "0".to_string();
    }
    let mut digits = Vec::new();
    while number > 0 {
        digits.push(char::from_digit(number % 36, 36).unwrap_or('0'));
        number /= 36;
    }
    digits.iter().rev().collect()
}
