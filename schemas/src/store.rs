//! What a Schemas instance reads through its Featurevisor instance: the module
//! API, and schemas compiled by the entry the datafile holds, so a datafile that
//! changes one compiles it again and references resolve at call time.

use crate::derived;
use crate::engine::{self, Followed, Matcher, Validator};
use crate::keywords::Reader;
use crate::messages::Scope;
use crate::mutations::mutated_rules;
use crate::nodes::{Applied, Kept, Made, Nodes};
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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

/// How many things the store remembers reporting, before it starts again.
const REPORTED_LIMIT: usize = 1024;

/// How many combinations of its mutations a node keeps its rules for, since values choose which
/// match, before everything worked out from nodes starts again.
const MAX_COMBINATIONS: usize = 256;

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
    validate: Validator,
    /// What a valid validation of the schema answers modules, the same every time.
    valid: Arc<Value>,
}

/// What a validation asks of a schema: its node and validator, what its rules say of it, and what a
/// valid answer says.
pub(crate) struct Ready<'e> {
    pub node: &'e Arc<Value>,
    pub validate: &'e Validator,
    pub valid: &'e Arc<Value>,
    pub shape: Shape,
}

/// A schema of an edition, with what its rules say of it, each once something asks for it.
struct Schema {
    node: Arc<Value>,
    /// Shared with the editions after this one that hold the same node.
    compiled: Arc<OnceLock<Compiled>>,
    held: OnceLock<()>,
    shape: OnceLock<Shape>,
    reads_values: OnceLock<bool>,
    follows_context: OnceLock<bool>,
}

impl Schema {
    /// The same schema with nothing worked out but its validator, which rests on its node alone.
    fn anew(&self) -> Self {
        Self::of(Arc::clone(&self.node), Arc::clone(&self.compiled))
    }

    fn of(node: Arc<Value>, compiled: Arc<OnceLock<Compiled>>) -> Self {
        Self {
            node,
            compiled,
            held: OnceLock::new(),
            shape: OnceLock::new(),
            reads_values: OnceLock::new(),
            follows_context: OnceLock::new(),
        }
    }
}

/// The schemas as they stand between two changes of any of them, with everything worked out from
/// them. What is worked out from one can rest on others it references, so all of it goes with the
/// edition, which is replaced and never emptied: a walk under way ends with the one it began with.
pub(crate) struct Edition {
    /// Another for every change, so a handle can tell what it keeps is of this one.
    pub number: u64,
    api: ModuleApi,
    schemas: HashMap<String, Schema>,
    nodes: Nodes,
    /// Whether values have chosen so much of what it keeps that it starts again.
    full: AtomicBool,
}

impl Edition {
    fn new(number: u64, api: &ModuleApi, schemas: HashMap<String, Schema>) -> Arc<Self> {
        Arc::new(Self {
            number,
            api: api.clone(),
            schemas,
            nodes: Nodes::default(),
            full: AtomicBool::new(false),
        })
    }

    /// The same schemas with nothing worked out but their validators.
    fn again(&self) -> Arc<Self> {
        let schemas = self
            .schemas
            .iter()
            .map(|(key, schema)| (key.clone(), schema.anew()))
            .collect();
        Self::new(self.number, &self.api, schemas)
    }

    /// A schema whose nodes are held, once anything reads them.
    fn schema(&self, key: &str) -> Option<&Schema> {
        let schema = self.schemas.get(key)?;
        schema.held.get_or_init(|| {
            self.nodes.hold(&schema.node);
        });
        Some(schema)
    }

    /// A schema's entry, without holding its nodes.
    pub(crate) fn entry(&self, key: &str) -> Option<&Arc<Value>> {
        self.schemas.get(key).map(|schema| &schema.node)
    }

    /// A schema's node, without compiling it, for what reads a node: references, annotations and
    /// messages. What is worked out from it and the nodes inside it is kept.
    pub(crate) fn node(&self, key: &str) -> Option<Arc<Value>> {
        self.schema(key).map(|schema| Arc::clone(&schema.node))
    }

    /// The schema's node and validator, compiled once per entry. Compiling reads no schema a node
    /// references, so a schema that references itself compiles.
    pub(crate) fn resolve(&self, key: &str) -> Option<(&Arc<Value>, &Validator)> {
        self.compiled(key)
            .map(|(schema, compiled)| (&schema.node, &compiled.validate))
    }

