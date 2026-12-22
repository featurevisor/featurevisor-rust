//! A schema's handle, or a field's.

use crate::checks::{CheckAnswer, CheckFn, CheckInfo, LookupFn, OptionSource};
use crate::dependents::{canonical_read, dependents_of, place_dependent, Dependents};
use crate::derived::{self, FieldConstraints, SchemaOption};
use crate::engine::{self, Followed, Matcher, Position, Run, Validator};
use crate::form_data;
use crate::issues::{ParseError, Read, SchemaError, SchemaIssue, SchemaResult};
use crate::keywords::Reader;
use crate::messages::{self, Lookup, MessageInfo, Scope, Sources};
use crate::paths::{self, PathPart, PathTree, Step, MAX_PATH_STEPS};
use crate::reading::Reading;
use crate::store::{self, Edition, Moment, Ready, Store, Walk};
use crate::values;
use crate::views::{self, Adjust, SchemaProgress};
use crate::{CheckError, Core, HandleOptions};
use featurevisor::{Context, EvaluationReason, PackageAnswer};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use std::any::Any;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Bound;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, OnceLock};

/// How many field handles a handle keeps.
const HANDLES_LIMIT: usize = 1024;

/// How many answers of its mutations a view keeps.
const ADJUSTED_LIMIT: usize = 1000;

/// How often defaults are read again under what they gave. Two that depend on each other never settle.
const MAX_STARTING_ROUNDS: usize = 10;

struct View {
    /// Shared with what reads them, so no handle of the view copies the whole input.
    values: Arc<Value>,
    context: Context,
    start: usize,
    /// What every handle of the view shares, until the datafile or the context changes.
    shared: Mutex<ViewShared>,
}

/// A value of a view that a node's mutations are matched against.
#[derive(PartialEq, Eq, Hash)]
enum Matched {
    /// The view's values as they were given.
    Given,
    /// The same as the rules read them.
    Read,
    /// Any other, by a fingerprint of what it holds.
    Other(u128),
}

/// The rules a node came to, where that is not the node, and which of its mutations matched.
type Answered = (Option<Arc<Value>>, String);

#[derive(Default)]
struct ViewShared {
    changes: u64,
    /// The values as the rules read them, once a handle has asked.
    read: Option<Arc<Value>>,
    judged: Option<Arc<Judged>>,
    /// What each node's matching mutations gave for each value, by a fingerprint of the node, since
    /// every field walks from the schema's root.
    adjusted: HashMap<(u128, Matched), Answered>,
}

/// What validating the fields of a view needs of its own values, worked out once while each field
/// is validated with the value the view holds for it, as a form's are, and kept for the context the
/// rules were answered with.
struct Judged {
    context: Context,
    /// The view's values as validating reads them.
    values: Arc<Value>,
    /// Where the issue entries report in them, once a field has asked.
    entries: OnceLock<PathTree>,
}

#[derive(Clone)]
enum CheckKind {
    Refine(CheckFn),
    Lookup(LookupFn),
}

struct Check {
    key: String,
    /// The path as the refinement or source wrote it.
    written: String,
    message: Option<String>,
    kind: CheckKind,
    steps: Vec<Step>,
    reads: Vec<Vec<Step>>,
}

/// The field a check or an option source is for, and what it says it reads.
struct CheckPath {
    target: String,
    steps: Vec<Step>,
    reads: Vec<Vec<Step>>,
}

/// Where a field sits, and how its value is read there.
#[derive(Clone)]
struct Located {
    validate: Validator,
    // Shared, since only checks in code read it, and copying a schema on every
    // validation cost more than validating it.
    node: Arc<Value>,
    lookup: Lookup,
    required: bool,
    dependent_on: Option<String>,
    /// The view's values and the path in them to the object the field sits in.
    around: Option<(Arc<Value>, Vec<Step>)>,
    /// Whether the field, or one it sits in, is excluded, so nothing about it is judged.
    excluded: bool,
    /// The value as the rules read it, none for a field that is not there.
    value: Option<Arc<Value>>,
    /// The whole input as the rules read it, in a view from the schema's root, or the value.
    input: Option<Arc<Value>>,
    /// For a field of a view, the view's whole input, whose objects' entries about the field it runs.
    whole: Option<Whole>,
}

/// A view's whole input, with a field's value in its place, and where the field sits in it.
#[derive(Clone)]
struct Whole {
    validate: Validator,
    value: Arc<Value>,
    lookup: Lookup,
    /// The field's path from the view's root.
    inside: Vec<PathPart>,
    /// What is kept of the view's values, where the field's value is the one the view holds.
    judged: Option<Arc<Judged>>,
}

/// What a handle describes: its node, in a view resolved, and where its field stands.
#[derive(Clone)]
struct Described {
    node: Arc<Value>,
    required: bool,
    excluded: bool,
    /// Whether an object it sits in is read only.
    read_only: bool,
    /// The field's value in a view, as the rules read it.
    value: Option<Arc<Value>>,
}

/// Where a field's handle sits outside a view, with the edition it was located in.
type FieldCache = Option<(u64, Located)>;

#[derive(Default)]
struct Memo {
    changes: u64,
    described: Option<Option<Described>>,
    made: HashMap<&'static str, Arc<dyn Any + Send + Sync>>,
}

struct HandleInner {
    core: Arc<Core>,
    key: String,
    options: Arc<HandleOptions>,
    form: Arc<HashMap<String, HashMap<String, messages::Message>>>,
    steps: Vec<Step>,
    path: OnceLock<String>,
    view: Option<Arc<View>>,
    handles: Mutex<HashMap<String, SchemaHandle>>,
    compiled: Mutex<FieldCache>,
    memo: Mutex<Memo>,
    /// The paths of the checks in `options`, read when first needed.
    check_paths: OnceLock<Vec<CheckPath>>,
}

/// A schema's handle, or a field's. Everything it does reads the current
/// datafile when it is used, so one handle stays right for the life of an
/// application. Handles are cheap to clone and safe to share between threads.
#[derive(Clone)]
pub struct SchemaHandle {
    inner: Arc<HandleInner>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// A copy of a value from the datafile, which every handle shares, for a form to change.
fn copied(value: &Value) -> Value {
    value.clone()
}

impl SchemaHandle {
    pub(crate) fn new(core: Arc<Core>, key: &str, options: Arc<HandleOptions>) -> Self {
        let form = Arc::new(messages::form_messages(&options.messages));
        Self::build(core, key, options, form, Vec::new(), None)
    }

    /// A handle for steps of a schema. `form` is the options' messages worked out, which every
    /// handle of the same options shares, and the path text waits until it is read.
    fn build(
        core: Arc<Core>,
        key: &str,
        options: Arc<HandleOptions>,
        form: Arc<HashMap<String, HashMap<String, messages::Message>>>,
        steps: Vec<Step>,
        view: Option<Arc<View>>,
    ) -> Self {
        let path = OnceLock::new();
        Self {
            inner: Arc::new(HandleInner {
                core,
                key: key.to_string(),
                options,
                form,
                steps,
                path,
                view,
                check_paths: OnceLock::new(),
                handles: Mutex::new(HashMap::new()),
                compiled: Mutex::new(None),
                memo: Mutex::default(),
            }),
        }
    }

    fn store(&self) -> &Arc<Store> {
        &self.inner.core.store
    }

    /// The schema's key, such as `signUp`.
    pub fn key(&self) -> &str {
        &self.inner.key
    }

    /// The field's path in its schema, such as `address.city` or `items[].name`, or empty for the schema.
    pub fn path(&self) -> &str {
        self.inner
            .path
            .get_or_init(|| paths::format(&self.inner.steps))
    }

    /// Its own key in the object it sits in, such as `city`, or empty for the schema itself.
    pub fn name(&self) -> String {
        self.inner.steps.last().map(Step::part).unwrap_or_default()
    }

    /// Validates a value. Checks in code run in order, after the rules.
    /// A context given is merged over the instance's. `value` on the result gives the
    /// value as the rules read it.
    pub fn validate(&self, value: &Value, context: Option<&Context>) -> SchemaResult {
        // The rules answer in the schema's evaluation, which modules see through every
        // phase, and checks in code run after it.
        let store = self.store();
        let now = store.moment();
        let edition = &*now.edition;
        let (rule_issues, located, sources, judged) = self.answered(value, context, &now);
        let checks = if located.is_some() {
            self.checks()
        } else {
            Vec::new()
        };
        // The value as the rules read it, which is only built for one that passes.
        let Some(located) = located.filter(|_| !checks.is_empty()) else {
            return SchemaResult::new(rule_issues, judged);
        };
        let sources = &sources;
        // After the evaluation, so wording a check's issue matches no conditions.
        let matcher: Matcher<'_> = &|_, _| false;
        // In a view from the root, a field's checks see the whole input with the value in its place,
        // as they would validating the schema, and the issues of the fields they read hold them back.
        let whole = self.is_root_view();
        let check_input = located.input.as_deref().unwrap_or(value).clone();
        // Judging the whole input again is only for a check that reads other fields.
        let read_issues = if whole && checks.iter().any(|check| !check.reads.is_empty()) {
            self.root_rule_issues(edition, &check_input, context)
        } else {
            rule_issues.clone()
        };
        let info = CheckInfo {
            input: check_input,
            context: sources.info.context().clone(),
        };
        let mut issues = rule_issues.clone();
        let checked = located.value.clone();
        // Where the rules report, so each target is looked up rather than compared with every issue.
        let mut refused = PathTree::default();
        for issue in &rule_issues {
            refused.add(&issue.path);
        }
        // The field as the value's mutations leave it names a check's issue, so one a mutation
        // adds has its title, and a view's mutations read the context its validation had.
        let merged = self.context_for(context);
        store.read(&self.inner.key, Some(&merged), |_, matcher_of_rules, _| {
            let adjust = views::adjuster(edition, matcher_of_rules);
            // The places a check failed, where the checks after it are not asked.
            let mut failed: HashSet<Vec<PathPart>> = HashSet::new();
            let walk = Walk {
                value: checked.as_deref(),
                start: 0,
                adjust: &adjust,
                open: false,
            };
            for check in &checks {
                // A check sees what the rules do, so none runs for a field that is excluded or blank.
                // An issue in a field the check reads holds back every target, so it is looked for once.
                if reads_blocked(check, &read_issues) {
                    continue;
                }
                let targets = match (&checked, located.excluded) {
                    (Some(checked), false) => expand(checked, &check.steps, Vec::new()),
                    _ => Vec::new(),
                };
                for (target_path, target) in targets {
                    if refused.reaches(&target_path) || failed.contains(&target_path) {
                        continue;
                    }
                    // A check runs only for a field the value's rules have now, so none runs in a
                    // variant the context does not offer, as none runs behind a rule issue.
                    if !target_path.is_empty() {
                        let applies = store::locate(
                            edition,
                            &located.node,
                            &paths::steps_of(&target_path),
                            Some((&located.lookup.mpath, &located.lookup.scopes)),
                            Some(&walk),
                        )
                        .is_some_and(|field| !field.excluded);
                        if !applies {
                            continue;
                        }
                    }
                    let answer = catch_unwind(AssertUnwindSafe(|| match &check.kind {
                        CheckKind::Refine(refine) => refine(target, &info),
                        CheckKind::Lookup(lookup) => lookup(target, &info).map(|found| {
                            if found.is_some() {
                                CheckAnswer::Pass
                            } else {
                                CheckAnswer::Fail
                            }
                        }),
                    }));
                    let (code, given) = match answer {
                        Ok(Ok(CheckAnswer::Pass)) => (None, None),
                        Ok(Ok(CheckAnswer::Fail)) => (
                            Some(match check.kind {
                                CheckKind::Refine(_) => "refine",
                                CheckKind::Lookup(_) => "enum",
                            }),
                            None,
                        ),
                        Ok(Ok(CheckAnswer::FailWith(params))) => (
                            Some(match check.kind {
                                CheckKind::Refine(_) => "refine",
                                CheckKind::Lookup(_) => "enum",
                            }),
                            Some(params),
                        ),
                        // A check that fails or panics fails closed, and says why once per datafile.
                        Ok(Err(error)) => {
                            store.fail(
                                &self.inner.key,
                                store::Failure::Check {
                                    check: check.key.clone(),
                                    path: check.written.clone(),
                                    error: error.to_string(),
                                },
                            );
                            (Some("refineError"), None)
                        }
                        Err(panic) => {
                            let error = panic
                                .downcast_ref::<&str>()
                                .map(|text| text.to_string())
                                .or_else(|| panic.downcast_ref::<String>().cloned())
                                .unwrap_or_else(|| "the check panicked".to_string());
                            store.fail(
                                &self.inner.key,
                                store::Failure::Check {
                                    check: check.key.clone(),
                                    path: check.written.clone(),
                                    error,
                                },
                            );
                            (Some("refineError"), None)
                        }
                    };
                    if let Some(code) = code {
                        failed.insert(target_path.clone());
                        let reporting = Run::new(
                            &self.inner.key,
                            sources,
                            self.inner.core.translate.as_ref(),
                            store,
                            edition,
                            matcher,
                        );
                        issues.extend(self.report_check(
                            reporting,
                            &located,
                            code,
                            check,
                            target_path,
                            given,
                            &adjust,
                        ));
                    }
                }
            }
        });
        SchemaResult::new(issues, judged)
    }

