//! What a handle derives from its node: constraints, choices, what a field renders as, field order and annotations.

use crate::engine::{self, Followed};
use crate::store::Edition;
use crate::values;
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// A backstop for walks that follow a chain of branches, which also stop at a schema on their way.
const MAX_DEPTH: usize = 64;

/// The HTML validation attributes a field's rules imply, None where the rules set none.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct FieldConstraints {
    /// Whether the object the field sits in requires it, and an empty value fails it.
    #[serde(skip_serializing_if = "is_false")]
    pub required: bool,
    /// A string's least length, in characters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_length: Option<u64>,
    /// A string's greatest length, in characters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_length: Option<u64>,
    /// A number's least value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    /// A number's greatest value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    /// 1 for an integer, or its `multipleOf`, such as 0.5.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<f64>,
    /// Whether the field holds a list.
    #[serde(skip_serializing_if = "is_false")]
    pub multiple: bool,
    /// The fewest items a list takes, for a counter such as "1 of 3 at least".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_items: Option<u64>,
    /// The most items a list takes, so an add button can stop there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_items: Option<u64>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl FieldConstraints {
    /// The constraints as HTML attributes, only those set, such as `required` and `maxlength`.
    pub fn attributes(&self) -> Vec<(&'static str, String)> {
        let mut attributes = Vec::new();
        if self.required {
            attributes.push(("required", String::new()));
        }
        if let Some(value) = self.min_length {
            attributes.push(("minlength", value.to_string()));
        }
        if let Some(value) = self.max_length {
            attributes.push(("maxlength", value.to_string()));
        }
        if let Some(value) = self.min {
            attributes.push(("min", value.to_string()));
        }
        if let Some(value) = self.max {
            attributes.push(("max", value.to_string()));
        }
        if let Some(value) = self.step {
            attributes.push(("step", value.to_string()));
        }
        if self.multiple {
            attributes.push(("multiple", String::new()));
        }
        attributes
    }
}

/// A choice a field allows, as its value with what the schema or a source says about it, such as its title.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct SchemaOption {
    /// The choice's value.
    pub value: Value,
    /// What the schema or the source says about the choice, its value included.
    pub fields: Map<String, Value>,
}

impl SchemaOption {
    /// A choice of a value, with nothing said about it yet.
    pub fn new(value: impl Into<Value>) -> Self {
        let value = value.into();
        let mut fields = Map::new();
        fields.insert("value".into(), value.clone());
        Self { value, fields }
    }

    /// The same choice with a field said about it, such as its title.
    pub fn with(mut self, name: &str, field: impl Into<Value>) -> Self {
        self.fields.insert(name.to_string(), field.into());
        self.fields.insert("value".into(), self.value.clone());
        self
    }

    pub(crate) fn from_entry(value: Value, entry: Option<&Map<String, Value>>) -> Self {
        let mut fields = entry.cloned().unwrap_or_default();
        fields.insert("value".into(), value.clone());
        Self { value, fields }
    }

    /// Its title, when the schema or the source gives one.
    pub fn title(&self) -> Option<&str> {
        self.fields.get("title").and_then(Value::as_str)
    }
}

impl Serialize for SchemaOption {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.fields.serialize(serializer)
    }
}

/// The branch that holds the rules of a nullable node, the node itself where it has no branches, or
/// none for a `oneOf` of several.
pub(crate) fn non_null_branch<'a>(node: &'a Value, edition: &Edition) -> Option<Followed<'a>> {
    let Some(branches) = values::list(node, "oneOf") else {
        return Some(Followed::Own(node));
    };
    let mut others = branches
        .iter()
        .filter_map(|branch| engine::resolved(branch, edition))
        .filter(|branch| values::child(branch, "const") != Some(&Value::Null));
    let found = others.next()?;
    others.next().is_none().then_some(found)
}

pub(crate) fn is_object_node(node: &Value) -> bool {
    node.is_object()
        && (values::string(node, "type") == Some("object")
            || (!values::has(node, "type") && values::map(node, "properties").is_some()))
}

pub(crate) fn takes_null(node: &Value, edition: &Edition, depth: usize) -> bool {
    let Some(resolved) = engine::resolved(node, edition).filter(|_| depth <= MAX_DEPTH) else {
        return false;
    };
    if let Some(constant) = values::child(&resolved, "const") {
        return constant.is_null();
    }
    if let Some(options) = values::list(&resolved, "enum") {
        return options.iter().any(Value::is_null);
    }
    values::list(&resolved, "oneOf").is_some_and(|branches| {
        branches
            .iter()
            .any(|branch| takes_null(branch, edition, depth + 1))
    })
}

