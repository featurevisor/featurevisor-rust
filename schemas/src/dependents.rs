//! Which fields to validate again when another changes.

use crate::derived::{non_null_branch, takes_null};
use crate::engine::{follow_node, reference_of};
use crate::keywords::{inputs_of_source, read_keywords};
use crate::paths::Step;
use crate::store::Edition;
use crate::values;
use crate::variants::variants_of;
use crate::views::{
    child_path, inputs_of, join_dots, join_key, join_read, kids, owner_of, some_node, writes_of,
    Written,
};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Bound;

/// A node with the shapes of its `oneOf` as an operation that writes some leaves them.
fn reshaped_by(operation: &Value, written: &Written, edition: &Edition) -> Value {
    let node = written
        .before
        .as_ref()
        .and_then(|before| follow_node(before, edition));
    let set = values::string(operation, "op") == Some("set");
    let replaced = written.rest.get(1).and_then(Value::as_u64);
    // The whole list, one shape in the place of another, or one beside the others.
    let mut shapes: Vec<Value> = node
        .as_deref()
        .and_then(|node| values::list(node, "oneOf"))
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(at, _)| !set || (written.rest.len() > 1 && replaced != Some(*at as u64)))
        .map(|(_, shape)| shape.clone())
        .collect();
    match values::child(operation, "value") {
        Some(Value::Array(added)) => shapes.extend(added.iter().cloned()),
        added => shapes.push(added.cloned().unwrap_or(Value::Null)),
    }
    let mut reshaped: Map<String, Value> = node
        .as_deref()
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    reshaped.insert("oneOf".to_string(), Value::Array(shapes));
    Value::Object(reshaped)
}

/// The names a value lists, a string, strings, or the lists of a map, for a change to what is required.
fn names_in(value: &Value, into: &mut Vec<String>) {
    match value {
        Value::String(name) => {
            if !into.contains(name) {
                into.push(name.clone());
            }
        }
        Value::Array(items) => items.iter().for_each(|item| names_in(item, into)),
        Value::Object(map) => map.values().for_each(|item| names_in(item, into)),
        _ => {}
    }
}

/// Names once each, in the order first added.
#[derive(Clone, Default)]
struct OrderedSet {
    list: Vec<String>,
    held: HashSet<String>,
}

impl OrderedSet {
    fn add(&mut self, name: &str) {
        if !self.held.contains(name) {
            self.held.insert(name.to_string());
            self.list.push(name.to_string());
        }
    }
}

/// Whether an operation writes into `required` or `dependentRequired`, so the fields it names are
/// asked for or not, and no more.
fn lists_fields(written: &Written) -> bool {
    matches!(
        written.rest.first().and_then(Value::as_str),
        Some("required" | "dependentRequired")
    )
}

/// Whether a path as `reads_of` writes it leads inside what another does.
fn is_inside(path: &str, around: &str) -> bool {
    path.strip_prefix(around)
        .is_some_and(|rest| rest.starts_with(['.', '[']))
}

/// What a field decides about another: whether it is excluded, or asked for.
struct Decision {
    by: String,
    field: String,
    excludes: bool,
}

/// What `dependents_of` gathers on its way through a schema.
#[derive(Default)]
struct Gathered {
    index: BTreeMap<String, OrderedSet>,
    reaching: BTreeMap<String, OrderedSet>,
    entries: Vec<(Vec<String>, String)>,
    decides: Vec<Decision>,
    /// The places that hold an object, which is there once it is asked for, even with no value in
    /// it, and the fields it then requires.
    objects: HashMap<String, Vec<String>>,
    /// The places whose `required` a mutation writes, and those it writes whole, which can change
    /// what an object always requires.
    rewritten: HashSet<String>,
    /// The fields mutations require in an object, by the object's place.
    brought: HashMap<String, Vec<String>>,
    /// What mutations write, by its place.
    parts: Vec<(String, Value)>,
    /// The fields mutations write whole, which the schema need not list, each with its object and
    /// whether it is one variant's.
    wholes: Vec<(String, String, bool)>,
    /// The field that tells an object's variants apart, by the object's place.
    telling: HashMap<String, String>,
}

