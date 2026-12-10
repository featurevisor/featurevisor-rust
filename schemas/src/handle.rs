//! A schema's handle, or a field's.

use crate::checks::{CheckFn, CheckInfo, LookupFn, OptionSource};
use crate::derived::{self, Constraints, SchemaOption};
use crate::engine::{self, Matcher, Position, Run, Validator};
use crate::issues::{Issue, ParseError, ValidationResult};
use crate::messages::{self, Lookup, MessageInfo, Sources};
use crate::paths::{self, PathPart, Step};
use crate::store::{self, Store, Walk};
use crate::values;
use crate::views;
use crate::{CheckError, Core, HandleOptions};
use featurevisor::{Context, EvaluationReason, PackageAnswer};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};

struct View {
    values: Value,
    context: Context,
    start: usize,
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

struct Located {
    validate: Validator,
    // Shared, since only checks in code read it, and copying a schema on every
    // validation cost more than validating it.
    node: Arc<Value>,
    lookup: Lookup,
}

type FieldCache = Option<(Option<String>, Validator, Arc<Value>, Lookup)>;

#[derive(Default)]
struct Memo {
    version: Option<String>,
    revision: String,
    /// A view's memo also ends when the instance's context or sticky values change.
    context: Option<u64>,
    made: HashMap<&'static str, Arc<dyn Any + Send + Sync>>,
}

struct HandleInner {
    core: Arc<Core>,
    key: String,
    options: Arc<HandleOptions>,
    form: Arc<HashMap<String, HashMap<String, messages::Message>>>,
    steps: Vec<Step>,
    path: String,
    view: Option<Arc<View>>,
    handles: Mutex<HashMap<String, SchemaHandle>>,
    compiled: Mutex<FieldCache>,
    memo: Mutex<Option<Memo>>,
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

impl SchemaHandle {
    pub(crate) fn new(core: Arc<Core>, key: &str, options: Arc<HandleOptions>) -> Self {
        Self::build(core, key, options, Vec::new(), None)
    }

