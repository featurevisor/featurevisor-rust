//! Datafile sections: top level keys besides the SDK's own, such as `schemas`,
//! kept by entry so packages built on modules read them without copying.

use serde_json::{Map, Value as JsonValue};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Debug)]
enum SectionValue {
    // A section: a top level value that is an object, kept by entry.
    Entries(HashMap<String, Arc<JsonValue>>),
    // Any other top level value, replaced whole. Nothing reads it back, since the SDK gives no datafile out.
    Other,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Sections(HashMap<String, SectionValue>);

fn entries_of(map: Map<String, JsonValue>) -> HashMap<String, Arc<JsonValue>> {
    map.into_iter()
        .map(|(key, value)| (key, Arc::new(value)))
        .collect()
}

fn hash_of(entry: &JsonValue) -> &str {
    entry.get("hash").and_then(JsonValue::as_str).unwrap_or("")
}

impl Sections {
    /// The sections a datafile brings, replacing every other.
    pub(crate) fn from_map(map: Map<String, JsonValue>) -> Self {
        Self::default().merged(map)
    }

    /// Sections merge by entry, as segments do. A top level value that is not an object is replaced whole.
    pub(crate) fn merged(&self, incoming: Map<String, JsonValue>) -> Self {
        let mut next = self.0.clone();
        for (name, value) in incoming {
            let merged = match (next.remove(&name), value) {
                (Some(SectionValue::Entries(mut entries)), JsonValue::Object(map)) => {
                    entries.extend(entries_of(map));
                    SectionValue::Entries(entries)
                }
                (_, JsonValue::Object(map)) => SectionValue::Entries(entries_of(map)),
                (_, _) => SectionValue::Other,
            };
            next.insert(name, merged);
        }
        Self(next)
    }

    fn entries(&self, section: &str) -> Option<&HashMap<String, Arc<JsonValue>>> {
        match self.0.get(section) {
            Some(SectionValue::Entries(entries)) => Some(entries),
            _ => None,
        }
    }

    pub(crate) fn entry(&self, section: &str, key: &str) -> Option<Arc<JsonValue>> {
        self.entries(section)?.get(key).map(Arc::clone)
    }

    pub(crate) fn keys(&self, section: &str) -> Vec<String> {
        let mut keys: Vec<_> = self
            .entries(section)
            .map(|entries| entries.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        keys
    }

    /// The entries of each section whose hash changed, by section name.
    pub(crate) fn changed(previous: &Self, next: &Self) -> HashMap<String, Vec<String>> {
        let empty = HashMap::new();
        let mut names: Vec<&String> = previous
            .0
            .keys()
            .chain(next.0.keys())
            .filter(|name| previous.entries(name).is_some() || next.entries(name).is_some())
            .collect();
        names.sort();
        names.dedup();
        names
            .into_iter()
            .map(|name| {
                let before = previous.entries(name).unwrap_or(&empty);
                let after = next.entries(name).unwrap_or(&empty);
                let mut keys: Vec<String> = before
                    .iter()
                    .filter(|(key, entry)| match after.get(*key) {
                        None => true,
                        Some(next_entry) => {
                            hash_of(entry).is_empty()
                                || hash_of(next_entry).is_empty()
                                || hash_of(entry) != hash_of(next_entry)
                        }
                    })
                    .map(|(key, _)| key.clone())
                    .chain(
                        after
                            .keys()
                            .filter(|key| !before.contains_key(*key))
                            .cloned(),
                    )
                    .collect();
                keys.sort();
                (name.clone(), keys)
            })
            .collect()
    }
}
