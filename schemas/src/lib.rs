#![forbid(unsafe_code)]
#![warn(missing_docs)]
//! Validates data against the schemas a Featurevisor datafile carries, with the
//! same rules, messages and conditions as `@featurevisor/schemas` in JavaScript.
//!
//! ```
//! use featurevisor::{create_featurevisor, DatafileInput, FeaturevisorOptions};
//! use featurevisor_schemas::Schemas;
//! use serde_json::json;
//!
//! let f = create_featurevisor(FeaturevisorOptions {
//!     datafile: Some(DatafileInput::Json(json!({
//!         "schemaVersion": "4",
//!         "revision": "1",
//!         "segments": {},
//!         "features": {},
//!         "schemas": {
//!             "signUp": {
//!                 "type": "object",
//!                 "properties": { "email": { "type": "string" } },
//!                 "required": ["email"]
//!             }
//!         }
//!     }).to_string())),
//!     ..Default::default()
//! });
//! let schemas = Schemas::new(&f);
//!
//! let result = schemas.validate("signUp", &json!({}), None);
//! assert_eq!(result.issues[0].message, "Value at \"email\" is required.");
//! ```

mod checks;
mod dependents;
mod derived;
mod engine;
mod form_data;
mod formats;
mod handle;
mod issues;
mod keywords;
mod messages;
mod mutations;
mod nodes;
mod paths;
mod patterns;
mod reading;
mod store;
mod values;
mod variants;
mod views;

pub use checks::{CheckAnswer, CheckFn, CheckInfo, LookupFn, OptionSource, Refinement, SearchFn};
pub use derived::{FieldConstraints, SchemaOption};
pub use handle::SchemaHandle;
pub use issues::{
    flatten_issues, FlattenedIssues, IssueCode, ParseError, RenderAs, SchemaError, SchemaIssue,
    SchemaResult,
};
pub use messages::{Message, MessageFn, MessageInfo};
pub use paths::PathPart;
pub use views::SchemaProgress;

use featurevisor::{Context, EventName, Featurevisor, Unsubscribe};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use store::Store;

/// Words an issue, or returns None to keep the chosen message.
pub type Translator = Arc<dyn Fn(&SchemaIssue, &MessageInfo) -> Option<String> + Send + Sync>;

/// What a check in code, a search or a lookup returns when it cannot answer, which reports `refineError`.
pub type CheckError = Box<dyn std::error::Error + Send + Sync>;

/// The application's wording of issues.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct SchemasOptions {
    /// Messages by issue code, such as `required`, under the form's and the schema's own.
    pub messages: HashMap<String, Message>,
    /// Words every issue, such as through the application's translations.
    pub translate: Option<Translator>,
}

impl SchemasOptions {
    /// Options with the default English messages and no translator.
    pub fn new() -> Self {
        Self::default()
    }

    /// The application's message for an issue code, such as `required`, under the form's and the schema's own.
    pub fn message(mut self, code: impl Into<String>, message: impl Into<Message>) -> Self {
        self.messages.insert(code.into(), message.into());
        self
    }

    /// Words every issue, such as through the application's translations.
    pub fn translate(
        mut self,
        translate: impl Fn(&SchemaIssue, &MessageInfo) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.translate = Some(Arc::new(translate));
        self
    }
}

/// What a form adds to a schema's handle.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct HandleOptions {
    /// The form's messages by field path, then by issue code, over every other.
    pub messages: HashMap<String, HashMap<String, Message>>,
    /// Checks in code, run in order after the rules.
    pub refine: Vec<Refinement>,
    /// Choices for fields from the application.
    pub option_sources: Vec<OptionSource>,
}

impl HandleOptions {
    /// Options with no messages, checks or sources.
    pub fn new() -> Self {
        Self::default()
    }

    /// The form's message for an issue code at a field path, over every other.
    pub fn message(
        mut self,
        path: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<Message>,
    ) -> Self {
        self.messages
            .entry(path.into())
            .or_default()
            .insert(code.into(), message.into());
        self
    }