    fn build(
        core: Arc<Core>,
        key: &str,
        options: Arc<HandleOptions>,
        steps: Vec<Step>,
        view: Option<Arc<View>>,
    ) -> Self {
        let form = Arc::new(messages::form_messages(&options.messages));
        let path = paths::format(&steps);
        Self {
            inner: Arc::new(HandleInner {
                core,
                key: key.to_string(),
                options,
                form,
                steps,
                path,
                view,
                handles: Mutex::new(HashMap::new()),
                compiled: Mutex::new(None),
                memo: Mutex::new(None),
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
        &self.inner.path
    }

    /// Its own key in the object it sits in, such as `city`, or empty for the schema itself.
    pub fn name(&self) -> String {
        self.inner.steps.last().map(Step::part).unwrap_or_default()
    }

    /// Validates a value. Checks in code run in order, after the rules.
    /// A context given is merged over the instance's.
    pub fn validate(&self, value: &Value, context: Option<&Context>) -> ValidationResult {
        // The rules answer in the schema's evaluation, which modules see through every
        // phase, and checks in code run after it.
        let (rule_issues, located, sources) = self.answered(value, context);
        let checks = if located.is_some() {
            self.checks()
        } else {
            Vec::new()
        };
        let Some(located) = located.filter(|_| !checks.is_empty()) else {
            return ValidationResult {
                issues: rule_issues,
            };
        };
        let store = self.store();
        let sources = &sources;
        // After the evaluation, so wording a check's issue matches no conditions.
        let matcher: Matcher<'_> = &|_, _| false;
        // In a view from the root, a field's checks see the whole input with the value in its place,
        // as they would validating the schema, and the issues of the fields they read hold them back.
        let whole = self.is_root_view();
        let check_input = match (&self.inner.view, whole) {
            (Some(view), true) => {
                views::place(Some(&view.values), &self.inner.steps, value.clone())
            }
            _ => value.clone(),
        };
        let read_issues = if whole {
            self.root_rule_issues(&check_input, context)
        } else {
            rule_issues.clone()
        };
        let info = CheckInfo {
            input: check_input,
            context: sources.info.context().clone(),
        };
        let mut issues = rule_issues.clone();
        for check in &checks {
            for (target_path, target) in expand(value, &check.steps, Vec::new()) {
                if is_blocked(&target_path, check, &rule_issues, &read_issues) {
                    continue;
                }
                let answer = catch_unwind(AssertUnwindSafe(|| match &check.kind {
                    CheckKind::Refine(refine) => {
                        refine(target, &info).map(|passes| passes.then_some(()))
                    }
                    CheckKind::Lookup(lookup) => {
                        lookup(target, &info).map(|found| found.map(|_| ()))
                    }
                }));
                let code = match answer {
                    Ok(Ok(Some(()))) => None,
                    Ok(Ok(None)) => Some(match check.kind {
                        CheckKind::Refine(_) => "refine",
                        CheckKind::Lookup(_) => "enum",
                    }),
                    // A check that fails or panics fails closed, and says why once per datafile.
                    Ok(Err(error)) => {
                        store.check_failed(
                            &self.inner.key,
                            &check.key,
                            &check.written,
                            &error.to_string(),
                        );
                        Some("refineError")
                    }
                    Err(panic) => {
                        let error = panic
                            .downcast_ref::<&str>()
                            .map(|text| text.to_string())
                            .or_else(|| panic.downcast_ref::<String>().cloned())
                            .unwrap_or_else(|| "the check panicked".to_string());
                        store.check_failed(&self.inner.key, &check.key, &check.written, &error);
                        Some("refineError")
                    }
                };
                if let Some(code) = code {
                    let reporting = Run::new(
                        &self.inner.key,
                        sources,
                        self.inner.core.translate.as_ref(),
                        store,
                        matcher,
                    );
                    issues.extend(self.report_check(reporting, &located, code, check, target_path));
                }
            }
        }
        ValidationResult { issues }
    }

    /// Validates the value against the schema's rules in the schema's evaluation, as an
    /// answer, so modules see it through every phase and observers count it, and keeps
    /// what comes back: `valid` drops the rules' issues, and an evaluation that failed, or
    /// `invalid` with no issue to show, fails the value closed with one `refineError` at
    /// the root, since no value can be shown to meet rules that could not be read. The
    /// schema resolves once, and its hash comes from what resolved.
    fn answered(
        &self,
        value: &Value,
        given: Option<&Context>,
    ) -> (Vec<Issue>, Option<Located>, Sources) {
        let store = self.store();
        let merged = self.context_for(given);
        let mut ran = None;
        let evaluation = store.evaluate(
            &self.inner.key,
            Some(&merged),
            |context, matcher, failed| {
                let root = store.resolve(&self.inner.key);
                let sources = self.sources(context);
                let mut run = Run::new(
                    &self.inner.key,
                    &sources,
                    self.inner.core.translate.as_ref(),
                    store,
                    matcher,
                );
                // A condition that failed fails the value closed, so nothing words the rest.
                run.halted = failed;
                let located = self.apply_rules(value, &mut run, root.as_ref());
                if failed() {
                    ran = Some((Vec::new(), None, sources));
                    return PackageAnswer::new("invalid");
                }
                // Last, once mutations have named their issues.
                engine::translate(&mut run, 0);
                let answer = match &root {
                    // A valid answer is the same every time, so it is shared.
                    Some((node, _)) if !run.failed => {
                        match store.valid_details(&self.inner.key, node) {
                            Some(details) => PackageAnswer::new("valid").with_details(details),
                            None => validation_answer(&run, Some(node)),
                        }
                    }
                    _ => validation_answer(&run, root.as_ref().map(|(node, _)| &**node)),
                };
                let issues = run.issues;
                ran = Some((issues, located, sources));
                answer
            },
        );
        let (mut issues, mut located, sources) =
            ran.unwrap_or_else(|| (Vec::new(), None, self.sources(&merged)));
        match &evaluation.reason {
            EvaluationReason::Package(reason) if reason == "valid" => issues.clear(),
            reason if *reason == EvaluationReason::Error || issues.is_empty() => {
                located = None;
                let mut run = Run::new(
                    &self.inner.key,
                    &sources,
                    self.inner.core.translate.as_ref(),
                    store,
                    &|_, _| false,
                );
                let at = Position {
                    path: Vec::new(),
                    lookup: Lookup::default(),
                };
                engine::report(&mut run, &at, "refineError", Map::new(), None);
                engine::translate(&mut run, 0);
                issues = run.issues;
            }
            _ => {}
        }
        (issues, located, sources)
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

    /// The value as the type asked for, when it passes its schema.
    pub fn parse<T: DeserializeOwned>(
        &self,
        value: &Value,
        context: Option<&Context>,
    ) -> Result<T, ParseError> {
        self.validate(value, context).into_result(&self.inner.key)?;
        T::deserialize(value).map_err(ParseError::Deserialize)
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
        let view = View {
            values: input.clone(),
            context: context.cloned().unwrap_or_default(),
            start: self.inner.steps.len(),
        };
        Self::build(
            Arc::clone(&self.inner.core),
            &self.inner.key,
            Arc::clone(&self.inner.options),
            self.inner.steps.clone(),
            Some(Arc::new(view)),
        )
    }

    /// The schema's key for the handle of the schema itself, whose node is its entry.
    fn own_key(&self) -> Option<&str> {
        self.inner
            .steps
            .is_empty()
            .then_some(self.inner.key.as_str())
    }

    /// The fields, relative to this handle, that its mutations' and issues' conditions read.
    pub fn reads(&self) -> Vec<String> {
        self.derive("reads", Vec::new(), |_, _| {
            let described = self.describe(None);
            views::reads_of(described.as_ref().map(|(node, _)| node), self.store())
        })
    }

    /// Its annotations, over those of a schema its field references.
    pub fn annotations(&self) -> Map<String, Value> {
        self.derive("annotations", Map::new(), |node, _| {
            derived::annotations(node, self.store())
        })
    }

    /// The keys of an object's fields: those its `order` annotation lists, then the rest in key order.
    fn field_keys(&self) -> Vec<String> {
        self.derive("fieldKeys", Vec::new(), |node, _| {
            derived::field_keys(node, self.store())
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
    pub fn constraints(&self) -> Constraints {
        self.derive("constraints", Constraints::default(), |node, required| {
            derived::constraints(node, required, self.store())
        })
    }

    /// An object's fields' constraints by dot path, such as `address.city`.
    pub fn field_constraints(&self) -> BTreeMap<String, Constraints> {
        self.derive("fieldConstraints", BTreeMap::new(), |node, _| {
            derived::field_constraints(node, self.own_key(), self.store())
        })
    }

    /// The choices the field allows, in the order its rules list them, empty when it lists none.
    pub fn options(&self) -> Vec<SchemaOption> {
        self.derive("options", Vec::new(), |node, _| {
            derived::options(node, self.store())
        })
    }

    /// An object's fields' choices by dot path, for the fields that list some.
    pub fn field_options(&self) -> BTreeMap<String, Vec<SchemaOption>> {
        self.derive("fieldOptions", BTreeMap::new(), |node, _| {
            derived::field_options(node, self.own_key(), self.store())
        })
    }

    /// The schema's own choice for a value.
    pub fn option(&self, value: &Value) -> Option<SchemaOption> {
        self.options()
            .into_iter()
            .find(|option| values::same(&option.value, value))
    }

    /// What the rules say the field renders as, such as `text`, `select` or `date-time`, or None for a oneOf of shapes.
    pub fn render_as(&self) -> Option<String> {
        self.derive("render_as", None, |node, _| {
            derived::render_as(node, self.store(), 0, &[])
        })
    }

    /// Whether an option source suggests choices for this field.
    pub fn is_searchable(&self) -> bool {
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
        let store = Arc::downgrade(self.store());
        let key = self.inner.key.clone();
        let version = Mutex::new(self.store().version(&key));
        self.inner.core.listen(Box::new(move || {
            let Some(store) = store.upgrade() else {
                return;
            };
            let current = store.version(&key);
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
    fn read<T>(&self, given: Option<&Context>, body: impl FnOnce(&Sources, Matcher<'_>) -> T) -> T {
        self.store().read(
            &self.inner.key,
            Some(&self.context_for(given)),
            |context, matcher| body(&self.sources(context), matcher),
        )
    }

    fn check_info(&self, context: Option<&Context>) -> CheckInfo {
        let input = self
            .inner
            .view
            .as_ref()
            .map(|view| view.values.clone())
            .unwrap_or(Value::Null);
        CheckInfo {
            input,
            context: self.read(context, |sources, _| sources.info.context().clone()),
        }
    }

    /// Where this handle's field sits in its schema, or None when the datafile lacks
    /// it. In a view, the fields around it read the view's values, with the value
    /// being validated in the field's place.
    fn locate(
        &self,
        value: &Value,
        run: &Run<'_>,
        root: Option<&(Arc<Value>, Validator)>,
    ) -> Option<Located> {
        let store = self.store();
        let (node, validate) = root?.clone();
        if self.inner.steps.is_empty() && self.inner.view.is_none() {
            return Some(Located {
                validate,
                node,
                lookup: Lookup::default(),
            });
        }
        let Some(view) = &self.inner.view else {
            // A field's node is kept until its schema changes.
            let version = store.version(&self.inner.key);
            if let Some((cached, validate, node, lookup)) = lock(&self.inner.compiled).as_ref() {
                if *cached == version {
                    return Some(Located {
                        validate: Arc::clone(validate),
                        node: Arc::clone(node),
                        lookup: lookup.clone(),
                    });
                }
            }
            let field = store::locate(store, &node, &self.inner.steps, &[], &[], None)?;
            let validate = engine::compile_node(&field.node, store);
            let lookup = engine::lookup(field.mpath, field.scopes, None, None);
            let node = Arc::new(field.node);
            *lock(&self.inner.compiled) = Some((
                version,
                Arc::clone(&validate),
                Arc::clone(&node),
                lookup.clone(),
            ));
            return Some(Located {
                validate,
                node,
                lookup,
            });
        };
        let walk = Walk {
            value: Some(views::place(
                Some(&view.values),
                &self.inner.steps[view.start..],
                value.clone(),
            )),
            start: view.start,
            adjust: views::adjuster(run.matcher),
        };
        let field = store::locate(store, &node, &self.inner.steps, &[], &[], Some(&walk))?;
        Some(Located {
            validate: engine::compile_node(&field.node, store),
            node: Arc::new(field.node),
            lookup: engine::lookup(field.mpath, field.scopes, None, None),
        })
    }

    fn apply_rules(
        &self,
        value: &Value,
        run: &mut Run<'_>,
        root: Option<&(Arc<Value>, Validator)>,
    ) -> Option<Located> {
        let Some(located) = self.locate(value, run, root) else {
            // A field the schema lacks is not a schema the datafile lacks.
            if root.is_none() {
                self.store().report_missing(&self.inner.key);
            }
            let mut params = Map::new();
            params.insert("schema".into(), Value::from(self.inner.key.as_str()));
            if !self.inner.steps.is_empty() {
                params.insert("field".into(), Value::from(self.inner.path.as_str()));
            }
            let at = Position {
                path: Vec::new(),
                lookup: Lookup::default(),
            };
            engine::report(run, &at, "schemaNotFound", params, None);
            return None;
        };
        (located.validate)(
            value,
            run,
            &Position {
                path: Vec::new(),
                lookup: located.lookup.clone(),
            },
        );
        Some(located)
    }

    fn is_root_view(&self) -> bool {
        !self.inner.steps.is_empty() && self.inner.view.as_ref().is_some_and(|view| view.start == 0)
    }

    /// The checks in code this handle runs, its sources' lookups first, then its refinements, its own or a field's share.
    fn checks(&self) -> Vec<Check> {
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
                // fields needs the whole input, which only a view from the schema's root holds.
                if (!reads.is_empty() && !self.is_root_view()) || owner.len() < own.len() {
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

    fn root_rule_issues(&self, input: &Value, given: Option<&Context>) -> Vec<Issue> {
        let store = self.store();
        let Some((_, validate)) = store.resolve(&self.inner.key) else {
            return Vec::new();
        };
        self.read(given, |sources, matcher| {
            let mut run = Run::new(&self.inner.key, sources, None, store, matcher);
            validate(
                input,
                &mut run,
                &Position {
                    path: Vec::new(),
                    lookup: Lookup::default(),
                },
            );
            run.issues
        })
    }

    fn report_check(
        &self,
        mut reporting: Run<'_>,
        located: &Located,
        code: &str,
        check: &Check,
        path: Vec<PathPart>,
    ) -> Vec<Issue> {
        let store = self.store();
        let found = &located.lookup;
        let field = store::locate(
            store,
            &located.node,
            &paths::steps_of(&path),
            &found.mpath,
            &found.scopes,
            None,
        );
        let lookup = match field {
            Some(field) => {
                let title = engine::title_of(&field.node, store);
                engine::lookup(field.mpath, field.scopes, title, None)
            }
            None => {
                let mut mpath = found.mpath.clone();
                mpath.extend(path.iter().map(PathPart::to_string));
                engine::lookup(mpath, found.scopes.clone(), None, None)
            }
        };
        let mut params = Map::new();
        let name = if matches!(check.kind, CheckKind::Refine(_)) {
            "refine"
        } else {
            "optionSource"
        };
        params.insert(name.into(), Value::from(check.key.as_str()));
        let at = Position { path, lookup };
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
        handles
            .entry(id)
            .or_insert_with(|| {
                let mut all = self.inner.steps.clone();
                all.extend(steps());
                Self::build(
                    Arc::clone(&self.inner.core),
                    &self.inner.key,
                    Arc::clone(&self.inner.options),
                    all,
                    self.inner.view.clone(),
                )
            })
            .clone()
    }

    fn describe(&self, view: Option<&View>) -> Option<(Value, bool)> {
        let store = self.store();
        let root = store.node(&self.inner.key)?;
        let Some(view) = view else {
            let field = store::locate(store, &root, &self.inner.steps, &[], &[], None)?;
            return Some((field.node, field.required));
        };
        // A view's mutations match in a read of the schema, with the view's context.
        store.read(&self.inner.key, Some(&view.context), |_, matcher| {
            let adjust = views::adjuster(matcher);
            let walk = Walk {
                value: Some(view.values.clone()),
                start: view.start,
                adjust: std::rc::Rc::clone(&adjust),
            };
            let field = store::locate(store, &root, &self.inner.steps, &[], &[], Some(&walk))?;
            Some((
                views::resolve_tree(&field.node, field.value.as_ref(), &adjust, store, &[]),
                field.required,
            ))
        })
    }

    /// What a member derives from the node, kept until the datafile changes, and for a view until
    /// the instance's context or sticky values change too, since its mutations' conditions read them.
    fn derive<T: Clone + Send + Sync + 'static>(
        &self,
        kind: &'static str,
        otherwise: T,
        make: impl FnOnce(Option<&Value>, bool) -> T,
    ) -> T {
        let store = self.store();
        if store.entry(&self.inner.key).is_none() {
            return otherwise;
        }
        let version = store.version(&self.inner.key);
        let revision = store.api.get_revision();
        let context = self.inner.view.as_ref().map(|_| store.context_version());
        {
            let mut memo = lock(&self.inner.memo);
            let fresh = memo.as_ref().is_some_and(|memo| {
                memo.version == version && memo.revision == revision && memo.context == context
            });
            if !fresh {
                *memo = Some(Memo {
                    version: version.clone(),
                    revision: revision.clone(),
                    context,
                    made: HashMap::new(),
                });
            }
            if let Some(made) = memo
                .as_ref()
                .and_then(|memo| memo.made.get(kind))
                .and_then(|made| made.downcast_ref::<T>())
            {
                return made.clone();
            }
        }
        let described = self.describe(self.inner.view.as_deref());
        let made = make(
            described.as_ref().map(|(node, _)| node),
            described.as_ref().is_some_and(|(_, required)| *required),
        );
        let mut memo = lock(&self.inner.memo);
        if let Some(memo) = memo
            .as_mut()
            .filter(|memo| memo.version == version && memo.context == context)
        {
            memo.made.insert(kind, Arc::new(made.clone()));
        }
        made
    }
}

impl std::fmt::Debug for SchemaHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = formatter.debug_struct("SchemaHandle");
        debug.field("key", &self.inner.key);
        if !self.inner.path.is_empty() {
            debug.field("path", &self.inner.path);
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

fn is_blocked(
    target: &[PathPart],
    check: &Check,
    rule_issues: &[Issue],
    read_issues: &[Issue],
) -> bool {
    rule_issues
        .iter()
        .any(|issue| paths::is_at_or_inside(&issue.path, target))
        || check.reads.iter().any(|read| {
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

#[cfg(test)]
mod tests {
    use crate::Schemas;
    use featurevisor::{create_featurevisor, DatafileInput, FeaturevisorOptions};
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
        let first = store.resolve("kept").unwrap().1;
        let other = store.resolve("other").unwrap().1;
        // A merged datafile that does not list an entry leaves its object as it was.
        f.set_datafile(file("2", "o2", ""), false);
        assert!(Arc::ptr_eq(&first, &store.resolve("kept").unwrap().1));
        assert!(!Arc::ptr_eq(&other, &store.resolve("other").unwrap().1));
    }
}
