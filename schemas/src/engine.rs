//! Compiles schema nodes, as the datafile holds them, into validators: the port of the JavaScript package's engine.

use crate::formats;
use crate::issues::SchemaIssue;
use crate::keywords::{self, Reader};
use crate::messages::{self, Lookup, Scope, Sources};
use crate::mutations::{self, matched};
use crate::paths::PathPart;
use crate::patterns;
use crate::reading::Reading;
use crate::store::{Failure, Store};
use crate::values;
use crate::variants::{self, variants_of};
use crate::Translator;
use featurevisor::ConditionReader;
use serde_json::{Map, Number, Value};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

pub(crate) use crate::mutations::{has_mutations, matching_mutations, mutated_rules};

/// Marks the node of an open object's value that allows any value, which no rule judges.
pub(crate) const ANY_VALUE: &str = "\u{0}any";

/// Where a reference keeps what mutations of the nodes around it change for this use of the schema.
pub(crate) const OVERRIDES: &str = "\u{0}overrides";

/// One validation: where issues go and how they are worded.
pub(crate) struct Run<'a> {
    pub schema: &'a str,
    pub sources: &'a Sources,
    pub translate: Option<&'a Translator>,
    pub store: &'a Store,
    pub issues: Vec<SchemaIssue>,
    pub trial: bool,
    pub failed: bool,
    // The paths of the issues of shape found so far, which hold back the issues entries that read them.
    pub shapes: Vec<Vec<PathPart>>,
    // How many issue entries are reading shapes around this point, which nothing else records them for.
    pub watching: usize,
    // How many references the walk follows at this point, which only a value nested as deep can need.
    pub depth: usize,
    // How many variants it passes through at this point, which a schema that leads to itself needs without a value.
    pub variant_depth: usize,
    // The references being followed, each with how deep in the value, so one that comes back to a
    // schema at the same value fails at once, rather than after as many steps as its branches multiply to.
    pub following: Vec<(Arc<str>, usize)>,
    // What the branches of each `oneOf` answered in this validation, shared with their trials.
    // None until a `oneOf` tries a branch, so other validations allocate nothing.
    pub trials: Option<Rc<RefCell<Trials>>>,
    // Answers conditions in the schema's package evaluation, with the context its modules leave.
    pub matcher: Matcher<'a>,
    // Reads what a keyword or an entry's param names, in the same evaluation.
    pub reader: Reader<'a>,
    // Whether the evaluation has failed, a condition it read having failed, so no
    // issue is kept or worded: the value fails closed whatever the rules found.
    pub halted: &'a dyn Fn() -> bool,
    // How the value is read, for a schema that does not read every value as given.
    pub reading: Option<&'a Reading<'a>>,
    // The SDK's count before this validation's evaluation, for what a view keeps of it.
    pub changes: u64,
    // Reports only the issues entries of the objects above this depth, for a field of a view,
    // which judges the entries around it on the whole input and its own below it.
    pub entries_above: Option<usize>,
}

/// What a branch's answer for a value depends on. The path says which value of the input it is,
/// and so what is beside it. The rest says how far the walk had come, since it fails closed
/// past a depth, or where it comes back to a reference it follows at this value.
#[derive(PartialEq, Eq, Hash)]
pub(crate) struct TrialKey {
    branch: usize,
    path: Vec<PathPart>,
    depth: usize,
    variant_depth: usize,
    followed: Vec<Arc<str>>,
}

pub(crate) struct Trial {
    /// The value as it was given, for a schema that reads values, since the branches around a
    /// value can each read it differently.
    given: Option<Value>,
    /// What was beside it, where the branch can read it, which those reads can change too.
    beside: Option<Value>,
    failed: bool,
    /// The value as the branch read it, where it differs.
    read: Option<Rc<Value>>,
}

pub(crate) type Trials = HashMap<TrialKey, Vec<Trial>>;

fn never() -> bool {
    false
}

fn unread(_: &Value) -> Option<Value> {
    None
}

/// Answers a schema's conditions in its package evaluation, with input leaves reading the value at the node.
pub(crate) type Matcher<'a> = &'a dyn Fn(&Value, &ConditionReader) -> bool;

impl<'a> Run<'a> {
    pub(crate) fn new(
        schema: &'a str,
        sources: &'a Sources,
        translate: Option<&'a Translator>,
        store: &'a Store,
        matcher: Matcher<'a>,
    ) -> Self {
        Self {
            schema,
            sources,
            translate,
            store,
            matcher,
            reader: &unread,
            halted: &never,
            reading: None,
            entries_above: None,
            trials: None,
            changes: 0,
            issues: Vec::new(),
            trial: false,
            failed: false,
            shapes: Vec::new(),
            watching: 0,
            depth: 0,
            variant_depth: 0,
            following: Vec::new(),
        }
    }

    fn trial_run(&self) -> Run<'a> {
        Run {
            issues: Vec::new(),
            trial: true,
            failed: false,
            shapes: Vec::new(),
            following: self.following.clone(),
            trials: self.trials.clone(),
            ..*self
        }
    }
}

/// A step of a path, borrowing the key it names.
#[derive(Clone, Copy)]
enum Part<'a> {
    Key(&'a str),
    Index(usize),
}

/// A whole path and its wording, for a place that is not below the one before it.
#[derive(Clone)]
struct Detached {
    path: Vec<PathPart>,
    lookup: Lookup,
    /// For a value of an open object, its key, which every issue about the value carries.
    value_key: Option<String>,
}

/// Where a validator is in the value, and how issues there are worded. A place borrows the one
/// above it and adds only its own step, since a value that passes reports nothing, and the path
/// and the message path are built, by walking up, only where an issue is reported or an entry
/// needs them.
#[derive(Clone)]
pub(crate) struct Position<'a> {
    parent: Option<&'a Position<'a>>,
    /// The whole path and wording, where this place stands alone.
    detached: Option<Box<Detached>>,
    part: Option<Part<'a>>,
    /// The step of the message path, `[]` for an item and `*` for an open object's value.
    step: Option<&'a str>,
    /// What this place adds: the schema messages of its node, and its title and an entry's message.
    scopes: Vec<Scope>,
    title: Option<String>,
    own: Option<String>,
    /// For an item without a title of its own, its list's, which its issues take.
    list_title: Option<&'a str>,
    depth: usize,
    mlen: usize,
    /// The object the field sits in, whose fields a lookup's key can read.
    pub around: Option<&'a Value>,
}

