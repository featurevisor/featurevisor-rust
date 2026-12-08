use crate::compare_versions::compare_versions;
use crate::{
    DatafileContent, Diagnostic, DiagnosticHandler, Featurevisor, FeaturevisorChild, LogLevel,
    VariableValue,
};
use chrono::{DateTime, Datelike, FixedOffset, Timelike};
use regex::RegexBuilder;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::cmp::Ordering;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};

pub(super) trait CheckResolver {
    fn global_variable(&self, variable: &str) -> Result<Option<VariableValue>, String>;
    fn feature_variable(
        &self,
        feature: &str,
        variable: &str,
    ) -> Result<Option<VariableValue>, String>;
    fn feature_enabled(&self, feature: &str) -> Result<bool, String>;
    fn feature_variation(&self, feature: &str) -> Result<Option<String>, String>;
    fn segment_defined(&self, _segment: &str) -> bool {
        false
    }
    fn validate_segment(&self, segment: &str, _datafile: &DatafileContent) -> Result<(), String> {
        if self.segment_defined(segment) {
            Ok(())
        } else {
            Err(format!(
                "segment {segment:?} is missing from authored definitions"
            ))
        }
    }
    fn segment_matches(&self, segment: &str) -> Result<bool, String> {
        Err(format!(
            "segment {segment:?} is missing from authored definitions"
        ))
    }
}

#[derive(Clone, Default)]
pub(super) struct CheckDiagnosticCollector(Arc<Mutex<Vec<String>>>);

impl CheckDiagnosticCollector {
    pub fn handler(&self) -> DiagnosticHandler {
        let collector = self.clone();
        Arc::new(move |diagnostic: &Diagnostic| {
            if matches!(diagnostic.level, LogLevel::Error | LogLevel::Fatal) {
                collector
                    .0
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(format!("{}: {}", diagnostic.code, diagnostic.message));
            }
        })
    }
    fn clear(&self) {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }
    fn take(&self) -> Result<(), String> {
        let mut errors = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if errors.is_empty() {
            Ok(())
        } else {
            let message = errors.join("; ");
            errors.clear();
            Err(message)
        }
    }
}

enum NativeCheckTarget<'a> {
    Parent(&'a Featurevisor),
    Child(&'a FeaturevisorChild),
}
pub(super) struct NativeCheckResolver<'a> {
    target: NativeCheckTarget<'a>,
    diagnostics: CheckDiagnosticCollector,
    segment_evaluator: Option<&'a Featurevisor>,
    segment_context: Option<&'a crate::Context>,
}
impl<'a> NativeCheckResolver<'a> {
    pub fn parent(sdk: &'a Featurevisor, diagnostics: CheckDiagnosticCollector) -> Self {
        Self {
            target: NativeCheckTarget::Parent(sdk),
            diagnostics,
            segment_evaluator: None,
            segment_context: None,
        }
    }
    pub fn child(child: &'a FeaturevisorChild, diagnostics: CheckDiagnosticCollector) -> Self {
        Self {
            target: NativeCheckTarget::Child(child),
            diagnostics,
            segment_evaluator: None,
            segment_context: None,
        }
    }
    pub fn with_segments(
        mut self,
        evaluator: &'a Featurevisor,
        context: &'a crate::Context,
    ) -> Self {
        self.segment_evaluator = Some(evaluator);
        self.segment_context = Some(context);
        self
    }
}
impl CheckResolver for NativeCheckResolver<'_> {
    fn global_variable(&self, variable: &str) -> Result<Option<VariableValue>, String> {
        self.diagnostics.clear();
        let value = match self.target {
            NativeCheckTarget::Parent(sdk) => sdk.get_global_variable(variable, None, None),
            NativeCheckTarget::Child(child) => child.get_global_variable(variable, None, None),
        };
        self.diagnostics.take()?;
        Ok(value)
    }
    fn feature_variable(
        &self,
        feature: &str,
        variable: &str,
    ) -> Result<Option<VariableValue>, String> {
        self.diagnostics.clear();
        let value = match self.target {
            NativeCheckTarget::Parent(sdk) => sdk.get_variable(feature, variable, None, None),
            NativeCheckTarget::Child(child) => child.get_variable(feature, variable, None, None),
        };
        self.diagnostics.take()?;
        Ok(value)
    }
    fn feature_enabled(&self, feature: &str) -> Result<bool, String> {
        self.diagnostics.clear();
        let value = catch_unwind(AssertUnwindSafe(|| match self.target {
            NativeCheckTarget::Parent(sdk) => sdk.is_enabled(feature, None),
            NativeCheckTarget::Child(child) => child.is_enabled(feature, None),
        }))
        .map_err(panic_message)?;
        self.diagnostics.take()?;
        Ok(value)
    }
    fn feature_variation(&self, feature: &str) -> Result<Option<String>, String> {
        self.diagnostics.clear();
        let value = catch_unwind(AssertUnwindSafe(|| match self.target {
            NativeCheckTarget::Parent(sdk) => sdk.get_variation(feature, None, None),
            NativeCheckTarget::Child(child) => child.get_variation(feature, None, None),
        }))
        .map_err(panic_message)?;
        self.diagnostics.take()?;
        Ok(value)
    }
    fn segment_defined(&self, segment: &str) -> bool {
        self.segment_evaluator.is_some_and(|evaluator| {
            evaluator
                .live_state()
                .data
                .datafile
                .segments
                .contains_key(segment)
        })
    }
    fn validate_segment(&self, segment: &str, datafile: &DatafileContent) -> Result<(), String> {
        let fallback = self.segment_evaluator.map(|e| e.live_state());
        validate_segment_dependencies(
            segment,
            datafile,
            fallback
                .as_ref()
                .map(|s| &s.data.datafile.segments)
                .unwrap_or(&datafile.segments),
        )
    }
    fn segment_matches(&self, segment: &str) -> Result<bool, String> {
        let evaluator = self
            .segment_evaluator
            .ok_or_else(|| format!("segment {segment:?} is missing from authored definitions"))?;
        let state = evaluator.live_state();
        let context = self.segment_context.cloned().unwrap_or_default();
        self.diagnostics.clear();
        let result = match self.target {
            NativeCheckTarget::Parent(sdk) => {
                sdk.segment_matches(segment, &state.data.datafile.segments, &context, None)
            }
            NativeCheckTarget::Child(child) => {
                child.segment_matches(segment, &state.data.datafile.segments, &context)
            }
        };
        self.diagnostics.take()?;
        result
    }
}

fn panic_message(panic: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = panic.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = panic.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic".to_string()
    }
}

