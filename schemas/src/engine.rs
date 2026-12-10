//! Compiles schema nodes, as the datafile holds them, into validators: the port of the JavaScript package's engine.

use crate::issues::Issue;
use crate::messages::{self, Lookup, Scope, Sources};
use crate::paths::PathPart;
use crate::patterns;
use crate::store::Store;
use crate::values;
use crate::Translator;
use featurevisor::{
    apply_variable_operations, get_portable_timestamp, is_valid_version, ConditionReader,
    VariableMutationOperation, VariableValue,
};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// One validation: where issues go and how they are worded.
pub(crate) struct Run<'a> {
    pub schema: &'a str,
    pub sources: &'a Sources,
    pub translate: Option<&'a Translator>,
    pub store: &'a Store,
    pub issues: Vec<Issue>,
    pub trial: bool,
    pub failed: bool,
    // The paths of the issues of shape found so far, which hold back the issues entries that read them.
    pub shapes: Vec<Vec<PathPart>>,
    // How many references the walk follows at this point, which only a value nested as deep can need.
    pub depth: usize,
    // Answers conditions in the schema's package evaluation, with the context its modules leave.
    pub matcher: Matcher<'a>,
    // Whether the evaluation has failed, a condition it read having failed, so no
    // issue is kept or worded: the value fails closed whatever the rules found.
    pub halted: &'a dyn Fn() -> bool,
}

fn never() -> bool {
    false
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
            halted: &never,
            issues: Vec::new(),
            trial: false,
            failed: false,
            shapes: Vec::new(),
            depth: 0,
        }
    }

    fn trial_run(&self) -> Run<'a> {
        Run {
            issues: Vec::new(),
            trial: true,
            failed: false,
            shapes: Vec::new(),
            ..*self
        }
    }
}

/// Where a validator is in the value, and how issues there are worded.
#[derive(Clone)]
pub(crate) struct Position {
    pub path: Vec<PathPart>,
    pub lookup: Lookup,
}

impl Position {
    fn child(&self, part: PathPart, mpath: &str) -> Self {
        let mut path = self.path.clone();
        path.push(part);
        let mut lookup_path = self.lookup.mpath.clone();
        lookup_path.push(mpath.to_string());
        Self {
            path,
            lookup: lookup(lookup_path, self.lookup.scopes.clone(), None, None),
        }
    }
}

pub(crate) type Validator = Arc<dyn Fn(&Value, &mut Run<'_>, &Position) + Send + Sync>;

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
const TYPES: [&str; 6] = ["string", "integer", "number", "boolean", "array", "object"];
/// The most references a validation follows inside one another, which limits how
/// deep a value can nest through them: a tree whose nodes each reference the tree's
/// schema can be 128 levels deep. A loop of references at one value, which lint
/// rejects, reaches the limit too. Past it, and before a stack overflow could abort
/// the process, the walk fails closed.
const MAX_REFERENCE_DEPTH: usize = 128;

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
    at: &Position,
    code: &str,
    mut params: Map<String, Value>,
    own: Option<&str>,
) {
    run.failed = true;
    if SHAPE_CODES.contains(&code) {
        run.shapes.push(at.path.clone());
    }
    // Nothing words an issue of an evaluation that failed, so no application code runs for it.
    if run.trial || (run.halted)() {
        return;
    }
    // The field's title, so a message can say {title} is required.
    if let Some(title) = &at.lookup.title {
        params.insert("title".into(), Value::String(title.clone()));
    }
    let message = messages::choose(code, &params, &at.path, &at.lookup, run.sources, own);
    run.issues.push(Issue {
        message,
        path: at.path.clone(),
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
    at: &Position,
    key: &str,
    field: Option<&Value>,
    store: &Store,
) -> Position {
    let mut mpath = at.lookup.mpath.clone();
    mpath.push(key.to_string());
    let mut scopes = at.lookup.scopes.clone();
    own_scopes(field, mpath.len(), store, &mut scopes, &mut Vec::new());
    let mut path = at.path.clone();
    path.push(PathPart::Key(key.to_string()));
    Position {
        path,
        lookup: lookup(
            mpath,
            scopes,
            field.and_then(|field| title_of(field, store)),
            None,
        ),
    }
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
    let referenced = store
        .node(key)
        .and_then(|target| annotations_of(&target, store, seen));
    match (referenced, own) {
        (Some(mut referenced), Some(own)) => {
            referenced.extend(own);
            Some(referenced)
        }
        (referenced, own) => own.or(referenced),
    }
}

pub(crate) fn title_of(node: &Value, store: &Store) -> Option<String> {
    annotations_of(node, store, &mut Vec::new())?
        .get("title")?
        .as_str()
        .map(str::to_string)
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
            if let Some(target) = store.node(key) {
                own_scopes(Some(&target), base, store, scopes, seen);
            }
        }
    }
}

