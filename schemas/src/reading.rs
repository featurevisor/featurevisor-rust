//! Reads a value once, before any rule: without what is excluded or blank, with text trimmed, and
//! as the variant it says it is.

use crate::engine::{
    child_of, is_excluded, reference_of, resolve_node, sole_branch, Followed, MAX_REFERENCE_DEPTH,
};
use crate::store::Edition;
use crate::values;
use crate::variants::{of_variant, variants_of};
use crate::views::Adjust;
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

/// Whether a value says nothing was entered: null, or text that is empty or all white space.
fn is_blank(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => values::trim(text).is_empty(),
        _ => false,
    }
}

/// The keys an object requires for a value.
fn required_of(node: &Value, value: &Value) -> Vec<String> {
    crate::engine::required_keys(node, value)
        .into_iter()
        .map(|(key, _)| key)
        .collect()
}

/// Of an object's keys whose own object holds nothing, as a form's untouched group does, those
/// that nothing asks for, which are not there. One that is asked for is there, and so can bring
/// others in turn.
fn not_asked_for<'k>(
    node: &Value,
    value: &Map<String, Value>,
    mut left: Vec<&'k String>,
) -> Vec<&'k String> {
    let mut held = value.clone();
    for key in &left {
        held.remove(*key);
    }
    let mut held = Value::Object(held);
    loop {
        let before = left.len();
        let required = required_of(node, &held);
        left.retain(|key| {
            if !required.contains(*key) {
                return true;
            }
            if let (Some(held), Some(found)) = (held.as_object_mut(), value.get(*key)) {
                held.insert((*key).clone(), found.clone());
            }
            false
        });
        if left.is_empty() || left.len() == before {
            return left;
        }
    }
}

/// The branch of a `oneOf` that took a value, and the value as it read it, where it differs.
type Taken = (Value, Option<Rc<Value>>);

/// How a schema whose fields can be excluded, blank or trimmed reads a value, before its rules
/// see it. A node's mutations match the value as it is read, and can change how it is read, so
/// the two are settled together: each round reads the value given under the mutations that
/// matched the round before, until the same ones match.
pub(crate) struct Reading<'a> {
    edition: &'a Edition,
    adjust: Adjust<'a>,
    /// A value that nests through references is read once for each schema it meets, however many
    /// rounds the nodes around it take. By the value, the schema and what is set over it.
    known: RefCell<HashMap<(u128, String, u128), Option<Value>>>,
    /// By the `oneOf` and the value.
    taken: RefCell<HashMap<(u128, u128), Taken>>,
    differs: Cell<bool>,
    settling: Cell<bool>,
    /// Whether excluded fields, and those of variants the value is not, stay, so what is left out
    /// is only what holds no value, as a saved record is judged.
    keep_excluded: bool,
}

impl<'a> Reading<'a> {
    pub(crate) fn new(edition: &'a Edition, adjust: Adjust<'a>) -> Self {
        Self {
            edition,
            adjust,
            known: RefCell::default(),
            taken: RefCell::default(),
            differs: Cell::new(false),
            settling: Cell::new(false),
            keep_excluded: false,
        }
    }

    /// A reading that keeps what is excluded, which judges a saved record.
    pub(crate) fn keeping_excluded(edition: &'a Edition, adjust: Adjust<'a>) -> Self {
        Self {
            keep_excluded: true,
            ..Self::new(edition, adjust)
        }
    }