    /// Validates the value against the schema's rules in the schema's evaluation, as an
    /// answer, so modules see it through every phase and observers count it, and keeps
    /// what comes back: `valid` drops the rules' issues, and an evaluation that failed, or
    /// `invalid` with no issue to show, fails the value closed with one `refineError` at
    /// the root, since no value can be shown to meet rules that could not be read. The
    /// schema resolves once, and its hash comes from what resolved. What it judged is the
    /// value as the rules read it, which is what a valid one answers with.
    fn answered(
        &self,
        value: &Value,
        given: Option<&Context>,
        now: &Moment<'_>,
    ) -> (Vec<SchemaIssue>, Option<Located>, Sources, Read) {
        let store = self.store();
        let edition = &*now.edition;
        let merged = self.context_for(given);
        let mut ran = None;
        let evaluation = store.evaluate(
            &self.inner.key,
            Some(&merged),
            |context, matcher, reader, failed| {
                let ready = edition.ready(&self.inner.key);
                let sources = self.sources(context);
                let adjust = views::adjuster(edition, matcher);
                let reads_input = ready.as_ref().is_some_and(|ready| ready.shape.reads_input);
                let reading = reads_input.then(|| Reading::new(edition, &adjust));
                let mut run = Run::new(
                    &self.inner.key,
                    &sources,
                    self.inner.core.translate.as_ref(),
                    store,
                    edition,
                    matcher,
                );
                // A condition that failed fails the value closed, so nothing words the rest.
                run.halted = failed;
                run.reader = reader;
                run.reading = reading.as_ref();
                run.kept = self.inner.view.as_ref().and_then(|_| now.still());
                let (located, judged) = self.apply_rules(value, &mut run, ready.as_ref());
                if failed() {
                    ran = Some((Vec::new(), None, sources, Read::Absent));
                    return PackageAnswer::new("invalid");
                }
                // `apply_rules` has translated, last, once mutations named their issues.
                let answer = match &ready {
                    // A valid answer is the same every time, so it is shared.
                    Some(ready) if !run.failed => {
                        PackageAnswer::new("valid").with_details(Arc::clone(ready.valid))
                    }
                    _ => validation_answer(&run, ready.as_ref().map(|ready| &**ready.node)),
                };
                let issues = run.issues;
                ran = Some((issues, located, sources, judged));
                answer
            },
        );
        let (mut issues, mut located, sources, mut judged) =
            ran.unwrap_or_else(|| (Vec::new(), None, self.sources(&merged), Read::Absent));
        match &evaluation.reason {
            EvaluationReason::Package(reason) if reason == "valid" => issues.clear(),
            reason if *reason == EvaluationReason::Error || issues.is_empty() => {
                located = None;
                judged = Read::Absent;
                let mut run = Run::new(
                    &self.inner.key,
                    &sources,
                    self.inner.core.translate.as_ref(),
                    store,
                    edition,
                    &|_, _| false,
                );
                engine::report(&mut run, &Position::root(), "refineError", Map::new(), None);
                engine::translate(&mut run, 0);
                issues = run.issues;
            }
            _ => {}
        }
        (issues, located, sources, judged)
    }

    /// The context a call evaluates with: a view's, with one given to the call merged over it.
    fn context_for(&self, given: Option<&Context>) -> Context {
        let mut merged = self
            .inner
            .view
            .as_ref()
            .map(|view| view.context.clone())
            .unwrap_or_default();
        merged.extend(given.cloned().unwrap_or_default());
        merged
    }

    /// Where messages come from, with the evaluation's context for a translator.
    fn sources(&self, context: &Context) -> Sources {
        let context = context.clone();
        Sources {
            form: Arc::clone(&self.inner.form),
            app: Arc::clone(&self.inner.core.messages),
            info: MessageInfo::new(move || context.clone()),
        }
    }

    /// Whether a value passes.
    pub fn is_valid(&self, value: &Value, context: Option<&Context>) -> bool {
        self.validate(value, context).is_valid()
    }

    /// The value as the type asked for, when it passes its schema: the value as the rules read it.
    pub fn parse<T: DeserializeOwned>(
        &self,
        value: &Value,
        context: Option<&Context>,
    ) -> Result<T, ParseError> {
        let result = self.validate(value, context);
        if result.is_valid() {
            return T::deserialize(result.value(value).unwrap_or(&Value::Null))
                .map_err(ParseError::Deserialize);
        }
        Err(ParseError::from(SchemaError {
            schema: self.inner.key.clone(),
            issues: result.issues,
        }))
    }

    /// The handle for a field at a path, such as `address.city`, `items[].name` or `labels.*`.
    pub fn field(&self, path: &str) -> SchemaHandle {
        self.handle(path.to_string(), || paths::parse(path))
    }

    /// The handle for one of an object's fields by its key, the same handle `field`
    /// gives when the key reads as itself, and its own for a key such as `a.b`,
    /// `*` or `2024`, which a path would read otherwise.
    fn child(&self, key: &str) -> SchemaHandle {
        let plain = !key.is_empty()
            && key != "*"
            && paths::index_of(key).is_none()
            && !key.contains(['.', '[', ']']);
        if plain {
            return self.field(key);
        }
        self.handle(format!("\u{0}{key}"), || vec![Step::Key(key.to_string())])
    }

    /// The same handle with an input, such as the values a form has so far: its
    /// members describe the rules with every mutation whose conditions match that
    /// input, and the context, applied at every depth.
    pub fn with_input(&self, input: &Value, context: Option<&Context>) -> SchemaHandle {
        // A view made from a view keeps its context, under what this one is given.
        let mut merged = self
            .inner
            .view
            .as_ref()
            .map(|view| view.context.clone())
            .unwrap_or_default();
        merged.extend(context.cloned().unwrap_or_default());
        // A field of a view keeps the view's whole input, with this field's value replaced, so the
        // mutations around it still see the rest. One that names no single place starts at itself.
        let placed = self.inner.view.as_ref().and_then(|view| {
            let inside = &self.inner.steps[view.start..];
            inside
                .iter()
                .all(|step| matches!(step, Step::Key(_) | Step::Index(_)))
                .then(|| views::placed(&view.values, inside, input))
                .flatten()
                .map(|values| (values, view.start))
        });
        match placed {
            Some((values, start)) => self.view_at(values, merged, start),
            None => self.view_at(Arc::new(input.clone()), merged, self.inner.steps.len()),
        }
    }

    /// The same handle with values and a context, a view from a step on.
    fn view_at(&self, values: Arc<Value>, context: Context, start: usize) -> SchemaHandle {
        let view = View {
            values,
            context,
            start,
            shared: Mutex::default(),
        };
        Self::build(
            Arc::clone(&self.inner.core),
            &self.inner.key,
            Arc::clone(&self.inner.options),
            Arc::clone(&self.inner.form),
            self.inner.steps.clone(),
            Some(Arc::new(view)),
        )
    }

    /// The node as the datafile holds it, whose every mutation and issue says what its rules read.
    fn written(&self, edition: &Edition) -> Option<Arc<Value>> {
        let root = edition.node(&self.inner.key)?;
        store::locate(edition, &root, &self.inner.steps, None, None).map(|field| field.node)
    }

    /// The fields, relative to this handle, that its mutations' and issues' conditions read.
    pub fn reads(&self) -> Vec<String> {
        let mut own = self.derive("reads", Vec::new(), false, |now, _| {
            views::reads_of(self.written(&now.edition).as_deref(), &now.edition)
        });
        for check in self.check_paths() {
            for steps in &check.reads {
                let read = canonical_read(steps);
                if !own.contains(&read) {
                    own.push(read);
                }
            }
        }
        own
    }

    /// The paths of the checks of the schema's handle, read once per handle.
    fn check_paths(&self) -> &[CheckPath] {
        if !self.inner.steps.is_empty() {
            return &[];
        }
        self.inner.check_paths.get_or_init(|| {
            let options = &self.inner.options;
            options
                .option_sources
                .iter()
                .map(|source| (&source.path, &source.read_paths))
                .chain(
                    options
                        .refine
                        .iter()
                        .map(|refinement| (&refinement.path, &refinement.read_paths)),
                )
                .map(|(path, reads)| {
                    let steps = paths::parse(path);
                    CheckPath {
                        target: paths::format(&steps),
                        steps,
                        reads: reads.iter().map(|read| paths::parse(read)).collect(),
                    }
                })
                .collect()
        })
    }

