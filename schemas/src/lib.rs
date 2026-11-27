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
mod derived;
mod engine;
mod handle;
mod issues;
mod messages;
mod paths;
mod patterns;
mod store;
mod values;
mod views;

pub use checks::{CheckFn, CheckInfo, LookupFn, OptionSource, Refinement, SearchFn};
pub use derived::{Constraints, SchemaOption};
pub use handle::SchemaHandle;
pub use issues::{FlattenedIssues, Issue, ParseError, ValidationError, ValidationResult};
pub use messages::{Message, MessageFn, MessageInfo};
pub use paths::PathPart;

use featurevisor::{Context, EventName, Featurevisor, Unsubscribe};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use store::Store;

/// Words an issue, or returns None to keep the chosen message.
pub type Translator = Arc<dyn Fn(&Issue, &MessageInfo) -> Option<String> + Send + Sync>;

/// What a check in code, a search or a lookup returns when it cannot answer, which reports `refineError`.
pub type CheckError = Box<dyn std::error::Error + Send + Sync>;

/// The application's wording of issues.
#[derive(Clone, Default)]
pub struct SchemasOptions {
    /// Messages by issue code, such as `required`, under the form's and the schema's own.
    pub messages: HashMap<String, Message>,
    /// Words every issue, such as through the application's translations.
    pub translate: Option<Translator>,
}

/// What a form adds to a schema's handle.
#[derive(Clone, Default)]
pub struct HandleOptions {
    /// The form's messages by field path, then by issue code, over every other.
    pub messages: HashMap<String, HashMap<String, Message>>,
    /// Checks in code, run in order after the rules.
    pub refine: Vec<Refinement>,
    /// Choices for fields from the application.
    pub option_sources: Vec<OptionSource>,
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
        let stop = self
            .store
            .f
            .on(EventName::DatafileSet, Arc::new(move |_| callback()));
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

    /// A schema's handle, the same one for the same key.
    pub fn get(&self, key: &str) -> SchemaHandle {
        self.handles
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(key.to_string())
            .or_insert_with(|| {
                SchemaHandle::new(
                    Arc::clone(&self.core),
                    key,
                    Arc::new(HandleOptions::default()),
                )
            })
            .clone()
    }

    /// A schema's handle with a form's messages, refinements and option sources.
    pub fn get_with(&self, key: &str, options: HandleOptions) -> SchemaHandle {
        SchemaHandle::new(Arc::clone(&self.core), key, Arc::new(options))
    }

    /// Validates a value against a schema. A context given is merged over the instance's.
    pub fn validate(
        &self,
        key: &str,
        value: &Value,
        context: Option<&Context>,
    ) -> ValidationResult {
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

    /// The keys of the schemas the datafile carries, sorted.
    pub fn keys(&self) -> Vec<String> {
        self.core.store.keys()
    }

    /// Whether the datafile carries a schema.
    pub fn contains(&self, key: &str) -> bool {
        self.core.store.entry(key).is_some()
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
