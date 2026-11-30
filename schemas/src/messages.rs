//! How issues are worded: the form's messages, then the schema's, then the application's, then the default.

use crate::paths::{self, PathPart};
use crate::values;
use featurevisor::Context;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// A message callable: the issue's params and the [`MessageInfo`] to a message.
pub type MessageFn = Arc<dyn Fn(&Map<String, Value>, &MessageInfo) -> String + Send + Sync>;

/// A message: text with placeholders such as `{title} is required`, or a callable.
#[derive(Clone)]
#[non_exhaustive]
pub enum Message {
    /// Text with `{name}` placeholders filled from the issue's params. `{{` and `}}` write braces.
    Text(String),
    /// A callable of the params and the [`MessageInfo`].
    Function(MessageFn),
}

impl Message {
    /// A message from a callable.
    pub fn function(
        message: impl Fn(&Map<String, Value>, &MessageInfo) -> String + Send + Sync + 'static,
    ) -> Self {
        Self::Function(Arc::new(message))
    }
}

impl From<&str> for Message {
    fn from(text: &str) -> Self {
        Self::Text(text.to_string())
    }
}

impl From<String> for Message {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

/// What a message callable and a translator get besides the issue: the context validation uses.
pub struct MessageInfo {
    make: Box<dyn Fn() -> Context + Send + Sync>,
    context: OnceLock<Context>,
}

impl MessageInfo {
    pub(crate) fn new(make: impl Fn() -> Context + Send + Sync + 'static) -> Self {
        Self {
            make: Box::new(make),
            context: OnceLock::new(),
        }
    }

    /// The instance's context, with any given to the validation merged over it, merged only when read.
    pub fn context(&self) -> &Context {
        self.context.get_or_init(|| (self.make)())
    }
}

#[derive(Clone)]
pub(crate) struct Scope {
    pub messages: Arc<Map<String, Value>>,
    pub base: usize,
}

#[derive(Clone, Default)]
pub(crate) struct Lookup {
    pub mpath: Vec<String>,
    pub scopes: Vec<Scope>,
    pub title: Option<String>,
    pub own: Option<String>,
}

pub(crate) struct Sources {
    pub form: Arc<HashMap<String, HashMap<String, Message>>>,
    pub app: Arc<HashMap<String, Message>>,
    pub info: MessageInfo,
}

const SEPARATOR: char = '\u{1f}';

/// A form's messages by field path, keyed by message path.
pub(crate) fn form_messages(
    messages: &HashMap<String, HashMap<String, Message>>,
) -> HashMap<String, HashMap<String, Message>> {
    let mut by_path: HashMap<String, HashMap<String, Message>> = HashMap::new();
    for (field, codes) in messages {
        let key = paths::message_path(field).join(&SEPARATOR.to_string());
        by_path.entry(key).or_default().extend(
            codes
                .iter()
                .map(|(code, message)| (code.clone(), message.clone())),
        );
    }
    by_path
}

fn navigate<'a>(
    messages: &'a Map<String, Value>,
    steps: &[String],
    from: usize,
) -> Option<&'a Map<String, Value>> {
    let mut node = messages;
    for step in steps.iter().skip(from) {
        node = node.get(step)?.as_object()?;
    }
    Some(node)
}

pub(crate) fn format_param(value: &Value) -> String {
    match value {
        Value::Array(items) => items
            .iter()
            .map(format_param)
            .collect::<Vec<_>>()
            .join(", "),
        Value::String(text) => text.clone(),
        Value::Null => "null".to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Number(number) => values::number_text(number),
        other => values::stringify(other),
    }
}

fn placeholder() -> &'static Regex {
    static PLACEHOLDER: OnceLock<Regex> = OnceLock::new();
    PLACEHOLDER.get_or_init(|| Regex::new(r"\{\{|\}\}|\{([^{}]*)\}").expect("valid placeholder"))
}

/// Fills {name} from params. Lists are joined with commas, and {{ and }} write braces.
pub(crate) fn fill(template: &str, params: &Map<String, Value>) -> String {
    placeholder()
        .replace_all(template, |captures: &regex::Captures<'_>| {
            match &captures[0] {
                "{{" => "{".to_string(),
                "}}" => "}".to_string(),
                // A name the params lack fills nothing, as undefined does in JavaScript.
                _ => params
                    .get(&captures[1])
                    .map(format_param)
                    .unwrap_or_default(),
            }
        })
        .into_owned()
}

fn apply(message: &Message, params: &Map<String, Value>, info: &MessageInfo) -> String {
    match message {
        Message::Text(template) => fill(template, params),
        Message::Function(function) => function(params, info),
    }
}

fn param(params: &Map<String, Value>, name: &str) -> String {
    params
        .get(name)
        .map(format_param)
        .unwrap_or_else(|| "undefined".to_string())
}

fn subject(path: &[PathPart]) -> String {
    if path.is_empty() {
        return "Value".to_string();
    }
    let field = path
        .iter()
        .map(PathPart::to_string)
        .collect::<Vec<_>>()
        .join(".");
    format!("Value at {}", values::quote(&field))
}

fn type_name(value: Option<&Value>) -> String {
    match value.and_then(Value::as_str) {
        Some("string") => "a string".to_string(),
        Some("integer") => "an integer".to_string(),
        Some("number") => "a number".to_string(),
        Some("boolean") => "a boolean".to_string(),
        Some("object") => "an object".to_string(),
        Some("array") => "an array".to_string(),
        Some("primitive") => "a string, number, boolean or null".to_string(),
        _ => value
            .map(format_param)
            .unwrap_or_else(|| "undefined".to_string()),
    }
}