impl<'a> Position<'a> {
    pub(crate) fn root() -> Position<'static> {
        // Nothing to carry, so nothing is allocated.
        Position {
            parent: None,
            detached: None,
            part: None,
            step: None,
            scopes: Vec::new(),
            title: None,
            own: None,
            list_title: None,
            depth: 0,
            mlen: 0,
            around: None,
        }
    }

    /// A place with its whole path and wording given.
    pub(crate) fn detached<'b>(
        path: Vec<PathPart>,
        lookup: Lookup,
        around: Option<&'b Value>,
    ) -> Position<'b> {
        Position {
            parent: None,
            depth: path.len(),
            mlen: lookup.mpath.len(),
            detached: Some(Box::new(Detached {
                path,
                lookup,
                value_key: None,
            })),
            part: None,
            step: None,
            scopes: Vec::new(),
            title: None,
            own: None,
            list_title: None,
            around,
        }
    }

    fn child<'b>(
        &'b self,
        part: Part<'b>,
        step: &'b str,
        around: Option<&'b Value>,
    ) -> Position<'b> {
        Position {
            parent: Some(self),
            detached: None,
            part: Some(part),
            step: Some(step),
            scopes: Vec::new(),
            title: None,
            own: None,
            list_title: None,
            depth: self.depth + 1,
            mlen: self.mlen + 1,
            around,
        }
    }

    /// The same place with a node's schema messages and title added.
    fn with<'b>(&'b self, scope: Option<Scope>, title: Option<String>) -> Position<'b> {
        Position {
            parent: Some(self),
            detached: None,
            part: None,
            step: None,
            scopes: scope.into_iter().collect(),
            title,
            own: None,
            list_title: self.list_title,
            depth: self.depth,
            mlen: self.mlen,
            around: self.around,
        }
    }

    /// How many steps deep in the value the place is.
    pub(crate) fn depth(&self) -> usize {
        self.depth
    }

    /// How many steps its message path has.
    pub(crate) fn message_depth(&self) -> usize {
        self.mlen
    }

    /// The places from the topmost that stands alone, or the first, down to this one.
    fn chain(&self) -> Vec<&Position<'a>> {
        let mut frames = vec![self];
        let mut at = self;
        while let Some(parent) = at.parent {
            frames.push(parent);
            at = parent;
        }
        frames.reverse();
        frames
    }

    /// The path, in keys and indexes.
    pub(crate) fn path(&self) -> Vec<PathPart> {
        let mut path = Vec::with_capacity(self.depth);
        for frame in self.chain() {
            if let Some(detached) = &frame.detached {
                path.extend(detached.path.iter().cloned());
            }
            match frame.part {
                Some(Part::Key(key)) => path.push(PathPart::Key(key.to_string())),
                Some(Part::Index(index)) => path.push(PathPart::Index(index)),
                None => {}
            }
        }
        path
    }

    /// The message path, with `[]` for items and `*` for open values.
    pub(crate) fn mpath(&self) -> Vec<String> {
        let mut mpath = Vec::with_capacity(self.mlen);
        for frame in self.chain() {
            if let Some(detached) = &frame.detached {
                mpath.extend(detached.lookup.mpath.iter().cloned());
            }
            if let Some(step) = frame.step {
                mpath.push(step.to_string());
            }
        }
        mpath
    }

    /// The schema messages around the place, from the outside in.
    pub(crate) fn scopes(&self) -> Vec<Scope> {
        let mut scopes = Vec::new();
        for frame in self.chain() {
            if let Some(detached) = &frame.detached {
                scopes.extend(detached.lookup.scopes.iter().cloned());
            }
            scopes.extend(frame.scopes.iter().cloned());
        }
        scopes
    }

    /// The place of a value of an open object, for a field's handle, whose issues carry its key.
    pub(crate) fn with_value_key(mut self, key: Option<String>) -> Self {
        if let Some(detached) = self.detached.as_mut() {
            detached.value_key = key;
        }
        self
    }

    /// The key of the value of an open object this place is, which its issues carry in params.
    fn value_key(&self) -> Option<String> {
        let mut at = self;
        loop {
            match at.part {
                Some(Part::Key(key)) => return (at.step == Some("*")).then(|| key.to_string()),
                Some(Part::Index(_)) => return None,
                None => {}
            }
            match (at.parent, &at.detached) {
                (Some(parent), _) => at = parent,
                (None, Some(detached)) => return detached.value_key.clone(),
                (None, None) => return None,
            }
        }
    }

    /// The place of an item of a list, which takes the list's title where it has none of its own.
    fn item<'b>(&'b self, index: usize) -> Position<'b> {
        let mut item = self.child(Part::Index(index), "[]", self.around);
        item.list_title = self.title_ref().or(self.list_title);
        item
    }

    /// The title of the field this place is, borrowed.
    fn title_ref(&self) -> Option<&str> {
        let mut at = self;
        loop {
            if let Some(title) = &at.title {
                return Some(title);
            }
            if at.part.is_some() {
                return None;
            }
            match (at.parent, &at.detached) {
                (Some(parent), _) => at = parent,
                (None, Some(detached)) => return detached.lookup.title.as_deref(),
                (None, None) => return None,
            }
        }
    }

    /// The title of the field this place is, which the place of a node of the same field shares.
    pub(crate) fn title(&self) -> Option<String> {
        let mut at = self;
        loop {
            if let Some(title) = &at.title {
                return Some(title.clone());
            }
            if at.part.is_some() {
                return None;
            }
            match (at.parent, &at.detached) {
                (Some(parent), _) => at = parent,
                (None, Some(detached)) => return detached.lookup.title.clone(),
                (None, None) => return None,
            }
        }
    }

    /// An issue entry's own message, which a place of the same field shares.
    fn own(&self) -> Option<String> {
        let mut at = self;
        loop {
            if let Some(own) = &at.own {
                return Some(own.clone());
            }
            if at.part.is_some() {
                return None;
            }
            match (at.parent, &at.detached) {
                (Some(parent), _) => at = parent,
                (None, Some(detached)) => return detached.lookup.own.clone(),
                (None, None) => return None,
            }
        }
    }

    /// The path and the wording the place carries, for reporting an issue, from one walk up.
    pub(crate) fn report_parts(&self) -> (Vec<PathPart>, Lookup) {
        let mut path = Vec::with_capacity(self.depth);
        let mut mpath = Vec::with_capacity(self.mlen);
        let mut scopes = Vec::new();
        for frame in self.chain() {
            if let Some(detached) = &frame.detached {
                path.extend(detached.path.iter().cloned());
                mpath.extend(detached.lookup.mpath.iter().cloned());
                scopes.extend(detached.lookup.scopes.iter().cloned());
            }
            match frame.part {
                Some(Part::Key(key)) => path.push(PathPart::Key(key.to_string())),
                Some(Part::Index(index)) => path.push(PathPart::Index(index)),
                None => {}
            }
            if let Some(step) = frame.step {
                mpath.push(step.to_string());
            }
            scopes.extend(frame.scopes.iter().cloned());
        }
        (
            path,
            lookup(
                mpath,
                scopes,
                self.title().or_else(|| self.list_title.map(str::to_string)),
                self.own(),
            ),
        )
    }
}

pub(crate) type Validator =
    Arc<dyn for<'r, 'p> Fn(&Value, &mut Run<'r>, &Position<'p>) + Send + Sync>;

/// Judges a value against a list of choices.
type Listed = Arc<dyn for<'r, 'p> Fn(&[Value], &Value, &mut Run<'r>, &Position<'p>) + Send + Sync>;

/// A type's rules. `rules` is the node itself, or a copy whose keywords hold what they read.
type Typed =
    Arc<dyn for<'r, 'p> Fn(&Value, &mut Run<'r>, &Position<'p>, Option<&Value>) + Send + Sync>;

/// Issues after which an object's issues could not trust the values they compare, `format` among
/// them, since the operators that read timestamps and versions cannot compare a value that is neither.
const SHAPE_CODES: [&str; 8] = [
    "type",
    "required",
    "enum",
    "const",
    "additionalProperties",
    "oneOf",
    "schemaNotFound",
    "format",
];
/// The most references a validation follows inside one another, which limits how
/// deep a value can nest through them: a tree whose nodes each reference the tree's
/// schema can be 128 levels deep. A loop of references at one value, which lint
/// rejects, reaches the limit too. Past it, and before a stack overflow could abort
/// the process, the walk fails closed.
pub(crate) const MAX_REFERENCE_DEPTH: usize = 128;

pub(crate) fn lookup(
    mpath: Vec<String>,
    scopes: Vec<Scope>,
    title: Option<String>,
    own: Option<String>,
) -> Lookup {
    Lookup {
        mpath,
        scopes,
        title,
        own,
    }
}

fn nothing() -> Validator {
    Arc::new(|_, _, _| {})
}

fn params<const N: usize>(entries: [(&str, Value); N]) -> Map<String, Value> {
    entries
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect()
}

pub(crate) fn report(
    run: &mut Run<'_>,
    at: &Position<'_>,
    code: &str,
    mut params: Map<String, Value>,
    own: Option<&str>,
) {
    run.failed = true;
    if run.watching > 0 && SHAPE_CODES.contains(&code) {
        run.shapes.push(at.path());
    }
    // Nothing words an issue of an evaluation that failed, so no application code runs for it.
    if run.trial || (run.halted)() {
        return;
    }
    // The field's title, so a message can say {title} is required.
    let (path, found) = at.report_parts();
    if let Some(title) = &found.title {
        params.insert("title".into(), Value::String(title.clone()));
    }
    // An open object's value's key, so a message can name which, never over a key of the issue's own.
    if let Some(key) = at.value_key() {
        params.entry("key").or_insert_with(|| Value::String(key));
    }
    let message = messages::choose(code, &params, &path, &found, run.sources, own);
    run.issues.push(SchemaIssue {
        message,
        path,
        code: code.to_string(),
        params,
        schema: run.schema.to_string(),
        mutation: None,
    });
}

/// Hands each issue from an index on to the application's translator, the last step of its
/// wording, once mutations have named theirs, so a translator sees `mutation` too.
pub(crate) fn translate(run: &mut Run<'_>, from: usize) {
    let Some(translate) = run.translate else {
        return;
    };
    if (run.halted)() {
        return;
    }
    for issue in run.issues.iter_mut().skip(from) {
        if let Some(translated) = translate(issue, &run.sources.info) {
            issue.message = translated;
        }
    }
}

/// Where a missing field's issue sits: at the field, worded by the messages for that field, with its title.
pub(crate) fn missing_field(
    at: &Position<'_>,
    key: &str,
    field: Option<&Value>,
    store: &Store,
) -> Position<'static> {
    let mut mpath = at.mpath();
    mpath.push(key.to_string());
    let mut scopes = at.scopes();
    own_scopes(field, mpath.len(), store, &mut scopes, &mut Vec::new());
    let mut path = at.path();
    path.push(PathPart::Key(key.to_string()));
    Position::detached(
        path,
        lookup(
            mpath,
            scopes,
            field.and_then(|field| title_of(field, store)),
            None,
        ),
        None,
    )
}

/// A plain object's own value for a key.
pub(crate) fn child_of<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    values::child(value, key)
}

/// Whether a node is left out of its object, whatever its value is.
pub(crate) fn is_excluded(node: &Value) -> bool {
    node.get("excluded") == Some(&Value::Bool(true))
}

/// A node, as it is or as a reference's use of a schema has it.
pub(crate) enum Followed<'a> {
    Own(&'a Value),
    Shared(Arc<Value>),
}

impl Followed<'_> {
    /// The node held by no one else, which only a changed one is.
    pub(crate) fn into_shared(self) -> Followed<'static> {
        match self {
            Self::Own(value) => Followed::Shared(Arc::new(value.clone())),
            Self::Shared(shared) => Followed::Shared(shared),
        }
    }

    /// The node as a value of its own.
    pub(crate) fn into_value(self) -> Value {
        match self {
            Self::Own(value) => value.clone(),
            Self::Shared(shared) => {
                Arc::try_unwrap(shared).unwrap_or_else(|shared| (*shared).clone())
            }
        }
    }
}

impl Clone for Followed<'_> {
    fn clone(&self) -> Self {
        match self {
            Self::Own(value) => Self::Own(value),
            Self::Shared(value) => Self::Shared(Arc::clone(value)),
        }
    }
}

impl Deref for Followed<'_> {
    type Target = Value;

    fn deref(&self) -> &Value {
        match self {
            Self::Own(value) => value,
            Self::Shared(value) => value,
        }
    }
}

/// The schema a reference leads to, as this use of it has it: after the schema's own mutations
/// come the changes that mutations around the reference make, so the use has the last word, and
/// every other use stays as it is.
pub(crate) fn reference_of(node: &Value, store: &Store) -> Option<Arc<Value>> {
    let target = store.node(values::string(node, "schema")?)?;
    let Some(overrides) = values::list(node, OVERRIDES) else {
        return Some(target);
    };
    let mut mutations = values::list(&target, "mutations")
        .cloned()
        .unwrap_or_default();
    mutations.extend(overrides.iter().cloned());
    let mut used = (*target).clone();
    if let Some(map) = used.as_object_mut() {
        map.insert("mutations".into(), Value::Array(mutations));
    }
    Some(Arc::new(used))
}