    /// The form's messages written as a schema's own `messages` are: a key that holds text is an
    /// issue code, and a key that holds a map is a field, with `[]` for the items of a list and
    /// `*` for the values of an open object. `{"address": {"city": {"minLength": "Too short"}}}`
    /// words the same field as `message("address.city", "minLength", "Too short")` does. Anything
    /// else in the map is left out.
    pub fn messages(mut self, nested: &Value) -> Self {
        fn walk(
            at: &str,
            map: &serde_json::Map<String, Value>,
            into: &mut HashMap<String, HashMap<String, Message>>,
        ) {
            for (key, value) in map {
                match value {
                    Value::String(text) => {
                        into.entry(at.to_string())
                            .or_default()
                            .insert(key.clone(), Message::Text(text.clone()));
                    }
                    Value::Object(inner) => {
                        let path = match (at.is_empty(), key.as_str()) {
                            (_, "[]") => format!("{at}[]"),
                            (true, _) => key.clone(),
                            (false, _) => format!("{at}.{key}"),
                        };
                        walk(&path, inner, into);
                    }
                    _ => {}
                }
            }
        }
        if let Some(map) = nested.as_object() {
            walk("", map, &mut self.messages);
        }
        self
    }

    /// A check in code, run in order after the rules.
    pub fn refine(mut self, refinement: Refinement) -> Self {
        self.refine.push(refinement);
        self
    }

    /// Choices for a field from the application.
    pub fn option_source(mut self, source: OptionSource) -> Self {
        self.option_sources.push(source);
        self
    }
}

pub(crate) struct Core {
    store: Arc<Store>,
    messages: Arc<HashMap<String, Message>>,
    translate: Option<Translator>,
    listeners: Mutex<HashMap<u64, Unsubscribe>>,
    next_listener: AtomicU64,
}

impl Core {
    pub(crate) fn listen(self: &Arc<Self>, callback: Box<dyn Fn() + Send + Sync>) -> Unsubscribe {
        // A new datafile, and a change of the context or the sticky values a handle's version follows.
        let callback: Arc<dyn Fn() + Send + Sync> = Arc::from(callback);
        let stops: Vec<Unsubscribe> = [
            EventName::DatafileSet,
            EventName::ContextSet,
            EventName::StickyFeaturesSet,
            EventName::StickyVariablesSet,
        ]
        .into_iter()
        .map(|event| {
            let callback = Arc::clone(&callback);
            let store = Arc::clone(&self.store);
            self.store.f.on(
                event,
                Arc::new(move |_| {
                    // Handlers run in no set order, so the counts a version reads are moved first.
                    store.touch(&event);
                    callback()
                }),
            )
        })
        .collect();
        let stop: Unsubscribe = Box::new(move || {
            for stop in stops {
                stop();
            }
        });
        let id = self.next_listener.fetch_add(1, Ordering::Relaxed);
        self.listeners
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(id, stop);
        let core = Arc::downgrade(self);
        Box::new(move || {
            let stop = core.upgrade().and_then(|core| {
                core.listeners
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .remove(&id)
            });
            if let Some(stop) = stop {
                stop();
            }
        })
    }

    fn close(&self) {
        let listeners: Vec<Unsubscribe> = self
            .listeners
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .drain()
            .map(|(_, stop)| stop)
            .collect();
        for stop in listeners {
            stop();
        }
        self.store.close();
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.close();
    }
}

/// Issues in the order a person reads the form, for an error summary or for focusing the first
/// field with an issue: issues about the whole value first, then by the handle's fields in their
/// order, depth first, rows by index, with a key the schema does not describe after those it does.
/// Give it the handle `with_input` makes for the value, when mutations or a choice bring some of
/// the fields. Issues at one place keep the order they came in. Validation itself promises no
/// order, since each platform walks a value in its own.
pub fn order_issues(issues: &[SchemaIssue], handle: &SchemaHandle) -> Vec<SchemaIssue> {
    // The fields of each place, listed once however many issues are about it.
    let mut listed: HashMap<Vec<PathPart>, Vec<SchemaHandle>> = HashMap::new();
    let mut ranked: Vec<(Vec<usize>, usize)> = issues
        .iter()
        .enumerate()
        .map(|(index, issue)| {
            let mut rank = Vec::with_capacity(issue.path.len());
            let mut at = Some(handle.clone());
            for (depth, step) in issue.path.iter().enumerate() {
                match step {
                    PathPart::Index(row) => {
                        rank.push(*row);
                        at = at.map(|at| at.field(&row.to_string()));
                    }
                    PathPart::Key(key) => {
                        let fields = at.as_ref().map(|at| {
                            listed
                                .entry(issue.path[..depth].to_vec())
                                .or_insert_with(|| at.fields())
                        });
                        let found = fields.and_then(|fields| {
                            let position = fields.iter().position(|field| field.name() == *key)?;
                            Some((position, fields[position].clone()))
                        });
                        match found {
                            Some((position, field)) => {
                                rank.push(position);
                                at = Some(field);
                            }
                            None => {
                                // Past every field the schema describes, and nothing below it is ordered.
                                rank.push(usize::MAX);
                                at = None;
                            }
                        }
                    }
                }
            }
            (rank, index)
        })
        .collect();
    ranked.sort_by(|(first, first_index), (second, second_index)| {
        let shared = first.len().min(second.len());
        first[..shared]
            .cmp(&second[..shared])
            // A place before the places inside it, and otherwise the order they came in.
            .then(first.len().cmp(&second.len()))
            .then(first_index.cmp(second_index))
    });
    ranked
        .into_iter()
        .map(|(_, index)| issues[index].clone())
        .collect()
}