    /// The value as a node's rules see it, sharing what it leaves unchanged.
    pub(crate) fn read<'v>(&self, node: &Value, value: &'v Value) -> Cow<'v, Value> {
        self.read_at(node, value, 0, 0)
    }

    fn follow<'v>(
        &self,
        reference: &Value,
        value: &'v Value,
        depth: usize,
        hops: usize,
    ) -> Cow<'v, Value> {
        let Some(target) = reference_of(reference, self.edition) else {
            return Cow::Borrowed(value);
        };
        // Validating fails closed at the same depth, so nothing past it needs reading.
        if depth >= MAX_REFERENCE_DEPTH {
            return Cow::Borrowed(value);
        }
        if !matches!(value, Value::Object(_) | Value::Array(_)) {
            return values::deeper(|| self.read_at(&target, value, depth + 1, hops));
        }
        let key = (
            values::fingerprint(value),
            values::string(reference, "schema")
                .unwrap_or_default()
                .to_string(),
            values::child(reference, crate::engine::OVERRIDES).map_or(0, values::fingerprint),
        );
        if let Some(known) = self.known.borrow().get(&key) {
            return known
                .as_ref()
                .map_or(Cow::Borrowed(value), |read| Cow::Owned(read.clone()));
        }
        let read = values::deeper(|| self.read_at(&target, value, depth + 1, hops));
        let kept = match &read {
            Cow::Borrowed(_) => None,
            Cow::Owned(read) => Some(read.clone()),
        };
        self.known.borrow_mut().insert(key, kept);
        read
    }

    fn fields_of<'v>(&self, node: &Value, value: &'v Value, depth: usize) -> Cow<'v, Value> {
        let Some(object) = value.as_object() else {
            return Cow::Borrowed(value);
        };
        let properties = values::map(node, "properties");
        let additional = values::child(node, "additionalProperties");
        let mut copy: Option<Map<String, Value>> = None;
        let mut empty: Vec<&String> = Vec::new();
        for (key, given) in object {
            let Some(field) = properties
                .and_then(|properties| properties.get(key))
                .or(additional)
                .filter(|field| field.is_object())
            else {
                continue;
            };
            let absent = (!self.keep_excluded && is_excluded(field))
                || (is_blank(given)
                    && resolve_node(field, self.edition, None)
                        .is_some_and(|found| values::string(&found, "blank") == Some("absent")));
            let found = (!absent).then(|| self.read_at(field, given, depth, 0));
            if found.as_ref().is_some_and(|found| {
                found.as_object().is_some_and(|map| map.is_empty())
                    && properties.is_some_and(|properties| properties.contains_key(key))
                    && crate::views::holds_object(field, self.edition)
            }) {
                empty.push(key);
            }
            if matches!(found, Some(Cow::Borrowed(_))) {
                continue;
            }
            let copy = copy.get_or_insert_with(|| object.clone());
            match found {
                Some(found) => {
                    copy.insert(key.clone(), found.into_owned());
                }
                None => {
                    copy.remove(key);
                }
            }
        }
        if !empty.is_empty() {
            let untouched = not_asked_for(node, copy.as_ref().unwrap_or(object), empty);
            if !untouched.is_empty() {
                let copy = copy.get_or_insert_with(|| object.clone());
                for key in untouched {
                    copy.remove(key);
                }
            }
        }
        copy.map_or(Cow::Borrowed(value), |copy| Cow::Owned(Value::Object(copy)))
    }

    fn under<'v>(
        &self,
        node: &Value,
        value: &'v Value,
        depth: usize,
        hops: usize,
    ) -> Cow<'v, Value> {
        if !node.is_object() {
            return Cow::Borrowed(value);
        }
        if values::string(node, "schema").is_some() {
            return self.follow(node, value, depth, hops);
        }
        // Text, a number or a boolean under a node with no `oneOf` has no variant to choose and
        // nothing to walk: it reads as given, or trimmed where the node says so.
        if hops < MAX_REFERENCE_DEPTH
            && !matches!(value, Value::Object(_) | Value::Array(_))
            && !values::has(node, "oneOf")
        {
            return match value {
                Value::String(text) if node.get("trim") == Some(&Value::Bool(true)) => {
                    let trimmed = values::trim(text);
                    if trimmed.len() != text.len() {
                        Cow::Owned(Value::String(trimmed.to_string()))
                    } else {
                        Cow::Borrowed(value)
                    }
                }
                _ => Cow::Borrowed(value),
            };
        }
        // Steps that go no deeper into the value stop where references do, so no schema can run the stack out.
        if hops >= MAX_REFERENCE_DEPTH {
            return Cow::Borrowed(value);
        }
        if let Some(variants) = variants_of(node, self.edition) {
            let variant = &variants
                .settled(node, variants.chosen(value), self.edition)
                .node;
            // Fields of a variant the value is not are left over from another choice, as an excluded one is.
            let stray = if self.keep_excluded {
                Vec::new()
            } else {
                variants.strays(variant, value)
            };
            if stray.is_empty() {
                return self.read_at(variant, value, depth, hops + 1);
            }
            let mut own = value.clone();
            if let Some(own) = own.as_object_mut() {
                for key in &stray {
                    own.remove(key);
                }
            }
            return Cow::Owned(self.read_at(variant, &own, depth, hops + 1).into_owned());
        }
        if values::list(node, "oneOf").is_some() {
            if let Some(branch) = sole_branch(node, value, self.edition) {
                return self.read_at(branch, value, depth, hops + 1);
            }
            let took = self.settling.get().then(|| {
                self.taken
                    .borrow()
                    .get(&(values::fingerprint(node), values::fingerprint(value)))
                    .cloned()
            });
            return match took.flatten() {
                Some((branch, Some(read))) => {
                    Cow::Owned(self.read_at(&branch, &read, depth, hops + 1).into_owned())
                }
                Some((branch, None)) => self.read_at(&branch, value, depth, hops + 1),
                None => Cow::Borrowed(value),
            };
        }
        match value {
            Value::String(text) => {
                if node.get("trim") == Some(&Value::Bool(true)) {
                    let trimmed = values::trim(text);
                    if trimmed.len() != text.len() {
                        return Cow::Owned(Value::String(trimmed.to_string()));
                    }
                }
                Cow::Borrowed(value)
            }
            Value::Array(list) => {
                let Some(items) = values::child(node, "items").filter(|items| items.is_object())
                else {
                    return Cow::Borrowed(value);
                };
                let read: Vec<Cow<'v, Value>> = list
                    .iter()
                    .map(|item| self.read_at(items, item, depth, 0))
                    .collect();
                if read.iter().all(|item| matches!(item, Cow::Borrowed(_))) {
                    Cow::Borrowed(value)
                } else {
                    Cow::Owned(Value::Array(
                        read.into_iter().map(Cow::into_owned).collect(),
                    ))
                }
            }
            Value::Object(_) => self.fields_of(node, value, depth),
            _ => Cow::Borrowed(value),
        }
    }

    fn read_at<'v>(
        &self,
        node: &Value,
        value: &'v Value,
        depth: usize,
        hops: usize,
    ) -> Cow<'v, Value> {
        if value.is_null() {
            return Cow::Borrowed(value);
        }
        let mut rules = (self.adjust)(node, Some(value));
        // It was read before it was judged, so the mutations that match it now are those that did.
        if self.settling.get() {
            return self.under(&rules.rules, value, depth, hops);
        }
        let rounds = values::list(node, "mutations").map_or(0, Vec::len);
        for _ in 0..rounds {
            let found = self.under(&rules.rules, value, depth, hops);
            if matches!(found, Cow::Borrowed(_)) {
                return found;
            }
            let next = (self.adjust)(node, Some(&found));
            if next.id == rules.id {
                return found;
            }
            rules = next;
        }
        self.under(&rules.rules, value, depth, hops)
    }

    /// Whether the field at a path from a node, or one it sits in, is excluded, for a value already read.
    pub(crate) fn excludes(&self, node: &Value, path: &[String], value: &Value) -> bool {
        let mut current: Followed<'_> = Followed::Own(node);
        let mut at = Some(value);
        for part in path {
            let mut rules = self.adjusted(&current, at);
            for _ in 0..MAX_REFERENCE_DEPTH {
                if values::string(&rules, "schema").is_none() {
                    break;
                }
                let Some(target) = reference_of(&rules, self.edition) else {
                    break;
                };
                rules = self.adjusted(&Followed::Shared(target), at);
            }
            let next = resolve_node(&rules, self.edition, at).and_then(|resolved| {
                let field = child_of(child_of(&resolved, "properties")?, part)?;
                Some(self.edition.alone(field))
            });
            // Neither an excluded field applies, nor one of a variant the value does not say it is.
            let applies = match &next {
                Some(next) => !is_excluded(next),
                None => !of_variant(&rules, part, self.edition),
            };
            if !applies {
                return true;
            }
            let Some(next) = next else {
                return false;
            };
            current = Followed::Shared(next);
            at = at.and_then(|at| child_of(at, part));
        }
        false
    }

    /// A node with the mutations that match a value applied.
    fn adjusted<'n>(&self, node: &Followed<'n>, value: Option<&Value>) -> Followed<'n> {
        let changed = (self.adjust)(node, value).rules.changed();
        changed.map_or_else(|| node.clone(), Followed::Shared)
    }

    /// Notes the branch that took a value under a `oneOf` its kind could not choose from, and the
    /// value as that branch read it, where it differs.
    pub(crate) fn took(
        &self,
        node: &Value,
        value: &Value,
        branch: &Value,
        read: Option<&Rc<Value>>,
    ) {
        self.taken.borrow_mut().insert(
            (values::fingerprint(node), values::fingerprint(value)),
            (branch.clone(), read.cloned()),
        );
        if read.is_some() {
            self.differs.set(true);
        }
    }

    /// What validating answers with: a value already read and judged, with each branch noted
    /// reading its part.
    pub(crate) fn settled<'v>(&self, node: &Value, value: &'v Value) -> Cow<'v, Value> {
        if !self.differs.get() {
            return Cow::Borrowed(value);
        }
        self.known.borrow_mut().clear();
        self.settling.set(true);
        let found = self.read(node, value);
        self.settling.set(false);
        self.known.borrow_mut().clear();
        found
    }
}