/// The node a reference leads to, through any chain of references.
pub(crate) fn follow_node<'a>(node: &'a Value, store: &Store) -> Option<Followed<'a>> {
    if !node.is_object() {
        return None;
    }
    let Some(key) = values::string(node, "schema") else {
        return Some(Followed::Own(node));
    };
    let mut seen = vec![key.to_string()];
    let mut current = reference_of(node, store)?;
    loop {
        if !current.is_object() {
            return None;
        }
        let Some(key) = values::string(&current, "schema").map(str::to_string) else {
            return Some(Followed::Shared(current));
        };
        if seen.contains(&key) {
            return None;
        }
        seen.push(key);
        current = reference_of(&current, store)?;
    }
}

/// What a node says of a value: the node a reference leads to, and for one with variants, its
/// shared fields with those of the variant the value says it is. Without a value, the shared
/// fields alone.
pub(crate) fn resolve_node<'a>(
    node: &'a Value,
    store: &Store,
    value: Option<&Value>,
) -> Option<Followed<'a>> {
    let mut resolved = follow_node(node, store)?;
    // A variant can have variants of its own, though never more than a value can nest.
    for _ in 0..MAX_REFERENCE_DEPTH {
        match variants::variant_for(&resolved, value, store) {
            Some(variant) => resolved = Followed::Shared(Arc::new(variant)),
            None => break,
        }
    }
    Some(resolved)
}

/// What a node says with its references followed and its variants settled without a value,
/// borrowed where nothing changed it.
pub(crate) fn resolved<'a>(node: &'a Value, store: &Store) -> Option<Followed<'a>> {
    resolve_keyed(node, store).map(|(node, _)| node)
}

/// The same, with the key of the schema it is the entry of, none for a node that references
/// nothing. A walk that describes a schema stops at a key already on its way.
pub(crate) fn resolve_keyed<'a>(
    node: &'a Value,
    store: &Store,
) -> Option<(Followed<'a>, Option<String>)> {
    if !node.is_object() {
        return None;
    }
    // A node that references nothing is its own, so it is not copied to be read.
    if values::string(node, "schema").is_none() {
        return resolve_node(node, store, None).map(|resolved| (resolved, None));
    }
    let mut seen: Vec<String> = Vec::new();
    let mut current = Arc::new(node.clone());
    while let Some(key) = values::string(&current, "schema").map(str::to_string) {
        if seen.contains(&key) {
            return None;
        }
        current = reference_of(&current, store)?;
        seen.push(key);
    }
    let resolved = resolve_node(&current, store, None)?;
    let found = match resolved {
        Followed::Own(_) => current,
        Followed::Shared(shared) => shared,
    };
    Some((Followed::Shared(found), seen.last().cloned()))
}

/// A node's annotations, over those of the schema it references, so the reference's own win.
pub(crate) fn annotations_of(
    node: &Value,
    store: &Store,
    seen: &mut Vec<String>,
) -> Option<Map<String, Value>> {
    let own = values::map(node, "annotations").cloned();
    let Some(key) = values::string(node, "schema") else {
        return own;
    };
    if seen.iter().any(|item| item == key) {
        return own;
    }
    seen.push(key.to_string());
    let referenced =
        reference_of(node, store).and_then(|target| annotations_of(&target, store, seen));
    match (referenced, own) {
        (Some(mut referenced), Some(own)) => {
            referenced.extend(own);
            Some(referenced)
        }
        (referenced, own) => own.or(referenced),
    }
}

/// A title, which text that is empty or all white space is not.
pub(crate) fn own_title(annotations: &Map<String, Value>) -> Option<String> {
    annotations
        .get("title")?
        .as_str()
        .filter(|title| !values::trim(title).is_empty())
        .map(str::to_string)
}

pub(crate) fn title_of(node: &Value, store: &Store) -> Option<String> {
    own_title(&annotations_of(node, store, &mut Vec::new())?)
}

/// What an enum's options annotation says about one value, keyed by the value, or its JSON text.
pub(crate) fn option_entry<'a>(node: &'a Value, value: &Value) -> Option<&'a Map<String, Value>> {
    let options = values::child(node, "annotations")
        .and_then(|annotations| values::map(annotations, "options"))?;
    let key = value
        .as_str()
        .map_or_else(|| values::stringify(value), str::to_string);
    options.get(&key)?.as_object()
}

fn put_titles(params: &mut Map<String, Value>, entries: &[Option<Map<String, Value>>]) {
    let titles: Option<Vec<Value>> = entries
        .iter()
        .map(|entry| {
            entry
                .as_ref()
                .and_then(|entry| entry.get("title"))
                .filter(|title| title.is_string())
                .cloned()
        })
        .collect();
    if let Some(titles) = titles.filter(|titles| !titles.is_empty()) {
        params.insert("titles".into(), Value::Array(titles));
    }
}

/// Schema messages around a field: its own node's, and a referenced schema's root's.
pub(crate) fn own_scopes(
    node: Option<&Value>,
    base: usize,
    store: &Store,
    scopes: &mut Vec<Scope>,
    seen: &mut Vec<String>,
) {
    let Some(node) = node.filter(|node| node.is_object()) else {
        return;
    };
    if let Some(messages) = values::map(node, "messages") {
        scopes.push(Scope {
            messages: Arc::new(messages.clone()),
            base,
        });
    }
    if let Some(key) = values::string(node, "schema") {
        if !seen.iter().any(|item| item == key) {
            seen.push(key.to_string());
            if let Some(target) = reference_of(node, store) {
                own_scopes(Some(&target), base, store, scopes, seen);
            }
        }
    }
}

/// The kinds of value a branch takes, or none when the branch alone cannot say.
fn branch_kinds(resolved: &Value) -> Option<Vec<String>> {
    if values::list(resolved, "oneOf").is_some() {
        return None;
    }
    match values::child(resolved, "type") {
        Some(Value::Null) | Some(Value::Bool(false)) | None => {}
        Some(Value::String(text)) if text.is_empty() => {}
        Some(Value::String(text)) => {
            return Some(vec![if text == "integer" {
                "number".into()
            } else {
                text.clone()
            }])
        }
        Some(other) => return Some(vec![values::stringify(other)]),
    }
    if let Some(constant) = values::child(resolved, "const") {
        return Some(vec![values::kind_of(constant).to_string()]);
    }
    let options = values::list(resolved, "enum")?;
    let mut kinds: Vec<String> = Vec::new();
    for option in options {
        let kind = values::kind_of(option).to_string();
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    Some(kinds)
}

/// Whether a node is a `oneOf` whose every branch is a `const`, a list of choices like an `enum`.
pub(crate) fn is_const_list(node: &Value, store: &Store) -> bool {
    values::list(node, "oneOf").is_some_and(|branches| {
        !branches.is_empty()
            && branches.iter().all(|branch| {
                resolve_node(branch, store, None)
                    .is_some_and(|resolved| values::has(&resolved, "const"))
            })
    })
}

/// The one branch of a `oneOf` that takes a value's kind, or none when several do, none does, or
/// a branch cannot say what it takes.
pub(crate) fn sole_branch<'a>(node: &'a Value, value: &Value, store: &Store) -> Option<&'a Value> {
    let kind = values::kind_of(value);
    let mut sole = None;
    for branch in values::list(node, "oneOf")? {
        let kinds =
            resolve_node(branch, store, None).and_then(|resolved| branch_kinds(&resolved))?;
        if !kinds.iter().any(|known| known == kind) {
            continue;
        }
        if sole.is_some() {
            return None;
        }
        sole = Some(branch);
    }
    sole
}

fn compile_const_list(node: &Value) -> Validator {
    let branches = values::list(node, "oneOf").cloned().unwrap_or_default();
    Arc::new(move |value, run, at| {
        let store = run.store;
        let options: Vec<Value> = branches
            .iter()
            .map(|branch| {
                resolve_node(branch, store, None)
                    .and_then(|resolved| values::child(&resolved, "const").cloned())
                    .unwrap_or(Value::Null)
            })
            .collect();
        if options.iter().any(|option| values::same(value, option)) {
            return;
        }
        let entries: Vec<_> = branches
            .iter()
            .map(|branch| annotations_of(branch, store, &mut Vec::new()))
            .collect();
        let mut found = params([("options", Value::Array(options))]);
        put_titles(&mut found, &entries);
        report(run, at, "enum", found, None);
    })
}

/// The branch that takes each kind of value, when every branch can say what it takes and no kind repeats across them.
fn select_branch(branches: &[Value], store: &Store) -> Option<Vec<(String, usize)>> {
    let mut select: Vec<(String, usize)> = Vec::new();
    for (index, branch) in branches.iter().enumerate() {
        let kinds =
            resolve_node(branch, store, None).and_then(|resolved| branch_kinds(&resolved))?;
        for kind in kinds {
            match select.iter().find(|(known, _)| *known == kind) {
                Some((_, other)) if *other != index => return None,
                Some(_) => {}
                None => select.push((kind, index)),
            }
        }
    }
    Some(select)
}

type Kinds = Arc<Option<Vec<(String, usize)>>>;

/// What `select_branch` says of the branches in the schemas' current edition.
fn kinds_now(kept: &Mutex<Option<(u64, Kinds)>>, branches: &[Value], store: &Store) -> Kinds {
    // Read before the schemas, so older ones are never kept as a newer edition's.
    let edition = store.edition();
    if let Some((of, kinds)) = &*kept.lock().unwrap_or_else(|error| error.into_inner()) {
        if *of == edition {
            return Arc::clone(kinds);
        }
    }
    let kinds = Arc::new(select_branch(branches, store));
    *kept.lock().unwrap_or_else(|error| error.into_inner()) = Some((edition, Arc::clone(&kinds)));
    kinds
}