impl Gathered {
    fn add(&mut self, read: &str, target: &str, reaches: bool) {
        if target.is_empty() || target == read {
            return;
        }
        self.index.entry(read.to_string()).or_default().add(target);
        if reaches {
            self.reaching
                .entry(read.to_string())
                .or_default()
                .add(target);
        }
    }

    /// A field told of what is inside it is a dependent of itself, so a change inside finds it.
    fn add_self(&mut self, target: &str) {
        if !target.is_empty() {
            self.index
                .entry(target.to_string())
                .or_default()
                .add(target);
        }
    }

    fn reaches(&self, read: &str, target: &str) -> bool {
        self.reaching
            .get(read)
            .is_some_and(|targets| targets.held.contains(target))
    }

    /// Choosing another variant takes away the fields of the one before.
    fn takes_away(&mut self, by: &str, field: String) {
        self.add(by, &field, true);
        self.decides.push(Decision {
            by: by.to_string(),
            field,
            excludes: true,
        });
    }

    fn choose(&mut self, current: &Value, at: &str, edition: &Edition) {
        let variants = variants_of(current, edition);
        // Items that repeat, and a value that fits no shape or several, are told at the list and
        // the choice.
        if values::child(current, "uniqueItems") == Some(&Value::Bool(true))
            || (variants.is_none() && non_null_branch(current, edition).is_none())
        {
            self.add_self(at);
        }
        let Some(variants) = variants else {
            return;
        };
        let by = join_key(at, &variants.key);
        self.telling.insert(at.to_string(), by.clone());
        for branch in &variants.branches {
            for name in values::map(&branch.node, "properties")
                .into_iter()
                .flat_map(Map::keys)
            {
                self.takes_away(&by, join_key(at, name));
            }
        }
    }
}

/// The fields to validate again when another changes, by what that one is read as.
#[derive(Default)]
pub(crate) struct Dependents {
    pub index: BTreeMap<String, Vec<String>>,
    /// Those of them whose rules change inside them too, where the others are only asked for or
    /// told of.
    pub reaching: BTreeMap<String, Vec<String>>,
}

/// The fields, relative to a node, that one of its mutation's operations changes: the field it
/// writes into, or for a change to what that object requires, every field it names. One that sets
/// or removes a whole list changes every field the list can hold too, whether the node, another
/// mutation or a schema it reaches into put it there.
fn changed_fields(
    operation: &Value,
    written: &Written,
    listed: &dyn Fn(&str, &str) -> Vec<Value>,
    edition: &Edition,
) -> Vec<String> {
    let at = &written.at;
    let keyword = written.rest.first().and_then(Value::as_str);
    if let Some(keyword) = keyword.filter(|_| lists_fields(written)) {
        let mut names = Vec::new();
        if let Some(value) = values::child(operation, "value") {
            names_in(value, &mut names);
        }
        if matches!(values::string(operation, "op"), Some("set" | "remove")) {
            if let Some(held) = written
                .before
                .as_ref()
                .and_then(|before| values::child(before, keyword))
            {
                names_in(held, &mut names);
            }
            for other in listed(at, keyword) {
                names_in(&other, &mut names);
            }
            // A change to one use of a schema comes after the schema's own, so it undoes those too.
            for (from, node) in &written.past {
                for write in writes_of(node, edition) {
                    if &join_read(from, &write.written.at) == at
                        && write.written.rest.first().and_then(Value::as_str) == Some(keyword)
                    {
                        if let Some(value) = values::child(write.operation, "value") {
                            names_in(value, &mut names);
                        }
                    }
                }
            }
        }
        return names.iter().map(|name| join_key(at, name)).collect();
    }
    if at.is_empty() {
        Vec::new()
    } else {
        vec![at.clone()]
    }
}