#[derive(Clone, Debug, PartialEq)]
enum ResolvedValue {
    Missing,
    Value(JsonValue),
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EvaluatedCheck {
    pub path: Vec<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub reference: JsonValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub property: Option<String>,
    pub operator: String,
    pub expected: JsonValue,
    pub actual: JsonValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_missing: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_missing: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compare_to: Option<JsonValue>,
}

#[derive(Clone, Debug)]
pub(super) struct CheckFailure {
    pub message: String,
    pub expected: JsonValue,
    pub actual: JsonValue,
    pub check_index: Option<usize>,
    pub check_key: Option<String>,
    pub check_description: Option<String>,
    pub evaluated: Vec<EvaluatedCheck>,
}

#[cfg(test)]
pub(super) fn evaluate_assertion_checks(
    assertion: &JsonValue,
    owner_variable: Option<&str>,
    resolver: &dyn CheckResolver,
    datafile: &DatafileContent,
    prefix: &str,
) -> Vec<String> {
    let outcome =
        evaluate_assertion_checks_detailed(assertion, owner_variable, resolver, datafile, prefix);
    let _had_error = outcome.had_error;
    outcome.failures
}

pub(super) struct CheckAssertionOutcome {
    pub failures: Vec<String>,
    pub report_failures: Vec<CheckFailure>,
    pub had_error: bool,
}

pub(super) fn preflight_assertion_checks(
    assertion: &JsonValue,
    owner_variable: Option<&str>,
    resolver: &dyn CheckResolver,
    datafile: &DatafileContent,
    prefix: &str,
) -> CheckAssertionOutcome {
    let Some(raw_checks) = assertion.get("checks") else {
        return CheckAssertionOutcome {
            failures: Vec::new(),
            report_failures: Vec::new(),
            had_error: false,
        };
    };
    let Some(checks) = raw_checks.as_array() else {
        return CheckAssertionOutcome {
            failures: vec![format!("{prefix}checks: expected a nonempty array")],
            report_failures: vec![validation_failure(
                format!("{prefix}checks: expected a nonempty array"),
                raw_checks.clone(),
                None,
            )],
            had_error: true,
        };
    };
    if checks.is_empty() {
        return CheckAssertionOutcome {
            failures: vec![format!("{prefix}checks: expected a nonempty array")],
            report_failures: vec![validation_failure(
                format!("{prefix}checks: expected a nonempty array"),
                raw_checks.clone(),
                None,
            )],
            had_error: true,
        };
    }
    if let Err(error) = validate_sibling_keys(checks, &format!("{prefix}checks")) {
        return CheckAssertionOutcome {
            failures: vec![error.clone()],
            report_failures: vec![validation_failure(error, raw_checks.clone(), None)],
            had_error: true,
        };
    }
    for (index, check) in checks.iter().enumerate() {
        if let Err(error) =
            validate_check_shape(check, owner_variable, &format!("{prefix}checks[{index}]"))
        {
            return CheckAssertionOutcome {
                failures: vec![error.clone()],
                report_failures: vec![validation_failure(error, check.clone(), Some(index))],
                had_error: true,
            };
        }
    }
    for (index, check) in checks.iter().enumerate() {
        if let Err(error) = validate_check_references(
            check,
            owner_variable,
            resolver,
            datafile,
            &format!("{prefix}checks[{index}]"),
        ) {
            return CheckAssertionOutcome {
                failures: vec![error.clone()],
                report_failures: vec![validation_failure(error, check.clone(), Some(index))],
                had_error: true,
            };
        }
    }
    CheckAssertionOutcome {
        failures: Vec::new(),
        report_failures: Vec::new(),
        had_error: false,
    }
}

pub(super) fn evaluate_assertion_checks_detailed(
    assertion: &JsonValue,
    owner_variable: Option<&str>,
    resolver: &dyn CheckResolver,
    datafile: &DatafileContent,
    prefix: &str,
) -> CheckAssertionOutcome {
    let preflight =
        preflight_assertion_checks(assertion, owner_variable, resolver, datafile, prefix);
    if preflight.had_error {
        return preflight;
    }
    let Some(checks) = assertion.get("checks").and_then(JsonValue::as_array) else {
        return preflight;
    };
    let mut failures = Vec::new();
    let mut report_failures = Vec::new();
    let mut had_error = false;
    for (index, check) in checks.iter().enumerate() {
        let path = format!("{prefix}checks[{index}]");
        let mut evaluated = Vec::new();
        match evaluate_check(
            check,
            owner_variable,
            resolver,
            datafile,
            &path,
            &[JsonValue::from(index)],
            &mut evaluated,
        ) {
            Ok((true, _)) => {}
            Ok((false, failure)) => {
                let message = with_check_metadata(check, failure);
                failures.push(message.clone());
                report_failures.push(check_failure(
                    check,
                    index,
                    message,
                    JsonValue::Bool(true),
                    JsonValue::Bool(false),
                    evaluated,
                ));
            }
            Err(error) => {
                let message = with_check_metadata(check, error);
                failures.push(message.clone());
                report_failures.push(check_failure(
                    check,
                    index,
                    message.clone(),
                    JsonValue::String("successful comparison".to_string()),
                    JsonValue::String(message),
                    evaluated,
                ));
                had_error = true;
            }
        }
    }
    CheckAssertionOutcome {
        failures,
        report_failures,
        had_error,
    }
}

fn validate_check_references(
    check: &JsonValue,
    owner_variable: Option<&str>,
    resolver: &dyn CheckResolver,
    datafile: &DatafileContent,
    path: &str,
) -> Result<(), String> {
    let object = check.as_object().expect("check shape was validated");
    for group in ["and", "or", "not"] {
        if let Some(children) = object.get(group).and_then(JsonValue::as_array) {
            for (index, child) in children.iter().enumerate() {
                validate_check_references(
                    child,
                    owner_variable,
                    resolver,
                    datafile,
                    &format!("{path}.{group}[{index}]"),
                )?;
            }
            return Ok(());
        }
    }
    if let Some(segment) = object.get("segment").and_then(JsonValue::as_str) {
        resolver
            .validate_segment(segment, datafile)
            .map_err(|error| format!("{path}: {error}"))?;
        return Ok(());
    }
    if object.contains_key("enabled") || object.contains_key("variation") {
        let feature = object["feature"]
            .as_str()
            .expect("feature shape was validated");
        if !datafile.features.contains_key(feature) {
            return Err(format!(
                "{path}: feature {feature:?} is absent from the selected datafile"
            ));
        }
        return Ok(());
    }
    validate_reference_membership(check, owner_variable, datafile)
        .map_err(|error| format!("{path}: {error}"))?;
    if let Some(compare_to) = object.get("compareTo") {
        validate_reference_membership(compare_to, owner_variable, datafile)
            .map_err(|error| format!("{path}.compareTo: {error}"))?;
    }
    Ok(())
}

pub(super) fn validate_segment_dependencies(
    key: &str,
    datafile: &DatafileContent,
    segments: &std::collections::HashMap<String, crate::Segment>,
) -> Result<(), String> {
    // Membership is checked across the complete graph before any getter runs.
    let mut pending = vec![serde_json::json!({"segment":key})];
    let mut seen = std::collections::HashSet::new();
    fn leaves(value: &JsonValue, pending: &mut Vec<JsonValue>, features: bool) {
        match value {
            JsonValue::String(key) if key != "*" => {
                if matches!(key.trim_start().chars().next(), Some('{' | '[' | '"')) {
                    if let Ok(value) = serde_json::from_str::<JsonValue>(key) {
                        leaves(&value, pending, features);
                    }
                } else {
                    pending.push(if features {
                        serde_json::json!({"feature":key})
                    } else {
                        serde_json::json!({"segment":key})
                    });
                }
            }
            JsonValue::Array(values) => {
                for value in values {
                    leaves(value, pending, features);
                }
            }
            JsonValue::Object(object) => {
                if object.contains_key("variable") || object.contains_key("feature") {
                    pending.push(value.clone());
                } else if !object.contains_key("attribute") {
                    for group in ["and", "or", "not"] {
                        if let Some(value) = object.get(group) {
                            leaves(value, pending, features);
                        }
                    }
                }
                // What a comparison reads on its other side, as Core's getComparisonReads finds it.
                if let Some(from) = object
                    .get("valueFrom")
                    .filter(|from| from.get("variable").is_some())
                {
                    pending.push(from.clone());
                }
            }
            _ => {}
        }
    }
    fn selectors(value: &JsonValue, pending: &mut Vec<JsonValue>) {
        for name in ["conditions", "segments", "requiredFeatures"] {
            if let Some(value) = value.get(name) {
                leaves(value, pending, name == "requiredFeatures");
            }
        }
    }
    while let Some(reference) = pending.pop() {
        let segment = reference.get("segment").and_then(JsonValue::as_str);
        let feature = reference.get("feature").and_then(JsonValue::as_str);
        let variable = reference.get("variable").and_then(JsonValue::as_str);
        if !seen.insert((
            segment.map(str::to_string),
            feature.map(str::to_string),
            variable.map(str::to_string),
        )) {
            continue;
        }
        if let Some(key) = segment {
            let segment = segments.get(key).or_else(|| datafile.segments.get(key)).ok_or_else(|| format!("segment {key:?} is missing from authored definitions and selected datafile"))?;
            leaves(&segment.conditions, &mut pending, false);
        } else if let Some(key) = feature {
            let feature = datafile
                .features
                .get(key)
                .ok_or_else(|| format!("feature {key:?} is absent from the selected datafile"))?;
            if let Some(variable) = variable {
                if !feature
                    .variables_schema
                    .as_ref()
                    .is_some_and(|s| s.contains_key(variable))
                {
                    return Err(format!("feature variable {key:?}.{variable:?} is absent from the selected datafile"));
                }
            }
            let value = serde_json::to_value(feature).expect("feature");
            selectors(&value, &mut pending);
            for name in ["force", "traffic", "variations"] {
                for entry in value[name].as_array().into_iter().flatten() {
                    selectors(entry, &mut pending);
                    if let Some(variable) = variable {
                        for entry in entry["variableOverrides"][variable]
                            .as_array()
                            .into_iter()
                            .flatten()
                        {
                            selectors(entry, &mut pending);
                        }
                    }
                }
            }
        } else if let Some(key) = variable {
            let variable = datafile.variables.get(key).ok_or_else(|| {
                format!("global variable {key:?} is absent from the selected datafile")
            })?;
            let value = serde_json::to_value(variable).expect("variable");
            selectors(&value, &mut pending);
            for name in ["overrides", "overrideProgram"] {
                for entry in value[name].as_array().into_iter().flatten() {
                    selectors(entry, &mut pending);
                }
            }
            if let Some(key) = value["compose"].as_str() {
                pending.push(serde_json::json!({"variable":key}));
            } else {
                pending.extend(value["compose"].as_array().into_iter().flatten().cloned());
            }
        }
    }
    Ok(())
}

fn validate_reference_membership(
    reference: &JsonValue,
    owner_variable: Option<&str>,
    datafile: &DatafileContent,
) -> Result<(), String> {
    let object = reference
        .as_object()
        .expect("reference shape was validated");
    let feature = object.get("feature").and_then(JsonValue::as_str);
    let variable = object
        .get("variable")
        .and_then(JsonValue::as_str)
        .or(owner_variable)
        .expect("variable shape was validated");
    if let Some(feature_key) = feature {
        let feature = datafile.features.get(feature_key).ok_or_else(|| {
            format!("feature {feature_key:?} is absent from the selected datafile")
        })?;
        if !feature
            .variables_schema
            .as_ref()
            .is_some_and(|variables| variables.contains_key(variable))
        {
            return Err(format!(
                "feature variable {feature_key:?}.{variable:?} is absent from the selected datafile"
            ));
        }
    } else if !datafile.variables.contains_key(variable) {
        return Err(format!(
            "global variable {variable:?} is absent from the selected datafile"
        ));
    }
    Ok(())
}

fn validation_failure(
    message: String,
    actual: JsonValue,
    check_index: Option<usize>,
) -> CheckFailure {
    CheckFailure {
        message,
        expected: JsonValue::String("valid checks".to_string()),
        actual,
        check_index,
        check_key: None,
        check_description: None,
        evaluated: Vec::new(),
    }
}

fn check_failure(
    check: &JsonValue,
    check_index: usize,
    message: String,
    expected: JsonValue,
    actual: JsonValue,
    evaluated: Vec<EvaluatedCheck>,
) -> CheckFailure {
    CheckFailure {
        message,
        expected,
        actual,
        check_index: Some(check_index),
        check_key: check
            .get("key")
            .and_then(JsonValue::as_str)
            .map(str::to_string),
        check_description: check
            .get("description")
            .and_then(JsonValue::as_str)
            .map(str::to_string),
        evaluated,
    }
}

fn validate_sibling_keys(checks: &[JsonValue], path: &str) -> Result<(), String> {
    let mut keys = std::collections::HashSet::new();
    for (index, check) in checks.iter().enumerate() {
        let Some(object) = check.as_object() else {
            continue;
        };
        if let Some(key) = object.get("key").and_then(JsonValue::as_str) {
            if !keys.insert(key) {
                return Err(format!(
                    "{path}[{index}].key: duplicate sibling check key {key:?}"
                ));
            }
        }
        for group in ["and", "or", "not"] {
            if let Some(children) = object.get(group).and_then(JsonValue::as_array) {
                validate_sibling_keys(children, &format!("{path}[{index}].{group}"))?;
            }
        }
    }
    Ok(())
}

fn validate_metadata(
    object: &serde_json::Map<String, JsonValue>,
    path: &str,
) -> Result<(), String> {
    if object.contains_key("key")
        && object
            .get("key")
            .and_then(JsonValue::as_str)
            .filter(|value| !value.is_empty())
            .is_none()
    {
        return Err(format!("{path}.key: expected a nonempty string"));
    }
    if object.contains_key("description") && !object["description"].is_string() {
        return Err(format!("{path}.description: expected a string"));
    }
    Ok(())
}

fn with_check_metadata(check: &JsonValue, failure: String) -> String {
    let Some(object) = check.as_object() else {
        return failure;
    };
    let mut metadata = Vec::new();
    if let Some(key) = object.get("key").and_then(JsonValue::as_str) {
        metadata.push(format!("key={key:?}"));
    }
    if let Some(description) = object.get("description").and_then(JsonValue::as_str) {
        metadata.push(format!("description={description:?}"));
    }
    if metadata.is_empty() {
        failure
    } else {
        format!("{}: {failure}", metadata.join(" "))
    }
}

fn validate_check_shape(
    check: &JsonValue,
    owner_variable: Option<&str>,
    path: &str,
) -> Result<(), String> {
    let object = check
        .as_object()
        .ok_or_else(|| format!("{path}: check must be an object"))?;
    validate_metadata(object, path)?;
    let groups = ["and", "or", "not"]
        .into_iter()
        .filter(|key| object.contains_key(*key))
        .collect::<Vec<_>>();
    if !groups.is_empty() {
        if groups.len() != 1
            || object
                .keys()
                .any(|key| ![groups[0], "key", "description"].contains(&key.as_str()))
        {
            return Err(format!(
                "{path}: group must contain exactly one of and, or, or not"
            ));
        }
        let group = groups[0];
        let children = object[group]
            .as_array()
            .filter(|items| !items.is_empty())
            .ok_or_else(|| format!("{path}.{group}: expected a nonempty array"))?;
        validate_sibling_keys(children, &format!("{path}.{group}"))?;
        for (index, child) in children.iter().enumerate() {
            validate_check_shape(child, owner_variable, &format!("{path}.{group}[{index}]"))?;
        }
        return Ok(());
    }
    if object.contains_key("segment") || object.contains_key("matches") {
        return validate_segment_check_shape(object, path);
    }
    if object.contains_key("enabled") || object.contains_key("variation") {
        return validate_feature_check_shape(object, path);
    }
    if object.contains_key("feature")
        && !object.contains_key("variable")
        && !object.contains_key("operator")
    {
        return Err(format!(
            "{path}: feature check requires enabled or variation"
        ));
    }
    let allowed = [
        "variable",
        "feature",
        "path",
        "operator",
        "value",
        "compareTo",
        "regexFlags",
        "key",
        "description",
    ];
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("{path}: unknown property {key:?}"));
    }
    let operator = object
        .get("operator")
        .and_then(JsonValue::as_str)
        .filter(|value| known_operator(value))
        .ok_or_else(|| {
            format!(
                "{path}: unknown operator {}",
                object.get("operator").unwrap_or(&JsonValue::Null)
            )
        })?;
    validate_reference_shape(check, false, owner_variable)
        .map_err(|error| format!("{path}: {error}"))?;
    let has_value = object.contains_key("value");
    let has_compare = object.contains_key("compareTo");
    let value_less = matches!(
        operator,
        "exists" | "notExists" | "isNull" | "notNull" | "empty" | "notEmpty"
    );
    if value_less && (has_value || has_compare) {
        return Err(format!(
            "{path}: {operator} accepts neither value nor compareTo"
        ));
    }
    if !value_less && has_value == has_compare {
        return Err(format!(
            "{path}: exactly one of value or compareTo is required"
        ));
    }
    if has_compare {
        let reference = object
            .get("compareTo")
            .filter(|value| value.is_object())
            .ok_or_else(|| format!("{path}.compareTo: reference must be an object"))?;
        validate_reference_shape(reference, true, owner_variable)
            .map_err(|error| format!("{path}.compareTo: {error}"))?;
    } else if has_value {
        validate_literal(
            operator,
            object.get("value").unwrap_or(&JsonValue::Null),
            object.get("regexFlags").and_then(JsonValue::as_str),
        )
        .map_err(|error| format!("{path}: {error}"))?;
    }
    if let Some(flags) = object.get("regexFlags") {
        if !matches!(operator, "matches" | "notMatches") {
            return Err(format!(
                "{path}: regexFlags are only allowed with regex operators"
            ));
        }
        let flags = flags
            .as_str()
            .ok_or_else(|| format!("{path}: regexFlags must be a string"))?;
        let mut seen = Vec::new();
        for flag in flags.chars() {
            if !"gims".contains(flag) || seen.contains(&flag) {
                return Err(format!("{path}: invalid or duplicate regex flag {flag:?}"));
            }
            seen.push(flag);
        }
    }
    Ok(())
}