/// What a `oneOf` with variants keeps of them, until a branch or a constant leads elsewhere.
struct VariantCache {
    /// The schemas a branch that references one led to, since a reference can lead to another
    /// schema in a later datafile.
    targets: Vec<Option<Arc<Value>>>,
    found: Option<variants::Variants>,
    /// The edition the constants were last read at, since a field can reference another schema.
    at: AtomicU64,
    /// The node and validator of each choice, by the branch chosen, or -1 for none.
    settled: Mutex<HashMap<isize, (Arc<Value>, Validator)>>,
}

impl VariantCache {
    fn made(node: &Value, store: &Store) -> Arc<Self> {
        Arc::new(Self {
            // Read before what it counts for.
            at: AtomicU64::new(store.edition()),
            targets: targets_of(node, store),
            found: variants_of(node, store),
            settled: Mutex::new(HashMap::new()),
        })
    }

    fn holds(&self, node: &Value, store: &Store) -> bool {
        if !same_targets(&self.targets, &targets_of(node, store)) {
            return false;
        }
        let edition = store.edition();
        if self.at.load(Ordering::Relaxed) != edition {
            if !variants::same_variants(&self.found, &variants_of(node, store)) {
                return false;
            }
            self.at.store(edition, Ordering::Relaxed);
        }
        true
    }

    fn validator(&self, node: &Value, index: isize, store: &Store) -> Validator {
        if let Some((_, validate)) = self
            .settled
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&index)
        {
            return Arc::clone(validate);
        }
        let found = self.found.as_ref().expect("variants");
        let settled = Arc::new(variants::settle(node, found, index, store));
        let validate = compile_node(&settled, store);
        self.settled
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(index, (settled, Arc::clone(&validate)));
        validate
    }
}

fn targets_of(node: &Value, store: &Store) -> Vec<Option<Arc<Value>>> {
    values::list(node, "oneOf")
        .into_iter()
        .flatten()
        .map(|branch| {
            values::string(branch, "schema")
                .is_some()
                .then(|| store.node(values::string(branch, "schema").unwrap_or_default()))
                .flatten()
        })
        .collect()
}

fn same_targets(first: &[Option<Arc<Value>>], second: &[Option<Arc<Value>>]) -> bool {
    first.len() == second.len()
        && first
            .iter()
            .zip(second)
            .all(|(first, second)| match (first, second) {
                (Some(first), Some(second)) => Arc::ptr_eq(first, second),
                (None, None) => true,
                _ => false,
            })
}

fn compile_one_of(node: &Value, store: &Store) -> Validator {
    // Whether the branches are all constants depends on the schemas a branch references, which
    // can change without this node doing so, so it is decided on each call then.
    let leads_through_reference = values::list(node, "oneOf")
        .into_iter()
        .flatten()
        .any(|branch| values::string(branch, "schema").is_some());
    if !leads_through_reference && is_const_list(node, store) {
        return compile_const_list(node);
    }
    let constants = leads_through_reference.then(|| compile_const_list(node));
    let node = node.clone();
    let branch_nodes = values::list(&node, "oneOf").cloned().unwrap_or_default();
    let branches: Vec<Validator> = branch_nodes
        .iter()
        .map(|branch| compile_node(branch, store))
        .collect();
    // Tells the branches of this `oneOf` apart from any other's, compiled before or after.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let first = NEXT.fetch_add(branches.len(), Ordering::Relaxed);
    // Kept until a branch's reference resolves to another schema.
    let variants: Mutex<Arc<VariantCache>> = Mutex::new(VariantCache::made(&node, store));
    // The branch that takes each kind of value, kept until a schema changes, since a branch, or a
    // field that tells a branch's own branches apart, can reference one.
    let kinds: Mutex<Option<(u64, Kinds)>> = Mutex::new(None);
    Arc::new(move |value, run, at| {
        if let Some(constants) = &constants {
            if is_const_list(&node, run.store) {
                constants(value, run, at);
                return;
            }
        }
        let cache = {
            let mut cache = variants.lock().unwrap_or_else(|error| error.into_inner());
            if !cache.holds(&node, run.store) {
                *cache = VariantCache::made(&node, run.store);
            }
            Arc::clone(&cache)
        };
        // Objects told apart by a field: the one the value names judges it, with the shared fields.
        if let Some(found) = &cache.found {
            // Variants that lead to themselves, which lint refuses, fail closed where references do.
            if run.variant_depth >= MAX_REFERENCE_DEPTH {
                run.store.fail(run.schema, Failure::Depth);
                report(run, at, "refineError", Map::new(), None);
                return;
            }
            let validate = cache.validator(&node, found.chosen(value), run.store);
            run.variant_depth += 1;
            validate(value, run, at);
            run.variant_depth -= 1;
            return;
        }
        if let Some(select) = kinds_now(&kinds, &branch_nodes, run.store).as_ref() {
            // The value's type selects a branch, whose own issues are the ones reported.
            let kind = values::kind_of(value);
            match select.iter().find(|(known, _)| known == kind) {
                Some((_, selected)) => branches[*selected](value, run, at),
                None => report(
                    run,
                    at,
                    "oneOf",
                    params([("matches", Value::from(0))]),
                    None,
                ),
            }
            return;
        }
        let mut matches = 0;
        let mut taken = None;
        for (index, branch) in branches.iter().enumerate() {
            let tried = try_branch(first + index, &branch_nodes[index], branch, value, run, at);
            if !tried.0 {
                matches += 1;
                taken = Some((index, tried.1));
            }
        }
        if matches != 1 {
            report(
                run,
                at,
                "oneOf",
                params([("matches", Value::from(matches))]),
                None,
            );
        } else if let (Some(reading), Some((index, read))) = (run.reading, &taken) {
            reading.took(
                &node,
                value,
                &branch_nodes[*index],
                read.as_deref().unwrap_or(value),
                read.is_some(),
            );
        }
    })
}

/// Whether a branch can read what is beside its value, as a limit looked up by a field there does.
fn looks_beside(branch: &Value, store: &Store) -> bool {
    resolve_node(branch, store, None).is_some_and(|found| {
        values::has(&found, "oneOf")
            || mutations::has_mutations(&found)
            || !keywords::read_keywords(&found).is_empty()
    })
}

/// Whether a branch refuses a value, and the value as it read it where that differs. Branches that
/// lead to the same schema again, as a filter's or a tree's do, would try what is inside the value
/// once for each branch around it, twice as often with every level, so inside a reference an object
/// or a list is tried once by each branch, and answers the same from then on.
fn try_branch(
    branch: usize,
    node: &Value,
    validate: &Validator,
    value: &Value,
    run: &mut Run<'_>,
    at: &Position<'_>,
) -> (bool, Option<Rc<Value>>) {
    let key = (run.depth > 0 && (value.is_object() || value.is_array())).then(|| {
        let level = at.depth();
        TrialKey {
            branch,
            path: at.path(),
            depth: run.depth,
            variant_depth: run.variant_depth,
            followed: run
                .following
                .iter()
                .rev()
                .take_while(|(_, at_level)| *at_level == level)
                .map(|(key, _)| Arc::clone(key))
                .collect(),
        }
    });
    let reads = run.reading.is_some();
    // The items of a list see what is around the list, whatever the branch itself reads.
    let beside = at
        .around
        .filter(|_| reads && key.is_some() && (value.is_array() || looks_beside(node, run.store)));
    // Made before the first trial run, which shares it.
    let memo = Rc::clone(run.trials.get_or_insert_with(Rc::default));
    if let Some(key) = &key {
        let trials = memo.borrow();
        let known = trials.get(key).and_then(|trials| {
            trials.iter().find(|trial| {
                !reads || trial.given.as_ref() == Some(value) && trial.beside.as_ref() == beside
            })
        });
        if let Some(trial) = known {
            return (trial.failed, trial.read.clone());
        }
    }
    let mut trial = run.trial_run();
    // Each branch can exclude, trim or leave blank other fields than the next.
    let read = match run.reading.map(|reading| reading.read(node, value)) {
        Some(Cow::Owned(read)) => Some(Rc::new(read)),
        _ => None,
    };
    validate(read.as_deref().unwrap_or(value), &mut trial, at);
    if let Some(key) = key {
        memo.borrow_mut().entry(key).or_default().push(Trial {
            given: reads.then(|| value.clone()),
            beside: beside.cloned(),
            failed: trial.failed,
            read: read.clone(),
        });
    }
    (trial.failed, read)
}

/// The longest list whose items are compared in pairs for repeats.
const SHORT_LIST: usize = 16;

fn code_point_length(text: &str) -> usize {
    text.chars().count()
}

/// A keyword that holds a number, or none without one.
fn number_in(node: &Value, keyword: &str) -> Option<Number> {
    values::number(node, keyword).cloned()
}