    /// The hash the build wrote for the schema, which names the rules that answer, or none when
    /// the datafile has no such schema. A field's handle gives its schema's.
    pub fn hash(&self) -> Option<String> {
        let edition = self.store().edition();
        values::string(edition.entry(&self.inner.key)?, "hash").map(str::to_string)
    }

    /// Text that changes whenever the same value could validate otherwise: with the schema's
    /// hash, and with the context or the sticky values when its keywords or conditions read
    /// anything but the value.
    pub fn version(&self) -> String {
        let store = self.store();
        let now = store.moment();
        let entry = now.edition.entry(&self.inner.key);
        let Some(hash) = entry.and_then(|entry| values::string(entry, "hash")) else {
            return store.api.get_revision();
        };
        if !now.edition.follows_context(&self.inner.key) {
            return hash.to_string();
        }
        let context = self.inner.view.as_ref().map(|view| &view.context);
        store.contextual_version(&now, &self.inner.key, hash, context)
    }

    /// The fields, relative to this handle, whose rules read the field at `path`, so a form
    /// validates them again when it changes: where a mutation's or an issue entry's conditions
    /// read it, the fields that mutation changes and the field that entry reports at, matching
    /// now or not. A field told of what is inside it, such as a list whose items may not repeat,
    /// is one of what is inside. A row's path, such as `items.2.room`, gives that row's fields,
    /// `items.2.price`. A change inside a value changes what contains it, and one to a group or a
    /// list changes everything inside it, so what reads around the path and what reads inside it
    /// are dependents too, bar the fields at or inside the path. The fields of checks in code and
    /// option sources come last.
    pub fn dependents(&self, path: &str) -> Vec<String> {
        let own = paths::parse(path);
        // No form holds a field so deep, so a path a request makes up costs nothing.
        if own.len() > paths::MAX_PATH_STEPS {
            return Vec::new();
        }
        let known: Arc<Dependents> = self.derive("dependents", Arc::default(), false, |now, _| {
            Arc::new(dependents_of(
                self.written(&now.edition).as_deref(),
                &now.edition,
            ))
        });
        let now = self.store().moment();
        let general =
            store::with_open_keys(&now.edition, self.written(&now.edition).as_deref(), &own);
        let mut list = named_by(&known.index, &own, &general);
        // What a check in code or an option source reads makes its field one to validate again,
        // named as the check names it. One that reads its own field across rows or keys, such
        // as a unique email, makes the fields of the others dependents. A check can name any
        // one row or key, which a schema's rules cannot, so its paths are compared by step.
        let checks = self.check_paths();
        if checks.is_empty() {
            return list;
        }
        let changed: Vec<Vec<Step>> = list.iter().map(|path| paths::parse(path)).collect();
        let reached: Vec<Vec<Step>> = named_by(&known.reaching, &own, &general)
            .iter()
            .map(|path| paths::parse(path))
            .collect();
        // A check also waits while a field it reads, or its own, is malformed, so what changes
        // the rules there changes its answer.
        let waits_for = |steps: &[Step]| {
            changed
                .iter()
                .any(|field| field.len() >= steps.len() && meets(steps, field))
                || reached.iter().any(|field| meets(steps, field))
        };
        // Asked for every row or key at once, the field of the others is the field itself.
        let others = own
            .iter()
            .any(|step| matches!(step, Step::Items | Step::Values))
            .then(|| canonical_read(&general));
        let mut listed: HashSet<String> = list.iter().cloned().collect();
        for check in checks {
            if listed.contains(&check.target)
                || (check.steps.starts_with(&own) && others.as_ref() != Some(&check.target))
            {
                continue;
            }
            if check
                .reads
                .iter()
                .any(|read| meets(read, &own) || waits_for(read))
                || (check.steps.len() < own.len() && meets(&check.steps, &own))
                || waits_for(&check.steps)
            {
                listed.insert(check.target.clone());
                list.push(check.target.clone());
            }
        }
        list
    }

    /// Every field required now, relative to this handle, under the mutations that match its input
    /// and context, inside the objects and rows the input holds, by dots with each row's index, and
    /// those of them without a value. It describes, and validates nothing. Without an input, the
    /// fields the value itself requires, all missing.
    pub fn progress(&self) -> SchemaProgress {
        self.derive("progress", SchemaProgress::default(), false, |now, _| {
            let edition = &*now.edition;
            let Some(root) = edition.node(&self.inner.key) else {
                return SchemaProgress::default();
            };
            let view = self.inner.view.as_deref();
            self.store().read(
                &self.inner.key,
                view.map(|view| &view.context),
                |_, matcher, reader| {
                    let kept = view.and_then(|_| now.still());
                    let adjust_view =
                        view.map(|view| self.adjust_once(view, edition, kept, matcher));
                    let adjust_plain = views::adjuster(edition, matcher);
                    let adjust: Adjust<'_> = match &adjust_view {
                        Some(adjust) => adjust,
                        None => &adjust_plain,
                    };
                    let values =
                        view.map(|view| self.values_of(view, edition, kept, &root, adjust));
                    let walk = view.map(|view| Walk {
                        value: values.as_deref(),
                        start: view.start,
                        adjust,
                        open: false,
                    });
                    let Some(field) =
                        store::locate(edition, &root, &self.inner.steps, None, walk.as_ref())
                    else {
                        return SchemaProgress::default();
                    };
                    let empty = if view.is_some() {
                        Value::Null
                    } else {
                        Value::Object(Map::new())
                    };
                    let value = field.value.unwrap_or(&empty);
                    views::progress_of(&field.node, value, adjust, edition, reader)
                },
            )
        })
    }

    /// Whether the field does not apply now, itself or with one it sits in: not judged, and not sent.
    pub fn excluded(&self) -> bool {
        self.derive("excluded", false, true, |_, described| {
            described.is_some_and(|described| described.excluded)
        })
    }

    /// In a view, its input as the rules read it: without what is excluded or blank, with text
    /// trimmed where rules say, and for a field its part of that, or none for one that is not there.
    pub fn payload(&self) -> Option<Value> {
        self.derive("payload", None, true, |_, described| {
            described.and_then(|described| described.value.as_deref().cloned())
        })
    }

    /// The values a form starts with: what a saved record holds, then each field's `default` for
    /// the keys it lacks. A default can follow what another field starts with, as its mutation
    /// says, so they are read again under the values they gave until they give the same. A record
    /// saved as null starts from the defaults, as no record does. A context given is merged over
    /// the instance's.
    pub fn starting_values(&self, saved: Option<&Value>, context: Option<&Context>) -> Value {
        // Nothing says which of a record's keys are the schema's before a datafile has it.
        if !self.store().has(&self.inner.key) {
            return Value::Object(Map::new());
        }
        let saved = saved.filter(|saved| !saved.is_null());
        let above: Vec<String> = if self.path().is_empty() {
            vec![self.inner.key.clone()]
        } else {
            Vec::new()
        };
        let start = |values: Option<&Value>| {
            self.with_input(values.unwrap_or(&Value::Null), context)
                .start(saved, &above, false, false)
        };
        let mut values = start(saved);
        for _ in 1..MAX_STARTING_ROUNDS {
            let next = start(values.as_ref());
            let same = match (&next, &values) {
                (Some(next), Some(values)) => crate::values::same(next, values),
                (None, None) => true,
                _ => false,
            };
            if same {
                break;
            }
            values = next;
        }
        values.unwrap_or_else(|| {
            if self.render_as() == Some("object") {
                Value::Object(Map::new())
            } else {
                Value::Null
            }
        })
    }

    /// What this field starts with, from its saved value or its default, or none for neither.
    /// `above` holds the schemas it sits in, by key. One that comes back to itself, such as a tree,
    /// starts one level deep where nothing is saved, with what a default `written` in it holds left
    /// as it is, and goes no deeper than validating does where it is saved.
    fn start(
        &self,
        saved: Option<&Value>,
        above: &[String],
        written: bool,
        optional: bool,
    ) -> Option<Value> {
        // A record as deep as validating allows must not need more stack than a small thread has.
        values::deeper(|| self.start_here(saved, above, written, optional))
    }

    fn start_here(
        &self,
        saved: Option<&Value>,
        above: &[String],
        written: bool,
        optional: bool,
    ) -> Option<Value> {
        let references = self.derive("references", Vec::new(), true, |now, described| {
            described
                .map(|described| views::references_of(&described.node, &now.edition))
                .unwrap_or_default()
        });
        if (written || saved.is_none()) && references.iter().any(|key| above.contains(key)) {
            return saved.cloned();
        }
        if above.len() >= engine::MAX_REFERENCE_DEPTH {
            return saved.cloned();
        }
        let mut above = above.to_vec();
        above.extend(references);
        let given: Option<Value> = match saved {
            Some(saved) => Some(saved.clone()),
            None => self.annotations().get("default").map(copied),
        };
        let written = written || saved.is_none();
        // Saved as nothing, which a form shows as an empty input, and never as the default.
        if given.as_ref().is_some_and(Value::is_null) {
            return None;
        }
        let render_as = self.render_as();
        if let (Some("list"), Some(Value::Array(rows))) = (render_as, &given) {
            return Some(Value::Array(
                rows.iter()
                    .enumerate()
                    .map(|(index, row)| {
                        if row.is_null() {
                            row.clone()
                        } else {
                            self.field(&index.to_string())
                                .start(Some(row), &above, written, false)
                                .unwrap_or(Value::Null)
                        }
                    })
                    .collect(),
            ));
        }
        if render_as != Some("object") || given.as_ref().is_some_and(|given| !given.is_object()) {
            return given;
        }
        let mut found = Map::new();
        let mut keep = |key: &str, value: Option<&Value>, listed: bool| {
            let own = match value {
                Some(value) if value.is_null() => None,
                value => {
                    // An optional object saved with no value, as a form keeps an untouched group,
                    // starts as one nothing was saved for, as validating reads it as absent.
                    let value = value.filter(|saved| {
                        let optional = listed && !self.child(key).constraints().required;
                        !(optional && self.child(key).reads_as_nothing(saved))
                    });
                    // An object nothing was saved for starts only where the object around it requires it.
                    let child = self.child(key);
                    let optional = listed && !child.constraints().required;
                    child.start(value, &above, written, optional)
                }
            };
            if let Some(own) = own {
                found.insert(key.to_string(), own);
            }
        };
        let keys = self.field_keys();
        for key in &keys {
            keep(
                key,
                given.as_ref().and_then(|given| given.get(key.as_str())),
                true,
            );
        }
        // Any other key is one the schema allows, or one it would refuse the whole form for.
        // Somebody added it, so it stays whatever it holds.
        if let Some(given) = &given {
            let open = self.derive("open", false, true, |now, described| {
                derived::allows_other_keys(
                    described.map(|described| &*described.node),
                    &now.edition,
                )
            });
            if open {
                for (key, value) in given.as_object().into_iter().flatten() {
                    if !keys.contains(key) {
                        keep(key, Some(value), false);
                    }
                }
            }
        }
        if given.is_some() || (!optional && !found.is_empty()) {
            Some(Value::Object(found))
        } else {
            None
        }
    }