/// Whether a field's rules can take an object, so it can be there with nothing in it.
fn can_hold_object(field: &Value, edition: &Edition) -> bool {
    let target;
    let node = if values::string(field, "schema").is_some() {
        target = reference_of(field, edition);
        target.as_deref()
    } else {
        Some(field)
    };
    node.is_some_and(|node| {
        values::string(node, "type") == Some("object")
            || values::map(node, "properties").is_some()
            || values::list(node, "oneOf").is_some()
    })
}

/// Collects the names of an object's own fields, its variants' too, and of those it requires,
/// since an open object can require a key it does not list.
fn own_fields(
    current: &Value,
    seen: &[String],
    edition: &Edition,
    listed: &mut OrderedSet,
    required: &mut OrderedSet,
) {
    if !current.is_object() {
        return;
    }
    if let Some(key) = values::string(current, "schema") {
        if !seen.iter().any(|known| known == key) {
            if let Some(target) = reference_of(current, edition) {
                let mut nested = seen.to_vec();
                nested.push(key.to_string());
                own_fields(&target, &nested, edition, listed, required);
            }
        }
        return;
    }
    for name in values::map(current, "properties")
        .into_iter()
        .flat_map(Map::keys)
    {
        listed.add(name);
    }
    for name in values::list(current, "required").into_iter().flatten() {
        if let Some(name) = name.as_str() {
            required.add(name);
        }
    }
    for branch in values::list(current, "oneOf").into_iter().flatten() {
        own_fields(branch, seen, edition, listed, required);
    }
}

/// Collects the path of everything inside a node at a place, at every depth.
fn paths_inside(
    current: &Value,
    at: &str,
    seen: &[String],
    edition: &Edition,
    found: &mut OrderedSet,
) {
    if !current.is_object() {
        return;
    }
    if let Some(key) = values::string(current, "schema") {
        if !seen.iter().any(|known| known == key) {
            if let Some(target) = reference_of(current, edition) {
                let mut nested = seen.to_vec();
                nested.push(key.to_string());
                paths_inside(&target, at, &nested, edition, found);
            }
        }
        return;
    }
    for (child, name, many) in kids(current) {
        let path = child_path(at, name, many);
        if name.is_some() || many.is_some() {
            found.add(&path);
        }
        paths_inside(child, &path, seen, edition, found);
    }
}

/// An optional object left with no values once read is not there, so each field inside one decides
/// whether its own fields are asked for, the fields mutations add too. One its parent always
/// requires is there whatever its fields hold, so they decide nothing.
fn optional(
    child: &Value,
    path: &str,
    always: bool,
    seen: &[String],
    edition: &Edition,
    added: &OrderedSet,
    state: &mut Gathered,
) {
    if !can_hold_object(child, edition) {
        return;
    }
    let mut listed = OrderedSet::default();
    let mut required = OrderedSet::default();
    for name in state.brought.get(path).into_iter().flatten() {
        required.add(name);
    }
    own_fields(child, seen, edition, &mut listed, &mut required);
    // Two variants can each hold a group of one name.
    state
        .objects
        .entry(path.to_string())
        .or_default()
        .extend(required.list.iter().map(|name| join_key(path, name)));
    if always {
        return;
    }
    for name in &required.list {
        listed.add(name);
    }
    let fields: Vec<String> = listed
        .list
        .iter()
        .map(|name| join_key(path, name))
        .collect();
    let mut found = OrderedSet::default();
    paths_inside(child, path, seen, edition, &mut found);
    for field in added.list.iter().filter(|field| is_inside(field, path)) {
        found.add(field);
    }
    for read in &found.list {
        for field in &fields {
            state.add(read, field, false);
        }
    }
}