/// A string's rules, with the lengths a node holds or the rules it read in their place.
fn compile_string(node: &Value) -> Typed {
    let own = lengths(node);
    let format = values::child(node, "format").cloned();
    let source = values::string(node, "pattern").map(str::to_string);
    let pattern = source.as_deref().and_then(patterns::compile);
    Arc::new(move |value, run, at, rules| {
        let Some(text) = value.as_str() else {
            return;
        };
        let read;
        let (min_length, max_length) = match rules {
            None => (&own.0, &own.1),
            Some(rules) => {
                read = lengths(rules);
                (&read.0, &read.1)
            }
        };
        if let Some(format) = &format {
            if !formats::matches_format(format, text) {
                report(
                    run,
                    at,
                    "format",
                    params([("format", format.clone())]),
                    None,
                );
            }
        }
        // The code points of text lie between a quarter of its bytes, rounded up, and all of them,
        // so they are counted only when those bounds leave a limit unsettled.
        let bytes = text.len();
        let low = bytes.div_ceil(4) as f64;
        let settled = min_length
            .as_ref()
            .map_or(true, |minimum| low >= minimum.as_f64().unwrap_or(0.0))
            && max_length.as_ref().map_or(true, |maximum| {
                (bytes as f64) <= maximum.as_f64().unwrap_or(f64::INFINITY)
            });
        if !settled {
            let length = code_point_length(text);
            if let Some(minimum) = min_length
                .as_ref()
                .filter(|minimum| (length as f64) < minimum.as_f64().unwrap_or(0.0))
            {
                report(
                    run,
                    at,
                    "minLength",
                    params([
                        ("minLength", Value::Number(minimum.clone())),
                        ("length", Value::from(length)),
                    ]),
                    None,
                );
            }
            if let Some(maximum) = max_length
                .as_ref()
                .filter(|maximum| (length as f64) > maximum.as_f64().unwrap_or(f64::INFINITY))
            {
                report(
                    run,
                    at,
                    "maxLength",
                    params([
                        ("maxLength", Value::Number(maximum.clone())),
                        ("length", Value::from(length)),
                    ]),
                    None,
                );
            }
        }
        if let Some(source) = &source {
            match &pattern {
                // A pattern the regex crate cannot compile fails closed, since no value can be shown to match it.
                None => {
                    run.store.fail(
                        run.schema,
                        Failure::Pattern {
                            pattern: source.clone(),
                        },
                    );
                    report(
                        run,
                        at,
                        "pattern",
                        params([("pattern", Value::from(source.as_str()))]),
                        None,
                    );
                }
                Some(regex) if !regex.is_match(text) => report(
                    run,
                    at,
                    "pattern",
                    params([("pattern", Value::from(source.as_str()))]),
                    None,
                ),
                _ => {}
            }
        }
    })
}

fn lengths(rules: &Value) -> (Option<Number>, Option<Number>) {
    (number_in(rules, "minLength"), number_in(rules, "maxLength"))
}

/// The keywords a number's rules hold, each only when it is a number.
struct Numbers {
    minimum: Option<Number>,
    maximum: Option<Number>,
    exclusive_minimum: Option<Number>,
    exclusive_maximum: Option<Number>,
    multiple_of: Option<Number>,
}

pub(crate) fn numbers_of(node: &Value) -> [Option<Number>; 5] {
    [
        number_in(node, "minimum"),
        number_in(node, "maximum"),
        number_in(node, "exclusiveMinimum"),
        number_in(node, "exclusiveMaximum"),
        number_in(node, "multipleOf"),
    ]
}

fn numbers(node: &Value) -> Numbers {
    let [minimum, maximum, exclusive_minimum, exclusive_maximum, multiple_of] = numbers_of(node);
    Numbers {
        minimum,
        maximum,
        exclusive_minimum,
        exclusive_maximum,
        multiple_of,
    }
}

fn compile_number(node: &Value) -> Typed {
    let own = numbers(node);
    Arc::new(move |value, run, at, rules| {
        let Some(number) = value.as_f64() else {
            return;
        };
        let read;
        let numbers = match rules {
            None => &own,
            Some(rules) => {
                read = self::numbers(rules);
                &read
            }
        };
        let limit = |bound: &Option<Number>| bound.as_ref().and_then(Number::as_f64);
        if let Some(minimum) = &numbers.minimum {
            if number < limit(&numbers.minimum).unwrap_or(f64::NEG_INFINITY) {
                report(
                    run,
                    at,
                    "minimum",
                    params([
                        ("minimum", Value::Number(minimum.clone())),
                        ("value", value.clone()),
                    ]),
                    None,
                );
            }
        }
        if let Some(maximum) = &numbers.maximum {
            if number > limit(&numbers.maximum).unwrap_or(f64::INFINITY) {
                report(
                    run,
                    at,
                    "maximum",
                    params([
                        ("maximum", Value::Number(maximum.clone())),
                        ("value", value.clone()),
                    ]),
                    None,
                );
            }
        }
        if let Some(bound) = &numbers.exclusive_minimum {
            if number <= limit(&numbers.exclusive_minimum).unwrap_or(f64::NEG_INFINITY) {
                report(
                    run,
                    at,
                    "exclusiveMinimum",
                    params([
                        ("exclusiveMinimum", Value::Number(bound.clone())),
                        ("value", value.clone()),
                    ]),
                    None,
                );
            }
        }
        if let Some(bound) = &numbers.exclusive_maximum {
            if number >= limit(&numbers.exclusive_maximum).unwrap_or(f64::INFINITY) {
                report(
                    run,
                    at,
                    "exclusiveMaximum",
                    params([
                        ("exclusiveMaximum", Value::Number(bound.clone())),
                        ("value", value.clone()),
                    ]),
                    None,
                );
            }
        }
        if let Some(multiple) = &numbers.multiple_of {
            let step = limit(&numbers.multiple_of).unwrap_or(f64::NAN);
            if number % step != 0.0 {
                report(
                    run,
                    at,
                    "multipleOf",
                    params([
                        ("multipleOf", Value::Number(multiple.clone())),
                        ("value", value.clone()),
                    ]),
                    None,
                );
            }
        }
    })
}

fn counts(rules: &Value) -> (Option<Number>, Option<Number>) {
    (number_in(rules, "minItems"), number_in(rules, "maxItems"))
}

fn compile_array(node: &Value, store: &Store) -> Typed {
    let own = counts(node);
    let items = values::child(node, "items").map(|items| compile_node(items, store));
    let unique = values::child(node, "uniqueItems") == Some(&Value::Bool(true));
    Arc::new(move |value, run, at, rules| {
        let Some(list) = value.as_array() else {
            return;
        };
        let read;
        let (min_items, max_items) = match rules {
            None => (&own.0, &own.1),
            Some(rules) => {
                read = counts(rules);
                (&read.0, &read.1)
            }
        };
        let count = list.len();
        if let Some(minimum) = min_items
            .as_ref()
            .filter(|minimum| (count as f64) < minimum.as_f64().unwrap_or(0.0))
        {
            report(
                run,
                at,
                "minItems",
                params([
                    ("minItems", Value::Number(minimum.clone())),
                    ("count", Value::from(count)),
                ]),
                None,
            );
        }
        if let Some(maximum) = max_items
            .as_ref()
            .filter(|maximum| (count as f64) > maximum.as_f64().unwrap_or(f64::INFINITY))
        {
            report(
                run,
                at,
                "maxItems",
                params([
                    ("maxItems", Value::Number(maximum.clone())),
                    ("count", Value::from(count)),
                ]),
                None,
            );
        }
        if unique {
            // A short list is compared in pairs, which costs no text. A longer one is found in one
            // pass, since the length of a list is the sender's to choose.
            let repeated = if count <= SHORT_LIST {
                (1..count).find(|&index| {
                    (0..index).any(|earlier| values::same_to(&list[earlier], &list[index], 0))
                })
            } else {
                let mut seen: HashSet<String> = HashSet::with_capacity(count);
                let mut text = String::new();
                list.iter().position(|item| {
                    text.clear();
                    values::text_of(item, 0, &mut text);
                    !seen.insert(text.clone())
                })
            };
            if let Some(repeated) = repeated {
                report(
                    run,
                    at,
                    "uniqueItems",
                    params([("index", Value::from(repeated))]),
                    None,
                );
            }
        }
        for (index, item) in list.iter().enumerate() {
            let position = at.item(index);
            match &items {
                Some(items) => items(item, run, &position),
                // An array without items holds strings only.
                None if !item.is_string() => report(
                    run,
                    &position,
                    "type",
                    params([
                        ("type", Value::from("string")),
                        ("received", Value::from(values::kind_of(item))),
                    ]),
                    None,
                ),
                None => {}
            }
        }
    })
}

/// Where a key an object has no field for sits, worded by the object's messages, without a title of its own.
fn untitled(at: &Position<'_>, key: &str) -> Position<'static> {
    let mut path = at.path();
    path.push(PathPart::Key(key.to_string()));
    Position::detached(path, lookup(at.mpath(), at.scopes(), None, None), None)
}

/// The keys an object requires for a value, in order, each with the key that asks for it, or none
/// for one `required` lists: those, then for each key of `dependentRequired` the value has, the
/// ones it brings. Each comes once.
pub(crate) fn required_keys(node: &Value, value: &Value) -> Vec<(String, Option<String>)> {
    let mut keys: Vec<(String, Option<String>)> = Vec::new();
    for key in values::list(node, "required").into_iter().flatten() {
        if let Some(key) = key.as_str() {
            if !keys.iter().any(|(known, _)| known == key) {
                keys.push((key.to_string(), None));
            }
        }
    }
    // In name order, so a key two others bring names the same one in every SDK.
    let dependent = values::map(node, "dependentRequired");
    let mut triggers: Vec<&String> = dependent.into_iter().flat_map(Map::keys).collect();
    triggers.sort();
    for trigger in triggers {
        let Some(brings) = dependent
            .and_then(|map| map.get(trigger))
            .and_then(Value::as_array)
        else {
            continue;
        };
        if child_of(value, trigger).is_none() {
            continue;
        }
        for key in brings.iter().filter_map(Value::as_str) {
            if !keys.iter().any(|(known, _)| known == key) {
                keys.push((key.to_string(), Some(trigger.clone())));
            }
        }
    }
    keys
}

/// The params of a missing key's issue, naming the key that asks for it when another does.
pub(crate) fn missing_params(key: &str, depends_on: Option<&str>) -> Map<String, Value> {
    match depends_on {
        None => params([("key", Value::from(key))]),
        Some(trigger) => params([
            ("key", Value::from(key)),
            ("dependentOn", Value::from(trigger)),
        ]),
    }
}

/// An object's validators by field. A few are found by comparing names, which costs less than
/// hashing the key of each value.
enum Fields {
    Few(Vec<(String, Validator)>),
    Many(HashMap<String, Validator>),
}

impl Fields {
    fn of(fields: Vec<(String, Validator)>) -> Self {
        if fields.len() > 12 {
            Self::Many(fields.into_iter().collect())
        } else {
            Self::Few(fields)
        }
    }

    fn get(&self, key: &str) -> Option<&Validator> {
        match self {
            Self::Few(fields) => fields
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, validate)| validate),
            Self::Many(fields) => fields.get(key),
        }
    }
}