    /// Whether a saved value is an object that holds no value, as an untouched group does: empty, or
    /// with every value blank as reading reads it. An excluded field's value is a value, since it
    /// starts with it for when it applies.
    fn reads_as_nothing(&self, saved: &Value) -> bool {
        let Some(object) = saved.as_object() else {
            return false;
        };
        if object.is_empty() {
            return true;
        }
        let now = self.store().moment();
        if !now.edition.shape(&self.inner.key).reads_input {
            return false;
        }
        let node: Option<Arc<Value>> =
            self.derive_at(&now, "startNode", None, true, |_, described| {
                described.map(|d| Arc::clone(&d.node))
            });
        let Some(node) = node else {
            return false;
        };
        let reading = Reading::keeping_excluded(&now.edition, &views::unchanged);
        reading
            .read(&node, saved)
            .as_object()
            .is_some_and(Map::is_empty)
    }

    /// Reads a raw `application/x-www-form-urlencoded` body, such as a server's request body
    /// as text, as [`from_form_data`](Self::from_form_data) reads its pairs, in the order posted.
    pub fn from_form_body(&self, body: &str, context: Option<&Context>) -> Value {
        self.from_form_data(form_data::parse_body(body), context)
    }

    /// Reads what a browser posts, the names and texts of a form in the order it posted them,
    /// by the types of the fields they name. It reads under the mutations that match in `context`
    /// and in what it read, so the fields a mutation brings are read too.
    pub fn from_form_data<I, K, V>(&self, data: I, context: Option<&Context>) -> Value
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let entries: Vec<(String, String)> = data
            .into_iter()
            .map(|(name, text)| (name.as_ref().to_string(), text.as_ref().to_string()))
            .collect();
        // It starts from no input at its own place, whatever a view holds there, so a body reads the
        // same however it is reached. Around a field of a view, the view's input stays.
        let mut reading = self
            .with_input(&Value::Null, context)
            .read_form(&entries, None);
        // Mutations can bring fields a form posts, such as a variant for business accounts, and the
        // variant a value chooses says how a field several share reads, so it is read again under a
        // view of what it read, until a reading comes back. Readings that go round stop at the first
        // one seen again.
        if !self
            .store()
            .edition()
            .shape(&self.inner.key)
            .holds_mutations
        {
            return reading.value;
        }
        let mut seen = vec![reading.value.to_string()];
        for _ in 1..MAX_STARTING_ROUNDS {
            reading = self
                .with_input(&reading.value, context)
                .read_form(&entries, reading.rows.take());
            let text = reading.value.to_string();
            if seen.contains(&text) {
                break;
            }
            seen.push(text);
        }
        reading.value
    }

    /// What a form posted, read in this handle's view, whose input is the last reading: each name is
    /// found as validating walks to it, under the mutations that match the last reading and the
    /// context, in the variant it chooses. `rows` says where the last reading's rows sit.
    fn read_form(
        &self,
        entries: &[(String, String)],
        rows: Option<form_data::RowPlaces>,
    ) -> form_data::FormReading {
        let now = self.store().moment();
        let edition = &*now.edition;
        let empty = || form_data::FormReading {
            value: Value::Object(Map::new()),
            rows: None,
        };
        let (Some(view), Some(root)) = (self.inner.view.as_deref(), edition.node(&self.inner.key))
        else {
            return empty();
        };
        self.store().read(
            &self.inner.key,
            Some(&view.context),
            |_, matcher, reader| {
                let kept = now.still();
                let adjust = self.adjust_once(view, edition, kept, matcher);
                let values = self.values_of(view, edition, kept, &root, &adjust);
                let walk = Walk {
                    value: Some(&values),
                    start: view.start,
                    adjust: &adjust,
                    open: false,
                };
                let Some(field) =
                    store::locate(edition, &root, &self.inner.steps, None, Some(&walk))
                else {
                    return empty();
                };
                form_data::read_form_data(
                    &field.node,
                    entries,
                    edition,
                    &form_data::FormWalk {
                        value: field.value.cloned(),
                        adjust: &adjust,
                        rows,
                        read: edition.reads_values(&self.inner.key).then_some(reader),
                    },
                )
            },
        )
    }

    /// Its annotations, over those of a schema its field references.
    pub fn annotations(&self) -> Map<String, Value> {
        self.derive("annotations", Map::new(), true, |now, described| {
            let mut own =
                derived::annotations(described.map(|described| &*described.node), &now.edition);
            // `readOnly` on an object reaches every field inside it, as `excluded` does.
            if described.is_some_and(|described| described.read_only)
                && own.get("readOnly") != Some(&Value::Bool(true))
            {
                own.insert("readOnly".into(), Value::Bool(true));
            }
            own
        })
    }

    /// The keys of an object's fields: those its `order` annotation lists, then the rest in key order.
    fn field_keys(&self) -> Vec<String> {
        self.derive("fieldKeys", Vec::new(), true, |now, described| {
            derived::field_keys(described.map(|described| &*described.node), &now.edition)
        })
    }

    /// An object's fields' handles, in its order, or none for any other value.
    pub fn fields(&self) -> Vec<SchemaHandle> {
        self.field_keys()
            .iter()
            .map(|key| self.child(key))
            .collect()
    }

    /// The HTML validation attributes its rules imply, with required from the object it sits in.
    pub fn constraints(&self) -> FieldConstraints {
        self.derive(
            "constraints",
            FieldConstraints::default(),
            true,
            |now, described| {
                derived::constraints(
                    described.map(|described| &*described.node),
                    described.is_some_and(|described| described.required),
                    &now.edition,
                )
            },
        )
    }

    /// An object's fields' constraints by dot path, such as `address.city`.
    pub fn field_constraints(&self) -> BTreeMap<String, FieldConstraints> {
        self.derive(
            "fieldConstraints",
            BTreeMap::new(),
            true,
            |now, described| {
                derived::field_constraints(
                    described.map(|described| &*described.node),
                    self.own_key(),
                    &now.edition,
                )
            },
        )
    }

    /// The schema's key for the handle of the schema itself, whose node is its entry.
    fn own_key(&self) -> Option<&str> {
        self.inner
            .steps
            .is_empty()
            .then_some(self.inner.key.as_str())
    }

    /// The choices the field allows, in the order its rules list them, empty when it lists none.
    pub fn options(&self) -> Vec<SchemaOption> {
        self.derive("options", Vec::new(), true, |now, described| {
            derived::options(described.map(|described| &*described.node), &now.edition)
        })
    }

    /// An object's fields' choices by dot path, for the fields that list some.
    pub fn field_options(&self) -> BTreeMap<String, Vec<SchemaOption>> {
        self.derive("fieldOptions", BTreeMap::new(), true, |now, described| {
            derived::field_options(
                described.map(|described| &*described.node),
                self.own_key(),
                &now.edition,
            )
        })
    }

    /// The schema's own choice for a value.
    pub fn option(&self, value: &Value) -> Option<SchemaOption> {
        self.options()
            .into_iter()
            .find(|option| values::same(&option.value, value))
    }

    /// What the rules say the field renders as, such as `text`, `select` or `date-time`, or None for a oneOf of shapes.
    pub fn render_as(&self) -> Option<&'static str> {
        let kind: Option<String> = self.derive("render_as", None, true, |now, described| {
            derived::render_as(
                described.map(|described| &*described.node),
                &now.edition,
                0,
                &[],
            )
        });
        let kind = kind?;
        crate::RenderAs::ALL
            .iter()
            .copied()
            .find(|known| *known == kind)
    }

    /// Whether an option source suggests choices for this field.
    pub fn can_search(&self) -> bool {
        self.source(|source| source.search.is_some()).is_some()
    }

    /// Suggestions from the field's option source for a query, none without a source that searches.
    pub fn search(
        &self,
        query: &str,
        context: Option<&Context>,
    ) -> Result<Vec<SchemaOption>, CheckError> {
        let Some(search) = self
            .source(|source| source.search.is_some())
            .and_then(|source| source.search.clone())
        else {
            return Ok(Vec::new());
        };
        search(query, &self.check_info(context))
    }

    /// The choice for a value: the schema's own, or else the one the field's option source finds.
    pub fn lookup(
        &self,
        value: &Value,
        context: Option<&Context>,
    ) -> Result<Option<SchemaOption>, CheckError> {
        if let Some(own) = self.option(value) {
            return Ok(Some(own));
        }
        let Some(lookup) = self
            .source(|source| source.lookup.is_some())
            .and_then(|source| source.lookup.clone())
        else {
            return Ok(None);
        };
        Ok(lookup(value, &self.check_info(context))?
            .map(|fields| SchemaOption::from_entry(value.clone(), Some(&fields))))
    }

    /// Calls back when the datafile changes this handle's schema, until the returned function is called.
    pub fn subscribe(
        &self,
        listener: impl Fn() + Send + Sync + 'static,
    ) -> featurevisor::Unsubscribe {
        // Held by the listener until it is stopped or the instance closes, so a handle made only to
        // subscribe still hears.
        let handle = self.clone();
        let version = Mutex::new(self.version());
        self.inner.core.listen(Box::new(move || {
            let current = handle.version();
            let mut seen = lock(&version);
            if *seen != current {
                *seen = current;
                drop(seen);
                listener();
            }
        }))
    }

    /// Runs the body with the sources and matcher of a read of the schema, so modules'
    /// `before_evaluation` sees it and its conditions read the context they leave, for
    /// what answers nothing on its own. A view's context comes first, with one given to
    /// the call merged over it.
    fn read<T>(
        &self,
        given: Option<&Context>,
        body: impl FnOnce(&Sources, Matcher<'_>, Reader<'_>) -> T,
    ) -> T {
        self.store().read(
            &self.inner.key,
            Some(&self.context_for(given)),
            |context, matcher, reader| body(&self.sources(context), matcher, reader),
        )
    }

    fn check_info(&self, context: Option<&Context>) -> CheckInfo {
        let now = self.store().moment();
        let edition = &*now.edition;
        let view = self.inner.view.as_deref();
        let root = edition.node(&self.inner.key);
        self.read(context, |sources, matcher, _| {
            // A context of this call's own reads the input for this call alone.
            let input = match (view, &root) {
                (Some(view), Some(root)) => {
                    let adjust = views::adjuster(edition, matcher);
                    if context.is_some() {
                        self.read_values(view, edition, root, &adjust)
                            .as_ref()
                            .clone()
                    } else {
                        self.values_of(view, edition, now.still(), root, &adjust)
                            .as_ref()
                            .clone()
                    }
                }
                _ => Value::Null,
            };
            CheckInfo {
                input,
                context: sources.info.context().clone(),
            }
        })
    }

    /// An adjuster that asks once for each node and value of the view. Every field of a form walks
    /// from the schema's root, so without it each would match all of the root's mutations again.
    fn adjust_once<'a>(
        &'a self,
        view: &'a View,
        edition: &'a Edition,
        kept: Option<u64>,
        matcher: Matcher<'a>,
    ) -> impl for<'n> Fn(&'n Value, Option<&Value>) -> views::Adjusted<'n> + 'a {
        let adjust = views::adjuster(edition, matcher);
        move |node, value| {
            if !crate::mutations::has_mutations(node) {
                return views::unchanged(node, None);
            }
            let value = value.unwrap_or(&Value::Null);
            // The whole input, as given or as read, is known by where it is, so it is not hashed.
            let at = if std::ptr::eq(value, &*view.values) {
                Matched::Given
            } else if Self::shared_of(view, kept, |shared| {
                shared
                    .read
                    .as_ref()
                    .is_some_and(|read| std::ptr::eq(value, &**read))
            }) {
                Matched::Read
            } else {
                Matched::Other(values::fingerprint(value))
            };
            let print = edition
                .kept(node)
                .map_or_else(|| values::fingerprint(node), |kept| kept.print);
            let key = (print, at);
            let known = Self::shared_of(view, kept, |shared| shared.adjusted.get(&key).cloned());
            let (changed, id) = known.unwrap_or_else(|| {
                let found = adjust(node, Some(value));
                let found = (found.rules.changed(), found.id);
                Self::shared_of(view, kept, |shared| {
                    // A view that is asked about many values keeps no more than this many answers.
                    if shared.adjusted.len() >= ADJUSTED_LIMIT {
                        shared.adjusted.clear();
                    }
                    shared.adjusted.insert(key, found.clone());
                });
                found
            });
            views::Adjusted {
                rules: changed.map_or(Followed::Own(node), Followed::Shared),
                id,
            }
        }
    }

    /// A view's values read as the rules read them, from the handle `with_input` was called on.
    fn read_values(
        &self,
        view: &View,
        edition: &Edition,
        root: &Value,
        adjust: Adjust<'_>,
    ) -> Arc<Value> {
        if !edition.shape(&self.inner.key).reads_input {
            return Arc::clone(&view.values);
        }
        let reading = Reading::new(edition, adjust);
        self.read_view(edition, root, &view.values, view, &reading)
    }

    /// Gives what a view's handles share, made again once the datafile or the context has changed,
    /// for a moment that still is. Otherwise what is given is empty, and nothing of it is kept.
    fn shared_of<T>(view: &View, kept: Option<u64>, body: impl FnOnce(&mut ViewShared) -> T) -> T {
        let Some(changes) = kept else {
            return body(&mut ViewShared::default());
        };
        let mut held = lock(&view.shared);
        if held.changes != changes {
            *held = ViewShared {
                changes,
                ..ViewShared::default()
            };
        }
        body(&mut held)
    }

    /// A view's values as its rules read them, kept for every handle of the view until the
    /// datafile or the context changes.
    fn values_of(
        &self,
        view: &View,
        edition: &Edition,
        kept: Option<u64>,
        root: &Value,
        adjust: Adjust<'_>,
    ) -> Arc<Value> {
        if let Some(read) = Self::shared_of(view, kept, |shared| shared.read.clone()) {
            return read;
        }
        // Read outside the lock, since conditions run the application's modules.
        let read = self.read_values(view, edition, root, adjust);
        Self::shared_of(view, kept, |shared| {
            Arc::clone(shared.read.get_or_insert(read))
        })
    }

    /// What a view keeps of its own values for validating, made again when a module gives another
    /// context. Nothing is kept of an evaluation a condition failed.
    fn judged_of(&self, view: &View, root: &Value, run: &Run<'_>) -> Arc<Judged> {
        let context = run.sources.info.context().clone();
        let kept = Self::shared_of(view, run.kept, |shared| shared.judged.clone());
        if let Some(kept) = kept.filter(|kept| kept.context == context) {
            return kept;
        }
        let values = match run.reading {
            Some(reading) => self.read_view(run.edition, root, &view.values, view, reading),
            None => Arc::clone(&view.values),
        };
        let made = Arc::new(Judged {
            context,
            values,
            entries: OnceLock::new(),
        });
        if !(run.halted)() {
            Self::shared_of(view, run.kept, |shared| {
                shared.judged = Some(Arc::clone(&made));
            });
        }
        made
    }

    fn read_view(
        &self,
        edition: &Edition,
        root: &Value,
        values: &Arc<Value>,
        view: &View,
        reading: &Reading<'_>,
    ) -> Arc<Value> {
        let start = if view.start == 0 {
            Some(Followed::Own(root))
        } else {
            store::locate(edition, root, &self.inner.steps[..view.start], None, None)
                .map(|field| Followed::Shared(field.node))
        };
        match start.map(|start| match reading.read(&start, values) {
            Cow::Owned(read) => Some(read),
            Cow::Borrowed(_) => None,
        }) {
            Some(Some(read)) => Arc::new(read),
            _ => Arc::clone(values),
        }
    }

    /// A value read outside a view: as a field, which can be absent, or as a schema's own value or a list's item.
    fn read_alone(&self, node: &Value, value: &Value, reading: &Reading<'_>) -> Option<Value> {
        match self.inner.steps.last() {
            None | Some(Step::Index(_) | Step::Items) => {
                Some(reading.read(node, value).into_owned())
            }
            Some(_) => {
                let wrapper = serde_json::json!({ "properties": { "field": node } });
                let held = serde_json::json!({ "field": value });
                match reading.read(&wrapper, &held).into_owned() {
                    Value::Object(mut map) => map.remove("field"),
                    _ => None,
                }
            }
        }
    }

    /// For a list's item, the title of the nearest list around it that has one, which an item
    /// without a title of its own takes in its issues.
    fn list_title(
        edition: &Edition,
        root: &Value,
        steps: &[Step],
        start: Option<(&[String], &[Scope])>,
        walk: Option<&Walk<'_>>,
    ) -> Option<String> {
        // Looking through every list around a place costs the square of its path, which a request chooses.
        if steps.len() > MAX_PATH_STEPS {
            return None;
        }
        let mut end = steps.len();
        while end > 0 && matches!(steps[end - 1], Step::Index(_) | Step::Items) {
            end -= 1;
            let list = store::locate(edition, root, &steps[..end], start, walk)?;
            if let Some(title) = engine::title_of(&list.node, edition) {
                return Some(title);
            }
        }
        None
    }

    /// Where this handle's field sits in its schema, or None when the datafile lacks
    /// it. In a view, the fields around it read the view's values, with the value
    /// being validated in the field's place.
    fn locate_field(&self, value: &Value, run: &Run<'_>, ready: &Ready<'_>) -> Option<Located> {
        let edition = run.edition;
        let (root_node, root_validate) = (ready.node, ready.validate);
        let reading = run.reading;
        let Some(view) = &self.inner.view else {
            // A field's node is kept until a schema changes, unless mutations that read the
            // context alone change it with the context.
            let context_mutates = ready.shape.context_mutates;
            let cached = lock(&self.inner.compiled)
                .as_ref()
                .filter(|(number, _)| !context_mutates && *number == edition.number)
                .map(|(_, located)| located.clone());
            let matcher = run.matcher;
            let context_only = |conditions: &Value, readers: &featurevisor::ConditionReader| {
                !views::reads_input_condition(conditions) && matcher(conditions, readers)
            };
            // A handle outside a view walks with the mutations that always apply, and those whose
            // conditions read the context alone, where the schema has any.
            let matcher: Matcher<'_> = if context_mutates {
                &context_only
            } else {
                &views::matches_always
            };
            let adjust = views::adjuster(edition, matcher);
            let mut located = match cached {
                Some(located) => located,
                None => {
                    let walk = (context_mutates || ready.shape.always_changes).then_some(Walk {
                        value: None,
                        start: 0,
                        adjust: &adjust,
                        open: true,
                    });
                    let field = if self.inner.steps.is_empty() && walk.is_none() {
                        None
                    } else {
                        Some(store::locate(
                            edition,
                            root_node,
                            &self.inner.steps,
                            None,
                            walk.as_ref(),
                        )?)
                    };
                    let located = match field {
                        None => Located {
                            validate: Arc::clone(root_validate),
                            node: Arc::clone(root_node),
                            lookup: Lookup::default(),
                            required: false,
                            dependent_on: None,
                            around: None,
                            excluded: false,
                            value: None,
                            input: None,
                            whole: None,
                        },
                        Some(field) => Located {
                            validate: edition.validator(&field.node),
                            node: field.node,
                            lookup: engine::lookup(
                                field.mpath,
                                field.scopes,
                                Self::list_title(
                                    edition,
                                    root_node,
                                    &self.inner.steps,
                                    None,
                                    walk.as_ref(),
                                ),
                                None,
                            ),
                            required: field.required,
                            dependent_on: field.dependent_on,
                            around: None,
                            excluded: field.excluded,
                            value: None,
                            input: None,
                            whole: None,
                        },
                    };
                    if !context_mutates {
                        *lock(&self.inner.compiled) = Some((edition.number, located.clone()));
                    }
                    located
                }
            };
            located.value = match reading {
                Some(reading) => self.read_alone(&located.node, value, reading),
                None => Some(value.clone()),
            }
            .map(Arc::new);
            located.input = located.value.clone();
            return Some(located);
        };
        let inside = &self.inner.steps[view.start..];
        let placed_value = views::placed(&view.values, inside, value);
        // A row far past the end is judged alone, with nothing placed in the input.
        let far = placed_value.is_none();
        let placed_value = placed_value.unwrap_or_else(|| Arc::clone(&view.values));
        let holds_entries = ready.shape.holds_entries;
        // Reading the input and judging its entries cost as much as the whole form, so the fields
        // that hold the view's values share them.
        let kept = (!far
            && Arc::ptr_eq(&placed_value, &view.values)
            && (reading.is_some() || holds_entries))
            .then(|| self.judged_of(view, root_node, run));
        let values = match (&kept, reading) {
            (Some(kept), _) => Arc::clone(&kept.values),
            (None, Some(reading)) => {
                self.read_view(edition, root_node, &placed_value, view, reading)
            }
            (None, None) => placed_value,
        };
        let over = views::adjuster(edition, run.matcher);
        let walk = Walk {
            value: Some(&values),
            start: view.start,
            adjust: &over,
            open: false,
        };
        let field = store::locate(edition, root_node, &self.inner.steps, None, Some(&walk))?;
        // A path that names one place in a view has been read there. Any other is read alone.
        let placed = !far
            && inside
                .iter()
                .all(|step| matches!(step, Step::Key(_) | Step::Index(_)));
        let shared = |found: &Value| {
            if std::ptr::eq(found, &*values) {
                Arc::clone(&values)
            } else {
                Arc::new(found.clone())
            }
        };
        let read = match reading {
            None => Some(Arc::new(value.clone())),
            Some(_) if placed => field.value.map(shared),
            Some(reading) => self.read_alone(&field.node, value, reading).map(Arc::new),
        };
        // The entries of the objects around a field judge the view's whole input, as validating it would.
        let whole = (placed && !inside.is_empty() && holds_entries)
            .then(|| {
                let start = if view.start == 0 {
                    Some((Arc::clone(root_validate), Vec::new(), Vec::new()))
                } else {
                    store::locate(
                        edition,
                        root_node,
                        &self.inner.steps[..view.start],
                        None,
                        None,
                    )
                    .map(|start| (edition.validator(&start.node), start.mpath, start.scopes))
                };
                start.map(|(validate, mpath, scopes)| Whole {
                    validate,
                    value: Arc::clone(&values),
                    lookup: engine::lookup(mpath, scopes, None, None),
                    inside: inside
                        .iter()
                        .map(|step| match step {
                            Step::Index(index) => PathPart::Index(*index),
                            other => PathPart::Key(other.part()),
                        })
                        .collect(),
                    judged: kept.clone(),
                })
            })
            .flatten();
        let list_title = Self::list_title(edition, root_node, &self.inner.steps, None, Some(&walk));
        let around = field.around.map(|end| {
            (
                Arc::clone(&values),
                self.inner.steps[view.start..end].to_vec(),
            )
        });
        Some(Located {
            validate: edition.validator(&field.node),
            node: field.node,
            lookup: engine::lookup(field.mpath, field.scopes, list_title, None),
            // An optional object the input does not hold, or that holds no values once read, asks for
            // none of its fields, as validating the whole input does not.
            required: field.required && !(placed && inside.len() > 1 && around.is_none()),
            dependent_on: field.dependent_on,
            around,
            excluded: field.excluded,
            input: if self.is_root_view() {
                Some(Arc::clone(&values))
            } else {
                read.clone()
            },
            value: read,
            whole,
        })
    }

    /// The issues a field's own node cannot report: those the entries of the objects around it
    /// report about the field, or a field inside it, judged on the view's whole input. Their paths
    /// start at the field, as its own do.
    fn entries_around(&self, whole: &Whole, run: &mut Run<'_>) {
        let at = Position::detached(Vec::new(), whole.lookup.clone(), None);
        // The issues of the entries above a depth in the whole input.
        let judge = |run: &Run<'_>, above: usize| {
            let mut around = Run::new(
                run.schema,
                run.sources,
                run.translate,
                run.store,
                run.edition,
                run.matcher,
            );
            around.halted = run.halted;
            around.reader = run.reader;
            around.reading = run.reading;
            around.entries_above = Some(above);
            (whole.validate)(&whole.value, &mut around, &at);
            around.issues
        };
        // Every field of a form asks for the same input, so where its entries report is found once,
        // and only the fields they report about word them.
        if let Some(judged) = &whole.judged {
            let found;
            let entries = match judged.entries.get() {
                Some(entries) => entries,
                None => {
                    let mut entries = PathTree::default();
                    for issue in judge(run, usize::MAX) {
                        if issue.code == "refine" {
                            entries.add(&issue.path);
                        }
                    }
                    found = entries;
                    if !(run.halted)() {
                        judged.entries.get_or_init(|| found)
                    } else {
                        &found
                    }
                }
            };
            if !entries.reaches(&whole.inside) {
                return;
            }
        }
        for mut issue in judge(run, whole.inside.len()) {
            if issue.code != "refine" || !paths::is_at_or_inside(&issue.path, &whole.inside) {
                continue;
            }
            issue.path = issue.path[whole.inside.len()..].to_vec();
            run.issues.push(issue);
            run.failed = true;
        }
    }

    fn apply_rules(
        &self,
        value: &Value,
        run: &mut Run<'_>,
        ready: Option<&Ready<'_>>,
    ) -> (Option<Located>, Read) {
        // A schema's own handle outside a view validates the value itself, with nothing to locate or copy.
        let own = self.inner.steps.is_empty() && self.inner.view.is_none();
        if let Some(ready) = ready.filter(|ready| own && !ready.shape.always_changes) {
            let (node, validate) = (ready.node, ready.validate);
            let read = run.reading.map(|reading| reading.read(node, value));
            let target: &Value = read.as_deref().unwrap_or(value);
            validate(target, run, &Position::root());
            // Last, once mutations have named their issues.
            engine::translate(run, 0);
            let judged = match (run.reading, &read) {
                (Some(reading), Some(first)) => match reading.settled(node, first) {
                    Cow::Owned(settled) => Read::Changed(settled),
                    Cow::Borrowed(_) => match first {
                        Cow::Owned(first) => Read::Changed(first.clone()),
                        Cow::Borrowed(_) => Read::Given,
                    },
                },
                _ => Read::Given,
            };
            let located = (!self.checks().is_empty()).then(|| Located {
                validate: Arc::clone(validate),
                node: Arc::clone(node),
                lookup: Lookup::default(),
                required: false,
                dependent_on: None,
                around: None,
                excluded: false,
                value: Some(Arc::new(target.clone())),
                input: Some(Arc::new(target.clone())),
                whole: None,
            });
            return (
                located.or_else(|| {
                    // Without checks nothing reads the location, though the caller knows it was found.
                    Some(Located {
                        validate: Arc::clone(validate),
                        node: Arc::clone(node),
                        lookup: Lookup::default(),
                        required: false,
                        dependent_on: None,
                        around: None,
                        excluded: false,
                        value: None,
                        input: None,
                        whole: None,
                    })
                }),
                judged,
            );
        }
        let located = ready.and_then(|ready| self.locate_field(value, run, ready));
        let Some(located) = located else {
            // A field the schema lacks is not a schema the datafile lacks.
            if ready.is_none() {
                self.store().report_missing(&self.inner.key);
            }
            let mut params = Map::new();
            params.insert("schema".into(), Value::from(self.inner.key.as_str()));
            if !self.inner.steps.is_empty() {
                params.insert("field".into(), Value::from(self.path()));
            }
            engine::report(run, &Position::root(), "schemaNotFound", params, None);
            engine::translate(run, 0);
            return (None, Read::Absent);
        };
        if located.excluded {
            // Whatever it holds, what does not apply is not judged.
        } else if located.value.is_none() && !self.inner.steps.is_empty() {
            // A field validated alone, as form libraries' field validators do, is absent, and fails only if required.
            if located.required {
                let mut scopes = located.lookup.scopes.clone();
                engine::own_scopes(
                    Some(&located.node),
                    located.lookup.mpath.len(),
                    run.edition,
                    &mut scopes,
                    &mut Vec::new(),
                );
                let at = Position::detached(
                    Vec::new(),
                    engine::lookup(
                        located.lookup.mpath.clone(),
                        scopes,
                        engine::title_of(&located.node, run.edition),
                        None,
                    ),
                    None,
                );
                let name = self.name();
                engine::report(
                    run,
                    &at,
                    "required",
                    engine::missing_params(&name, located.dependent_on.as_deref()),
                    None,
                );
            }
        } else if let Some(read) = &located.value {
            let around = located
                .around
                .as_ref()
                .and_then(|(values, path)| views::value_at(values, path));
            (located.validate)(
                read,
                run,
                &Position::detached(Vec::new(), located.lookup.clone(), around).with_value_key(
                    // A value of an open object carries its key in its issues, as validating the whole value does.
                    open_key(self.inner.steps.last(), &located.lookup.mpath),
                ),
            );
        }
        if !located.excluded {
            if let Some(whole) = &located.whole {
                self.entries_around(whole, run);
            }
        }
        // Last, once mutations have named their issues.
        engine::translate(run, 0);
        let judged = match (&located.value, run.reading) {
            (None, _) => Read::Absent,
            (Some(read), Some(reading)) => {
                Read::Changed(reading.settled(&located.node, read).into_owned())
            }
            (Some(read), None) => Read::Changed(read.as_ref().clone()),
        };
        (Some(located), judged)
    }

    fn is_root_view(&self) -> bool {
        !self.inner.steps.is_empty() && self.inner.view.as_ref().is_some_and(|view| view.start == 0)
    }

    /// The checks in code this handle runs, its sources' lookups first, then its refinements, its own or a field's share.
    fn checks(&self) -> Vec<Check> {
        if self.inner.options.refine.is_empty() && self.inner.options.option_sources.is_empty() {
            return Vec::new();
        }
        let own = &self.inner.steps;
        let mut result = Vec::new();
        let mut add =
            |key: &str, message: &Option<String>, kind: CheckKind, path: &str, reads: &[String]| {
                let owner = paths::parse(path);
                let reads: Vec<Vec<Step>> = reads.iter().map(|read| paths::parse(read)).collect();
                if own.is_empty() {
                    result.push(Check {
                        key: key.to_string(),
                        written: path.to_string(),
                        message: message.clone(),
                        kind,
                        steps: owner,
                        reads,
                    });
                    return;
                }
                // A field's handle carries the checks at or inside it. One that reads other
                // fields needs the whole input, which only a view from the schema's root holds,
                // unless it reads only inside the field, where the issues it is matched against are.
                let whole = self.is_root_view();
                if owner.len() < own.len() {
                    return;
                }
                if !whole && !reads.iter().all(|read| read.starts_with(own)) {
                    return;
                }
                if !own
                    .iter()
                    .zip(&owner)
                    .all(|(own, step)| step_reaches(step, own))
                {
                    return;
                }
                let steps = owner[own.len()..].to_vec();
                let reads = if whole {
                    reads
                } else {
                    reads
                        .into_iter()
                        .map(|read| read[own.len()..].to_vec())
                        .collect()
                };
                result.push(Check {
                    key: key.to_string(),
                    written: path.to_string(),
                    message: message.clone(),
                    kind,
                    steps,
                    reads,
                });
            };
        for source in &self.inner.options.option_sources {
            if let Some(lookup) = &source.lookup {
                add(
                    &source.key,
                    &source.message,
                    CheckKind::Lookup(Arc::clone(lookup)),
                    &source.path,
                    &source.read_paths,
                );
            }
        }
        for refinement in &self.inner.options.refine {
            add(
                &refinement.key,
                &refinement.message,
                CheckKind::Refine(Arc::clone(&refinement.check)),
                &refinement.path,
                &refinement.read_paths,
            );
        }
        result
    }

    fn root_rule_issues(
        &self,
        edition: &Edition,
        input: &Value,
        given: Option<&Context>,
    ) -> Vec<SchemaIssue> {
        let store = self.store();
        let Some((_, validate)) = edition.resolve(&self.inner.key) else {
            return Vec::new();
        };
        self.read(given, |sources, matcher, reader| {
            let mut run = Run::new(&self.inner.key, sources, None, store, edition, matcher);
            run.reader = reader;
            validate(input, &mut run, &Position::root());
            run.issues
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn report_check(
        &self,
        mut reporting: Run<'_>,
        located: &Located,
        code: &str,
        check: &Check,
        path: Vec<PathPart>,
        given: Option<Map<String, Value>>,
        adjust: Adjust<'_>,
    ) -> Vec<SchemaIssue> {
        let edition = reporting.edition;
        let found = &located.lookup;
        let walk = located.value.as_deref().map(|value| Walk {
            value: Some(value),
            start: 0,
            adjust,
            open: false,
        });
        let steps = paths::steps_of(&path);
        let start = Some((found.mpath.as_slice(), found.scopes.as_slice()));
        let field = store::locate(edition, &located.node, &steps, start, walk.as_ref());
        // An item without a title of its own takes its list's, as the rules' issues do.
        let list_title = Self::list_title(edition, &located.node, &steps, start, walk.as_ref())
            .or_else(|| {
                path.iter()
                    .all(|part| matches!(part, PathPart::Index(_)))
                    .then(|| found.title.clone())
                    .flatten()
            });
        let mut value_key = None;
        let lookup = match field {
            Some(field) => {
                let title = engine::title_of(&field.node, edition).or(list_title);
                value_key = open_key(steps.last().or(self.inner.steps.last()), &field.mpath);
                engine::lookup(field.mpath, field.scopes, title, None)
            }
            None => {
                let mut mpath = found.mpath.clone();
                mpath.extend(path.iter().map(PathPart::to_string));
                engine::lookup(mpath, found.scopes.clone(), None, None)
            }
        };
        let mut params = Map::new();
        // What a check that failed gave for its message, never over `refine` or `title`.
        for (name, value) in given.into_iter().flatten() {
            if name != "refine" && name != "title" {
                params.insert(name, value);
            }
        }
        let name = if matches!(check.kind, CheckKind::Refine(_)) {
            "refine"
        } else {
            "optionSource"
        };
        params.insert(name.into(), Value::from(check.key.as_str()));
        let at = Position::detached(path, lookup, None).with_value_key(value_key);
        let own = if code == "refineError" {
            None
        } else {
            check.message.as_deref()
        };
        engine::report(&mut reporting, &at, code, params, own);
        engine::translate(&mut reporting, 0);
        reporting.issues
    }

    fn source(&self, has: impl Fn(&OptionSource) -> bool) -> Option<&OptionSource> {
        let own = &self.inner.steps;
        self.inner.options.option_sources.iter().find(|source| {
            if !has(source) {
                return false;
            }
            let steps = paths::parse(&source.path);
            let exact = steps.len() == own.len();
            let holder = steps.len() == own.len() + 1 && steps[own.len()] == Step::Items;
            (exact || holder)
                && own
                    .iter()
                    .zip(&steps)
                    .all(|(own, step)| step_reaches(step, own))
        })
    }

    fn handle(&self, id: String, steps: impl FnOnce() -> Vec<Step>) -> SchemaHandle {
        let mut handles = lock(&self.inner.handles);
        // The paths a request names are its own to choose, so no more are kept than a form has fields.
        if handles.len() >= HANDLES_LIMIT && !handles.contains_key(&id) {
            handles.clear();
        }
        handles
            .entry(id)
            .or_insert_with(|| {
                let mut all = self.inner.steps.clone();
                all.extend(steps());
                Self::build(
                    Arc::clone(&self.inner.core),
                    &self.inner.key,
                    Arc::clone(&self.inner.options),
                    Arc::clone(&self.inner.form),
                    all,
                    self.inner.view.clone(),
                )
            })
            .clone()
    }

    /// The node this handle describes, in a view with the matching mutations applied at every
    /// depth, and whether the object it sits in requires it.
    fn describe(&self, now: &Moment<'_>, reads: bool) -> Option<Described> {
        let store = self.store();
        let edition = &*now.edition;
        let root = edition.node(&self.inner.key)?;
        let shape = edition.shape(&self.inner.key);
        let Some(view) = self.inner.view.as_deref() else {
            let described = |matcher: Option<Matcher<'_>>, read: Option<Reader<'_>>| {
                // The mutations whose conditions read no input, answered with the instance's context,
                // or those that always apply where nothing answers.
                let context_only = |conditions: &Value, readers: &featurevisor::ConditionReader| {
                    !views::reads_input_condition(conditions)
                        && matcher.is_some_and(|matcher| matcher(conditions, readers))
                };
                let contextual = matcher.is_some() && shape.context_mutates;
                let matches: Matcher<'_> = if contextual {
                    &context_only
                } else {
                    &views::matches_always
                };
                let adjusting = views::adjuster(edition, matches);
                let walk = (contextual || shape.always_changes).then_some(Walk {
                    value: None,
                    start: 0,
                    adjust: &adjusting,
                    open: true,
                });
                let field = store::locate(edition, &root, &self.inner.steps, None, walk.as_ref())?;
                let adjust: Adjust<'_> = match &walk {
                    Some(walk) => walk.adjust,
                    None => &views::unchanged,
                };
                let resolved = (read.is_some() || walk.is_some())
                    .then(|| {
                        views::resolve_tree(
                            &field.node,
                            None,
                            adjust,
                            edition,
                            read,
                            None,
                            true,
                            &[],
                            0,
                        )
                    })
                    .flatten();
                Some(Described {
                    node: resolved.unwrap_or(field.node),
                    required: field.required,
                    excluded: field.excluded,
                    read_only: field.read_only,
                    value: None,
                })
            };
            // What its keywords read, and the mutations that read the context alone, follow the
            // context around it, with no condition that reads the input matched.
            return if reads || shape.context_mutates {
                store.read(&self.inner.key, None, |_, matcher, reader| {
                    described(Some(matcher), reads.then_some(reader))
                })
            } else {
                described(None, None)
            };
        };
        // A view's mutations match in the schema's evaluation, with the view's context.
        store.read(
            &self.inner.key,
            Some(&view.context),
            |_, matcher, reader| {
                let kept = now.still();
                let adjust = self.adjust_once(view, edition, kept, matcher);
                let values = self.values_of(view, edition, kept, &root, &adjust);
                let walk = Walk {
                    value: Some(&values),
                    start: view.start,
                    adjust: &adjust,
                    open: false,
                };
                let field = store::locate(edition, &root, &self.inner.steps, None, Some(&walk))?;
                let around = field
                    .around
                    .and_then(|end| views::value_at(&values, &self.inner.steps[view.start..end]));
                let resolved = views::resolve_tree(
                    &field.node,
                    field.value,
                    &adjust,
                    edition,
                    reads.then_some(reader),
                    around,
                    field.open,
                    &[],
                    0,
                );
                Some(Described {
                    node: resolved.unwrap_or(field.node),
                    required: field.required,
                    excluded: field.excluded,
                    read_only: field.read_only,
                    value: field.value.map(|value| {
                        if std::ptr::eq(value, &*values) {
                            Arc::clone(&values)
                        } else {
                            Arc::new(value.clone())
                        }
                    }),
                })
            },
        )
    }

    /// What a handle says of its schema, kept until the datafile, the context or the scope
    /// changes. `make` gets the node as the view describes it, which is worked out once and only
    /// for what reads it, so `reads`, `dependents` and `progress`, which read the schema as
    /// written, never pay for it.
    fn derive<T: Clone + Send + Sync + 'static>(
        &self,
        kind: &'static str,
        otherwise: T,
        describes: bool,
        make: impl FnOnce(&Moment<'_>, Option<&Described>) -> T,
    ) -> T {
        self.derive_at(&self.store().moment(), kind, otherwise, describes, make)
    }

    fn derive_at<T: Clone + Send + Sync + 'static>(
        &self,
        now: &Moment<'_>,
        kind: &'static str,
        otherwise: T,
        describes: bool,
        make: impl FnOnce(&Moment<'_>, Option<&Described>) -> T,
    ) -> T {
        let edition = &*now.edition;
        if edition.entry(&self.inner.key).is_none() {
            return otherwise;
        }
        // What is kept, of this count alone.
        let memo = || {
            let mut memo = lock(&self.inner.memo);
            if memo.changes != now.count {
                *memo = Memo {
                    changes: now.count,
                    ..Memo::default()
                };
            }
            memo
        };
        let known = {
            let memo = memo();
            if let Some(made) = memo.made.get(kind) {
                if let Some(made) = made.downcast_ref::<T>() {
                    return made.clone();
                }
            }
            memo.described.clone()
        };
        // The memo is not held while the node is worked out, since that runs the application's conditions.
        let described = match known {
            _ if !describes => None,
            Some(described) => described,
            None => {
                let described = self.describe(now, edition.reads_values(&self.inner.key));
                if now.still().is_some() {
                    memo().described = Some(described.clone());
                }
                described
            }
        };
        let made = make(now, described.as_ref());
        if now.still().is_some() {
            memo().made.insert(kind, Arc::new(made.clone()));
        }
        made
    }
}