/// Whether choices are a box to tick: booleans, null aside, with one answer, such as `const: true`
/// for accepting terms. Two answers, `true` and `false`, are a yes or no question, which no
/// unticked box can answer.
fn is_boolean_choice(values: Option<&[Value]>) -> bool {
    values.is_some_and(|values| {
        values.iter().any(Value::is_boolean)
            && values
                .iter()
                .all(|value| value.is_boolean() || value.is_null())
            && !(values.contains(&Value::Bool(true)) && values.contains(&Value::Bool(false)))
    })
}

fn empty_fails(rules: &Value, edition: &Edition) -> bool {
    if values::string(rules, "type") == Some("array") {
        return values::number(rules, "minItems")
            .and_then(|minimum| minimum.as_f64())
            .is_some_and(|minimum| minimum > 0.0);
    }
    match values_of(rules, edition) {
        None => values::string(rules, "type") != Some("boolean"),
        Some(choices) => {
            !is_boolean_choice(Some(&choices)) || !choices.contains(&Value::Bool(false))
        }
    }
}

/// A number's `min`, `max` and `step`. An integer above an exclusive bound starts at the next
/// one, and a multiple at the next multiple, since a browser counts steps from `min`. A decimal
/// has no next value, so its exclusive bound stays.
fn range_of(rules: &Value) -> (Option<f64>, Option<f64>, Option<f64>) {
    let [minimum, maximum, exclusive_minimum, exclusive_maximum, multiple_of] =
        engine::numbers_of(rules).map(|number| number.and_then(|number| number.as_f64()));
    let integer = values::string(rules, "type") == Some("integer");
    let multiple = multiple_of.filter(|multiple| *multiple != 0.0);
    if exclusive_minimum.is_none() && exclusive_maximum.is_none() && multiple.is_none() && !integer
    {
        return (minimum, maximum, None);
    }
    let step = integer.then(|| multiple.unwrap_or(1.0));
    let limit = |bound: Option<f64>, exclusive: Option<f64>, upward: bool| {
        let towards = if upward { 1.0 } else { -1.0 };
        let mut limits: Vec<f64> = bound.into_iter().collect();
        if let Some(exclusive) = exclusive {
            limits.push(if integer && exclusive.fract() == 0.0 {
                exclusive + towards
            } else {
                exclusive
            });
        }
        let tightest = if upward {
            limits.iter().copied().reduce(f64::max)
        } else {
            limits.iter().copied().reduce(f64::min)
        }?;
        Some(match step {
            None => tightest,
            // Adding zero turns the -0 that rounding up a negative can give into 0.
            Some(step) if upward => (tightest / step).ceil() * step + 0.0,
            Some(step) => (tightest / step).floor() * step + 0.0,
        })
    };
    (
        limit(minimum, exclusive_minimum, true),
        limit(maximum, exclusive_maximum, false),
        step,
    )
}

/// The same for a node followed to, which can be held by nothing else.
fn rules_in<'a>(node: Followed<'a>, edition: &Edition) -> Option<Followed<'a>> {
    match node {
        Followed::Own(own) => non_null_branch(own, edition),
        Followed::Shared(shared) => {
            let branch = values::list(&shared, "oneOf")
                .is_some()
                .then(|| non_null_branch(&shared, edition).map(|found| edition.shared(found)));
            match branch {
                Some(found) => found.map(Followed::Shared),
                None => Some(Followed::Shared(shared)),
            }
        }
    }
}

/// The branch that holds the rules of a nullable node, or none for a node that is not one.
pub(crate) fn nullable_of<'a>(node: &'a Value, edition: &Edition) -> Option<Followed<'a>> {
    values::list(node, "oneOf")?;
    non_null_branch(node, edition)
}

pub(crate) fn constraints(
    node: Option<&Value>,
    required: bool,
    edition: &Edition,
) -> FieldConstraints {
    let resolved = node.and_then(|node| engine::resolved(node, edition));
    let rules = resolved
        .as_ref()
        .and_then(|resolved| non_null_branch(resolved, edition));
    let takes = resolved
        .as_ref()
        .is_some_and(|resolved| takes_null(resolved, edition, 0));
    let is_required = required
        && !takes
        && rules
            .as_ref()
            .map_or(true, |rules| empty_fails(rules, edition));
    let Some(rules) = rules else {
        return FieldConstraints {
            required: is_required,
            ..Default::default()
        };
    };
    let number = |key: &str| values::number(&rules, key).and_then(|number| number.as_f64());
    match values::string(&rules, "type") {
        Some("string") => FieldConstraints {
            required: is_required,
            min_length: number("minLength").map(|value| value as u64),
            max_length: number("maxLength").map(|value| value as u64),
            ..Default::default()
        },
        Some("integer" | "number") => {
            let (min, max, step) = range_of(&rules);
            FieldConstraints {
                required: is_required,
                min,
                max,
                step,
                ..Default::default()
            }
        }
        kind => FieldConstraints {
            required: is_required,
            multiple: kind == Some("array"),
            min_items: (kind == Some("array"))
                .then(|| number("minItems").map(|value| value as u64))
                .flatten(),
            max_items: (kind == Some("array"))
                .then(|| number("maxItems").map(|value| value as u64))
                .flatten(),
            ..Default::default()
        },
    }
}