/// Every optional object inside a node, at every depth.
fn optionals(
    current: &Value,
    at: &str,
    seen: &[String],
    edition: &Edition,
    added: &OrderedSet,
    state: &mut Gathered,
) {
    if !current.is_object() {
        return;
    }
    if let Some(key) = values::string(current, "schema") {
        if !seen.iter().any(|known| known == key) {
            if let Some(target) = reference_of(current, edition) {
                let mut nested = seen.to_vec();
                nested.push(key.to_string());
                optionals(&target, at, &nested, edition, added, state);
            }
        }
        return;
    }
    for (child, name, many) in kids(current) {
        let path = child_path(at, name, many);
        // Items, open values and branches are never left out for being empty, and a mutation can
        // change what the parent requires.
        let always = name.map_or(true, |name| {
            values::list(current, "required")
                .is_some_and(|required| required.iter().any(|item| item.as_str() == Some(name)))
                && !state.rewritten.contains(at)
                && !takes_null(child, edition, 0)
        });
        optional(child, &path, always, seen, edition, added, state);
        optionals(child, &path, seen, edition, added, state);
    }
}

/// Calls `each` with every read that is a field, holds it or sits inside it.
fn each_around<'a>(reads: &BTreeSet<&'a str>, field: &str, mut each: impl FnMut(&'a str)) {
    // What holds the field is one of the paths it starts with.
    for (at, _) in field.match_indices(['.', '[']) {
        if let Some(read) = reads.get(&field[..at]) {
            each(read);
        }
    }
    // The field and all inside it sort together, from the field on.
    for read in reads
        .range::<str, _>((Bound::Included(field), Bound::Unbounded))
        .take_while(|read| read.starts_with(field))
    {
        if *read == field || is_inside(read, field) {
            each(read);
        }
    }
}