impl std::fmt::Debug for SchemaHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = formatter.debug_struct("SchemaHandle");
        debug.field("key", &self.inner.key);
        if !self.path().is_empty() {
            debug.field("path", &self.path());
        }
        debug.finish()
    }
}

/// Whether a source's step reaches a handle's: [] every index, * every key.
fn step_reaches(step: &Step, own: &Step) -> bool {
    match step {
        Step::Items => matches!(own, Step::Items | Step::Index(_)),
        Step::Values => matches!(own, Step::Values | Step::Key(_)),
        Step::Key(key) => matches!(own, Step::Key(own) if own == key),
        Step::Index(index) => matches!(own, Step::Index(own) if own == index),
    }
}

/// Whether steps lead to, around or inside what others do, where [] is every index and * every key.
fn meets(steps: &[Step], others: &[Step]) -> bool {
    steps
        .iter()
        .zip(others)
        .all(|(step, other)| step_reaches(step, other) || step_reaches(other, step))
}

/// What an index names for a change at a path, once each, placed by the path's rows and keys.
/// `general` is the path with * for the keys an open object does not list.
fn named_by(index: &BTreeMap<String, Vec<String>>, own: &[Step], general: &[Step]) -> Vec<String> {
    let read = canonical_read(general);
    let at = |key: &str, targets: &[String], into: &mut Vec<String>| {
        let steps = paths::parse(key);
        into.extend(
            targets
                .iter()
                .map(|dependent| place_dependent(dependent, &steps, own)),
        );
    };
    let looked_up = |key: &str, into: &mut Vec<String>| {
        if let Some(targets) = index.get(key) {
            at(key, targets, into);
        }
    };
    let mut named = Vec::new();
    looked_up(&read, &mut named);
    let own_text = paths::format(own);
    named.retain(|dependent| *dependent != own_text);
    // A change inside what a rule reads changes what it reads, so what reads around this field is
    // a dependent too, the nearest first and never the whole value. Only the prefixes are looked
    // up, not the whole index.
    let mut others = Vec::new();
    for length in (1..own.len()).rev() {
        looked_up(&canonical_read(&general[..length]), &mut others);
    }
    // A change here changes everything inside it, so what reads a field inside is a dependent
    // too. Both leave out the fields at or inside this one, which validating it covers.
    let canonical = paths::parse(&read);
    for (key, targets) in index
        .range::<str, _>((Bound::Excluded(read.as_str()), Bound::Unbounded))
        .take_while(|(key, _)| key.starts_with(&read))
    {
        if key[read.len()..].starts_with(['.', '[']) && paths::parse(key).starts_with(&canonical) {
            at(key, targets, &mut others);
        }
    }
    named.extend(
        others
            .into_iter()
            .filter(|dependent| !paths::parse(dependent).starts_with(own)),
    );
    // Once each, where it first appears.
    let mut listed = HashSet::new();
    named.retain(|dependent| listed.insert(dependent.clone()));
    named
}