fn compile_field(key: &str, node: &Value, store: &Store, kept: Option<&Kept>) -> Validator {
    let Some(kept) = kept else {
        return compile_node(node, store);
    };
    let lock = || kept.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((known, validate)) = lock().get(key) {
        if known == node {
            return Arc::clone(validate);
        }
    }
    let validate = compile_node(node, store);
    lock()
        .entry(key.to_string())
        .or_insert_with(|| (node.clone(), Arc::clone(&validate)));
    validate
}

fn compile_object(node: &Value, store: &Store, kept: Option<&Kept>) -> Typed {
    let properties = values::map(node, "properties").cloned();
    let compiled = Fields::of(
        properties
            .iter()
            .flatten()
            .map(|(key, property)| (key.clone(), compile_field(key, property, store, kept)))
            .collect(),
    );
    let node = node.clone();
    // Without `dependentRequired`, what an object requires is the same for every value.
    let required =
        (!values::child(&node, "dependentRequired").is_some_and(Value::is_object)).then(|| {
            required_keys(&node, &Value::Null)
                .into_iter()
                .filter(|(key, _)| {
                    !properties
                        .as_ref()
                        .and_then(|properties| properties.get(key))
                        .is_some_and(is_excluded)
                })
                .collect::<Vec<_>>()
        });
    let additional = values::child(&node, "additionalProperties").cloned();
    let open = additional == Some(Value::Bool(true));
    let compiled_additional = additional
        .as_ref()
        .filter(|additional| additional.is_object())
        .map(|additional| compile_node(additional, store));
    // Anything but true or a schema, false included, takes no key beyond properties.
    let closed = additional.is_some() && !open && compiled_additional.is_none();
    Arc::new(move |value, run, at, _| {
        let Some(object) = value.as_object() else {
            return;
        };
        // Each key the object requires must be there, whatever `properties` holds.
        let computed;
        let required = match &required {
            Some(required) => required,
            None => {
                computed = required_keys(&node, value);
                &computed
            }
        };
        for (key, depends_on) in required {
            if object.contains_key(key) {
                continue;
            }
            let field = properties
                .as_ref()
                .and_then(|properties| properties.get(key));
            // What does not apply is never asked for.
            if field.is_some_and(is_excluded) {
                continue;
            }
            report(
                run,
                &missing_field(at, key, field, run.store),
                "required",
                missing_params(key, depends_on.as_deref()),
                None,
            );
        }
        for (key, child) in object {
            if let Some(validate) = compiled.get(key) {
                validate(child, run, &at.child(Part::Key(key), key, Some(value)));
            } else if open {
                continue;
            } else if let Some(additional) = &compiled_additional {
                additional(child, run, &at.child(Part::Key(key), "*", Some(value)));
            } else if properties.is_some() || closed {
                // An extra key has no field of its own, so the object that rejects it words its issue, without a title.
                report(
                    run,
                    &untitled(at, key),
                    "additionalProperties",
                    params([("key", Value::from(key.as_str()))]),
                    None,
                );
            } else if !values::is_primitive(child) {
                // Without properties or additionalProperties, an object is flat.
                report(
                    run,
                    &untitled(at, key),
                    "type",
                    params([
                        ("type", Value::from("primitive")),
                        ("received", Value::from(values::kind_of(child))),
                    ]),
                    None,
                );
            }
        }
    })
}

#[derive(Clone, Copy)]
enum Kind {
    String,
    Integer,
    Number,
    Boolean,
    Array,
    Object,
}

impl Kind {
    fn of(name: &str) -> Option<Self> {
        Some(match name {
            "string" => Self::String,
            "integer" => Self::Integer,
            "number" => Self::Number,
            "boolean" => Self::Boolean,
            "array" => Self::Array,
            "object" => Self::Object,
            _ => return None,
        })
    }

    fn matches(self, value: &Value) -> bool {
        match self {
            Self::String => value.is_string(),
            Self::Integer => value.as_number().is_some_and(values::is_integer),
            Self::Number => value.is_number(),
            Self::Boolean => value.is_boolean(),
            Self::Array => value.is_array(),
            Self::Object => value.is_object(),
        }
    }
}

/// A node's rules by its type, which a value is judged by with the node's own keywords or with
/// the ones a read gave.
struct TypedRules {
    declared: Option<Value>,
    /// What the declared type is, none for a type the package does not know.
    kind: Option<Kind>,
    /// Whether the node has no keyword of a string's or a number's own, so judging its own keywords runs nothing.
    plain_text: bool,
    plain_number: bool,
    string: Option<Typed>,
    number: Option<Typed>,
    array: Option<Typed>,
    object: Option<Typed>,
}

impl TypedRules {
    fn judge(&self, value: &Value, run: &mut Run<'_>, at: &Position<'_>, rules: Option<&Value>) {
        if let Some(declared) = &self.declared {
            if !self.kind.is_some_and(|kind| kind.matches(value)) {
                report(
                    run,
                    at,
                    "type",
                    params([
                        ("type", declared.clone()),
                        ("received", Value::from(values::kind_of(value))),
                    ]),
                    None,
                );
                return;
            }
        }
        let validate = match value {
            Value::String(_) if rules.is_none() && self.plain_text => return,
            Value::Number(_) if rules.is_none() && self.plain_number => return,
            Value::String(_) => &self.string,
            Value::Number(_) => &self.number,
            Value::Array(_) => &self.array,
            Value::Object(_) => &self.object,
            _ => return,
        };
        if let Some(validate) = validate {
            validate(value, run, at, rules);
        }
    }
}

/// A node's rules by its type: the type itself, then the keywords that type takes. The first
/// judges with the node's own keywords, and the second with the ones a read gave.
fn compile_typed(node: &Value, store: &Store, kept: Option<&Kept>) -> (Validator, Typed) {
    // A type the package does not know, such as `null` or `"date"`, fails every value.
    let declared = values::child(node, "type").cloned();
    let name = declared.as_ref().and_then(Value::as_str);
    let kind = name.and_then(Kind::of);
    let applies = |own: &[&str]| match (&declared, name) {
        (None, _) => true,
        (Some(_), Some(kind)) => own.contains(&kind),
        (Some(_), None) => false,
    };
    // With a type, only its own keywords can apply, so only they are compiled.
    let parts = Arc::new(TypedRules {
        string: applies(&["string"]).then(|| compile_string(node)),
        number: applies(&["integer", "number"]).then(|| compile_number(node)),
        array: applies(&["array"]).then(|| compile_array(node, store)),
        object: applies(&["object"]).then(|| compile_object(node, store, kept)),
        plain_text: !["minLength", "maxLength", "format", "pattern"]
            .iter()
            .any(|keyword| values::has(node, keyword)),
        plain_number: ![
            "minimum",
            "maximum",
            "exclusiveMinimum",
            "exclusiveMaximum",
            "multipleOf",
        ]
        .iter()
        .any(|keyword| values::has(node, keyword)),
        declared,
        kind,
    });
    let own = Arc::clone(&parts);
    (
        Arc::new(move |value, run, at| own.judge(value, run, at, None)),
        Arc::new(move |value, run, at, rules| parts.judge(value, run, at, rules)),
    )
}