fn validate_segment_check_shape(
    object: &serde_json::Map<String, JsonValue>,
    path: &str,
) -> Result<(), String> {
    let allowed = ["segment", "matches", "key", "description"];
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!(
            "{path}: segment check has unexpected property {key:?}"
        ));
    }
    if object
        .get("segment")
        .and_then(JsonValue::as_str)
        .filter(|segment| !segment.is_empty())
        .is_none()
    {
        return Err(format!("{path}: segment must be a nonempty string"));
    }
    if !object.get("matches").is_some_and(JsonValue::is_boolean) {
        return Err(format!("{path}: matches must be a boolean"));
    }
    Ok(())
}

fn validate_feature_check_shape(
    object: &serde_json::Map<String, JsonValue>,
    path: &str,
) -> Result<(), String> {
    let allowed = ["feature", "enabled", "variation", "key", "description"];
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!(
            "{path}: feature check has unexpected property {key:?}"
        ));
    }
    if object
        .get("feature")
        .and_then(JsonValue::as_str)
        .filter(|feature| !feature.is_empty())
        .is_none()
    {
        return Err(format!("{path}: feature must be a nonempty string"));
    }
    if !object.contains_key("enabled") && !object.contains_key("variation") {
        return Err(format!(
            "{path}: feature check requires enabled or variation"
        ));
    }
    if object.contains_key("enabled") && !object["enabled"].is_boolean() {
        return Err(format!("{path}: enabled must be a boolean"));
    }
    if object.contains_key("variation")
        && !object["variation"].is_string()
        && !object["variation"].is_null()
    {
        return Err(format!("{path}: variation must be a string or null"));
    }
    Ok(())
}

fn validate_reference_shape(
    reference: &JsonValue,
    nested: bool,
    owner_variable: Option<&str>,
) -> Result<(), String> {
    let object = reference
        .as_object()
        .ok_or_else(|| "reference must be an object".to_string())?;
    let leaf_allowed = [
        "variable",
        "feature",
        "path",
        "operator",
        "value",
        "compareTo",
        "regexFlags",
        "key",
        "description",
    ];
    let nested_allowed = ["variable", "feature", "path"];
    let allowed = if nested {
        &nested_allowed[..]
    } else {
        &leaf_allowed[..]
    };
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("unknown reference property {key:?}"));
    }
    if let Some(feature) = object.get("feature") {
        if feature.as_str().filter(|value| !value.is_empty()).is_none() {
            return Err("feature must be a nonempty string".to_string());
        }
        if object
            .get("variable")
            .and_then(JsonValue::as_str)
            .filter(|value| !value.is_empty())
            .is_none()
        {
            return Err("variable is required for a feature reference".to_string());
        }
    }
    if object.contains_key("variable")
        && object
            .get("variable")
            .and_then(JsonValue::as_str)
            .filter(|value| !value.is_empty())
            .is_none()
    {
        return Err("variable must be a nonempty string".to_string());
    }
    if !object.contains_key("variable")
        && (owner_variable.is_none() || object.contains_key("feature"))
    {
        return Err(
            "an explicit variable is required in a scenario or feature reference".to_string(),
        );
    }
    parse_path(object.get("path"))?;
    Ok(())
}

fn validate_literal(
    operator: &str,
    value: &JsonValue,
    regex_flags: Option<&str>,
) -> Result<(), String> {
    match operator {
        "greaterThan" | "greaterThanOrEquals" | "lessThan" | "lessThanOrEquals" => {
            if !value.is_number() {
                return Err("numeric comparison requires a finite number".to_string());
            }
        }
        "contains"
        | "notContains"
        | "startsWith"
        | "endsWith"
        | "semverEquals"
        | "semverNotEquals"
        | "semverGreaterThan"
        | "semverGreaterThanOrEquals"
        | "semverLessThan"
        | "semverLessThanOrEquals" => {
            if !value.is_string() {
                return Err("string comparison requires a string".to_string());
            }
        }
        "matches" | "notMatches" => {
            let pattern = value
                .as_str()
                .ok_or_else(|| "string comparison requires a string".to_string())?;
            portable_regex(pattern, regex_flags.unwrap_or(""))?;
        }
        "before" | "after" => {
            let value = value.as_str().ok_or_else(|| {
                "date comparison requires a timestamp string with a timezone".to_string()
            })?;
            parse_portable_date(value)?;
        }
        "in" | "notIn" | "includesAny" | "notIncludesAny" => {
            if !value
                .as_array()
                .is_some_and(|items| items.iter().all(primitive))
            {
                return Err(
                    "membership comparison requires an array of primitive values".to_string(),
                );
            }
        }
        _ if !primitive(value) => {
            return Err("comparison requires a primitive value".to_string());
        }
        _ => {}
    }
    Ok(())
}

fn portable_regex(pattern: &str, flags: &str) -> Result<regex::Regex, String> {
    let unsupported_reference = regex::Regex::new(r"\\(?:[1-9]|k<|k'|g<|g')").unwrap();
    let unsupported_possessive = regex::Regex::new(r"(?:[?*+]|\{\d+(?:,\d*)?\})\+").unwrap();
    if pattern.contains("(?")
        || unsupported_reference.is_match(pattern)
        || unsupported_possessive.is_match(pattern)
    {
        return Err("unsupported portable regular expression".to_string());
    }
    let mut builder = RegexBuilder::new(pattern);
    for flag in flags.chars() {
        match flag {
            'g' => {}
            'i' => {
                builder.case_insensitive(true);
            }
            'm' => {
                builder.multi_line(true);
            }
            's' => {
                builder.dot_matches_new_line(true);
            }
            _ => return Err(format!("unsupported regex flag {flag:?}")),
        }
    }
    builder
        .build()
        .map_err(|error| format!("invalid regular expression: {error}"))
}

fn parse_portable_date(value: &str) -> Result<DateTime<FixedOffset>, String> {
    let pattern = regex::Regex::new(
        r"^([0-9]{4})-([0-9]{2})-([0-9]{2})T([0-9]{2}):([0-9]{2}):([0-9]{2})(?:\.[0-9]{1,9})?(Z|([+-])([0-9]{2}):([0-9]{2}))$",
    )
    .unwrap();
    let captures = pattern
        .captures(value)
        .ok_or_else(|| "date comparison requires a portable timestamp".to_string())?;
    let year = captures[1].parse::<i32>().unwrap_or_default();
    if !(1..=9999).contains(&year) {
        return Err("date comparison year is out of range".to_string());
    }
    let hour = captures[4].parse::<u32>().unwrap_or(u32::MAX);
    let minute = captures[5].parse::<u32>().unwrap_or(u32::MAX);
    let second = captures[6].parse::<u32>().unwrap_or(u32::MAX);
    if hour > 23 || minute > 59 || second > 59 {
        return Err("date comparison time is out of range".to_string());
    }
    if &captures[7] != "Z" {
        let hours = captures[9].parse::<u32>().unwrap_or(u32::MAX);
        let minutes = captures[10].parse::<u32>().unwrap_or(u32::MAX);
        if hours > 14 || minutes > 59 || (hours == 14 && minutes != 0) {
            return Err("date comparison timezone offset is out of range".to_string());
        }
    }
    let parsed = DateTime::parse_from_rfc3339(value)
        .map_err(|_| "date comparison requires a real Gregorian timestamp".to_string())?;
    let utc_year = parsed.to_utc().year();
    if !(1..=9999).contains(&utc_year) {
        return Err("date comparison UTC instant is out of range".to_string());
    }
    Ok(parsed
        .with_nanosecond((parsed.nanosecond() / 1_000_000) * 1_000_000)
        .unwrap())
}

fn known_operator(operator: &str) -> bool {
    matches!(
        operator,
        "equals"
            | "notEquals"
            | "before"
            | "after"
            | "in"
            | "notIn"
            | "contains"
            | "notContains"
            | "startsWith"
            | "endsWith"
            | "greaterThan"
            | "greaterThanOrEquals"
            | "lessThan"
            | "lessThanOrEquals"
            | "semverEquals"
            | "semverNotEquals"
            | "semverGreaterThan"
            | "semverGreaterThanOrEquals"
            | "semverLessThan"
            | "semverLessThanOrEquals"
            | "matches"
            | "notMatches"
            | "exists"
            | "notExists"
            | "includes"
            | "notIncludes"
            | "includesAny"
            | "notIncludesAny"
            | "isNull"
            | "notNull"
            | "empty"
            | "notEmpty"
    )
}