/// The concrete paths a check's steps reach in a value, with the value at each.
fn expand<'a>(
    value: &'a Value,
    steps: &[Step],
    path: Vec<PathPart>,
) -> Vec<(Vec<PathPart>, &'a Value)> {
    let Some((step, rest)) = steps.split_first() else {
        return vec![(path, value)];
    };
    let mut found = Vec::new();
    let mut descend = |part: PathPart, item: &'a Value| {
        let mut next = path.clone();
        next.push(part);
        found.extend(expand(item, rest, next));
    };
    match step {
        Step::Items => {
            for (index, item) in value.as_array().into_iter().flatten().enumerate() {
                descend(PathPart::Index(index), item);
            }
        }
        Step::Values => {
            for (key, item) in value.as_object().into_iter().flatten() {
                descend(PathPart::Key(key.clone()), item);
            }
        }
        Step::Index(index) => {
            if let Some(item) = value.as_array().and_then(|list| list.get(*index)) {
                descend(PathPart::Index(*index), item);
            }
        }
        Step::Key(key) => {
            if let Some(item) = value.as_object().and_then(|object| object.get(key)) {
                descend(PathPart::Key(key.clone()), item);
            }
        }
    }
    found
}

/// Whether an issue sits at or inside a field the check reads.
fn reads_blocked(check: &Check, read_issues: &[SchemaIssue]) -> bool {
    check.reads.iter().any(|read| {
        read_issues
            .iter()
            .any(|issue| paths::matches_steps(&issue.path, read))
    })
}