fn compile_rules(node: &Value, store: &Store, kept: Option<&Kept>) -> Validator {
    if let Some(reference) = values::string(node, "schema").map(str::to_string) {
        // A use that mutations around it changed keeps its own node, kept until the schema it leads to changes.
        let overridden = values::child(node, OVERRIDES).is_some();
        let key: Arc<str> = Arc::from(reference.as_str());
        let node = node.clone();
        let used: Mutex<Option<(Arc<Value>, Validator)>> = Mutex::new(None);
        return Arc::new(move |value, run, at| {
            let level = at.depth();
            // A walk only goes deeper into the value, so the same key at the same depth is the same value.
            if run.depth >= MAX_REFERENCE_DEPTH
                || run
                    .following
                    .iter()
                    .any(|(key, at_level)| *at_level == level && **key == *reference)
            {
                run.store.fail(run.schema, Failure::Depth);
                report(run, at, "refineError", Map::new(), None);
                return;
            }
            let resolved = if overridden {
                run.store.node(&reference).map(|target| {
                    let mut cached = used.lock().unwrap_or_else(|error| error.into_inner());
                    match &*cached {
                        Some((known, validate)) if Arc::ptr_eq(known, &target) => {
                            Arc::clone(validate)
                        }
                        _ => {
                            let validate = reference_of(&node, run.store)
                                .map_or_else(nothing, |used| compile_node(&used, run.store));
                            *cached = Some((target, Arc::clone(&validate)));
                            validate
                        }
                    }
                })
            } else {
                run.store.resolve(&reference).map(|(_, validate)| validate)
            };
            match resolved {
                Some(validate) => {
                    run.depth += 1;
                    run.following.push((Arc::clone(&key), level));
                    values::deeper(|| validate(value, run, at));
                    run.following.pop();
                    run.depth -= 1;
                }
                None => report(
                    run,
                    at,
                    "schemaNotFound",
                    params([("schema", Value::from(reference.as_str()))]),
                    None,
                ),
            }
        });
    }
    if values::list(node, "oneOf").is_some() {
        return compile_one_of(node, store);
    }
    let (own, of_type) = compile_typed(node, store, kept);
    // A listed date, timestamp or version must still be one, so its typed rules run after the value matches.
    let typed: Option<Validator> = values::has(node, "format").then(|| Arc::clone(&own));
    if let Some(constant) = values::child(node, "const").cloned() {
        return Arc::new(move |value, run, at| {
            if !values::same(value, &constant) {
                report(
                    run,
                    at,
                    "const",
                    params([("const", constant.clone())]),
                    None,
                );
            } else if let Some(typed) = &typed {
                typed(value, run, at);
            }
        });
    }
    let names = keywords::read_keywords(node);
    let enumerated = values::list(node, "enum").is_some();
    // Nothing below applies, so no copy of the node is kept for it.
    if names.is_empty() && !enumerated {
        return own;
    }
    let node = node.clone();
    let listed: Listed = {
        let node = node.clone();
        Arc::new(move |options, value, run, at| {
            if options.iter().any(|option| values::same(value, option)) {
                if let Some(typed) = &typed {
                    typed(value, run, at);
                }
                return;
            }
            let entries: Vec<Option<Map<String, Value>>> = options
                .iter()
                .map(|option| option_entry(&node, option).cloned())
                .collect();
            let mut found = params([("options", Value::Array(options.to_vec()))]);
            put_titles(&mut found, &entries);
            report(run, at, "enum", found, None);
        })
    };
    if !names.is_empty() {
        return Arc::new(move |value, run, at| {
            let found = keywords::resolve_keywords(&node, &names, run.reader, at.around);
            if let Some(problem) = found.problem {
                run.store.fail(
                    run.schema,
                    Failure::Read {
                        code: problem.code,
                        keyword: problem.keyword,
                        read: problem.read,
                    },
                );
                report(run, at, "refineError", Map::new(), None);
                return;
            }
            for (keyword, read) in found.skipped {
                run.store
                    .fail(run.schema, Failure::Skipped { keyword, read });
            }
            match values::list(&found.rules, "enum") {
                Some(options) => listed(options, value, run, at),
                None => of_type(value, run, at, Some(&found.rules)),
            }
        });
    }
    if enumerated {
        let options = values::list(&node, "enum").cloned().unwrap_or_default();
        // Text among many texts is found by hash, and anything else, or text not found, by the
        // deep comparison, which also words the issue.
        let without_format = !values::has(&node, "format");
        let texts: Option<HashSet<String>> =
            (options.len() > 4 && options.iter().all(Value::is_string)).then(|| {
                options
                    .iter()
                    .filter_map(|option| option.as_str().map(str::to_string))
                    .collect()
            });
        return Arc::new(move |value, run, at| {
            if let (Some(texts), Some(text)) = (&texts, value.as_str()) {
                if without_format && texts.contains(text) {
                    return;
                }
            }
            listed(&options, value, run, at)
        });
    }
    own
}

/// The value at a dot path inside a value, for input leaves, or none when absent.
pub(crate) fn read_input(value: &Value, path: &str) -> Option<Value> {
    let parts: Vec<&str> = path.split('.').collect();
    let mut current = value;
    for (position, part) in parts.iter().enumerate() {
        current = match current {
            Value::Object(object) => object.get(*part)?,
            Value::Array(list) => {
                // A list's own keys are its indexes and its length, as JavaScript reads items.0.name.
                if *part == "length" {
                    // A number has no keys, so the length ends the path.
                    return (position + 1 == parts.len()).then(|| Value::from(list.len()));
                }
                list.get(crate::paths::index_of(part)?)?
            }
            _ => return None,
        };
    }
    Some(current.clone())
}

pub(crate) fn input_reader(value: &Value) -> ConditionReader {
    shared_reader(Arc::new(value.clone()))
}

/// The reader of a value that is shared already, which costs no copy of it.
pub(crate) fn shared_reader(value: Arc<Value>) -> ConditionReader {
    Arc::new(move |path: &str| read_input(&value, path))
}

struct Variant {
    validate: Option<Validator>,
    rules: Value,
    matched: Vec<usize>,
    failure: Option<String>,
}

/// How many combinations of matching mutations a node keeps before it starts again, since values
/// choose which match.
const MAX_COMBINATIONS: usize = 256;

/// The validators of an object's fields, by key, with the node each was made from, which every
/// combination of its mutations that leaves the field alone shares.
type Kept = Mutex<HashMap<String, (Value, Validator)>>;

/// A node whose rules change under conditions: each value is validated against the node with
/// every mutation whose conditions match applied, in order. Each combination of matches compiles
/// once and is kept for the node. An issue whose rule a matching mutation set or changed names
/// the last such mutation.
fn compile_mutations(node: &Value) -> Validator {
    let node = node.clone();
    let mutations = values::list(&node, "mutations")
        .cloned()
        .unwrap_or_default();
    let variants: Mutex<HashMap<String, Arc<Variant>>> = Mutex::new(HashMap::new());
    let kept = Kept::default();
    Arc::new(move |value, run, at| {
        let id = matching_mutations(&node, value, run.matcher);
        let cached = variants
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&id)
            .cloned();
        let variant = match cached {
            Some(variant) => variant,
            None => {
                let variant = Arc::new(match mutated_rules(&node, &id) {
                    Ok(rules) => Variant {
                        validate: Some(compile_node_sharing(&rules, run.store, Some(&kept))),
                        rules,
                        matched: matched(&id),
                        failure: None,
                    },
                    Err(error) => Variant {
                        validate: None,
                        rules: Value::Null,
                        matched: Vec::new(),
                        failure: Some(error),
                    },
                });
                let mut variants = variants.lock().unwrap_or_else(|error| error.into_inner());
                if variants.len() >= MAX_COMBINATIONS {
                    variants.clear();
                }
                variants.insert(id, Arc::clone(&variant));
                variant
            }
        };
        let Some(validate) = &variant.validate else {
            // Operations the interpreter refuses fail closed: no value can be shown to meet rules nobody can read.
            run.store.fail(
                run.schema,
                Failure::Mutation {
                    error: variant.failure.clone().unwrap_or_default(),
                },
            );
            report(run, at, "refineError", Map::new(), None);
            return;
        };
        let start = run.issues.len();
        validate(value, run, at);
        // Without a matching mutation, no issue names one.
        if variant.matched.is_empty() {
            return;
        }
        for position in start..run.issues.len() {
            // A mutation inside the node applies last, so its claim stands.
            if run.issues[position].mutation.is_some() {
                continue;
            }
            let (code, issue_params, relative) = {
                let issue = &run.issues[position];
                (
                    issue.code.clone(),
                    issue.params.clone(),
                    issue.path.get(at.depth()..).unwrap_or(&[]).to_vec(),
                )
            };
            // An issue entry's issue sits at its own path, so the mutation is one that changed `issues`.
            let refine = code == "refine";
            let (rule, whole) = if refine {
                (Vec::new(), false)
            } else {
                mutations::rule_of(&variant.rules, &relative, &code, &issue_params, run.store)
            };
            for &index in variant.matched.iter().rev() {
                let mutation = &mutations[index];
                let sets = values::list(mutation, "operations")
                    .into_iter()
                    .flatten()
                    .any(|operation| {
                        let path = values::list(operation, "path").map_or(&[][..], Vec::as_slice);
                        let reached = if refine {
                            path.iter().any(|part| part.as_str() == Some("issues"))
                        } else {
                            mutations::reaches(path, &rule, whole)
                        };
                        reached && mutations::asks_for(operation, &rule, &code, &issue_params)
                    });
                if sets {
                    run.issues[position].mutation =
                        values::string(mutation, "key").map(str::to_string);
                    break;
                }
            }
        }
    })
}

/// Conditions as a tree, since datafiles can carry them as JSON text, as features' are. As the
/// SDK reads it, white space may come first.
pub(crate) fn condition_tree(conditions: &Value) -> Option<std::borrow::Cow<'_, Value>> {
    let Value::String(text) = conditions else {
        return Some(Cow::Borrowed(conditions));
    };
    let trimmed = text.trim_start_matches(values::is_space);
    if !trimmed.starts_with(['{', '[', '"']) {
        return Some(Cow::Borrowed(conditions));
    }
    serde_json::from_str(text).ok().map(Cow::Owned)
}

/// Whether conditions read anything but the value validated: a segment, an attribute, a variable or a feature.
pub(crate) fn reads_outside(conditions: &Value) -> bool {
    let Some(tree) = condition_tree(conditions) else {
        return false;
    };
    match &*tree {
        Value::Array(items) => items.iter().any(reads_outside),
        Value::Object(map) => {
            let groups: Vec<&Value> = ["and", "or", "not"]
                .iter()
                .filter_map(|group| map.get(*group))
                .collect();
            if !groups.is_empty() {
                return groups.into_iter().any(reads_outside);
            }
            !map.contains_key("input")
                || map
                    .get("valueFrom")
                    .and_then(Value::as_object)
                    .is_some_and(|from| !from.contains_key("input"))
        }
        Value::String(text) => text != "*",
        _ => false,
    }
}

/// An entry's `params` for its message: each literal as written, and each read answered, an
/// `{ input }` from the value at the entry's node. One with no value is left out, so the message
/// fills it with nothing.
fn entry_params(
    params: &Map<String, Value>,
    value: &Value,
    read: Reader<'_>,
) -> Map<String, Value> {
    let mut resolved = Map::new();
    for (name, param) in params {
        if name == "refine" || name == "title" {
            continue;
        }
        let found = match param.as_object() {
            Some(source) => keywords::read_source(source, read, Some(value)),
            None => Some(param.clone()),
        };
        if let Some(found) = found {
            resolved.insert(name.clone(), found);
        }
    }
    resolved
}