fn evaluate_check(
    check: &JsonValue,
    owner_variable: Option<&str>,
    resolver: &dyn CheckResolver,
    datafile: &DatafileContent,
    check_path: &str,
    trace_path: &[JsonValue],
    evaluated: &mut Vec<EvaluatedCheck>,
) -> Result<(bool, String), String> {
    let object = check
        .as_object()
        .ok_or_else(|| format!("{check_path}: check must be an object"))?;
    let groups = ["and", "or", "not"]
        .into_iter()
        .filter(|key| object.contains_key(*key))
        .collect::<Vec<_>>();
    if !groups.is_empty() {
        if groups.len() != 1
            || object
                .keys()
                .any(|key| ![groups[0], "key", "description"].contains(&key.as_str()))
        {
            return Err(format!(
                "{check_path}: group must contain exactly one of and, or, or not"
            ));
        }
        let operator = groups[0];
        let children = object[operator]
            .as_array()
            .filter(|children| !children.is_empty())
            .ok_or_else(|| format!("{check_path}.{operator}: expected a nonempty array"))?;
        return match operator {
            "and" => {
                for (index, child) in children.iter().enumerate() {
                    let result = evaluate_check(
                        child,
                        owner_variable,
                        resolver,
                        datafile,
                        &format!("{check_path}.and[{index}]"),
                        &trace_child_path(trace_path, "and", index),
                        evaluated,
                    )
                    .map_err(|error| with_check_metadata(child, error))?;
                    if !result.0 {
                        return Ok((false, with_check_metadata(child, result.1)));
                    }
                }
                Ok((true, String::new()))
            }
            "or" => {
                let mut failures = Vec::new();
                for (index, child) in children.iter().enumerate() {
                    let (matched, failure) = evaluate_check(
                        child,
                        owner_variable,
                        resolver,
                        datafile,
                        &format!("{check_path}.or[{index}]"),
                        &trace_child_path(trace_path, "or", index),
                        evaluated,
                    )
                    .map_err(|error| with_check_metadata(child, error))?;
                    if matched {
                        return Ok((true, String::new()));
                    }
                    failures.push(with_check_metadata(child, failure));
                }
                Ok((
                    false,
                    format!(
                        "{check_path}: no OR branch matched ({})",
                        failures.join("; ")
                    ),
                ))
            }
            "not" => {
                for (index, child) in children.iter().enumerate() {
                    let (matched, _) = evaluate_check(
                        child,
                        owner_variable,
                        resolver,
                        datafile,
                        &format!("{check_path}.not[{index}]"),
                        &trace_child_path(trace_path, "not", index),
                        evaluated,
                    )
                    .map_err(|error| with_check_metadata(child, error))?;
                    if !matched {
                        return Ok((true, String::new()));
                    }
                }
                Ok((false, format!("{check_path}: NOT group matched")))
            }
            _ => unreachable!(),
        };
    }

    if object.contains_key("segment") || object.contains_key("matches") {
        return evaluate_segment_check(object, resolver, check_path, trace_path, evaluated);
    }

    if object.contains_key("enabled") || object.contains_key("variation") {
        return evaluate_feature_check(
            object, resolver, datafile, check_path, trace_path, evaluated,
        );
    }
    if object.contains_key("feature") && !object.contains_key("variable") {
        return Err(format!(
            "{check_path}: feature check requires enabled or variation"
        ));
    }

    let operator = object
        .get("operator")
        .and_then(JsonValue::as_str)
        .filter(|operator| !operator.is_empty())
        .ok_or_else(|| format!("{check_path}: leaf is missing operator"))?;
    let trace_index = evaluated.len();
    evaluated.push(EvaluatedCheck {
        path: trace_path.to_vec(),
        key: string_field(object, "key"),
        description: string_field(object, "description"),
        reference: report_reference(check, owner_variable),
        property: None,
        operator: operator.to_string(),
        expected: object.get("value").cloned().unwrap_or_else(undefined_value),
        actual: JsonValue::String("<unresolved>".to_string()),
        actual_missing: Some(false),
        expected_missing: Some(false),
        compare_to: object
            .get("compareTo")
            .map(|reference| report_reference(reference, owner_variable)),
    });
    let left_reference = reference_label(check, owner_variable);
    let left = resolve_reference(check, owner_variable, resolver, datafile)
        .map_err(|error| format!("{check_path} left {left_reference}: {error}"))?;
    evaluated[trace_index].actual = report_resolved_value(&left);
    evaluated[trace_index].actual_missing = Some(matches!(left, ResolvedValue::Missing));
    let has_value = object.contains_key("value");
    let has_compare_to = object.contains_key("compareTo");
    let value_less = matches!(
        operator,
        "exists" | "notExists" | "isNull" | "notNull" | "empty" | "notEmpty"
    );
    if value_less && (has_value || has_compare_to) {
        return Err(format!(
            "{check_path}: {operator} accepts neither value nor compareTo"
        ));
    }
    if !value_less && has_value == has_compare_to {
        return Err(format!(
            "{check_path}: exactly one of value or compareTo is required"
        ));
    }
    let (right, right_reference) = if has_compare_to {
        let reference = object
            .get("compareTo")
            .filter(|value| value.is_object())
            .ok_or_else(|| format!("{check_path}.compareTo: reference must be an object"))?;
        let label = reference_label(reference, owner_variable);
        let value = resolve_reference(reference, owner_variable, resolver, datafile)
            .map_err(|error| format!("{check_path} right {label}: {error}"))?;
        (value, label)
    } else {
        (
            ResolvedValue::Value(object.get("value").cloned().unwrap_or(JsonValue::Null)),
            "literal".to_string(),
        )
    };
    if has_value || has_compare_to {
        evaluated[trace_index].expected = report_resolved_value(&right);
        evaluated[trace_index].expected_missing = Some(matches!(right, ResolvedValue::Missing));
    }
    let matched = match_values(
        &left,
        operator,
        &right,
        object.get("regexFlags").and_then(JsonValue::as_str),
    )
    .map_err(|error| {
        format!(
            "{check_path}: {left_reference} against {right_reference} failed: {error} (left={}, right={})",
            display_value(&left),
            display_value(&right)
        )
    })?;
    if matched {
        Ok((true, String::new()))
    } else {
        Ok((
            false,
            format!(
                "{check_path}: {left_reference} {operator} {right_reference} did not match (left={}, right={})",
                display_value(&left),
                display_value(&right)
            ),
        ))
    }
}

fn evaluate_segment_check(
    object: &serde_json::Map<String, JsonValue>,
    resolver: &dyn CheckResolver,
    check_path: &str,
    trace_path: &[JsonValue],
    evaluated: &mut Vec<EvaluatedCheck>,
) -> Result<(bool, String), String> {
    let segment = object
        .get("segment")
        .and_then(JsonValue::as_str)
        .filter(|segment| !segment.is_empty())
        .ok_or_else(|| format!("{check_path}: segment must be a nonempty string"))?;
    let expected = object
        .get("matches")
        .and_then(JsonValue::as_bool)
        .ok_or_else(|| format!("{check_path}: matches must be a boolean"))?;
    let actual = resolver.segment_matches(segment)?;
    evaluated.push(EvaluatedCheck {
        path: trace_path.to_vec(),
        key: string_field(object, "key"),
        description: string_field(object, "description"),
        reference: serde_json::json!({"segment": segment}),
        property: Some("matches".to_string()),
        operator: "equals".to_string(),
        expected: JsonValue::Bool(expected),
        actual: JsonValue::Bool(actual),
        actual_missing: None,
        expected_missing: None,
        compare_to: None,
    });
    if actual == expected {
        Ok((true, String::new()))
    } else {
        Ok((
            false,
            format!(
                "{check_path}: segment {segment:?} expected matches={expected}, actual matches={actual}"
            ),
        ))
    }
}

fn evaluate_feature_check(
    object: &serde_json::Map<String, JsonValue>,
    resolver: &dyn CheckResolver,
    datafile: &DatafileContent,
    check_path: &str,
    trace_path: &[JsonValue],
    evaluated: &mut Vec<EvaluatedCheck>,
) -> Result<(bool, String), String> {
    let feature = object
        .get("feature")
        .and_then(JsonValue::as_str)
        .filter(|feature| !feature.is_empty())
        .ok_or_else(|| format!("{check_path}: feature must be a nonempty string"))?;
    if !datafile.features.contains_key(feature) {
        return Err(format!(
            "{check_path}: feature {feature:?} is absent from the selected datafile"
        ));
    }
    let mut matched = true;
    let mut details = Vec::new();
    if let Some(expected) = object.get("enabled") {
        let expected = expected
            .as_bool()
            .ok_or_else(|| format!("{check_path}: enabled must be a boolean"))?;
        let trace_index = evaluated.len();
        evaluated.push(feature_trace(
            object,
            trace_path,
            feature,
            "enabled",
            JsonValue::Bool(expected),
        ));
        let actual = resolver.feature_enabled(feature).map_err(|error| {
            format!("{check_path}: feature {feature:?} enabled getter failed: {error}")
        })?;
        evaluated[trace_index].actual = JsonValue::Bool(actual);
        details.push(format!(
            "expected enabled={expected}, actual enabled={actual}"
        ));
        if actual != expected {
            matched = false;
        }
    }
    if let Some(expected) = object.get("variation") {
        let trace_index = evaluated.len();
        evaluated.push(feature_trace(
            object,
            trace_path,
            feature,
            "variation",
            expected.clone(),
        ));
        let actual = resolver.feature_variation(feature).map_err(|error| {
            format!("{check_path}: feature {feature:?} variation getter failed: {error}")
        })?;
        evaluated[trace_index].actual = actual
            .as_ref()
            .map(|value| JsonValue::String(value.clone()))
            .unwrap_or(JsonValue::Null);
        let variation_matches = match expected.as_str() {
            Some(expected) => actual.as_deref() == Some(expected),
            None if expected.is_null() => actual.is_none(),
            None => false,
        };
        details.push(format!(
            "expected variation={}, actual variation={}",
            expected,
            actual
                .as_ref()
                .map(|value| JsonValue::String(value.clone()).to_string())
                .unwrap_or_else(|| "null".to_string())
        ));
        if !variation_matches {
            matched = false;
        }
    }
    if matched {
        Ok((true, String::new()))
    } else {
        Ok((
            false,
            format!("{check_path}: feature {feature:?} {}", details.join("; ")),
        ))
    }
}

fn trace_child_path(path: &[JsonValue], group: &str, index: usize) -> Vec<JsonValue> {
    let mut child = path.to_vec();
    child.push(JsonValue::String(group.to_string()));
    child.push(JsonValue::from(index));
    child
}

fn string_field(object: &serde_json::Map<String, JsonValue>, key: &str) -> Option<String> {
    object
        .get(key)
        .and_then(JsonValue::as_str)
        .map(str::to_string)
}

fn undefined_value() -> JsonValue {
    serde_json::json!({"$type": "undefined"})
}

fn report_resolved_value(value: &ResolvedValue) -> JsonValue {
    match value {
        ResolvedValue::Missing => undefined_value(),
        ResolvedValue::Value(value) => value.clone(),
    }
}