/// Walks an object's fields at every depth, through references. A schema that comes back
/// to itself along the current path stops the walk there, while one used by two fields,
/// such as an address, is walked for each.
fn collect_objects(
    node: Option<&Value>,
    own: Option<&str>,
    edition: &Edition,
    visit: &mut dyn FnMut(&str, &Value, bool),
) {
    fn collect(
        current: &Value,
        prefix: &str,
        ancestors: &[String],
        edition: &Edition,
        visit: &mut dyn FnMut(&str, &Value, bool),
    ) {
        let Some(properties) = values::map(current, "properties") else {
            return;
        };
        let required = values::list(current, "required");
        for (key, child) in properties {
            let path = crate::paths::join_key(prefix, key);
            visit(
                &path,
                child,
                required
                    .is_some_and(|required| required.iter().any(|item| item.as_str() == Some(key))),
            );
            if let Some((resolved, schema)) = engine::resolve_keyed(child, edition)
                .and_then(|(resolved, schema)| Some((rules_in(resolved, edition)?, schema)))
                .filter(|(resolved, _)| is_object_node(resolved))
            {
                let mut path_of = ancestors.to_vec();
                if let Some(schema) = schema {
                    if ancestors.contains(&schema) {
                        continue;
                    }
                    path_of.push(schema);
                }
                collect(&resolved, &path, &path_of, edition, visit);
            }
        }
    }
    if let Some((resolved, schema)) = node
        .and_then(|node| engine::resolve_keyed(node, edition))
        .and_then(|(resolved, schema)| Some((rules_in(resolved, edition)?, schema)))
        .filter(|(resolved, _)| is_object_node(resolved))
    {
        // A schema's own handle starts on its entry, which is on the way already.
        let start: Vec<String> = schema.into_iter().chain(own.map(str::to_string)).collect();
        collect(&resolved, "", &start, edition, visit);
    }
}

pub(crate) fn field_constraints(
    node: Option<&Value>,
    own: Option<&str>,
    edition: &Edition,
) -> BTreeMap<String, FieldConstraints> {
    let mut result = BTreeMap::new();
    collect_objects(node, own, edition, &mut |path, child, required| {
        result.insert(
            path.to_string(),
            constraints(Some(child), required, edition),
        );
    });
    result
}

/// The choices a node lists. `ancestors` holds the schemas on the way, so a loop stops
/// while two branches naming one schema both count.
fn choices(
    node: &Value,
    edition: &Edition,
    branch: bool,
    depth: usize,
    ancestors: &[String],
) -> Option<Vec<SchemaOption>> {
    let (resolved, schema) = engine::resolve_keyed(node, edition).filter(|_| depth <= MAX_DEPTH)?;
    let mut on_the_way = ancestors.to_vec();
    if let Some(schema) = schema {
        if ancestors.contains(&schema) {
            return None;
        }
        on_the_way.push(schema);
    }
    if let Some(options) = values::list(&resolved, "enum") {
        return Some(
            options
                .iter()
                .map(|value| {
                    SchemaOption::from_entry(value.clone(), engine::option_entry(&resolved, value))
                })
                .collect(),
        );
    }
    if let Some(constant) = values::child(&resolved, "const") {
        let annotations = branch
            .then(|| engine::annotations_of(node, edition, &mut Vec::new()))
            .flatten();
        return Some(vec![SchemaOption::from_entry(
            constant.clone(),
            annotations.as_ref(),
        )]);
    }
    if let Some(branches) = values::list(&resolved, "oneOf") {
        // Only a list of choices gives its branches' annotations to the choices. Any other branch's are a field's.
        let listed = engine::is_const_list(&resolved, edition);
        let mut result: Vec<SchemaOption> = Vec::new();
        for each in branches {
            for option in choices(each, edition, listed, depth + 1, &on_the_way)? {
                if !result
                    .iter()
                    .any(|other| values::same(&other.value, &option.value))
                {
                    result.push(option);
                }
            }
        }
        return Some(result);
    }
    if values::string(&resolved, "type") == Some("array") {
        if let Some(items) = values::child(&resolved, "items") {
            return choices(items, edition, false, depth + 1, &on_the_way);
        }
    }
    None
}

fn values_of(node: &Value, edition: &Edition) -> Option<Vec<Value>> {
    choices(node, edition, false, 0, &[])
        .map(|options| options.into_iter().map(|option| option.value).collect())
}