/// Whether `inner`, a path relative to an object, is `outer` or a path inside it.
fn at_or_inside(inner: &[PathPart], outer: &[String]) -> bool {
    inner.len() >= outer.len()
        && outer
            .iter()
            .zip(inner)
            .all(|(part, own)| own.to_string() == *part)
}

/// An object's issues: after its own rules, each entry whose conditions match reports its issue
/// at its path, with that field's title and the messages around it. An entry waits while an issue
/// of shape sits at or inside its path, or anywhere in the object for an entry without one, as a
/// check in code does, or at or inside a field its conditions read, whose value it could not trust.
fn compile_issues(node: &Value, rules: Validator) -> Validator {
    let node = node.clone();
    let entries = values::list(&node, "issues").cloned().unwrap_or_default();
    let waits: Vec<Vec<Vec<String>>> = entries
        .iter()
        .map(|entry| {
            let mut own: Vec<Vec<String>> = vec![values::string(entry, "path")
                .filter(|path| !path.is_empty())
                .map(|path| path.split('.').map(str::to_string).collect())
                .unwrap_or_default()];
            crate::views::inputs_of(
                values::child(entry, "conditions").unwrap_or(&Value::Null),
                &mut |read| own.push(read.split('.').map(str::to_string).collect()),
            );
            own
        })
        .collect();
    Arc::new(move |value, run, at| {
        let before = run.shapes.len();
        run.watching += 1;
        rules(value, run, at);
        run.watching -= 1;
        if !value.is_object() || run.entries_above.is_some_and(|above| at.depth() >= above) {
            return;
        }
        let shapes_found: Vec<Vec<PathPart>> = run.shapes[before..]
            .iter()
            .map(|path| path[at.depth().min(path.len())..].to_vec())
            .collect();
        // `input` reads the value at this node, as a mutation's conditions do.
        let reader = input_reader(value);
        for (index, entry) in entries.iter().enumerate() {
            if shapes_found
                .iter()
                .any(|path| waits[index].iter().any(|wait| at_or_inside(path, wait)))
            {
                continue;
            }
            if !entry.is_object()
                || !(run.matcher)(
                    values::child(entry, "conditions").unwrap_or(&Value::Null),
                    &reader,
                )
            {
                continue;
            }
            // The entry's own path, read once with the fields it waits for.
            let parts = &waits[index][0];
            if run
                .reading
                .is_some_and(|reading| reading.excludes(&node, parts, value))
            {
                continue;
            }
            let mut scopes = at.scopes();
            let mpath_depth = at.message_depth();
            let mut field: Option<Value> = Some(node.clone());
            let mut held: Option<Value> = Some(value.clone());
            for (depth, part) in parts.iter().enumerate() {
                field = field.as_ref().and_then(|field| {
                    resolve_node(field, run.store, held.as_ref()).and_then(|resolved| {
                        values::map(&resolved, "properties")?.get(part).cloned()
                    })
                });
                held = held.as_ref().and_then(|held| child_of(held, part).cloned());
                own_scopes(
                    field.as_ref(),
                    mpath_depth + depth + 1,
                    run.store,
                    &mut scopes,
                    &mut Vec::new(),
                );
            }
            let title = if parts.is_empty() {
                at.title()
            } else {
                field.as_ref().and_then(|field| title_of(field, run.store))
            };
            let mut path = at.path();
            path.extend(parts.iter().map(|part| PathPart::Key(part.clone())));
            let mut mpath = at.mpath();
            mpath.extend(parts.iter().cloned());
            let target = Position::detached(
                path,
                lookup(
                    mpath,
                    scopes,
                    title,
                    values::string(entry, "message").map(str::to_string),
                ),
                None,
            );
            let key = values::child(entry, "key").cloned().unwrap_or(Value::Null);
            // The entry's own params, read only now that it reports, never over `refine` or `title`.
            let mut found = values::map(entry, "params")
                .map(|params| entry_params(params, value, run.reader))
                .unwrap_or_default();
            found.insert("refine".into(), key);
            report(run, &target, "refine", found, None);
        }
    })
}

/// The keys a delivered node may hold in this release: the keywords this package reads, and what
/// sits beside them. Datafiles carry no authoring keys, so any other key is a keyword from a newer release.
const KNOWN_KEYS: [&str; 33] = [
    "type",
    "schema",
    "oneOf",
    "format",
    "enum",
    "const",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "pattern",
    "items",
    "minItems",
    "maxItems",
    "uniqueItems",
    "properties",
    "required",
    "dependentRequired",
    "additionalProperties",
    "excluded",
    "blank",
    "trim",
    "messages",
    "annotations",
    "mutations",
    "issues",
    "hash",
    OVERRIDES,
    crate::variants::UNCHOSEN,
    ANY_VALUE,
];

/// The keywords that hold a list, so anything else in one is from a newer release, such as a read.
const LIST_KEYWORDS: [&str; 4] = ["required", "oneOf", "mutations", "issues"];

/// A keyword that holds a list, `dependentRequired`, whose fields each do, or one that says how
/// a field is read, when it holds anything else.
fn unknown_shape(node: &Value) -> Option<String> {
    for keyword in LIST_KEYWORDS {
        if values::child(node, keyword).is_some_and(|value| !value.is_array()) {
            return Some(keyword.to_string());
        }
    }
    for (keyword, allowed) in [
        ("excluded", &[Value::Bool(true), Value::Bool(false)][..]),
        ("trim", &[Value::Bool(true), Value::Bool(false)][..]),
        ("blank", &[Value::from("absent"), Value::from("value")][..]),
    ] {
        if values::child(node, keyword).is_some_and(|value| !allowed.contains(value)) {
            return Some(keyword.to_string());
        }
    }
    let dependent = values::child(node, "dependentRequired")?;
    let Some(dependent) = dependent.as_object() else {
        return Some("dependentRequired".into());
    };
    dependent
        .iter()
        .find(|(_, value)| !value.is_array())
        .map(|(key, _)| format!("dependentRequired.{key}"))
}

/// What a node holds that this release cannot read, a key or a `format`: its name, and the format.
fn unsupported_keyword(node: &Value) -> Option<(String, Option<String>)> {
    let map = node.as_object()?;
    if let Some(key) = map.keys().find(|key| !KNOWN_KEYS.contains(&key.as_str())) {
        return Some((key.clone(), None));
    }
    if let Some(read) = unknown_shape(node).or_else(|| keywords::unsupported_read(node)) {
        return Some((read, None));
    }
    let format = map.get("format")?;
    (!formats::is_known(format)).then(|| {
        (
            "format".to_string(),
            Some(
                format
                    .as_str()
                    .map_or_else(|| values::stringify(format), str::to_string),
            ),
        )
    })
}

/// The first construct in a node's mutations' and issue entries' conditions that the SDK does not know.
fn unsupported_conditions(node: &Value, store: &Store) -> Option<String> {
    let reader: featurevisor::ConditionReader = Arc::new(|_: &str| None);
    let readers = HashMap::from([("input".to_string(), reader)]);
    for keyword in ["mutations", "issues"] {
        for entry in values::list(node, keyword).into_iter().flatten() {
            if !entry.is_object() {
                continue;
            }
            let conditions = values::child(entry, "conditions").unwrap_or(&Value::Null);
            if let Some(construct) = store.api.find_unsupported_condition(conditions, &readers) {
                return Some(construct);
            }
        }
    }
    None
}

/// Compiles a schema node into a validator, with its messages and title in scope.
pub(crate) fn compile_node(node: &Value, store: &Store) -> Validator {
    compile_node_sharing(node, store, None)
}

fn compile_node_sharing(node: &Value, store: &Store, kept: Option<&Kept>) -> Validator {
    if !node.is_object() || values::has(node, ANY_VALUE) {
        return nothing();
    }
    // A keyword from a newer release fails the node closed, rather than letting through what its rule would refuse.
    if let Some((keyword, format)) = unsupported_keyword(node) {
        return Arc::new(move |_, run, at| {
            run.store.fail(
                run.schema,
                Failure::Keyword {
                    keyword: keyword.clone(),
                    format: format.clone(),
                    construct: None,
                },
            );
            report(run, at, "refineError", Map::new(), None);
        });
    }
    // Conditions the SDK cannot read would not match, so a rule that tightens what the node accepts
    // would let through what it refuses: the node fails closed instead.
    if let Some(construct) = unsupported_conditions(node, store) {
        return Arc::new(move |_, run, at| {
            run.store.fail(
                run.schema,
                Failure::Keyword {
                    keyword: "conditions".to_string(),
                    format: None,
                    construct: Some(construct.clone()),
                },
            );
            report(run, at, "refineError", Map::new(), None);
        });
    }
    if has_mutations(node) {
        return compile_mutations(node);
    }
    let mut rules = compile_rules(node, store, kept);
    if values::list(node, "issues").is_some_and(|issues| !issues.is_empty()) {
        rules = compile_issues(node, rules);
    }
    let messages = values::map(node, "messages").cloned().map(Arc::new);
    let title = values::map(node, "annotations").and_then(own_title);
    if messages.is_none() && title.is_none() {
        return rules;
    }
    Arc::new(move |value, run, at| {
        let scope = messages.as_ref().map(|messages| Scope {
            messages: Arc::clone(messages),
            base: at.message_depth(),
        });
        // A reference's own title wins over the title of the schema it references.
        let own = if at.title().is_some() {
            None
        } else {
            title.clone()
        };
        rules(value, run, &at.with(scope, own));
    })
}