/// The node a reference resolves to, through any chain of references.
pub(crate) fn resolve_node(node: &Value, store: &Store) -> Option<Arc<Value>> {
    resolve_keyed(node, store).map(|(resolved, _)| resolved)
}

/// The node a reference resolves to, with the key of the schema it is the entry of, none for a node
/// that references nothing. A walk that describes a schema stops at a key already on its way.
pub(crate) fn resolve_keyed(node: &Value, store: &Store) -> Option<(Arc<Value>, Option<String>)> {
    let mut seen: Vec<String> = Vec::new();
    let mut current = Arc::new(node.clone());
    loop {
        if !current.is_object() {
            return None;
        }
        let Some(key) = values::string(&current, "schema").map(str::to_string) else {
            return Some((current, seen.last().cloned()));
        };
        if seen.contains(&key) {
            return None;
        }
        current = store.node(&key)?;
        seen.push(key);
    }
}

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

/// Whether a node is a oneOf whose every branch is a const, a list of choices like an enum.
pub(crate) fn is_const_list(node: &Value, store: &Store) -> bool {
    values::list(node, "oneOf").is_some_and(|branches| {
        !branches.is_empty()
            && branches.iter().all(|branch| {
                resolve_node(branch, store).is_some_and(|resolved| values::has(&resolved, "const"))
            })
    })
}