    /// What a validation asks of a schema, or none for one the datafile lacks.
    pub(crate) fn ready(&self, key: &str) -> Option<Ready<'_>> {
        let (schema, compiled) = self.compiled(key)?;
        Some(Ready {
            node: &schema.node,
            validate: &compiled.validate,
            valid: &compiled.valid,
            shape: self.shape_of(schema),
        })
    }

    fn compiled(&self, key: &str) -> Option<(&Schema, &Compiled)> {
        let schema = self.schema(key)?;
        if let Some(compiled) = schema.compiled.get() {
            return Some((schema, compiled));
        }
        let validate = self.validator(&schema.node);
        let mut valid = serde_json::Map::new();
        valid.insert("valid".into(), Value::Bool(true));
        if let Some(hash) = values::string(&schema.node, "hash") {
            valid.insert("hash".into(), Value::from(hash));
        }
        valid.insert("issues".into(), Value::Array(Vec::new()));
        let compiled = schema.compiled.get_or_init(|| Compiled {
            validate,
            valid: Arc::new(Value::Object(valid)),
        });
        Some((schema, compiled))
    }

    /// Whether a schema's keywords read values, at any node and through references.
    pub(crate) fn reads_values(&self, key: &str) -> bool {
        self.schema(key).is_some_and(|schema| {
            known(&schema.reads_values, || {
                views::reads_values(&schema.node, self)
            })
        })
    }

    /// What every validation asks of a schema's rules.
    pub(crate) fn shape(&self, key: &str) -> Shape {
        self.schema(key)
            .map(|schema| self.shape_of(schema))
            .unwrap_or_default()
    }

    fn shape_of(&self, schema: &Schema) -> Shape {
        let node = &schema.node;
        known(&schema.shape, || Shape {
            reads_input: views::reads_input(node, self),
            always_changes: views::always_changes(node, self),
            context_mutates: views::context_mutates(node, self),
            holds_mutations: views::holds_mutations(node, self),
            holds_entries: views::holds_entries(node, self),
        })
    }

    /// Whether what a schema says or accepts follows the context, through what its rules read.
    pub(crate) fn follows_context(&self, key: &str) -> bool {
        self.schema(key).is_some_and(|schema| {
            known(&schema.follows_context, || {
                views::follows_context(&schema.node, self)
            })
        })
    }

    /// The first construct in conditions that the SDK does not know.
    pub(crate) fn unsupported_condition(
        &self,
        conditions: &Value,
        readers: &HashMap<String, ConditionReader>,
    ) -> Option<String> {
        self.api.find_unsupported_condition(conditions, readers)
    }

    /// What is kept of a node, or none for a node that is none of the schemas' own, such as a
    /// copy or one made for a single call, for which nothing is.
    pub(crate) fn kept(&self, node: &Value) -> Option<Arc<Kept>> {
        self.nodes.kept(node)
    }

    /// The same for a node a validator holds, which can come from an edition before this one.
    pub(crate) fn kept_of(&self, node: &Arc<Value>) -> Arc<Kept> {
        self.nodes
            .kept(node)
            .unwrap_or_else(|| self.nodes.hold(node))
    }

    /// Keeps a node made from the schemas' own, such as one with its mutations applied, so what is
    /// worked out from it is kept too.
    pub(crate) fn hold(&self, node: &Arc<Value>) {
        self.nodes.hold(node);
    }

    #[cfg(test)]
    pub(crate) fn held(&self) -> (usize, usize) {
        self.nodes.len()
    }

    /// A node on its own, copied once out of the one it is in.
    pub(crate) fn alone(&self, node: &Value) -> Arc<Value> {
        let Some(kept) = self.kept(node) else {
            return Arc::new(node.clone());
        };
        if let Some(alone) = kept.alone.get() {
            return Arc::clone(alone);
        }
        let alone = Arc::new(node.clone());
        let alone = kept.alone.get_or_init(|| alone);
        self.nodes.hold(alone);
        Arc::clone(alone)
    }

    /// The same for a node followed to, which can be on its own already.
    pub(crate) fn shared(&self, node: Followed<'_>) -> Arc<Value> {
        match node {
            Followed::Own(node) => self.alone(node),
            Followed::Shared(node) => node,
        }
    }

    /// A node inside another, borrowed where that one is, and on its own where it is shared.
    pub(crate) fn inside<'n>(
        &self,
        node: &Followed<'n>,
        pick: impl for<'x> Fn(&'x Value) -> Option<&'x Value>,
    ) -> Option<Followed<'n>> {
        match node {
            Followed::Own(own) => pick(own).map(Followed::Own),
            Followed::Shared(shared) => {
                pick(shared).map(|found| Followed::Shared(self.alone(found)))
            }
        }
    }

    /// A node's validator, compiled once for the nodes that hold the same.
    pub(crate) fn validator(&self, node: &Value) -> Validator {
        let Some(kept) = self.kept(node) else {
            return engine::compile_node(node, self);
        };
        if let Some(validate) = kept.validator.get() {
            return Arc::clone(validate);
        }
        let validate = engine::compile_node(node, self);
        Arc::clone(kept.validator.get_or_init(|| validate))
    }

    /// A node's rules with the mutations an id names applied, which costs far more than the
    /// validation they are for, with what is kept of the node.
    pub(crate) fn applied(&self, kept: Option<&Kept>, node: &Value, id: &str) -> Applied {
        let Some(kept) = kept else {
            return made_by(node, id);
        };
        let lock = || {
            kept.applied
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        };
        if let Some(known) = lock().get(id) {
            return known.clone();
        }
        let made = made_by(node, id);
        let made = {
            let mut applied = lock();
            if applied.len() >= MAX_COMBINATIONS {
                self.full.store(true, Ordering::Relaxed);
                return made;
            }
            applied.entry(id.to_string()).or_insert(made).clone()
        };
        if let Ok(made) = &made {
            self.nodes.hold(&made.node);
        }
        made
    }
}