/// What a validation of the schema's rules answers for modules: its reason, and in its
/// details each issue by its path, its code and its mutation, never a value or a message,
/// since either can carry what people typed, with the schema's hash when it has one.
fn validation_answer(run: &Run<'_>, entry: Option<&Value>) -> PackageAnswer {
    let reason = match (entry.is_some(), run.failed) {
        (false, _) => "schema_not_found",
        (true, false) => "valid",
        (true, true) => "invalid",
    };
    let mut details = Map::new();
    details.insert("valid".into(), Value::Bool(!run.failed));
    if let Some(hash) = entry.and_then(|entry| values::string(entry, "hash")) {
        details.insert("hash".into(), Value::from(hash));
    }
    // A valid answer's list is empty, which allocates nothing.
    let issues = if run.failed {
        run.issues
            .iter()
            .map(|issue| {
                let mut item = Map::new();
                let path = issue.path.iter().map(|part| match part {
                    PathPart::Key(key) => Value::from(key.as_str()),
                    PathPart::Index(index) => Value::from(*index),
                });
                item.insert("path".into(), Value::Array(path.collect()));
                item.insert("code".into(), Value::from(issue.code.as_str()));
                // An entry's key tells apart entries that report at one path. It is authored text, never a value.
                if let (true, Some(Value::String(refine))) =
                    (issue.code == "refine", issue.params.get("refine"))
                {
                    item.insert("refine".into(), Value::from(refine.as_str()));
                }
                if let Some(mutation) = &issue.mutation {
                    item.insert("mutation".into(), Value::from(mutation.as_str()));
                }
                Value::Object(item)
            })
            .collect()
    } else {
        Vec::new()
    };
    details.insert("issues".into(), Value::Array(issues));
    PackageAnswer::new(reason).with_details(Value::Object(details))
}