fn compile_const_list(node: &Value) -> Validator {
    let branches = values::list(node, "oneOf").cloned().unwrap_or_default();
    Arc::new(move |value, run, at| {
        let store = run.store;
        let options: Vec<Value> = branches
            .iter()
            .map(|branch| {
                resolve_node(branch, store)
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
        let kinds = resolve_node(branch, store).and_then(|resolved| branch_kinds(&resolved))?;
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

fn compile_one_of(node: &Value, store: &Store) -> Validator {
    if is_const_list(node, store) {
        return compile_const_list(node);
    }
    let branch_nodes = values::list(node, "oneOf").cloned().unwrap_or_default();
    let branches: Vec<Validator> = branch_nodes
        .iter()
        .map(|branch| compile_node(branch, store))
        .collect();
    // Without a reference among the branches, what each takes cannot change, so it is worked out once.
    let fixed = branch_nodes
        .iter()
        .all(|branch| values::string(branch, "schema").is_none())
        .then(|| select_branch(&branch_nodes, store));
    Arc::new(move |value, run, at| {
        // Read each time otherwise, since a branch's reference can resolve to another schema.
        let current;
        let select = match &fixed {
            Some(select) => select.as_ref(),
            None => {
                current = select_branch(&branch_nodes, run.store);
                current.as_ref()
            }
        };
        if let Some(select) = select {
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
        for branch in &branches {
            let mut trial = run.trial_run();
            branch(value, &mut trial, at);
            if !trial.failed {
                matches += 1;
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
        }
    })
}

fn compile_string(node: &Value) -> Validator {
    let min_length = values::number(node, "minLength").cloned();
    let max_length = values::number(node, "maxLength").cloned();
    let format = values::string(node, "format").map(str::to_string);
    let source = values::string(node, "pattern").map(str::to_string);
    let pattern = source.as_deref().and_then(patterns::compile);
    Arc::new(move |value, run, at| {
        let Some(text) = value.as_str() else {
            return;
        };
        match format.as_deref() {
            Some("date-time") if get_portable_timestamp(text).is_none() => report(
                run,
                at,
                "format",
                params([("format", Value::from("date-time"))]),
                None,
            ),
            Some("semver") if !is_valid_version(text) => report(
                run,
                at,
                "format",
                params([("format", Value::from("semver"))]),
                None,
            ),
            _ => {}
        }
        if min_length.is_some() || max_length.is_some() {
            let length = text.chars().count();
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
                    run.store.unsupported_pattern(source);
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

fn compile_number(node: &Value) -> Validator {
    let minimum = values::number(node, "minimum").cloned();
    let maximum = values::number(node, "maximum").cloned();
    Arc::new(move |value, run, at| {
        let Some(number) = value.as_f64() else {
            return;
        };
        if let Some(minimum) = minimum
            .as_ref()
            .filter(|minimum| number < minimum.as_f64().unwrap_or(f64::NEG_INFINITY))
        {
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
        if let Some(maximum) = maximum
            .as_ref()
            .filter(|maximum| number > maximum.as_f64().unwrap_or(f64::INFINITY))
        {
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
    })
}

fn compile_array(node: &Value, store: &Store) -> Validator {
    let min_items = values::number(node, "minItems").cloned();
    let max_items = values::number(node, "maxItems").cloned();
    let items = values::child(node, "items").map(|items| compile_node(items, store));
    let unique = values::child(node, "uniqueItems") == Some(&Value::Bool(true));
    Arc::new(move |value, run, at| {
        let Some(list) = value.as_array() else {
            return;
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
            if let Some(repeated) = (1..count)
                .find(|&index| (0..index).any(|earlier| values::same(&list[earlier], &list[index])))
            {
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
            let position = at.child(PathPart::Index(index), "[]");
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
fn untitled(at: &Position, key: &str) -> Position {
    let mut path = at.path.clone();
    path.push(PathPart::Key(key.to_string()));
    Position {
        path,
        lookup: lookup(
            at.lookup.mpath.clone(),
            at.lookup.scopes.clone(),
            None,
            None,
        ),
    }
}

fn compile_object(node: &Value, store: &Store) -> Validator {
    let properties = values::map(node, "properties").cloned();
    let compiled: HashMap<String, Validator> = properties
        .iter()
        .flatten()
        .map(|(key, property)| (key.clone(), compile_node(property, store)))
        .collect();
    let required: Vec<String> = values::list(node, "required")
        .map(|required| {
            required
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let additional = values::child(node, "additionalProperties").cloned();
    let open = additional == Some(Value::Bool(true));
    let compiled_additional = additional
        .as_ref()
        .filter(|additional| additional.is_object())
        .map(|additional| compile_node(additional, store));
    // Anything but true or a schema, false included, takes no key beyond properties.
    let closed = additional.is_some() && !open && compiled_additional.is_none();
    Arc::new(move |value, run, at| {
        let Some(object) = value.as_object() else {
            return;
        };
        // Each key `required` lists must be there, whatever `properties` holds.
        for key in &required {
            if object.contains_key(key) {
                continue;
            }
            let field = properties
                .as_ref()
                .and_then(|properties| properties.get(key));
            report(
                run,
                &missing_field(at, key, field, run.store),
                "required",
                params([("key", Value::from(key.as_str()))]),
                None,
            );
        }
        for (key, child) in object {
            if let Some(validate) = compiled.get(key) {
                validate(child, run, &at.child(PathPart::Key(key.clone()), key));
            } else if open {
                continue;
            } else if let Some(additional) = &compiled_additional {
                additional(child, run, &at.child(PathPart::Key(key.clone()), "*"));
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

fn type_matches(kind: &str, value: &Value) -> bool {
    match kind {
        "string" => value.is_string(),
        "integer" => value.as_number().is_some_and(values::is_integer),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => false,
    }
}

fn compile_rules(node: &Value, store: &Store) -> Validator {
    if let Some(reference) = values::string(node, "schema").map(str::to_string) {
        return Arc::new(move |value, run, at| {
            if run.depth >= MAX_REFERENCE_DEPTH {
                run.store.reference_too_deep(run.schema);
                report(run, at, "refineError", Map::new(), None);
                return;
            }
            match run.store.resolve(&reference) {
                Some((_, validate)) => {
                    run.depth += 1;
                    validate(value, run, at);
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
    // A listed timestamp must still be one, so its typed rules run after the value matches.
    let typed =
        (values::string(node, "format") == Some("date-time")).then(|| compile_typed(node, store));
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
    if let Some(options) = values::list(node, "enum").cloned() {
        let entries: Vec<Option<Map<String, Value>>> = options
            .iter()
            .map(|option| option_entry(node, option).cloned())
            .collect();
        return Arc::new(move |value, run, at| {
            if options.iter().any(|option| values::same(value, option)) {
                if let Some(typed) = &typed {
                    typed(value, run, at);
                }
                return;
            }
            let mut found = params([("options", Value::Array(options.clone()))]);
            put_titles(&mut found, &entries);
            report(run, at, "enum", found, None);
        });
    }
    compile_typed(node, store)
}

/// A node's rules by its type: the type itself, then the keywords that type takes.
fn compile_typed(node: &Value, store: &Store) -> Validator {
    // A type the package does not know, such as `null` or `"date"`, fails every value.
    let declared = values::child(node, "type").cloned();
    let kind = declared
        .as_ref()
        .and_then(Value::as_str)
        .map(str::to_string);
    let known = kind.as_deref().is_some_and(|kind| TYPES.contains(&kind));
    let applies = |own: &[&str]| match (&declared, kind.as_deref()) {
        (None, _) => true,
        (Some(_), Some(kind)) => own.contains(&kind),
        (Some(_), None) => false,
    };
    // With a type, only its own keywords can apply, so only they are compiled.
    let string = applies(&["string"]).then(|| compile_string(node));
    let number = applies(&["integer", "number"]).then(|| compile_number(node));
    let array = applies(&["array"]).then(|| compile_array(node, store));
    let object = applies(&["object"]).then(|| compile_object(node, store));
    Arc::new(move |value, run, at| {
        if let Some(declared) = &declared {
            let matches = known
                && kind
                    .as_deref()
                    .is_some_and(|kind| type_matches(kind, value));
            if !matches {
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
            Value::String(_) => &string,
            Value::Number(_) => &number,
            Value::Array(_) => &array,
            Value::Object(_) => &object,
            _ => return,
        };
        if let Some(validate) = validate {
            validate(value, run, at);
        }
    })
}

/// The value at a dot path inside a value, for input leaves, or None when absent.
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

pub(crate) fn input_reader(value: &Value) -> featurevisor::ConditionReader {
    let value = value.clone();
    Arc::new(move |path: &str| read_input(&value, path))
}

/// Where the rule an issue reports sits in a node's rules, such as
/// properties.taxId.pattern, and whether the walk reached it, which it does
/// not through a reference or a oneOf.
fn rule_of(rules: &Value, path: &[PathPart], code: &str) -> (Vec<String>, bool) {
    // A missing or an extra key is a rule of the object around it.
    let steps = if matches!(code, "required" | "additionalProperties") {
        &path[..path.len().saturating_sub(1)]
    } else {
        path
    };
    let mut at = Vec::new();
    let mut current = rules;
    for step in steps {
        let property = match step {
            PathPart::Key(key) => {
                values::map(current, "properties").and_then(|properties| properties.get(key))
            }
            PathPart::Index(_) => None,
        };
        if let (Some(property), PathPart::Key(key)) = (property, step) {
            at.push("properties".to_string());
            at.push(key.clone());
            current = property;
        } else if let (PathPart::Index(_), Some(items)) = (
            step,
            values::child(current, "items").filter(|items| items.is_object()),
        ) {
            at.push("items".to_string());
            current = items;
        } else if let Some(additional) = values::child(current, "additionalProperties")
            .filter(|additional| additional.is_object())
        {
            at.push("additionalProperties".to_string());
            current = additional;
        } else {
            return (at, false);
        }
    }
    match code {
        "required" => at.push("required".to_string()),
        "additionalProperties" => {
            at.push("properties".to_string());
            at.push(path.last().map(PathPart::to_string).unwrap_or_default());
        }
        _ => at.push(code.to_string()),
    }
    (at, true)
}

/// Whether an operation's path reaches a rule, as a prefix of it or, when the rule was reached, beyond it.
fn reaches(operation: &[Value], rule: &[String], whole: bool) -> bool {
    // A selector picks an item by its fields, as any item can.
    operation
        .iter()
        .zip(rule)
        .all(|(part, step)| part.is_object() || part.as_str() == Some(step.as_str()))
        && (operation.len() <= rule.len() || whole)
}

pub(crate) fn has_mutations(node: &Value) -> bool {
    values::list(node, "mutations").is_some_and(|mutations| !mutations.is_empty())
}

/// Which of a node's mutations match the value at it, as an id such as "0,2,".
pub(crate) fn matching_mutations(node: &Value, value: &Value, matcher: Matcher<'_>) -> String {
    // input reads the value at this node, so a mutation in address reads the address's own fields.
    let reader = input_reader(value);
    values::list(node, "mutations")
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(_, mutation)| {
            matcher(
                values::child(mutation, "conditions").unwrap_or(&Value::Null),
                &reader,
            )
        })
        .map(|(index, _)| format!("{index},"))
        .collect()
}

fn matched(id: &str) -> Vec<usize> {
    id.split(',')
        .filter_map(|index| index.parse().ok())
        .collect()
}

/// A node's rules with the mutations an id names applied in order, without mutations.
pub(crate) fn mutated_rules(node: &Value, id: &str) -> Result<Value, String> {
    let mut rules = node.clone();
    if let Some(rules) = rules.as_object_mut() {
        rules.remove("mutations");
    }
    let mutations = values::list(node, "mutations").cloned().unwrap_or_default();
    for index in matched(id) {
        let operations = values::child(&mutations[index], "operations")
            .cloned()
            .unwrap_or(Value::Null);
        let operations: Vec<VariableMutationOperation> =
            serde_json::from_value(operations).map_err(|error| error.to_string())?;
        rules = apply_variable_operations(&VariableValue::from_json(rules), &operations)?.to_json();
    }
    if !rules.is_object() {
        return Err("Mutations of a schema node must keep it an object".into());
    }
    Ok(rules)
}

struct Variant {
    validate: Option<Validator>,
    rules: Value,
    matched: Vec<usize>,
    failure: Option<String>,
}

/// A node whose rules change under conditions: each value is validated
/// against the node with every mutation whose conditions match applied, in
/// order. Each combination of matches compiles once and is kept for the node.
/// An issue whose rule a matching mutation set or changed names the last such mutation.
fn compile_mutations(node: &Value) -> Validator {
    let node = node.clone();
    let mutations = values::list(&node, "mutations")
        .cloned()
        .unwrap_or_default();
    let variants: Mutex<HashMap<String, Arc<Variant>>> = Mutex::new(HashMap::new());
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
                        validate: Some(compile_node(&rules, run.store)),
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
                variants
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .insert(id, Arc::clone(&variant));
                variant
            }
        };
        let Some(validate) = &variant.validate else {
            // Operations the interpreter refuses fail closed: no value can be shown to meet rules nobody can read.
            run.store
                .mutation_failed(run.schema, variant.failure.as_deref().unwrap_or(""));
            report(run, at, "refineError", Map::new(), None);
            return;
        };
        let start = run.issues.len();
        validate(value, run, at);
        if variant.matched.is_empty() {
            return;
        }
        for position in start..run.issues.len() {
            // A mutation inside the node applies last, so its claim stands.
            if run.issues[position].mutation.is_some() {
                continue;
            }
            let relative = run.issues[position]
                .path
                .get(at.path.len()..)
                .unwrap_or(&[])
                .to_vec();
            // An issue entry's issue sits at its own path, so the mutation is one that changed `issues`.
            let refine = run.issues[position].code == "refine";
            let (rule, whole) = if refine {
                (Vec::new(), false)
            } else {
                rule_of(&variant.rules, &relative, &run.issues[position].code)
            };
            let sets = |path: &[Value]| {
                if refine {
                    path.iter().any(|part| part.as_str() == Some("issues"))
                } else {
                    reaches(path, &rule, whole)
                }
            };
            for &index in variant.matched.iter().rev() {
                let mutation = &mutations[index];
                if values::list(mutation, "operations")
                    .into_iter()
                    .flatten()
                    .any(|operation| {
                        sets(values::list(operation, "path").map_or(&[][..], Vec::as_slice))
                    })
                {
                    run.issues[position].mutation =
                        values::string(mutation, "key").map(str::to_string);
                    break;
                }
            }
        }
    })
}

/// Whether `inner`, a path relative to an object, is `outer` or a path inside it.
fn at_or_inside(inner: &[PathPart], outer: &[String]) -> bool {
    inner.len() >= outer.len()
        && outer
            .iter()
            .zip(inner)
            .all(|(part, own)| own.to_string() == *part)
}

/// An object's issues: after its own rules, each entry whose conditions match
/// reports its issue at its path, with that field's title and the messages
/// around it. An entry waits while an issue of shape sits at or inside its path,
/// or anywhere in the object for an entry without one, as a check in code does,
/// or at or inside a field its conditions read.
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
        rules(value, run, at);
        if !value.is_object() {
            return;
        }
        let shapes_found: Vec<Vec<PathPart>> = run.shapes[before..]
            .iter()
            .map(|path| path[at.path.len().min(path.len())..].to_vec())
            .collect();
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
            let mut scopes = at.lookup.scopes.clone();
            let mut field: Option<Value> = Some(node.clone());
            for (depth, part) in parts.iter().enumerate() {
                field = field
                    .as_ref()
                    .and_then(|field| resolve_node(field, run.store))
                    .and_then(|resolved| {
                        values::map(&resolved, "properties")
                            .and_then(|properties| properties.get(part))
                            .cloned()
                    });
                own_scopes(
                    field.as_ref(),
                    at.lookup.mpath.len() + depth + 1,
                    run.store,
                    &mut scopes,
                    &mut Vec::new(),
                );
            }
            let title = if parts.is_empty() {
                at.lookup.title.clone()
            } else {
                field.as_ref().and_then(|field| title_of(field, run.store))
            };
            let mut path = at.path.clone();
            path.extend(parts.iter().map(|part| PathPart::Key(part.clone())));
            let mut mpath = at.lookup.mpath.clone();
            mpath.extend(parts.iter().cloned());
            let target = Position {
                path,
                lookup: lookup(
                    mpath,
                    scopes,
                    title,
                    values::string(entry, "message").map(str::to_string),
                ),
            };
            let key = values::child(entry, "key").cloned().unwrap_or(Value::Null);
            report(run, &target, "refine", params([("refine", key)]), None);
        }
    })
}

/// Compiles a schema node into a validator, with its messages and title in scope.
pub(crate) fn compile_node(node: &Value, store: &Store) -> Validator {
    if !node.is_object() {
        return nothing();
    }
    if has_mutations(node) {
        return compile_mutations(node);
    }
    let mut rules = compile_rules(node, store);
    if values::list(node, "issues").is_some_and(|issues| !issues.is_empty()) {
        rules = compile_issues(node, rules);
    }
    let messages = values::map(node, "messages").cloned().map(Arc::new);
    let title = values::child(node, "annotations")
        .and_then(|annotations| values::string(annotations, "title"))
        .map(str::to_string);
    if messages.is_none() && title.is_none() {
        return rules;
    }
    Arc::new(move |value, run, at| {
        let mut scopes = at.lookup.scopes.clone();
        if let Some(messages) = &messages {
            scopes.push(Scope {
                messages: Arc::clone(messages),
                base: at.lookup.mpath.len(),
            });
        }
        // A reference's own title wins over the title of the schema it references.
        let found = lookup(
            at.lookup.mpath.clone(),
            scopes,
            at.lookup.title.clone().or_else(|| title.clone()),
            at.lookup.own.clone(),
        );
        rules(
            value,
            run,
            &Position {
                path: at.path.clone(),
                lookup: found,
            },
        );
    })
}