/// Something a schema's rules say of it, worked out once, before the slot is taken, since a schema
/// can lead back to itself.
fn known<T: Copy>(slot: &OnceLock<T>, work: impl FnOnce() -> T) -> T {
    if let Some(found) = slot.get() {
        return *found;
    }
    let found = work();
    *slot.get_or_init(|| found)
}

fn made_by(node: &Value, id: &str) -> Applied {
    mutated_rules(node, id)
        .map(|rules| Arc::new(Made::of(Arc::new(rules))))
        .map_err(Arc::from)
}

/// What one operation reads of the schemas, so it reads one datafile from beginning to end while
/// other threads set another.
pub(crate) struct Moment<'s> {
    store: &'s Store,
    /// The SDK's count the edition stands at.
    pub count: u64,
    pub edition: Arc<Edition>,
}

impl Moment<'_> {
    /// The count, while nothing has changed since. Asked in an evaluation or after a read, it says
    /// that the context there is of this moment too, so what is kept under the count holds for it.
    /// Without it, nothing kept is read and nothing is kept.
    pub(crate) fn still(&self) -> Option<u64> {
        (self.store.changes() == self.count).then_some(self.count)
    }
}

pub(crate) struct Store {
    pub(crate) f: Featurevisor,
    pub(crate) api: ModuleApi,
    remove: Mutex<Option<Unsubscribe>>,
    /// The schemas' edition, and the SDK's count they were last compared at, once they were.
    current: RwLock<(Option<u64>, Arc<Edition>)>,
    /// How many datafiles the instance has taken, which what was reported is kept for.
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
        let first = Edition::new(0, &api, HashMap::new());
        Some(Self {
            f: f.clone(),
            api,
            remove: Mutex::new(Some(remove)),
            current: RwLock::new((None, first)),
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

    /// The schemas' edition, another one when any schema changes, whatever revision the datafile
    /// keeps, so what rests on the schemas is kept while only the context or sticky values change.
    pub(crate) fn edition(&self) -> Arc<Edition> {
        self.moment().edition
    }

    /// The schemas' edition with the count it stands at, taken once before what an operation reads.
    pub(crate) fn moment(&self) -> Moment<'_> {
        let mut changes = self.changes();
        {
            let current = self
                .current
                .read()
                .unwrap_or_else(|error| error.into_inner());
            if current.0 == Some(changes) && !current.1.full.load(Ordering::Relaxed) {
                return self.moment_of(&current);
            }
        }
        // Read outside the lock, one by one, so again when anything changed meanwhile, since they
        // could be of two datafiles.
        let entries = loop {
            let entries: Vec<(String, Arc<Value>)> = self
                .keys()
                .into_iter()
                .filter_map(|key| {
                    let node = self.api.get_entry(SECTION, &key)?;
                    node.is_object().then_some((key, node))
                })
                .collect();
            let now = self.changes();
            if now == changes {
                break entries;
            }
            changes = now;
        };
        let mut current = self
            .current
            .write()
            .unwrap_or_else(|error| error.into_inner());
        // Another thread may have compared at a later count, whose schemas these must not replace.
        if current.0 < Some(changes) {
            let before = &current.1.schemas;
            let known = |key: &str, node: &Arc<Value>| {
                before
                    .get(key)
                    .filter(|schema| Arc::ptr_eq(&schema.node, node))
            };
            let same = before.len() == entries.len()
                && entries.iter().all(|(key, node)| known(key, node).is_some());
            if !same {
                let schemas = entries
                    .into_iter()
                    .map(|(key, node)| {
                        let schema = known(&key, &node)
                            .map_or_else(|| Schema::of(node, Arc::default()), Schema::anew);
                        (key, schema)
                    })
                    .collect();
                current.1 = Edition::new(current.1.number + 1, &self.api, schemas);
            }
            current.0 = Some(changes);
        }
        if current.1.full.load(Ordering::Relaxed) {
            current.1 = current.1.again();
        }
        self.moment_of(&current)
    }

    fn moment_of(&self, current: &(Option<u64>, Arc<Edition>)) -> Moment<'_> {
        Moment {
            store: self,
            count: current.0.unwrap_or_default(),
            edition: Arc::clone(&current.1),
        }
    }