pub(crate) fn options(node: Option<&Value>, edition: &Edition) -> Vec<SchemaOption> {
    node.and_then(|node| choices(node, edition, false, 0, &[]))
        .unwrap_or_default()
}

pub(crate) fn field_options(
    node: Option<&Value>,
    own: Option<&str>,
    edition: &Edition,
) -> BTreeMap<String, Vec<SchemaOption>> {
    let mut result = BTreeMap::new();
    collect_objects(node, own, edition, &mut |path, child, _| {
        if let Some(found) = choices(child, edition, false, 0, &[]) {
            result.insert(path.to_string(), found);
        }
    });
    result
}

/// The keys of an object's fields, the ones its order lists first, then the rest in key order.
pub(crate) fn field_keys(node: Option<&Value>, edition: &Edition) -> Vec<String> {
    let Some(node) = node else {
        return Vec::new();
    };
    let Some(followed) = engine::resolved(node, edition) else {
        return Vec::new();
    };
    let Some(resolved) = non_null_branch(&followed, edition) else {
        return Vec::new();
    };
    let Some(properties) = values::map(&resolved, "properties") else {
        return Vec::new();
    };
    let keys: Vec<String> = properties.keys().cloned().collect();
    let annotations = engine::annotations_of(node, edition, &mut Vec::new());
    let mut first: Vec<String> = Vec::new();
    let own =
        values::child(&resolved, "annotations").and_then(|annotations| annotations.get("order"));
    for key in annotations
        .as_ref()
        .and_then(|annotations| annotations.get("order"))
        .or(own)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(key) = key.as_str().filter(|key| keys.iter().any(|own| own == key)) {
            if !first.iter().any(|own| own == key) {
                first.push(key.to_string());
            }
        }
    }
    // The rest in name order, by code point, as every SDK orders them: bytes of UTF-8 sort so.
    let mut rest: Vec<String> = keys
        .into_iter()
        .filter(|key| !first.contains(key))
        .collect();
    rest.sort();
    first.extend(rest);
    first
}

/// Whether an object takes keys its `properties` do not list: any, for one without `properties`.
pub(crate) fn allows_other_keys(node: Option<&Value>, edition: &Edition) -> bool {
    let Some(followed) = node.and_then(|node| engine::resolved(node, edition)) else {
        return false;
    };
    let Some(rules) = non_null_branch(&followed, edition) else {
        return false;
    };
    !matches!(
        values::child(&rules, "additionalProperties"),
        None | Some(Value::Null) | Some(Value::Bool(false))
    ) || values::map(&rules, "properties").is_none()
}

pub(crate) fn annotations(node: Option<&Value>, edition: &Edition) -> Map<String, Value> {
    node.and_then(|node| engine::annotations_of(node, edition, &mut Vec::new()))
        .unwrap_or_default()
}

/// What a node's rules say a field renders as, or None for a oneOf of shapes. `ancestors` holds the
/// schemas on the way, so one that comes back to itself, such as a list of such lists, stops.
pub(crate) fn render_as(
    node: Option<&Value>,
    edition: &Edition,
    depth: usize,
    ancestors: &[String],
) -> Option<String> {
    let (resolved, schema) = node
        .and_then(|node| engine::resolve_keyed(node, edition))
        .filter(|_| depth <= MAX_DEPTH)?;
    let mut on_the_way = ancestors.to_vec();
    if let Some(schema) = schema {
        if ancestors.contains(&schema) {
            return None;
        }
        on_the_way.push(schema);
    }
    if values::list(&resolved, "enum").is_some()
        || values::has(&resolved, "const")
        || engine::is_const_list(&resolved, edition)
    {
        let choices = values_of(&resolved, edition);
        return Some(
            if is_boolean_choice(choices.as_deref()) {
                "boolean"
            } else {
                "select"
            }
            .to_string(),
        );
    }
    if values::list(&resolved, "oneOf").is_some() {
        // A nullable field is what its other branch is.
        let rules = non_null_branch(&resolved, edition)?;
        return render_as(Some(&rules), edition, depth + 1, &on_the_way);
    }
    Some(
        match values::string(&resolved, "type") {
            Some("string") => match values::string(&resolved, "format") {
                Some("date") => "date",
                Some("date-time") => "date-time",
                Some("semver") => "version",
                _ => "text",
            },
            Some("array") => {
                if render_as(
                    values::child(&resolved, "items"),
                    edition,
                    depth + 1,
                    &on_the_way,
                )
                .as_deref()
                    == Some("select")
                {
                    "multiselect"
                } else {
                    "list"
                }
            }
            Some("integer" | "number") => "number",
            Some("boolean") => "boolean",
            _ if is_object_node(&resolved) => "object",
            _ => return None,
        }
        .to_string(),
    )
}