/// Validates against the schemas of a Featurevisor instance's datafile. It
/// holds no copy of them: every handle reads the current datafile when it is
/// used, so a new datafile takes effect at the next validation. Clones share
/// one instance, which closes when the last clone and handle are dropped.
#[derive(Clone)]
pub struct Schemas {
    core: Arc<Core>,
    handles: Arc<Mutex<HashMap<String, SchemaHandle>>>,
}

impl Schemas {
    /// Schemas for an instance, with the default English messages.
    ///
    /// # Panics
    ///
    /// When the instance is closed, since a closed instance takes no modules.
    pub fn new(f: &Featurevisor) -> Self {
        Self::with_options(f, SchemasOptions::default())
    }

    /// Schemas for an instance, with the application's messages and translator.
    ///
    /// # Panics
    ///
    /// When the instance is closed, since a closed instance takes no modules.
    pub fn with_options(f: &Featurevisor, options: SchemasOptions) -> Self {
        Self::try_with_options(f, options)
            .expect("featurevisor-schemas needs an open Featurevisor instance")
    }

    /// Schemas for an instance, or None when the instance is closed.
    pub fn try_with_options(f: &Featurevisor, options: SchemasOptions) -> Option<Self> {
        let store = Arc::new(Store::new(f)?);
        Some(Self {
            core: Arc::new(Core {
                store,
                messages: Arc::new(options.messages),
                translate: options.translate,
                listeners: Mutex::new(HashMap::new()),
                next_listener: AtomicU64::new(0),
            }),
            handles: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// A schema's handle, the same one for the same key. A key the datafile lacks gets a handle
    /// that is not kept, which reports the missing schema when used.
    pub fn get(&self, key: &str) -> SchemaHandle {
        let mut handles = self
            .handles
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(handle) = handles.get(key) {
            return handle.clone();
        }
        let handle = SchemaHandle::new(
            Arc::clone(&self.core),
            key,
            Arc::new(HandleOptions::default()),
        );
        // Only for a key the datafile has, so asking for keys it lacks keeps nothing.
        if self.core.store.has(key) {
            handles.insert(key.to_string(), handle.clone());
        }
        handle
    }

    /// A schema's handle with a form's messages, refinements and option sources.
    pub fn get_with(&self, key: &str, options: HandleOptions) -> SchemaHandle {
        SchemaHandle::new(Arc::clone(&self.core), key, Arc::new(options))
    }

    /// Validates a value against a schema. A context given is merged over the instance's.
    pub fn validate(&self, key: &str, value: &Value, context: Option<&Context>) -> SchemaResult {
        self.get(key).validate(value, context)
    }

    /// Whether a value passes a schema.
    pub fn is_valid(&self, key: &str, value: &Value, context: Option<&Context>) -> bool {
        self.get(key).is_valid(value, context)
    }

    /// The value as the type asked for, when it passes its schema.
    pub fn parse<T: DeserializeOwned>(
        &self,
        key: &str,
        value: &Value,
        context: Option<&Context>,
    ) -> Result<T, ParseError> {
        self.get(key).parse(value, context)
    }

    /// The keys of the schemas the datafile carries, in name order by code point, whatever order the datafile has.
    pub fn keys(&self) -> Vec<String> {
        let mut keys = self.core.store.keys();
        // UTF-8 bytes sort as code points do, and the map the datafile is read into keeps no order of its own.
        keys.sort_unstable();
        keys
    }

    /// Whether the datafile carries a schema.
    pub fn has(&self, key: &str) -> bool {
        self.core.store.has(key)
    }

    /// Stops every subscription and removes the module from the Featurevisor instance, for every clone.
    pub fn close(&self) {
        self.core.close();
    }
}

impl std::fmt::Debug for Schemas {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Schemas")
            .field("keys", &self.keys())
            .finish()
    }
}