/// Which fields, relative to a node, to validate again when another changes: for each field the
/// conditions of a mutation or an issue entry read, at any depth and through references, the
/// fields that mutation changes and the field that entry reports at, whether its conditions match
/// now or not, as `reads_of` writes paths. An entry's `params` read too, since its message words
/// what they read. An entry also waits while a field it reads, or its own, is malformed, so what
/// can change the rules there changes the entry's answer, and any rule reads an excluded field as
/// absent.
pub(crate) fn dependents_of(node: Option<&Value>, edition: &Edition) -> Dependents {
    fn visit(
        current: &Value,
        at: &str,
        seen: &[String],
        owner: Option<&str>,
        edition: &Edition,
        state: &mut Gathered,
    ) {
        if !current.is_object() {
            return;
        }
        if let Some(owner) = owner {
            for keyword in read_keywords(current) {
                let mut found = Vec::new();
                inputs_of_source(&current[keyword], &mut |path| {
                    found.push(join_dots(owner, path))
                });
                for read in found {
                    state.add(&read, at, false);
                }
            }
        }
        let writes = writes_of(current, edition);
        let listed = |field: &str, keyword: &str| -> Vec<Value> {
            writes
                .iter()
                .filter(|write| {
                    write.written.at == field
                        && write.written.rest.first().and_then(Value::as_str) == Some(keyword)
                })
                .filter_map(|write| values::child(write.operation, "value").cloned())
                .collect()
        };
        for write in &writes {
            let written = &write.written;
            let fields = changed_fields(write.operation, written, &listed, edition);
            let place = join_read(at, &written.at);
            let whole = written.rest.is_empty();
            let keyword = written.rest.first().and_then(Value::as_str);
            let requires = keyword == Some("required");
            // A field written whole, or in another variant, is excluded, or not, as what is
            // written says.
            let excludes = whole
                || keyword == Some("oneOf")
                || (written.part.is_object()
                    && some_node(
                        &written.part,
                        edition,
                        &|each| values::child(each, "excluded").is_some(),
                        &mut Vec::new(),
                    ));
            if whole || requires {
                state.rewritten.insert(place.clone());
            }
            state.parts.push((place.clone(), written.part.clone()));
            if let Some(object) = written.owner.as_ref().filter(|_| whole) {
                state
                    .wholes
                    .push((place.clone(), join_read(at, object), written.in_branch));
            }
            let brought = state.brought.entry(place.clone()).or_default();
            if let Some(required) = values::child(&written.part, "required") {
                names_in(required, brought);
            }
            let reaches = !lists_fields(written);
            let mut paths = Vec::new();
            inputs_of(
                values::child(write.mutation, "conditions").unwrap_or(&Value::Null),
                &mut |path| paths.push(join_dots(at, path)),
            );
            for path in paths {
                for field in &fields {
                    let target = join_read(at, field);
                    state.add(&path, &target, reaches);
                    if excludes || requires {
                        state.decides.push(Decision {
                            by: path.clone(),
                            field: target,
                            excludes,
                        });
                    }
                }
            }
            // What it writes reads once the mutation matches, as what the node holds does.
            visit(
                &written.part,
                &place,
                seen,
                owner_of(at, written, owner).as_deref(),
                edition,
                state,
            );
            if keyword == Some("oneOf") && values::string(write.operation, "op") != Some("remove") {
                let reshaped = reshaped_by(write.operation, written, edition);
                state.choose(&reshaped, &place, edition);
            }
        }
        for entry in values::list(current, "issues").into_iter().flatten() {
            if !entry.is_object() {
                continue;
            }
            let target = match values::string(entry, "path") {
                Some(path) => join_dots(at, path),
                None => at.to_string(),
            };
            let mut reads = Vec::new();
            inputs_of(
                values::child(entry, "conditions").unwrap_or(&Value::Null),
                &mut |path| reads.push(join_dots(at, path)),
            );
            for param in values::map(entry, "params")
                .into_iter()
                .flat_map(Map::values)
            {
                inputs_of_source(param, &mut |path| reads.push(join_dots(at, path)));
            }
            state.entries.push((reads, target));
        }
        state.choose(current, at, edition);
        for (trigger, brings) in values::map(current, "dependentRequired")
            .into_iter()
            .flatten()
        {
            let mut names = Vec::new();
            names_in(brings, &mut names);
            let by = join_key(at, trigger);
            for name in names {
                let field = join_key(at, &name);
                state.add(&by, &field, false);
                state.decides.push(Decision {
                    by: by.clone(),
                    field,
                    excludes: false,
                });
            }
        }
        if let Some(key) = values::string(current, "schema") {
            if !seen.iter().any(|known| known == key) {
                if let Some(target) = reference_of(current, edition) {
                    let mut nested = seen.to_vec();
                    nested.push(key.to_string());
                    visit(&target, at, &nested, owner, edition, state);
                }
            }
        }
        for (child, name, many) in kids(current) {
            let child_at = child_path(at, name, many);
            let child_owner = if name.is_some() || many == Some("*") {
                Some(at)
            } else {
                owner
            };
            visit(child, &child_at, seen, child_owner, edition, state);
        }
    }
    let mut state = Gathered::default();
    let mut added = OrderedSet::default();
    if let Some(node) = node {
        visit(node, "", &[], None, edition, &mut state);
    }
    let wholes = std::mem::take(&mut state.wholes);
    for (at, object, in_branch) in &wholes {
        if let Some(by) = state.telling.get(object).filter(|_| *in_branch).cloned() {
            state.takes_away(&by, at.clone());
        }
        added.add(at);
    }
    let parts = std::mem::take(&mut state.parts);
    for (at, part) in &parts {
        paths_inside(part, at, &[], edition, &mut added);
    }
    if let Some(node) = node {
        optionals(node, "", &[], edition, &added, &mut state);
    }
    for (at, part) in &parts {
        if added.held.contains(at) {
            optional(part, at, false, &[], edition, &added, &mut state);
        }
        optionals(part, at, &[], edition, &added, &mut state);
    }
    let decides = std::mem::take(&mut state.decides);
    for Decision {
        by,
        field,
        excludes,
    } in &decides
    {
        if !excludes {
            for required in state.objects.get(field).cloned().unwrap_or_default() {
                state.add(by, &required, false);
            }
        }
    }
    // Entries judge no shape themselves, so one pass over what the rest can change is enough.
    let shaped: Vec<String> = state.index.keys().cloned().collect();
    for (mut waits_for, target) in std::mem::take(&mut state.entries) {
        for read in &waits_for {
            state.add(read, &target, false);
        }
        state.add_self(&target);
        waits_for.push(target.clone());
        for changed in &shaped {
            let waited = state.index[changed].list.iter().any(|field| {
                waits_for.iter().any(|each| {
                    field == each
                        || is_inside(field, each)
                        || (is_inside(each, field) && state.reaches(changed, field))
                })
            });
            if waited {
                state.add(changed, &target, false);
            }
        }
    }
    // Rules read an excluded field as absent, which changes what holds it too, and an empty object
    // as there only once it is asked for. So what decides either decides what they answer too,
    // through as many fields as decide about one another in turn.
    let known: BTreeSet<&str> = state
        .index
        .keys()
        .chain(decides.iter().map(|decision| &decision.by))
        .map(String::as_str)
        .collect();
    // What each field's decisions reach, those that decide in the order they were found.
    let mut deciders: Vec<&str> = Vec::new();
    let mut leads: HashMap<&str, OrderedSet> = HashMap::new();
    for Decision {
        by,
        field,
        excludes,
    } in &decides
    {
        let mut lead = |read: &str| {
            leads
                .entry(by)
                .or_insert_with(|| {
                    deciders.push(by);
                    OrderedSet::default()
                })
                .add(read);
        };
        if *excludes {
            each_around(&known, field, lead);
        } else if state.objects.contains_key(field) && known.contains(field.as_str()) {
            lead(field);
        }
    }
    drop(known);
    // What each field names before any of this is added, since a walk reaches every step itself.
    let own: HashMap<String, Vec<String>> = state
        .index
        .iter()
        .map(|(read, fields)| (read.clone(), fields.list.clone()))
        .collect();
    for by in deciders {
        // The list grows with what each read leads to in turn.
        let mut reads = OrderedSet::default();
        reads.add(by);
        let mut at = 0;
        while at < reads.list.len() {
            for next in leads
                .get(reads.list[at].as_str())
                .into_iter()
                .flat_map(|leads| &leads.list)
            {
                reads.add(next);
            }
            at += 1;
        }
        for read in &reads.list {
            for target in own.get(read).into_iter().flatten() {
                let reaches = state.reaches(read, target);
                state.add(by, target, reaches);
            }
        }
    }
    let listed = |sets: BTreeMap<String, OrderedSet>| {
        sets.into_iter()
            .map(|(read, fields)| (read, fields.list))
            .collect()
    };
    Dependents {
        index: listed(state.index),
        reaching: listed(state.reaching),
    }
}

/// A path as `reads_of` writes it, with `[]` for every index.
pub(crate) fn canonical_read(steps: &[Step]) -> String {
    let general: Vec<Step> = steps
        .iter()
        .map(|step| match step {
            Step::Index(_) => Step::Items,
            step => step.clone(),
        })
        .collect();
    crate::paths::format(&general)
}

/// A dependent's path for a form library, by the row and the key of the field that changed where
/// the two share a list or an open object, so a row's dependents are that row's: `items[].price`
/// for `items.2.room` is `items.2.price`, and `labels.*.note` for `labels.nl.text` is
/// `labels.nl.note`. What they do not share keeps `[]` and `*`. `read` are the steps of what the
/// change was found by, as `reads_of` writes it.
pub(crate) fn place_dependent(dependent: &str, read: &[Step], changed: &[Step]) -> String {
    let mut placed = crate::paths::parse(dependent);
    let shared = placed.iter_mut().zip(read).zip(changed);
    for ((step, read), changed) in shared {
        if step != read {
            break;
        }
        *step = changed.clone();
    }
    crate::paths::format(&placed)
}