fn report_reference(reference: &JsonValue, owner_variable: Option<&str>) -> JsonValue {
    let mut reported = serde_json::Map::new();
    if let Some(variable) = reference
        .get("variable")
        .and_then(JsonValue::as_str)
        .or(owner_variable)
    {
        reported.insert(
            "variable".to_string(),
            JsonValue::String(variable.to_string()),
        );
    }
    for key in ["feature", "path"] {
        if let Some(value) = reference.get(key) {
            reported.insert(key.to_string(), value.clone());
        }
    }
    JsonValue::Object(reported)
}

fn feature_trace(
    object: &serde_json::Map<String, JsonValue>,
    path: &[JsonValue],
    feature: &str,
    property: &str,
    expected: JsonValue,
) -> EvaluatedCheck {
    EvaluatedCheck {
        path: path.to_vec(),
        key: string_field(object, "key"),
        description: string_field(object, "description"),
        reference: serde_json::json!({"feature": feature}),
        property: Some(property.to_string()),
        operator: "equals".to_string(),
        expected,
        actual: JsonValue::String("<unresolved>".to_string()),
        actual_missing: None,
        expected_missing: None,
        compare_to: None,
    }
}

fn resolve_reference(
    reference: &JsonValue,
    owner_variable: Option<&str>,
    resolver: &dyn CheckResolver,
    datafile: &DatafileContent,
) -> Result<ResolvedValue, String> {
    let object = reference
        .as_object()
        .ok_or_else(|| "reference must be an object".to_string())?;
    let feature = object.get("feature").and_then(JsonValue::as_str);
    let variable = object
        .get("variable")
        .and_then(JsonValue::as_str)
        .filter(|value| !value.is_empty())
        .or(owner_variable)
        .ok_or_else(|| "variable is required".to_string())?;
    if feature.is_some() && object.get("variable").and_then(JsonValue::as_str).is_none() {
        return Err("variable is required for a feature reference".to_string());
    }
    let value = if let Some(feature_key) = feature {
        let feature = datafile.features.get(feature_key).ok_or_else(|| {
            format!("feature {feature_key:?} is absent from the selected datafile")
        })?;
        if !feature
            .variables_schema
            .as_ref()
            .is_some_and(|variables| variables.contains_key(variable))
        {
            return Err(format!(
                "feature variable {feature_key:?}.{variable:?} is absent from the selected datafile"
            ));
        }
        resolver.feature_variable(feature_key, variable)?
    } else {
        if !datafile.variables.contains_key(variable) {
            return Err(format!(
                "global variable {variable:?} is absent from the selected datafile"
            ));
        }
        resolver.global_variable(variable)?
    };
    let mut value = ResolvedValue::Value(
        value
            .map(|value| value.to_json())
            .unwrap_or(JsonValue::Null),
    );
    for part in parse_path(object.get("path"))? {
        value = match (value, part) {
            (ResolvedValue::Value(JsonValue::Object(object)), PathPart::Property(key)) => object
                .get(&key)
                .cloned()
                .map(ResolvedValue::Value)
                .unwrap_or(ResolvedValue::Missing),
            (ResolvedValue::Value(JsonValue::Array(array)), PathPart::Property(key)) => {
                if key == "length" {
                    ResolvedValue::Value(JsonValue::from(array.len()))
                } else if let Some(index) = canonical_index(&key) {
                    array
                        .get(index)
                        .cloned()
                        .map(ResolvedValue::Value)
                        .unwrap_or(ResolvedValue::Missing)
                } else {
                    ResolvedValue::Missing
                }
            }
            (ResolvedValue::Value(JsonValue::Array(array)), PathPart::Index(index)) => array
                .get(index)
                .cloned()
                .map(ResolvedValue::Value)
                .unwrap_or(ResolvedValue::Missing),
            _ => ResolvedValue::Missing,
        };
        if value == ResolvedValue::Missing {
            break;
        }
    }
    Ok(value)
}

enum PathPart {
    Property(String),
    Index(usize),
}

fn parse_path(raw: Option<&JsonValue>) -> Result<Vec<PathPart>, String> {
    let unsafe_key = |value: &str| matches!(value, "__proto__" | "prototype" | "constructor");
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    if let Some(path) = raw.as_str() {
        if path.is_empty() {
            return Err("path must not be empty".to_string());
        }
        return path
            .split('.')
            .map(|part| {
                if part.is_empty() || part.contains('*') || unsafe_key(part) {
                    Err(format!("path contains invalid component {part:?}"))
                } else if canonical_index_syntax(part) {
                    let index = part
                        .parse::<u64>()
                        .map_err(|_| "path index must be a safe integer".to_string())?;
                    if index > 9_007_199_254_740_991 {
                        Err("path index must be a safe integer".to_string())
                    } else {
                        Ok(PathPart::Index(index as usize))
                    }
                } else {
                    Ok(PathPart::Property(part.to_string()))
                }
            })
            .collect();
    }
    let values = raw
        .as_array()
        .ok_or_else(|| "path must be a string or array".to_string())?;
    values
        .iter()
        .map(|value| {
            if let Some(property) = value.as_str() {
                if property.contains('*') || unsafe_key(property) {
                    Err(format!("path contains invalid component {property:?}"))
                } else {
                    Ok(PathPart::Property(property.to_string()))
                }
            } else if let Some(index) = value.as_u64() {
                if index > 9_007_199_254_740_991 {
                    return Err(format!("path contains invalid array index {index}"));
                }
                usize::try_from(index)
                    .map(PathPart::Index)
                    .map_err(|_| format!("path contains invalid array index {index}"))
            } else {
                Err(format!("path contains unsupported component {value}"))
            }
        })
        .collect()
}

fn canonical_index(value: &str) -> Option<usize> {
    if !canonical_index_syntax(value) {
        return None;
    }
    value
        .parse::<u64>()
        .ok()
        .filter(|index| *index <= 9_007_199_254_740_991)
        .and_then(|index| usize::try_from(index).ok())
}

fn canonical_index_syntax(value: &str) -> bool {
    value == "0"
        || (!value.starts_with('0')
            && !value.is_empty()
            && value.chars().all(|character| character.is_ascii_digit()))
}

fn match_values(
    left: &ResolvedValue,
    operator: &str,
    right: &ResolvedValue,
    regex_flags: Option<&str>,
) -> Result<bool, String> {
    if operator == "exists" {
        return Ok(!matches!(left, ResolvedValue::Missing));
    }
    if operator == "notExists" {
        return Ok(matches!(left, ResolvedValue::Missing));
    }
    if operator == "isNull" {
        return Ok(matches!(left, ResolvedValue::Value(JsonValue::Null)));
    }
    if operator == "notNull" {
        return Ok(matches!(left, ResolvedValue::Value(value) if !value.is_null()));
    }
    if matches!(operator, "empty" | "notEmpty") {
        let is_empty = match left {
            ResolvedValue::Missing | ResolvedValue::Value(JsonValue::Null) => return Ok(false),
            ResolvedValue::Value(JsonValue::String(value)) => value.is_empty(),
            ResolvedValue::Value(JsonValue::Array(value)) => value.is_empty(),
            ResolvedValue::Value(JsonValue::Object(value)) => value.is_empty(),
            ResolvedValue::Value(_) => {
                return Err(format!(
                    "{operator} requires a string, array, or object operand"
                ));
            }
        };
        return Ok(if operator == "empty" {
            is_empty
        } else {
            !is_empty
        });
    }
    let (ResolvedValue::Value(left), ResolvedValue::Value(right)) = (left, right) else {
        return Ok(false);
    };
    match operator {
        "equals" => {
            if !primitive(left) || !primitive(right) {
                return Err("equals requires scalar operands".to_string());
            }
            Ok(scalar_equal(left, right))
        }
        "notEquals" => {
            if !primitive(left) || !primitive(right) {
                return Err("notEquals requires scalar operands".to_string());
            }
            Ok(!scalar_equal(left, right))
        }
        "in" | "notIn" => {
            if !string_number_or_null(left) {
                return Err(format!(
                    "{operator} requires a string, number, or null left operand"
                ));
            }
            let values = right
                .as_array()
                .ok_or_else(|| format!("{operator} requires an array right operand"))?;
            let found = values.iter().any(|value| scalar_equal(left, value));
            Ok(if operator == "in" { found } else { !found })
        }
        "includesAny" | "notIncludesAny" => {
            let actual = left
                .as_array()
                .ok_or_else(|| format!("{operator} requires an array left operand"))?;
            let candidates = right
                .as_array()
                .filter(|items| items.iter().all(primitive))
                .ok_or_else(|| format!("{operator} requires a primitive array right operand"))?;
            let found = candidates
                .iter()
                .any(|candidate| actual.iter().any(|item| scalar_equal(item, candidate)));
            Ok(if operator == "includesAny" {
                found
            } else {
                !found
            })
        }
        "includes" | "notIncludes" => {
            let values = left
                .as_array()
                .ok_or_else(|| format!("{operator} requires an array left operand"))?;
            if !primitive(right) {
                return Err(format!("{operator} requires a primitive right operand"));
            }
            let found = values.iter().any(|value| scalar_equal(value, right));
            Ok(if operator == "includes" {
                found
            } else {
                !found
            })
        }
        "greaterThan" | "greaterThanOrEquals" | "lessThan" | "lessThanOrEquals" => {
            let left = left
                .as_f64()
                .ok_or_else(|| format!("{operator} requires numeric operands"))?;
            let right = right
                .as_f64()
                .ok_or_else(|| format!("{operator} requires numeric operands"))?;
            Ok(match operator {
                "greaterThan" => left > right,
                "greaterThanOrEquals" => left >= right,
                "lessThan" => left < right,
                _ => left <= right,
            })
        }
        "before" | "after" => {
            let left = left
                .as_str()
                .ok_or_else(|| format!("{operator} requires RFC 3339 string operands"))?;
            let right = right
                .as_str()
                .ok_or_else(|| format!("{operator} requires RFC 3339 string operands"))?;
            let left = parse_portable_date(left)
                .map_err(|_| format!("{operator} requires valid portable dates"))?;
            let right = parse_portable_date(right)
                .map_err(|_| format!("{operator} requires valid portable dates"))?;
            Ok(if operator == "before" {
                left < right
            } else {
                left > right
            })
        }
        "contains"
        | "notContains"
        | "startsWith"
        | "endsWith"
        | "matches"
        | "notMatches"
        | "semverEquals"
        | "semverNotEquals"
        | "semverGreaterThan"
        | "semverGreaterThanOrEquals"
        | "semverLessThan"
        | "semverLessThanOrEquals" => {
            let left = left
                .as_str()
                .ok_or_else(|| format!("{operator} requires string operands"))?;
            let right = right
                .as_str()
                .ok_or_else(|| format!("{operator} requires string operands"))?;
            match operator {
                "contains" => Ok(left.contains(right)),
                "notContains" => Ok(!left.contains(right)),
                "startsWith" => Ok(left.starts_with(right)),
                "endsWith" => Ok(left.ends_with(right)),
                "matches" | "notMatches" => {
                    let matched = portable_regex(right, regex_flags.unwrap_or(""))?.is_match(left);
                    Ok(if operator == "matches" {
                        matched
                    } else {
                        !matched
                    })
                }
                _ => {
                    let comparison = compare_versions(left, right)?;
                    Ok(match operator {
                        "semverEquals" => comparison == Ordering::Equal,
                        "semverNotEquals" => comparison != Ordering::Equal,
                        "semverGreaterThan" => comparison == Ordering::Greater,
                        "semverGreaterThanOrEquals" => comparison != Ordering::Less,
                        "semverLessThan" => comparison == Ordering::Less,
                        _ => comparison != Ordering::Greater,
                    })
                }
            }
        }
        _ => Err(format!("unknown operator {operator:?}")),
    }
}

