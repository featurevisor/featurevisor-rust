use crate::diagnostics::Diagnostic;
use crate::types::{AttributeValue, Context};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
/// Events emitted by a Featurevisor instance.
pub enum EventName {
    /// A datafile was merged or replaced.
    DatafileSet,
    /// Stored context was merged or replaced.
    ContextSet,
    /// Sticky feature evaluations were merged or replaced.
    StickyFeaturesSet,
    /// Sticky global variables were merged or replaced.
    StickyVariablesSet,
    /// An error diagnostic was emitted.
    Error,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
/// Details emitted with a datafile update event, which can gain fields.
#[allow(missing_docs)]
#[non_exhaustive]
pub struct DatafileSetDetails {
    pub revision: String,
    pub previous_revision: String,
    pub revision_changed: bool,
    pub features: Vec<String>,
    pub variables: Vec<String>,
    /// Segment keys whose definitions were added, changed or, on replace, removed.
    pub segments: Vec<String>,
    pub replaced: bool,
    /// The entries of each section whose hash changed, by section name, for modules that cache by entry.
    pub sections: std::collections::HashMap<String, Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
/// Details emitted with a context update event, which can gain fields.
#[allow(missing_docs)]
#[non_exhaustive]
pub struct ContextSetDetails {
    pub context: Context,
    pub replaced: bool,
    /// The top level keys whose values changed, compared by value, sorted. Worked out only
    /// when a listener or a debug diagnostic receiver reads them, and empty otherwise.
    pub keys: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
/// Details emitted with a sticky evaluation update event.
#[allow(missing_docs)]
pub struct StickyFeaturesSetDetails {
    pub features: Vec<String>,
    pub replaced: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
/// Details emitted with a sticky global variable update event.
pub struct StickyVariablesSetDetails {
    /// Global variable keys affected by the update.
    pub variables: Vec<String>,
    /// Whether the previous sticky variable map was replaced.
    pub replaced: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
/// Event payloads emitted by the SDK.
pub enum EventDetails {
    /// Details for a datafile update.
    DatafileSet(DatafileSetDetails),
    /// Details for a context update.
    ContextSet(ContextSetDetails),
    /// Details for a sticky evaluation update.
    StickyFeaturesSet(StickyFeaturesSetDetails),
    /// Details for a sticky global variable update.
    StickyVariablesSet(StickyVariablesSetDetails),
    /// Details for an error diagnostic.
    Error {
        /// The diagnostic that caused the event.
        diagnostic: Diagnostic,
    },
}

/// How deep two context values are compared. A value nested deeper counts as changed.
const ATTRIBUTE_VALUE_DEPTH: usize = 64;

/// The top level keys whose values differ between two contexts, compared by value and sorted.
/// A merge passes only the incoming context as `next`, since it can change only the keys it
/// carries. A replace passes the whole next context, and can change any key of either. Null is
/// a value, so a key set to null where it was absent has changed.
pub(crate) fn changed_context_keys(previous: &Context, next: &Context, merge: bool) -> Vec<String> {
    let mut keys: Vec<String> = next
        .iter()
        .filter(|(key, after)| {
            previous
                .get(*key)
                .map_or(true, |before| !same_attribute_value(before, after, 0))
        })
        .map(|(key, _)| key.clone())
        .collect();
    if !merge {
        keys.extend(
            previous
                .keys()
                .filter(|key| !next.contains_key(*key))
                .cloned(),
        );
    }
    keys.sort();
    keys
}

/// Whether an attribute keeps its value. Numbers compare by numeric value, so an integer and
/// a double holding 30 are the same, objects key by key and arrays item by item.
fn same_attribute_value(before: &AttributeValue, after: &AttributeValue, depth: usize) -> bool {
    if depth > ATTRIBUTE_VALUE_DEPTH {
        return false;
    }
    match (before, after) {
        (AttributeValue::Integer(left), AttributeValue::Integer(right)) => left == right,
        (AttributeValue::Integer(left), AttributeValue::Double(right))
        | (AttributeValue::Double(right), AttributeValue::Integer(left)) => *left as f64 == *right,
        (AttributeValue::Double(left), AttributeValue::Double(right)) => left == right,
        (AttributeValue::Array(left), AttributeValue::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| same_attribute_value(left, right, depth + 1))
        }
        (AttributeValue::Object(left), AttributeValue::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, value)| {
                    right
                        .get(key)
                        .is_some_and(|other| same_attribute_value(value, other, depth + 1))
                })
        }
        _ => before == after,
    }
}

/// A thread safe callback that receives instance events.
pub type EventHandler = std::sync::Arc<dyn Fn(&EventDetails) + Send + Sync>;