/// The key of the open object's value that a path ends at, which its issues carry.
fn open_key(last: Option<&Step>, mpath: &[String]) -> Option<String> {
    match (last, mpath.last()) {
        (Some(Step::Key(key)), Some(part)) if part == "*" => Some(key.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::SchemaHandle;
    use crate::Schemas;
    use featurevisor::{create_featurevisor, DatafileInput, Featurevisor, FeaturevisorOptions};
    use serde_json::json;
    use std::sync::Arc;

    // A key that starts with a digit but is not an index reads as itself in a path,
    // so fields and at give one handle for it, as they do for any other such key.
    #[test]
    fn a_field_named_like_a_digit_led_key_is_the_handle_at_gives() {
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(
                r#"{"schemaVersion":"4","revision":"1","segments":{},"features":{},"variables":{},"schemas":{"account":{"hash":"a1","type":"object","properties":{"2fa":{"type":"boolean"},"2024":{"type":"string"},"a.b":{"type":"string"}}}}}"#.to_string(),
            )),
            ..Default::default()
        });
        let account = Schemas::new(&f).get("account");
        for field in account.fields() {
            match field.name().as_str() {
                "2fa" => assert!(Arc::ptr_eq(&field.inner, &account.field("2fa").inner)),
                // Keys a path would read otherwise keep handles of their own.
                _ => assert!(!Arc::ptr_eq(
                    &field.inner,
                    &account.field(&field.name()).inner
                )),
            }
        }
        assert_eq!(account.fields().len(), 3);
    }

    // The store keeps a compiled validator per entry, so a datafile that leaves a schema's
    // entry as it was compiles nothing again, and one that changes it compiles once.
    #[test]
    fn a_datafile_change_keeps_the_validators_of_unchanged_entries() {
        let file = |revision: &str, other: &str, kept: &str| {
            DatafileInput::Json(format!(
                r#"{{"schemaVersion":"4","revision":"{revision}","segments":{{}},"features":{{}},"variables":{{}},"schemas":{{{kept}"other":{{"hash":"{other}","type":"string"}}}}}}"#
            ))
        };
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(file("1", "o1", r#""kept":{"hash":"k1","type":"string"},"#)),
            ..Default::default()
        });
        let s = Schemas::new(&f);
        let store = Arc::clone(&s.get("kept").inner.core.store);
        let validator = |key: &str| Arc::clone(store.edition().resolve(key).unwrap().1);
        let first = validator("kept");
        let other = validator("other");
        // A merged datafile that does not list an entry leaves its object as it was.
        f.set_datafile(file("2", "o2", ""), false);
        assert!(Arc::ptr_eq(&first, &validator("kept")));
        assert!(!Arc::ptr_eq(&other, &validator("other")));
    }

    /// A form whose payment is one of two objects a constant tells apart, each with a mutation, and
    /// as many mutations around it as asked for.
    fn checkout(flags: usize) -> (Featurevisor, SchemaHandle) {
        let variant = |kind: &str, field: &str| {
            json!({"type": "object", "properties": {"kind": {"const": kind}, field: {"type": "string"}},
                "mutations": [{"key": "short",
                    "conditions": [{"input": field, "operator": "equals", "value": "x"}],
                    "operations": [{"op": "set", "path": ["properties", field, "minLength"], "value": 4}]}]})
        };
        let mut properties = json!({
            "name": {"type": "string", "trim": true},
            "pay": {"schema": "pay"},
            "rows": {"type": "array", "items": {"schema": "pay"}}});
        let mut mutations = Vec::new();
        for flag in 0..flags {
            let name = format!("f{flag}");
            properties[&name] = json!({"type": "boolean"});
            mutations.push(json!({"key": name,
                "conditions": [{"input": name, "operator": "equals", "value": true}],
                "operations": [{"op": "append", "path": ["required"], "value": format!("{name}Why")}]}));
        }
        let schemas = json!({
            "form": {"hash": "f", "type": "object", "required": [], "properties": properties,
                "mutations": mutations},
            "pay": {"hash": "p", "oneOf": [variant("card", "number"), variant("bank", "iban")]}});
        let f = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(
                json!({"schemaVersion": "4", "revision": "1", "segments": {}, "features": {},
                    "variables": {}, "schemas": schemas})
                .to_string(),
            )),
            ..Default::default()
        });
        let form = Schemas::new(&f).get("form");
        (f, form)
    }

    /// Asks the form and a view of it about a value with the given flags and a name of its own.
    fn ask(form: &SchemaHandle, flags: u32, own: usize) {
        let kind = if own % 2 == 0 { "card" } else { "bank" };
        let mut value = json!({"name": format!(" {own} "),
            "pay": {"kind": kind, "number": "x", "iban": format!("{own}")},
            "rows": [{"kind": kind, "iban": "x"}, {"number": own}]});
        for flag in 0..u32::BITS {
            if flags & (1 << flag) != 0 {
                value[format!("f{flag}")] = json!(true);
            }
        }
        form.validate(&value, None);
        let view = form.with_input(&value, None);
        for path in ["name", "pay", "pay.number", "rows[1]"] {
            let field = view.field(path);
            field.validate(&json!({"kind": kind, "number": format!("{own}")}), None);
            field.constraints();
        }
    }

    #[test]
    fn what_is_kept_of_the_schemas_does_not_grow_with_values() {
        let (_f, form) = checkout(2);
        let held = || form.inner.core.store.edition().held();
        (0..8).for_each(|own| ask(&form, own as u32 % 4, own));
        let before = held();
        (8..200).for_each(|own| ask(&form, own as u32 % 4, own));
        assert_eq!(held(), before);
    }

    // Values choose which mutations match, so what is kept starts again past a number of them.
    #[test]
    fn what_is_kept_of_the_schemas_starts_again_past_the_combinations_of_mutations() {
        let (_f, form) = checkout(10);
        let mut most = 0;
        for flags in 0..1024 {
            ask(&form, flags, flags as usize);
            most = most.max(form.inner.core.store.edition().held().0);
        }
        assert!((256..400).contains(&most), "{most}");
    }

    #[test]
    fn a_replaced_datafiles_schemas_are_let_go() {
        let (f, form) = checkout(1);
        ask(&form, 1, 0);
        let store = &form.inner.core.store;
        let edition = Arc::downgrade(&store.edition());
        let node = Arc::downgrade(store.edition().entry("pay").unwrap());
        assert!(edition.upgrade().is_some() && node.upgrade().is_some());
        let schemas =
            r#"{"form":{"hash":"n","type":"object","properties":{"name":{"type":"string"}}}}"#;
        f.set_datafile(
            DatafileInput::Json(format!(
                r#"{{"schemaVersion":"4","revision":"2","segments":{{}},"features":{{}},"variables":{{}},"schemas":{schemas}}}"#
            )),
            true,
        );
        ask(&form, 0, 1);
        assert!(edition.upgrade().is_none());
        assert!(node.upgrade().is_none());
    }
}