fn is_one(value: Option<&Value>) -> bool {
    value.and_then(Value::as_f64) == Some(1.0)
}

/// The default wording of each issue, in lint's English.
pub(crate) fn default_message(
    code: &str,
    params: &Map<String, Value>,
    path: &[PathPart],
) -> String {
    let at = subject(path);
    let stringify = |name: &str| values::stringify(params.get(name).unwrap_or(&Value::Null));
    match code {
        "type" => format!(
            "{at} must be {} (got {}).",
            type_name(params.get("type")),
            param(params, "received")
        ),
        "const" => format!("{at} must equal {}.", stringify("const")),
        "enum" => {
            let listed = params.get("titles").or_else(|| params.get("options"));
            // An option source's lookup knows no list to name.
            let Some(Value::Array(listed)) = listed else {
                return format!("{at} is not one of its choices.");
            };
            let listed: Vec<String> = listed
                .iter()
                .map(|option| {
                    option
                        .as_str()
                        .map_or_else(|| values::stringify(option), str::to_string)
                })
                .collect();
            format!("{at} must be one of {}.", listed.join(", "))
        }
        "minimum" => format!(
            "{at} must be at least {} (got {}).",
            param(params, "minimum"),
            param(params, "value")
        ),
        "maximum" => format!(
            "{at} must be at most {} (got {}).",
            param(params, "maximum"),
            param(params, "value")
        ),
        "minLength" => format!(
            "{at} must be at least {} characters long (got {}).",
            param(params, "minLength"),
            param(params, "length")
        ),
        "maxLength" => format!(
            "{at} must be at most {} characters long (got {}).",
            param(params, "maxLength"),
            param(params, "length")
        ),
        "pattern" => format!("{at} does not match the expected pattern."),
        "format" => {
            if params.get("format").and_then(Value::as_str) == Some("date-time") {
                format!("{at} must be a timestamp such as 2026-01-31T09:00:00Z.")
            } else {
                format!("{at} must be a version such as 1.2.3.")
            }
        }
        "minItems" => format!(
            "{at} must have at least {} {} (got {}).",
            param(params, "minItems"),
            if is_one(params.get("minItems")) {
                "item"
            } else {
                "items"
            },
            param(params, "count")
        ),
        "maxItems" => format!(
            "{at} must have at most {} {} (got {}).",
            param(params, "maxItems"),
            if is_one(params.get("maxItems")) {
                "item"
            } else {
                "items"
            },
            param(params, "count")
        ),
        "uniqueItems" => format!(
            "{at} must not repeat items (item {} repeats an earlier one).",
            param(params, "index")
        ),
        "required" => format!("{at} is required."),
        "additionalProperties" => format!("{at} is not allowed."),
        "oneOf" => {
            if params.get("matches").and_then(Value::as_u64) == Some(0) {
                format!("{at} does not match any of the allowed shapes.")
            } else {
                format!(
                    "{at} must match exactly one of the allowed shapes (matched {}).",
                    param(params, "matches")
                )
            }
        }
        "refine" => format!("{at} is not valid."),
        "refineError" => format!("{at} could not be checked."),
        "schemaNotFound" => {
            if params.contains_key("field") {
                format!(
                    "Field {} was not found in schema {}.",
                    stringify("field"),
                    stringify("schema")
                )
            } else {
                format!("Schema {} was not found.", stringify("schema"))
            }
        }
        _ => format!("{at} is not valid."),
    }
}

fn list_placeholder() -> &'static Regex {
    static LIST: OnceLock<Regex> = OnceLock::new();
    LIST.get_or_init(|| Regex::new(r"\{(?:options|titles)\}").expect("valid placeholder"))
}

fn fits_text(text: &str, listless: bool) -> bool {
    !listless || !list_placeholder().is_match(text)
}

fn fits(message: &Message, listless: bool) -> bool {
    match message {
        Message::Text(text) => fits_text(text, listless),
        Message::Function(_) => true,
    }
}

/// The message an issue carries, the first of: a check's own message, the
/// form's for the field, the schema's from the outside in, an issue entry's
/// own, the application's for the code, and the default. A message is for the
/// field it names, never for fields inside it.
pub(crate) fn choose(
    code: &str,
    params: &Map<String, Value>,
    path: &[PathPart],
    lookup: &Lookup,
    sources: &Sources,
    own_message: Option<&str>,
) -> String {
    if let Some(own) = own_message {
        return fill(own, params);
    }
    // An option source's enum names no list, so a wording that fills one in is passed over.
    let listless =
        code == "enum" && !params.contains_key("options") && !params.contains_key("titles");
    let key = lookup.mpath.join(&SEPARATOR.to_string());
    if let Some(form) = sources.form.get(&key).and_then(|codes| codes.get(code)) {
        if fits(form, listless) {
            return apply(form, params, &sources.info);
        }
    }
    for scope in &lookup.scopes {
        if scope.base > lookup.mpath.len() {
            continue;
        }
        let template = navigate(&scope.messages, &lookup.mpath, scope.base)
            .and_then(|messages| messages.get(code))
            .and_then(Value::as_str);
        if let Some(template) = template.filter(|template| fits_text(template, listless)) {
            return fill(template, params);
        }
    }
    if let Some(own) = lookup.own.as_deref().filter(|own| fits_text(own, listless)) {
        return fill(own, params);
    }
    if let Some(app) = sources.app.get(code).filter(|app| fits(app, listless)) {
        return apply(app, params, &sources.info);
    }
    default_message(code, params, path)
}