fn primitive(value: &JsonValue) -> bool {
    value.is_null() || value.is_boolean() || value.is_number() || value.is_string()
}
fn string_number_or_null(value: &JsonValue) -> bool {
    value.is_null() || value.is_number() || value.is_string()
}
fn scalar_equal(left: &JsonValue, right: &JsonValue) -> bool {
    if let (Some(left), Some(right)) = (left.as_f64(), right.as_f64()) {
        return left == right;
    }
    primitive(left) && primitive(right) && left == right
}
fn display_value(value: &ResolvedValue) -> String {
    match value {
        ResolvedValue::Missing => "<missing>".to_string(),
        ResolvedValue::Value(value) => value.to_string(),
    }
}

fn reference_label(reference: &JsonValue, owner_variable: Option<&str>) -> String {
    let variable = reference
        .get("variable")
        .and_then(JsonValue::as_str)
        .or(owner_variable)
        .unwrap_or("<missing variable>");
    let mut label = reference
        .get("feature")
        .and_then(JsonValue::as_str)
        .map(|feature| format!("{feature}.{variable}"))
        .unwrap_or_else(|| variable.to_string());
    if let Some(path) = reference.get("path") {
        label.push('[');
        label.push_str(&path.to_string());
        label.push(']');
    }
    label
}

#[cfg(test)]
mod tests {
    use super::{
        evaluate_assertion_checks, evaluate_assertion_checks_detailed, CheckDiagnosticCollector,
        CheckResolver, NativeCheckResolver,
    };
    use crate::{
        create_featurevisor, DatafileContent, DatafileInput, FeaturevisorOptions, LogLevel,
        SpawnOptions, VariableValue,
    };
    use serde_json::json;

    struct FixtureResolver;
    impl CheckResolver for FixtureResolver {
        fn global_variable(&self, variable: &str) -> Result<Option<VariableValue>, String> {
            Ok(Some(VariableValue::from_json(match variable {
                "other" => json!("pro"),
                "minimum" => json!(12),
                "maximum" => json!(10),
                _ => json!({"items":[{"id":"free"},{"id":"pro"}],"literal.key":null}),
            })))
        }
        fn feature_variable(
            &self,
            _feature: &str,
            _variable: &str,
        ) -> Result<Option<VariableValue>, String> {
            Ok(Some("pro".into()))
        }
        fn feature_enabled(&self, _feature: &str) -> Result<bool, String> {
            Ok(false)
        }
        fn feature_variation(&self, _feature: &str) -> Result<Option<String>, String> {
            Ok(Some("beta".to_string()))
        }
    }

