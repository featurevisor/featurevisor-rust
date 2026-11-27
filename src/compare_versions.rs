use regex::Regex;
use std::cmp::Ordering;
use std::sync::OnceLock;

static SEMVER_REGEX: OnceLock<Regex> = OnceLock::new();

fn semver_regex() -> &'static Regex {
    SEMVER_REGEX.get_or_init(|| {
        Regex::new(r"(?i)^[v\^~<>=]*?(\d+)(?:\.([x*]|\d+)(?:\.([x*]|\d+)(?:\.([x*]|\d+))?(?:-([\da-z\-]+(?:\.[\da-z\-]+)*))?(?:\+[\da-z\-]+(?:\.[\da-z\-]+)*)?)?)?$")
            .expect("valid version regex")
    })
}

/// Whether a string is a version the semver operators accept, for packages that check versions.
pub fn is_valid_version(version: &str) -> bool {
    parts(version).is_ok()
}

fn parts(version: &str) -> Result<Vec<String>, String> {
    if !version.is_ascii() {
        return Err(format!(
            "Invalid argument not valid semver ('{version}' received)"
        ));
    }
    let captures = semver_regex()
        .captures(version)
        .ok_or_else(|| format!("Invalid argument not valid semver ('{version}' received)"))?;
    if captures.get(0).map(|m| m.as_str()) != Some(version) {
        return Err(format!(
            "Invalid argument not valid semver ('{version}' received)"
        ));
    }
    Ok((1..=5)
        .map(|index| {
            captures
                .get(index)
                .map(|m| m.as_str().to_string())
                .unwrap_or_default()
        })
        .collect())
}

fn compare_segment(left: &str, right: &str, prerelease: bool) -> Ordering {
    let left = if left.is_empty() { "0" } else { left };
    let right = if right.is_empty() { "0" } else { right };
    if !prerelease
        && (left == "*"
            || left.eq_ignore_ascii_case("x")
            || right == "*"
            || right.eq_ignore_ascii_case("x"))
    {
        return Ordering::Equal;
    }
    let an = left.bytes().all(|c| c.is_ascii_digit());
    let bn = right.bytes().all(|c| c.is_ascii_digit());
    if an && bn {
        let a = left.trim_start_matches('0');
        let b = right.trim_start_matches('0');
        a.len().cmp(&b.len()).then_with(|| a.cmp(b))
    } else if prerelease && an != bn {
        if an {
            Ordering::Less
        } else {
            Ordering::Greater
        }
    } else {
        left.cmp(right)
    }
}

pub(crate) fn compare_versions(left: &str, right: &str) -> Result<Ordering, String> {
    let mut a = parts(left)?;
    let mut b = parts(right)?;
    let pre_a = a.pop().unwrap_or_default();
    let pre_b = b.pop().unwrap_or_default();
    for index in 0..4 {
        let ordering = compare_segment(
            a.get(index).map(String::as_str).unwrap_or("0"),
            b.get(index).map(String::as_str).unwrap_or("0"),
            false,
        );
        if ordering != Ordering::Equal {
            return Ok(ordering);
        }
    }
    if !pre_a.is_empty() && !pre_b.is_empty() {
        let left_parts = pre_a.split('.').collect::<Vec<_>>();
        let right_parts = pre_b.split('.').collect::<Vec<_>>();
        for index in 0..left_parts.len().max(right_parts.len()) {
            if index == left_parts.len() || index == right_parts.len() {
                return Ok(left_parts.len().cmp(&right_parts.len()));
            }
            let left_part = left_parts.get(index).copied().unwrap_or("0");
            let right_part = right_parts.get(index).copied().unwrap_or("0");
            let ordering = compare_segment(left_part, right_part, true);
            if ordering != Ordering::Equal {
                return Ok(ordering);
            }
        }
        return Ok(Ordering::Equal);
    }
    Ok(match (pre_a.is_empty(), pre_b.is_empty()) {
        (true, true) => Ordering::Equal,
        (false, true) => Ordering::Less,
        (true, false) => Ordering::Greater,
        (false, false) => Ordering::Equal,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn portable_semver() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../conformance/semver.json")).unwrap();
        assert_eq!(fixture["kind"], "featurevisor.semver");
        assert_eq!(fixture["version"], 1);
        let cases = fixture["cases"].as_array().unwrap();
        assert!(!cases.is_empty());
        let mut executed = 0;
        for case in cases {
            for reverse in [false, true] {
                let (a, b) = if reverse {
                    (&case["right"], &case["left"])
                } else {
                    (&case["left"], &case["right"])
                };
                let actual = compare_versions(a.as_str().unwrap(), b.as_str().unwrap());
                if case["order"].is_null() {
                    assert!(actual.is_err(), "{} reverse={reverse}", case["name"]);
                } else {
                    let order = case["order"].as_i64().unwrap();
                    let expected = (if reverse { -order } else { order }).cmp(&0);
                    assert_eq!(
                        actual.unwrap(),
                        expected,
                        "{} reverse={reverse}",
                        case["name"]
                    );
                }
            }
            executed += 1;
        }
        assert_eq!(executed, cases.len());
    }
}
