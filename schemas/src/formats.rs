//! The three formats, which are the text Featurevisor's own operators compare.

use featurevisor::{get_portable_timestamp, is_valid_version};
use serde_json::Value;

/// The `format` names this release checks.
pub(crate) const FORMAT_NAMES: [&str; 3] = ["date-time", "date", "semver"];

/// Whether a format is one this release reads.
pub(crate) fn is_known(format: &Value) -> bool {
    format
        .as_str()
        .is_some_and(|name| FORMAT_NAMES.contains(&name))
}

/// Whether text meets a format, which any text does for one this release does not read.
pub(crate) fn matches_format(format: &Value, text: &str) -> bool {
    match format.as_str() {
        Some("date-time") => get_portable_timestamp(text).is_some(),
        // A day that exists, in the years timestamps cover.
        Some("date") => {
            text.len() == 10 && get_portable_timestamp(&format!("{text}T00:00:00Z")).is_some()
        }
        Some("semver") => is_valid_version(text),
        _ => true,
    }
}