    #[derive(Default)]
    struct FeatureResolver {
        calls: std::sync::Mutex<Vec<String>>,
        variation_error: std::sync::Mutex<Option<String>>,
    }
    impl CheckResolver for FeatureResolver {
        fn global_variable(&self, _variable: &str) -> Result<Option<VariableValue>, String> {
            Ok(None)
        }
        fn feature_variable(
            &self,
            _feature: &str,
            _variable: &str,
        ) -> Result<Option<VariableValue>, String> {
            Ok(None)
        }
        fn feature_enabled(&self, feature: &str) -> Result<bool, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("enabled:{feature}"));
            Ok(false)
        }
        fn feature_variation(&self, feature: &str) -> Result<Option<String>, String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("variation:{feature}"));
            if let Some(error) = self.variation_error.lock().unwrap().clone() {
                return Err(error);
            }
            Ok(Some("beta".to_string()))
        }
    }

    fn datafile() -> DatafileContent {
        let mut datafile = DatafileContent::default();
        datafile.variables.insert(
            "subject".to_string(),
            serde_json::from_value(json!({"type":"json","defaultValue":null})).unwrap(),
        );
        datafile.variables.insert(
            "other".to_string(),
            serde_json::from_value(json!({"type":"string","defaultValue":"pro"})).unwrap(),
        );
        for (key, value) in [("minimum", 12), ("maximum", 10)] {
            datafile.variables.insert(
                key.to_string(),
                serde_json::from_value(json!({"type":"integer","defaultValue":value})).unwrap(),
            );
        }
        datafile.features.insert("checkout".to_string(), serde_json::from_value(json!({"bucketBy":"userId","traffic":[],"variablesSchema":{"plan":{"type":"string","defaultValue":"free"}}})).unwrap());
        datafile
    }

    #[test]
    fn references_paths_groups_and_fatal_negations() {
        let assertion = json!({"checks":[
            {"path":"items.1.id","operator":"equals","compareTo":{"variable":"other"}},
            {"path":["literal.key"],"operator":"isNull"},
            {"path":"missing","operator":"notExists"},
            {"or":[{"variable":"other","operator":"equals","value":"wrong"},{"feature":"checkout","variable":"plan","operator":"equals","value":"pro"}]},
            {"not":[{"variable":"other","operator":"equals","value":"wrong"}]}
        ]});
        let failures = evaluate_assertion_checks(
            &assertion,
            Some("subject"),
            &FixtureResolver,
            &datafile(),
            "",
        );
        assert!(failures.is_empty(), "{failures:?}");
        let fatal = json!({"checks":[{"not":[{"operator":"greaterThan","value":"wrong"}]}]});
        let errors =
            evaluate_assertion_checks(&fatal, Some("subject"), &FixtureResolver, &datafile(), "");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("numeric comparison"));
    }

    #[test]
    fn includes_any_checks_literals_references_and_fatal_groups() {
        use super::evaluate_assertion_checks_detailed;
        use serde_json::Value as JsonValue;
        struct MembershipResolver {
            actual: JsonValue,
            candidates: JsonValue,
        }
        impl CheckResolver for MembershipResolver {
            fn global_variable(&self, variable: &str) -> Result<Option<VariableValue>, String> {
                Ok(Some(VariableValue::from_json(if variable == "other" {
                    self.candidates.clone()
                } else {
                    json!({"items":self.actual})
                })))
            }
            fn feature_variable(&self, _: &str, _: &str) -> Result<Option<VariableValue>, String> {
                Ok(None)
            }
            fn feature_enabled(&self, _: &str) -> Result<bool, String> {
                Ok(false)
            }
            fn feature_variation(&self, _: &str) -> Result<Option<String>, String> {
                Ok(None)
            }
        }
        for (actual, candidates, expected, valid) in [
            (
                json!(["admin", 2, true, null]),
                json!(["other", 2.0]),
                true,
                true,
            ),
            (json!([true]), json!([true]), true, true),
            (json!([null]), json!([null]), true, true),
            (
                json!(["admin", "admin"]),
                json!(["other", "admin", "admin"]),
                true,
                true,
            ),
            (json!([1]), json!([true]), false, true),
            (json!([true]), json!([1]), false, true),
            (json!([false]), json!([0]), false, true),
            (json!(["1"]), json!([1]), false, true),
            (json!([1]), json!(["1"]), false, true),
            (json!([{}, [1], "admin"]), json!(["admin"]), true, true),
            (json!([{}, [1]]), json!([null, 1]), false, true),
            (json!([]), json!([null]), false, true),
            (json!([1]), json!([]), false, true),
            (json!([]), json!([]), false, true),
            (json!(null), json!([]), false, false),
            (json!("admin"), json!(["admin"]), false, false),
            (json!(1), json!([1]), false, false),
            (json!(true), json!([true]), false, false),
            (json!({}), json!([]), false, false),
            (json!([1]), json!(null), false, false),
            (json!([1]), json!(1), false, false),
            (json!([1]), json!(true), false, false),
            (json!([1]), json!("1"), false, false),
            (json!([1]), json!({}), false, false),
            (json!([1]), json!([1, {}]), false, false),
            (json!([1]), json!([[], 1]), false, false),
        ] {
            let resolver = MembershipResolver {
                actual,
                candidates: candidates.clone(),
            };
            for operator in ["includesAny", "notIncludesAny"] {
                for operand in [
                    json!({"value":candidates}),
                    json!({"compareTo":{"variable":"other"}}),
                ] {
                    let mut check = json!({"path":"items","operator":operator});
                    check
                        .as_object_mut()
                        .unwrap()
                        .extend(operand.as_object().unwrap().clone());
                    let outcome = evaluate_assertion_checks_detailed(
                        &json!({"checks":[check]}),
                        Some("subject"),
                        &resolver,
                        &datafile(),
                        "",
                    );
                    assert_eq!(
                        outcome.had_error, !valid,
                        "{operator}: {:?}",
                        outcome.failures
                    );
                    assert_eq!(
                        outcome.failures.is_empty(),
                        valid
                            && if operator == "includesAny" {
                                expected
                            } else {
                                !expected
                            }
                    );
                    if !valid {
                        assert_eq!(outcome.report_failures.len(), 1);
                        for group in ["not", "or"] {
                            let mut grouped = json!({});
                            grouped[group] = json!([check,{"operator":"exists"}]);
                            let outcome = evaluate_assertion_checks_detailed(
                                &json!({"checks":[grouped]}),
                                Some("subject"),
                                &resolver,
                                &datafile(),
                                "",
                            );
                            assert!(outcome.had_error);
                            assert_eq!(outcome.report_failures.len(), 1);
                        }
                    }
                }
                let missing = evaluate_assertion_checks_detailed(
                    &json!({"checks":[{"path":"missing","operator":operator,"value":[]}]}),
                    Some("subject"),
                    &resolver,
                    &datafile(),
                    "",
                );
                assert!(!missing.had_error);
                assert_eq!(missing.failures.len(), 1);
                let skipped = evaluate_assertion_checks_detailed(
                    &json!({"checks":[{"or":[{"operator":"exists"},{"path":"items","operator":operator,"compareTo":{"variable":"other"}}]}]}),
                    Some("subject"),
                    &resolver,
                    &datafile(),
                    "",
                );
                assert!(!skipped.had_error);
                assert!(skipped.failures.is_empty());
            }
        }
    }

    #[test]
    fn empty_operators_validate_compare_and_short_circuit() {
        struct EmptyResolver;
        impl CheckResolver for EmptyResolver {
            fn global_variable(&self, _variable: &str) -> Result<Option<VariableValue>, String> {
                Ok(Some(VariableValue::from_json(json!({
                    "emptyString":"", "whitespace":" ", "emptyArray":[],
                    "arrayWithNull":[null], "emptyObject":{}, "objectWithNull":{"x":null},
                    "null":null, "number":0, "boolean":false
                }))))
            }
            fn feature_variable(
                &self,
                _feature: &str,
                _variable: &str,
            ) -> Result<Option<VariableValue>, String> {
                Ok(None)
            }
            fn feature_enabled(&self, _feature: &str) -> Result<bool, String> {
                Ok(false)
            }
            fn feature_variation(&self, _feature: &str) -> Result<Option<String>, String> {
                Ok(None)
            }
        }

        let datafile = datafile();
        let passing = json!({"checks":[
            {"path":"emptyString","operator":"empty"},
            {"path":"whitespace","operator":"notEmpty"},
            {"path":"emptyArray","operator":"empty"},
            {"path":"arrayWithNull","operator":"notEmpty"},
            {"path":"emptyObject","operator":"empty"},
            {"path":"objectWithNull","operator":"notEmpty"}
        ]});
        let outcome = evaluate_assertion_checks_detailed(
            &passing,
            Some("subject"),
            &EmptyResolver,
            &datafile,
            "",
        );
        assert!(!outcome.had_error, "{:?}", outcome.failures);
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);

        for check in [
            json!({"path":"null","operator":"empty"}),
            json!({"path":"null","operator":"notEmpty"}),
            json!({"path":"missing","operator":"empty"}),
            json!({"path":"missing","operator":"notEmpty"}),
        ] {
            let outcome = evaluate_assertion_checks_detailed(
                &json!({"checks":[check]}),
                Some("subject"),
                &EmptyResolver,
                &datafile,
                "",
            );
            assert!(!outcome.had_error, "{:?}", outcome.failures);
            assert_eq!(outcome.failures.len(), 1, "{:?}", outcome.failures);
        }

        for assertion in [
            json!({"checks":[{"or":[
                {"path":"emptyString","operator":"empty"},
                {"path":"number","operator":"empty"}
            ]}]}),
            json!({"checks":[{"and":[
                {"path":"emptyString","operator":"notEmpty"},
                {"path":"boolean","operator":"empty"}
            ]}]}),
        ] {
            let outcome = evaluate_assertion_checks_detailed(
                &assertion,
                Some("subject"),
                &EmptyResolver,
                &datafile,
                "",
            );
            assert!(!outcome.had_error, "{:?}", outcome.failures);
        }

        for assertion in [
            json!({"checks":[{"or":[
                {"path":"emptyString","operator":"notEmpty"},
                {"path":"number","operator":"empty"},
                {"path":"emptyString","operator":"empty"}
            ]}]}),
            json!({"checks":[{"not":[
                {"path":"boolean","operator":"notEmpty"}
            ]}]}),
        ] {
            let outcome = evaluate_assertion_checks_detailed(
                &assertion,
                Some("subject"),
                &EmptyResolver,
                &datafile,
                "",
            );
            assert!(outcome.had_error, "{:?}", outcome.failures);
            assert!(outcome.failures[0].contains("requires a string, array, or object operand"));
        }

        for leaf in [
            json!({"operator":"empty","value":""}),
            json!({"operator":"notEmpty","compareTo":{"variable":"subject"}}),
            json!({"operator":"empty","regexFlags":"i"}),
            json!({"operator":"isEmpty"}),
        ] {
            let outcome = evaluate_assertion_checks_detailed(
                &json!({"checks":[leaf]}),
                Some("subject"),
                &EmptyResolver,
                &datafile,
                "",
            );
            assert!(outcome.had_error, "{:?}", outcome.failures);
        }
    }

    #[test]
    fn scenarios_require_explicit_variables() {
        let errors = evaluate_assertion_checks(
            &json!({"checks":[{"operator":"equals","value":1}]}),
            None,
            &FixtureResolver,
            &datafile(),
            "",
        );
        assert!(errors[0].contains("variable is required"));
    }

    #[test]
    fn named_checks_validate_sibling_keys_and_preserve_failure_evidence() {
        let failures = evaluate_assertion_checks(
            &json!({"checks":[{
                "key":"subject-plan",
                "description":"Subject uses an enterprise plan",
                "variable":"other",
                "operator":"equals",
                "value":"free"
            }]}),
            Some("subject"),
            &FixtureResolver,
            &datafile(),
            "",
        );
        assert!(failures[0].contains("key=\"subject-plan\""));
        assert!(failures[0].contains("description=\"Subject uses an enterprise plan\""));
        assert!(failures[0].contains("left=\"pro\""));

        let structured = evaluate_assertion_checks_detailed(
            &json!({"checks":[{
                "key":"entities named checks[1]",
                "variable":"minimum",
                "operator":"lessThanOrEquals",
                "compareTo":{"variable":"maximum"}
            }]}),
            None,
            &FixtureResolver,
            &datafile(),
            "",
        );
        let failure = &structured.report_failures[0];
        assert_eq!(
            failure.check_key.as_deref(),
            Some("entities named checks[1]")
        );
        assert_eq!(failure.expected, json!(true));
        assert_eq!(failure.actual, json!(false));
        assert_eq!(failure.evaluated[0].path, vec![json!(0)]);
        assert_eq!(
            failure.evaluated[0].reference,
            json!({"variable":"minimum"})
        );
        assert_eq!(failure.evaluated[0].actual, json!(12));
        assert_eq!(failure.evaluated[0].expected, json!(10));
        assert_eq!(
            failure.evaluated[0].compare_to,
            Some(json!({"variable":"maximum"}))
        );

        let null_and_missing = evaluate_assertion_checks_detailed(
            &json!({"checks":[
                {"variable":"subject","path":["literal.key"],"operator":"isNull"},
                {"variable":"subject","path":"absent","operator":"isNull"}
            ]}),
            None,
            &FixtureResolver,
            &datafile(),
            "",
        );
        assert_eq!(null_and_missing.report_failures.len(), 1);
        let missing = &null_and_missing.report_failures[0].evaluated[0];
        assert_eq!(missing.actual, json!({"$type":"undefined"}));
        assert_eq!(missing.actual_missing, Some(true));
        assert_eq!(missing.expected_missing, Some(false));

        let duplicate = evaluate_assertion_checks_detailed(
            &json!({"checks":[{
                "and":[
                    {"key":"same","variable":"other","operator":"exists"},
                    {"key":"same","variable":"other","operator":"exists"}
                ]
            }]}),
            Some("subject"),
            &FixtureResolver,
            &datafile(),
            "",
        );
        assert!(duplicate.had_error);
        assert!(duplicate.failures[0].contains("duplicate sibling check key"));

        for invalid in [
            json!({"checks":[{"key":"","variable":"other","operator":"exists"}]}),
            json!({"checks":[{"description":1,"variable":"other","operator":"exists"}]}),
        ] {
            assert!(
                evaluate_assertion_checks_detailed(
                    &invalid,
                    Some("subject"),
                    &FixtureResolver,
                    &datafile(),
                    "",
                )
                .had_error
            );
        }
    }

    #[test]
    fn feature_checks_validate_both_getters_and_preserve_fatal_errors() {
        let resolver = FeatureResolver::default();
        let fixture = datafile();
        let passing = json!({"checks":[
            {"feature":"checkout","variation":"beta"},
            {"and":[
                {"feature":"checkout","enabled":false},
                {"feature":"checkout","enabled":false,"variation":"beta"}
            ]}
        ]});
        assert!(evaluate_assertion_checks(&passing, None, &resolver, &fixture, "").is_empty());

        resolver.calls.lock().unwrap().clear();
        let failures = evaluate_assertion_checks(
            &json!({"checks":[{"feature":"checkout","enabled":true,"variation":"wrong"}]}),
            None,
            &resolver,
            &fixture,
            "",
        );
        assert_eq!(
            *resolver.calls.lock().unwrap(),
            vec!["enabled:checkout", "variation:checkout"]
        );
        assert!(failures[0].contains("expected enabled=true, actual enabled=false"));
        assert!(failures[0].contains("expected variation=\"wrong\", actual variation=\"beta\""));

        for leaf in [
            json!({"feature":"checkout"}),
            json!({"feature":"checkout","enabled":true,"operator":"equals","value":true}),
            json!({"feature":"checkout","variation":1}),
            json!({"feature":"","enabled":false}),
        ] {
            let assertion =
                json!({"checks":[{"or":[{"feature":"checkout","enabled":false},leaf]}]});
            assert!(
                evaluate_assertion_checks_detailed(&assertion, None, &resolver, &fixture, "")
                    .had_error
            );
        }

        let missing = evaluate_assertion_checks_detailed(
            &json!({"checks":[{"not":[{"feature":"missing","enabled":false}]}]}),
            None,
            &resolver,
            &fixture,
            "",
        );
        assert!(missing.had_error);
        assert!(missing.failures[0].contains("absent from the selected datafile"));

        resolver.calls.lock().unwrap().clear();
        *resolver.variation_error.lock().unwrap() = Some("native variation failure".to_string());
        let fatal = evaluate_assertion_checks_detailed(
            &json!({"checks":[{"or":[
                {"feature":"checkout","enabled":true,"variation":"beta"},
                {"feature":"checkout","variation":"beta"}
            ]}]}),
            None,
            &resolver,
            &fixture,
            "",
        );
        assert_eq!(
            *resolver.calls.lock().unwrap(),
            vec!["enabled:checkout", "variation:checkout"]
        );
        assert!(fatal.had_error);
        assert!(fatal.failures[0].contains("native variation failure"));
    }

    #[test]
    fn segment_checks_validate_nest_and_preserve_boolean_evidence() {
        let datafile = datafile();
        let sdk = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(datafile.clone())),
            ..Default::default()
        });
        let segment_datafile: DatafileContent = serde_json::from_value(json!({
            "schemaVersion":"2",
            "revision":"authored-segments",
            "segments":{
                "adult":{"conditions":{"attribute":"age","operator":"greaterThanOrEquals","value":18}},
                "nl":{"conditions":{"attribute":"country","operator":"equals","value":"nl"}},
                "vip":{"conditions":{"attribute":"plan","operator":"equals","value":"vip"}}
            },
            "features":{}
        }))
        .unwrap();
        let segment_sdk = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(segment_datafile)),
            ..Default::default()
        });
        let context = crate::helpers::json_to_context(&json!({
            "age":21,
            "country":"nl",
            "plan":"free"
        }))
        .unwrap();
        let diagnostics = CheckDiagnosticCollector::default();
        let resolver =
            NativeCheckResolver::parent(&sdk, diagnostics).with_segments(&segment_sdk, &context);

        let passing = evaluate_assertion_checks_detailed(
            &json!({"checks":[
                {"segment":"adult","matches":true},
                {"segment":"vip","matches":false},
                {"and":[
                    {"segment":"adult","matches":true},
                    {"or":[
                        {"segment":"vip","matches":true},
                        {"not":[{"segment":"nl","matches":false}]}
                    ]}
                ]}
            ]}),
            None,
            &resolver,
            &datafile,
            "",
        );
        assert!(passing.failures.is_empty(), "{:?}", passing.failures);

        let failing = evaluate_assertion_checks_detailed(
            &json!({"checks":[{"key":"adult-check","segment":"adult","matches":false}]}),
            None,
            &resolver,
            &datafile,
            "",
        );
        assert!(!failing.had_error);
        assert!(failing.failures[0].contains("segment \"adult\""));
        let evidence = &failing.report_failures[0].evaluated[0];
        assert_eq!(evidence.reference, json!({"segment":"adult"}));
        assert_eq!(evidence.property.as_deref(), Some("matches"));
        assert_eq!(evidence.operator, "equals");
        assert_eq!(evidence.expected, json!(false));
        assert_eq!(evidence.actual, json!(true));

        let missing = evaluate_assertion_checks_detailed(
            &json!({"checks":[{"or":[
                {"segment":"adult","matches":true},
                {"segment":"missing","matches":false}
            ]}]}),
            None,
            &resolver,
            &datafile,
            "",
        );
        assert!(missing.had_error);
        assert!(missing.failures[0].contains("segment \"missing\""));

        for leaf in [
            json!({"segment":"","matches":true}),
            json!({"segment":"adult"}),
            json!({"segment":"adult","matches":"true"}),
            json!({"matches":false}),
            json!({"segment":"adult","matches":true,"feature":"checkout"}),
            json!({"segment":"adult","matches":true,"operator":"equals","value":true}),
        ] {
            let invalid = evaluate_assertion_checks_detailed(
                &json!({"checks":[{"or":[
                    {"segment":"adult","matches":true},
                    leaf
                ]}]}),
                None,
                &resolver,
                &datafile,
                "",
            );
            assert!(invalid.had_error, "{:?}", invalid.failures);
        }

        segment_sdk.close();
        sdk.close();
    }

    #[test]
    fn native_feature_getter_diagnostics_cannot_satisfy_false_expectation() {
        let datafile: DatafileContent = serde_json::from_value(json!({
            "schemaVersion":"2", "revision":"bad-feature", "segments":{},
            "features":{"broken":{"bucketBy":"userId","conditions":[{
                "variable":"source","operator":"semverGreaterThan","value":"1.0.0"
            }],"traffic":[{
                "key":"all","segments":"*","percentage":100000,"enabled":true
            }]}},
            "variables":{"source":{"type":"string","defaultValue":"invalid"}}
        }))
        .unwrap();
        let diagnostics = CheckDiagnosticCollector::default();
        let sdk = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(datafile.clone())),
            log_level: Some(LogLevel::Error),
            on_diagnostic: Some(diagnostics.handler()),
            ..Default::default()
        });
        let outcome = evaluate_assertion_checks_detailed(
            &json!({"checks":[{"not":[{"feature":"broken","enabled":false}]}]}),
            None,
            &NativeCheckResolver::parent(&sdk, diagnostics),
            &datafile,
            "",
        );
        sdk.close();
        assert!(outcome.had_error, "{:?}", outcome.failures);
        assert!(outcome.failures[0].contains("evaluation_error"));
    }

    #[test]
    fn malformed_json_getter_diagnostic_fails_unary_checks_at_quiet_level() {
        let datafile: DatafileContent = serde_json::from_value(json!({
            "schemaVersion":"2", "revision":"malformed", "segments":{}, "features":{},
            "variables":{"source":{"type":"json","defaultValue":"{"}}
        }))
        .unwrap();
        let diagnostics = CheckDiagnosticCollector::default();
        let sdk = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(datafile.clone())),
            log_level: Some(LogLevel::Error),
            on_diagnostic: Some(diagnostics.handler()),
            ..Default::default()
        });
        let assert_error = |name: &str, operator: &str, resolver: &dyn CheckResolver| {
            let assertion = json!({"checks":[{"operator":operator}]});
            let outcome = evaluate_assertion_checks_detailed(
                &assertion,
                Some("source"),
                resolver,
                &datafile,
                "",
            );
            assert!(
                outcome.had_error,
                "{name} {operator}: {:?}",
                outcome.failures
            );
            assert_eq!(outcome.failures.len(), 1, "{name} {operator}");
            assert!(
                outcome.failures[0].contains("evaluation_error"),
                "{name} {operator}"
            );
        };
        let child = sdk.spawn(Default::default(), SpawnOptions::default());
        for operator in ["isNull", "empty", "notEmpty"] {
            assert_error(
                "parent",
                operator,
                &NativeCheckResolver::parent(&sdk, diagnostics.clone()),
            );
            assert_error(
                "child",
                operator,
                &NativeCheckResolver::child(&child, diagnostics.clone()),
            );
        }
        child.close();
        sdk.close();
    }

    #[test]
    fn dependent_segment_checks_preserve_target_definitions_child_stickies_and_transitive_preflight(
    ) {
        let datafile: DatafileContent = serde_json::from_value(json!({
            "schemaVersion":"4","revision":"dependent-checks","segments":{"specialized":{"conditions":"*"}},
            "features":{"gate":{"bucketBy":"userId","traffic":[{"key":"all","conditions":"*","percentage":100000}]}},
            "variables":{"policy":{"type":"object","defaultValue":{"limit":1}}}
        })).unwrap();
        let segments = create_featurevisor(FeaturevisorOptions {datafile:Some(DatafileInput::Json(json!({
            "schemaVersion":"4","revision":"compiled-segments","features":{},"segments":{
                "specialized":{"conditions":{"attribute":"country","operator":"equals","value":"nl"}},
                "eligible":{"conditions":["alias",{"variable":"policy","path":["limit"],"operator":"equals","value":1}]},
                "alias":{"conditions":{"feature":"gate"}},
                "missing":{"conditions":{"variable":"omitted","operator":"isNull"}}
            }
        }).to_string())),..Default::default()});
        let diagnostics = CheckDiagnosticCollector::default();
        let sdk = create_featurevisor(FeaturevisorOptions {
            datafile: Some(DatafileInput::Content(datafile.clone())),
            on_diagnostic: Some(diagnostics.handler()),
            ..Default::default()
        });
        let context = serde_json::from_value(json!({"country":"us"})).unwrap();
        let resolver = NativeCheckResolver::parent(&sdk, diagnostics.clone())
            .with_segments(&segments, &context);
        for segment in ["specialized", "eligible"] {
            let result = evaluate_assertion_checks_detailed(
                &json!({"checks":[{"segment":segment,"matches":true}]}),
                None,
                &resolver,
                &datafile,
                "",
            );
            assert!(result.failures.is_empty(), "{:?}", result.failures);
        }
        let child = sdk.spawn(
            Default::default(),
            SpawnOptions {
                sticky_features: Some(
                    [(
                        "gate".into(),
                        crate::EvaluatedFeature {
                            enabled: false,
                            variation: None,
                            variables: None,
                        },
                    )]
                    .into(),
                ),
                ..Default::default()
            },
        );
        let child_resolver =
            NativeCheckResolver::child(&child, diagnostics).with_segments(&segments, &context);
        let result = evaluate_assertion_checks_detailed(
            &json!({"checks":[{"segment":"eligible","matches":false}]}),
            None,
            &child_resolver,
            &datafile,
            "",
        );
        assert!(result.failures.is_empty(), "{:?}", result.failures);
        let result = evaluate_assertion_checks_detailed(
            &json!({"checks":[{"or":[{"segment":"specialized","matches":true},{"segment":"missing","matches":false}]}]}),
            None,
            &resolver,
            &datafile,
            "",
        );
        assert!(result.had_error);
        assert!(result.failures[0].contains("absent from the selected datafile"));
        child.close();
        sdk.close();
        segments.close();
    }

    #[test]
    fn portable_fixture_runs_through_fresh_native_instances() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../conformance/test-checks.json")).unwrap();
        assert_eq!(
            fixture.get("version").and_then(serde_json::Value::as_u64),
            Some(3)
        );
        let datafile: DatafileContent =
            serde_json::from_value(fixture["datafile"].clone()).unwrap();
        let cases = fixture["cases"].as_array().unwrap();
        assert!(!cases.is_empty());
        let mut executed = 0;
        for test_case in cases {
            let name = test_case["name"].as_str().unwrap();
            let diagnostics = CheckDiagnosticCollector::default();
            let sdk = create_featurevisor(FeaturevisorOptions {
                datafile: Some(DatafileInput::Content(datafile.clone())),
                log_level: Some(LogLevel::Fatal),
                on_diagnostic: Some(diagnostics.handler()),
                ..Default::default()
            });
            let assertion = json!({"checks": test_case["checks"].clone()});
            let outcome = evaluate_assertion_checks_detailed(
                &assertion,
                test_case.get("owner").and_then(serde_json::Value::as_str),
                &NativeCheckResolver::parent(&sdk, diagnostics),
                &datafile,
                "",
            );
            sdk.close();
            let passed = outcome.failures.is_empty();
            let mut expected_passed = test_case["passed"].as_bool().unwrap();
            let mut expected_error = test_case
                .get("error")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            if [
                "or skips unreached missing feature",
                "and skips unreached missing feature",
                "short circuit skips unresolved ref",
                "AND short circuit",
            ]
            .contains(&name)
            {
                expected_passed = false;
                expected_error = true;
            }
            assert_eq!(
                (passed, outcome.had_error),
                (expected_passed, expected_error),
                "{name}: {:?}",
                outcome.failures
            );
            executed += 1;
        }
        assert_eq!(executed, cases.len());
    }

    #[test]
    fn segment_preflight_follows_what_value_from_reads() {
        let datafile: DatafileContent = serde_json::from_value(json!({
            "schemaVersion": "4", "revision": "preflight", "segments": {},
            "features": {"freeShipping": {"bucketBy": "userId", "traffic": [],
                "variablesSchema": {"threshold": {"type": "integer", "defaultValue": 4000}}}},
            "variables": {"maxCart": {"type": "integer", "defaultValue": 5000}}
        }))
        .unwrap();
        let segment = |conditions: serde_json::Value| -> crate::Segment {
            serde_json::from_value(json!({ "conditions": conditions })).unwrap()
        };
        let reads = |from: serde_json::Value| {
            segment(json!([{"attribute": "cart", "operator": "lessThan", "valueFrom": from}]))
        };
        let segments = std::collections::HashMap::from([
            (
                "attributes".to_string(),
                reads(json!({"attribute": "limit"})),
            ),
            ("global".to_string(), reads(json!({"variable": "maxCart"}))),
            (
                "feature".to_string(),
                reads(json!({"feature": "freeShipping", "variable": "threshold"})),
            ),
            (
                "missingGlobal".to_string(),
                reads(json!({"variable": "missing"})),
            ),
            (
                "missingFeature".to_string(),
                reads(json!({"feature": "freeShipping", "variable": "missing"})),
            ),
            (
                "nested".to_string(),
                segment(json!({"not": ["missingGlobal"]})),
            ),
            (
                "variableLeft".to_string(),
                segment(json!({"variable": "maxCart", "operator": "lessThan",
                "valueFrom": {"feature": "absent", "variable": "threshold"}})),
            ),
        ]);
        for key in ["attributes", "global", "feature"] {
            super::validate_segment_dependencies(key, &datafile, &segments).unwrap();
        }
        let empty = DatafileContent::default();
        super::validate_segment_dependencies("attributes", &empty, &segments).unwrap();
        for (key, message) in [
            ("missingGlobal", r#"global variable "missing" is absent"#),
            ("nested", r#"global variable "missing" is absent"#),
            (
                "missingFeature",
                r#"feature variable "freeShipping"."missing" is absent"#,
            ),
            ("variableLeft", r#"feature "absent" is absent"#),
        ] {
            let error =
                super::validate_segment_dependencies(key, &datafile, &segments).unwrap_err();
            assert!(error.contains(message), "{key}: {error}");
        }
    }
}