    pub(crate) fn has(&self, key: &str) -> bool {
        self.edition().entry(key).is_some()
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

    /// A schema's hash with a digest of what its rules read answers in the context, merged over
    /// the instance's, so a change to an attribute nothing reads changes nothing, and no context is
    /// held in clear. It is worked out again only after a context, sticky or datafile change.
    pub(crate) fn contextual_version(
        &self,
        now: &Moment<'_>,
        key: &str,
        hash: &str,
        context: Option<&Context>,
    ) -> String {
        let mut stamp = format!("{hash} {}", now.count);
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
        let edition = &*now.edition;
        let Some(entry) = edition.node(key) else {
            return hash.to_string();
        };
        let reads = views::outside_reads_of(&entry, edition);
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
        if now.still().is_none() {
            return made;
        }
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
    pub node: Arc<Value>,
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

/// A path's steps with `*` for each key an open object does not list, as the paths of what rules
/// read name one. A path the schema does not describe is as it was.
pub(crate) fn with_open_keys(edition: &Edition, root: Option<&Value>, steps: &[Step]) -> Vec<Step> {
    let mut general = steps.to_vec();
    if let Some(found) = root.and_then(|root| locate(edition, root, steps, None, None)) {
        for (step, part) in general.iter_mut().zip(&found.mpath) {
            if part == "*" && matches!(step, Step::Key(_)) {
                *step = Step::Values;
            }
        }
    }
    general
}

/// Follows a path from a node, through references, properties, array items and the values an
/// open object allows. It stops at oneOf, and gives None for a path the schema does not describe.
/// In a view, each node on the way, and each schema it references, has its matching mutations
/// applied for the value there.
pub(crate) fn locate<'r, 'w>(
    edition: &Edition,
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
            || engine::annotation_of(&node, "readOnly", edition, &mut Vec::new())
                == Some(Value::Bool(true))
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
                .then(|| variants::variant_for(&resolved, value, edition))
                .flatten();
            if let (Some(chosen), Step::Key(name)) = (&variant, step) {
                if !has_field(chosen, name) {
                    // In a view, a field of a variant the value does not say it is does not apply.
                    if let Some(other) = variants::variant_with(&resolved, name, edition)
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
                    .then(|| derived::nullable_of(&resolved, edition))
                    .flatten()
                    .map(|branch| edition.shared(branch))
            });
            if let Some(inner) = inner {
                resolved = adjusted(&Followed::Shared(inner), value);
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
            let target = engine::reference_of(&resolved, edition)?;
            resolved = adjusted(&Followed::Shared(target), value);
        }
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
                    edition.inside(&resolved, |node| values::map(node, "properties")?.get(name))
                {
                    node = property;
                    // A view that starts at a field has no input for what is around it, so only what is
                    // inside it can say the field does not apply, and it is judged rather than let through.
                    excluded =
                        excluded || (engine::is_excluded(&node) && (walk.is_none() || in_view));
                    mpath.push(name.clone());
                } else if values::child(&resolved, "additionalProperties")
                    .is_some_and(Value::is_object)
                {
                    node = edition.inside(&resolved, |node| {
                        values::child(node, "additionalProperties")
                    })?;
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
                node = edition.inside(&resolved, |node| {
                    values::child(node, "additionalProperties")
                        .filter(|additional| additional.is_object())
                })?;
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
                node = edition
                    .inside(&resolved, |node| values::child(node, "items"))
                    .unwrap_or_else(|| Followed::Shared(Arc::new(json!({ "type": "string" }))));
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
        node: edition.shared(node),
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
