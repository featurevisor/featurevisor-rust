#![forbid(unsafe_code)]
#![warn(missing_docs)]
//! Feature flag and remote configuration evaluation for Featurevisor datafiles.
//!
//! Create a [`Featurevisor`] instance with [`create_featurevisor`], provide a
//! schema 4 datafile, and evaluate flags, variations, and variables:
//!
//! ```
//! use featurevisor::{context, create_featurevisor, DatafileInput, FeaturevisorOptions};
//! use serde_json::json;
//!
//! let datafile = serde_json::from_value(json!({
//!     "schemaVersion": "4",
//!     "revision": "example",
//!     "segments": {},
//!     "features": {
//!         "welcome": {
//!             "bucketBy": "userId",
//!             "traffic": [{
//!                 "key": "everyone",
//!                 "conditions": "*",
//!                 "percentage": 100000,
//!                 "enabled": true
//!             }]
//!         }
//!     }
//! })).expect("valid datafile");
//! let f = create_featurevisor(FeaturevisorOptions {
//!     datafile: Some(DatafileInput::Content(datafile)),
//!     ..Default::default()
//! });
//! assert!(f.is_enabled("welcome", Some(&context!("userId" => "123"))));
//! ```

mod bucketer;
mod child;
mod compare_versions;
mod conditions;
mod diagnostics;
mod emitter;
mod evaluate;
mod events;
mod helpers;
mod instance;
mod modules;
mod murmurhash;
mod mutations;
mod normalize;
mod package_conditions;
mod sections;
mod supported;
mod types;

#[cfg(feature = "cli")]
#[allow(missing_docs)]
pub mod cli;

pub use bucketer::MAX_BUCKETED_NUMBER;
pub use child::FeaturevisorChild;
pub use chrono;
pub use compare_versions::is_valid_version;
pub use conditions::get_portable_timestamp;
pub use diagnostics::{Diagnostic, DiagnosticHandler, LogLevel};
pub use evaluate::{
    DependencyEntry, DependencyPurpose, EvaluateOptions, Evaluation, EvaluationDependency,
    EvaluationReason, EvaluationType,
};
pub use events::{
    ContextSetDetails, DatafileSetDetails, EventDetails, EventHandler, EventName,
    StickyFeaturesSetDetails, StickyVariablesSetDetails,
};
pub use instance::{
    create_featurevisor, Featurevisor, FeaturevisorOptions, OverrideOptions, SpawnOptions,
};
pub use modules::{
    ConditionReader, ConfigureBucketKeyOptions, ConfigureBucketValueOptions, EvaluationSource,
    FeaturevisorModule, MatchConditionsOptions, ModuleApi, ObserveEvaluationOptions, PackageAnswer,
    PackageEvaluationRequest, PackageEvaluationScope,
};
pub use mutations::apply_variable_operations;
pub use types::{
    Allocation, AndCondition, AndGroupSegment, AttributeValue, BucketBy, Condition, Context,
    DatafileContent, DatafileInput, EvaluatedFeature, EvaluatedFeatures, EvaluatedVariables,
    Feature, FeatureCondition, FeatureKey, Force, GlobalVariable, GroupSegment, NotCondition,
    NotGroupSegment, Operator, OrCondition, OrGroupSegment, PlainCondition, RequiredFeature,
    ResolvedVariableSchema, RuleKey, Segment, SegmentKey, StickyFeatures, StickyVariables, Traffic,
    VariableCondition, VariableMutationOperation, VariableOverride, VariableOverrideStep,
    VariableValue, Variation, VariationValue,
};

/// A one shot cleanup callback returned by subscriptions and module registration.
pub type Unsubscribe = Box<dyn FnOnce() + Send + Sync>;

/// Builds a [`Context`] from key and value pairs.
#[macro_export]
macro_rules! context {
    ($($key:expr => $value:expr),* $(,)?) => {{
        let mut context = ::std::collections::HashMap::new();
        $(context.insert($key.to_string(), $crate::AttributeValue::from($value));)*
        context
    }};
}
