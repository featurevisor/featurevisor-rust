use super::options::TestOptions;
use super::project::{
    build_datafile_for_set, datafile_key, input, json_command, list_targets_for_set, project_path,
    project_sets, unique_targets,
};
use super::test_checks::{
    evaluate_assertion_checks_detailed, preflight_assertion_checks, CheckAssertionOutcome,
    CheckDiagnosticCollector, NativeCheckResolver,
};
use crate::modules::ConfigureBucketValueOptions;
use crate::{
    Featurevisor, FeaturevisorChild, FeaturevisorModule, FeaturevisorOptions, LogLevel,
    OverrideOptions, Segment, SpawnOptions,
};
use regex::{Regex, RegexBuilder};
use serde::Serialize;
use serde_json::{json, Map, Value as JsonValue};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

struct TestModule {
    at: Option<f64>,
    coverage: Option<Arc<Mutex<BTreeSet<CoverageSelection>>>>,
    set: Option<String>,
    environment: Option<String>,
    target: Option<String>,
}

impl FeaturevisorModule for TestModule {
    fn name(&self) -> Option<&str> {
        Some("tester")
    }

    fn bucket_value(&self, options: ConfigureBucketValueOptions) -> u32 {
        self.at
            .map(|at| (at * (crate::MAX_BUCKETED_NUMBER as f64 / 100.0)) as u32)
            .unwrap_or(options.bucket_value)
    }

    fn after_evaluation(
        &self,
        evaluation: crate::Evaluation,
        _options: &crate::evaluate::EvaluateOptions,
    ) -> crate::Evaluation {
        // A package's evaluation, such as a schema validation's, selects no rule.
        if _options.synthetic_segment_gate
            || evaluation.evaluation_type == crate::EvaluationType::Entry
        {
            return evaluation;
        }
        if let Some(coverage) = &self.coverage {
            let mut paths = evaluation
                .variable_override_paths
                .clone()
                .unwrap_or_default();
            if paths.is_empty() {
                if let Some(path) = evaluation.variable_override_path.clone() {
                    paths.push(path);
                } else if let Some(key) = evaluation.variable_override_key.clone() {
                    paths.push(vec![key]);
                }
            }
            if evaluation.rule_key.is_some()
                || !paths.is_empty()
                || evaluation.variable_override_index.is_some()
            {
                if paths.is_empty() {
                    paths.push(Vec::new());
                }
                if let Ok(mut selections) = coverage.lock() {
                    for path in paths {
                        selections.insert(CoverageSelection {
                            set: self.set.clone(),
                            environment: self.environment.clone(),
                            target: self.target.clone(),
                            feature_key: (!evaluation.feature_key.is_empty())
                                .then(|| evaluation.feature_key.clone()),
                            variable_key: evaluation.variable_key.clone(),
                            rule_key: evaluation.rule_key.clone(),
                            variation: evaluation
                                .variation
                                .as_ref()
                                .map(|variation| variation.value.clone()),
                            override_path: (!path.is_empty()).then_some(path),
                            override_index: if evaluation
                                .variable_override_paths
                                .as_ref()
                                .is_some_and(|paths| !paths.is_empty())
                                || evaluation.variable_override_path.is_some()
                                || evaluation.variable_override_key.is_some()
                            {
                                None
                            } else {
                                evaluation.variable_override_index
                            },
                        });
                    }
                }
            }
        }
        evaluation
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
struct CoverageSelection {
    set: Option<String>,
    environment: Option<String>,
    target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    feature_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    variable_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rule_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    variation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    override_path: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    override_index: Option<usize>,
}

#[derive(Clone, Debug, Default, Serialize)]
struct Counts {
    passed: usize,
    failed: usize,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    specs: Counts,
    assertions: Counts,
    entity_specs: Counts,
    entity_assertions: Counts,
    scenario_specs: Counts,
    scenario_cases: Counts,
}

#[derive(Clone, Debug, Serialize)]
struct ReportError {
    message: String,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    error_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<Vec<JsonValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected: Option<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    actual: Option<JsonValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    details: Option<JsonValue>,
}

impl ReportError {
    fn expectation(
        kind: &str,
        path: Vec<JsonValue>,
        expected: JsonValue,
        actual: JsonValue,
    ) -> Self {
        Self {
            message: format!("expected {expected}, received {actual}"),
            error_type: Some(kind.to_string()),
            path: Some(path),
            expected: Some(expected),
            actual: Some(actual),
            details: None,
        }
    }

    fn prefixed(mut self, prefix: &[JsonValue]) -> Self {
        if self.error_type.as_deref() != Some("check") {
            if let Some(path) = self.path.take() {
                self.path = Some(prefix.iter().cloned().chain(path).collect());
            }
        }
        self
    }

    fn message(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            error_type: None,
            path: None,
            expected: None,
            actual: None,
            details: None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
struct Rerun {
    command: String,
    args: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CaseResult {
    id: String,
    description: Option<String>,
    environment: Option<String>,
    target: Option<String>,
    context: JsonValue,
    matrix_values: JsonValue,
    passed: bool,
    errors: Vec<ReportError>,
    rerun: Rerun,
}

#[derive(Clone, Debug, Serialize)]
struct SpecResult {
    #[serde(rename = "type")]
    entity_type: String,
    key: String,
    source: String,
    set: Option<String>,
    passed: bool,
    cases: Vec<CaseResult>,
}

#[derive(Clone, Debug, Serialize)]
struct Uncovered {
    set: Option<String>,
    features: Vec<String>,
    variables: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
struct Coverage {
    mode: &'static str,
    selections: Vec<CoverageSelection>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TestReport {
    schema_version: u8,
    runner: &'static str,
    passed: bool,
    summary: Summary,
    results: Vec<SpecResult>,
    errors: Vec<ReportError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    uncovered: Option<Vec<Uncovered>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage: Option<Coverage>,
}

fn context_from_json(value: Option<&JsonValue>) -> crate::Context {
    value
        .and_then(crate::helpers::json_to_context)
        .unwrap_or_default()
}

fn log_level(options: &TestOptions) -> LogLevel {
    if options.common.verbose {
        LogLevel::Debug
    } else if options.common.quiet {
        LogLevel::Error
    } else {
        LogLevel::Warn
    }
}

fn compile_pattern(option: &str, pattern: Option<&str>) -> Result<Option<Regex>, String> {
    pattern
        .map(|pattern| {
            RegexBuilder::new(pattern)
                .case_insensitive(true)
                .build()
                .map_err(|error| format!("Invalid {option}: {error}"))
        })
        .transpose()
}

fn authored_test_key<'a>(test: &'a JsonValue, entity_type: &str) -> &'a str {
    test.get(entity_type)
        .and_then(JsonValue::as_str)
        .or_else(|| test.get("key").and_then(JsonValue::as_str))
        .unwrap_or("unknown")
}

fn json_equal(
    actual: Option<&crate::VariableValue>,
    expected: &JsonValue,
    variable_type: &str,
) -> bool {
    let mut expected = expected.clone();
    if variable_type == "json" {
        if let Some(value) = expected.as_str() {
            if let Ok(parsed) = serde_json::from_str(value) {
                expected = parsed;
            }
        }
    }
    actual
        .map(crate::VariableValue::to_json)
        .unwrap_or(JsonValue::Null)
        == expected
}

fn compare_evaluation(
    errors: &mut Vec<ReportError>,
    _feature: &str,
    path: &[JsonValue],
    expected: &Map<String, JsonValue>,
    actual: &JsonValue,
) {
    for (key, expected_value) in expected {
        if actual.get(key) != Some(expected_value) {
            errors.push(ReportError::expectation(
                "evaluation",
                path.iter().cloned().chain([json!(key)]).collect(),
                expected_value.clone(),
                actual.get(key).cloned().unwrap_or(JsonValue::Null),
            ));
        }
    }
}

fn compare_global_variable_evaluation(
    errors: &mut Vec<ReportError>,
    _variable_key: &str,
    assertion: &JsonValue,
    evaluation: &crate::Evaluation,
    child_index: Option<usize>,
) {
    let prefix = child_index
        .map(|index| vec![json!("children"), json!(index)])
        .unwrap_or_default();
    if let Some(expected) = assertion.get("expectedValue") {
        let actual = evaluation
            .variable_value
            .as_ref()
            .map(crate::VariableValue::to_json)
            .unwrap_or(JsonValue::Null);
        if actual != *expected {
            errors.push(
                ReportError::expectation(
                    "variable",
                    vec![json!("expectedValue")],
                    expected.clone(),
                    actual,
                )
                .prefixed(&prefix),
            );
        }
    }
    if let Some(expected) = assertion
        .get("expectedEvaluation")
        .and_then(JsonValue::as_object)
    {
        let actual = serde_json::to_value(evaluation).unwrap_or(JsonValue::Null);
        for (key, expected_value) in expected {
            let actual_value = actual.get(key).cloned().unwrap_or(JsonValue::Null);
            if actual_value != *expected_value {
                errors.push(
                    ReportError::expectation(
                        "evaluation",
                        vec![json!("expectedEvaluation"), json!(key)],
                        expected_value.clone(),
                        actual_value,
                    )
                    .prefixed(&prefix),
                );
            }
        }
    }
}

fn compare_evaluations(
    errors: &mut Vec<ReportError>,
    feature_key: &str,
    assertion: &JsonValue,
    sdk: &Featurevisor,
) {
    let Some(expected_evaluations) = assertion
        .get("expectedEvaluations")
        .and_then(JsonValue::as_object)
    else {
        return;
    };

    if let Some(expected) = expected_evaluations
        .get("flag")
        .and_then(JsonValue::as_object)
    {
        let actual =
            serde_json::to_value(sdk.evaluate_flag(feature_key, None)).unwrap_or(JsonValue::Null);
        compare_evaluation(
            errors,
            feature_key,
            &[json!("expectedEvaluations"), json!("flag")],
            expected,
            &actual,
        );
    }
    if let Some(expected) = expected_evaluations
        .get("variation")
        .and_then(JsonValue::as_object)
    {
        let actual = serde_json::to_value(sdk.evaluate_variation(feature_key, None, None))
            .unwrap_or(JsonValue::Null);
        compare_evaluation(
            errors,
            feature_key,
            &[json!("expectedEvaluations"), json!("variation")],
            expected,
            &actual,
        );
    }
    if let Some(expected_variables) = expected_evaluations
        .get("variables")
        .and_then(JsonValue::as_object)
    {
        for (variable_key, expected) in expected_variables {
            if let Some(expected) = expected.as_object() {
                let actual = serde_json::to_value(sdk.evaluate_variable(
                    feature_key,
                    variable_key,
                    None,
                    None,
                ))
                .unwrap_or(JsonValue::Null);
                compare_evaluation(
                    errors,
                    feature_key,
                    &[
                        json!("expectedEvaluations"),
                        json!("variables"),
                        json!(variable_key),
                    ],
                    expected,
                    &actual,
                );
            }
        }
    }
}

fn compare_child_evaluations(
    errors: &mut Vec<ReportError>,
    feature_key: &str,
    assertion: &JsonValue,
    child: &FeaturevisorChild,
) {
    let Some(expected_evaluations) = assertion
        .get("expectedEvaluations")
        .and_then(JsonValue::as_object)
    else {
        return;
    };

    if let Some(expected) = expected_evaluations
        .get("flag")
        .and_then(JsonValue::as_object)
    {
        let actual =
            serde_json::to_value(child.evaluate_flag(feature_key, None)).unwrap_or(JsonValue::Null);
        compare_evaluation(
            errors,
            feature_key,
            &[json!("expectedEvaluations"), json!("flag")],
            expected,
            &actual,
        );
    }
    if let Some(expected) = expected_evaluations
        .get("variation")
        .and_then(JsonValue::as_object)
    {
        let actual = serde_json::to_value(child.evaluate_variation(feature_key, None, None))
            .unwrap_or(JsonValue::Null);
        compare_evaluation(
            errors,
            feature_key,
            &[json!("expectedEvaluations"), json!("variation")],
            expected,
            &actual,
        );
    }
    if let Some(expected_variables) = expected_evaluations
        .get("variables")
        .and_then(JsonValue::as_object)
    {
        for (variable_key, expected) in expected_variables {
            if let Some(expected) = expected.as_object() {
                let actual = serde_json::to_value(child.evaluate_variable(
                    feature_key,
                    variable_key,
                    None,
                    None,
                ))
                .unwrap_or(JsonValue::Null);
                compare_evaluation(
                    errors,
                    feature_key,
                    &[
                        json!("expectedEvaluations"),
                        json!("variables"),
                        json!(variable_key),
                    ],
                    expected,
                    &actual,
                );
            }
        }
    }
}

fn compare_variables(
    errors: &mut Vec<ReportError>,
    feature_key: &str,
    assertion: &JsonValue,
    sdk: &Featurevisor,
) {
    let Some(expected_variables) = assertion
        .get("expectedVariables")
        .and_then(JsonValue::as_object)
    else {
        return;
    };
    let feature = sdk.get_feature(feature_key);

    for (variable_key, expected) in expected_variables {
        let Some(schema) = feature
            .as_ref()
            .and_then(|feature| feature.variables_schema.as_ref())
            .and_then(|schemas| schemas.get(variable_key))
        else {
            errors.push(ReportError::expectation(
                "variable",
                vec![json!("expectedVariables"), json!(variable_key)],
                expected.clone(),
                JsonValue::Null,
            ));
            continue;
        };
        let default_value = assertion
            .get("defaultVariableValues")
            .and_then(|values| values.get(variable_key))
            .map(|value| crate::VariableValue::from_json(value.clone()));
        let actual = sdk.get_variable(
            feature_key,
            variable_key,
            None,
            Some(&OverrideOptions {
                default_variation_value: None,
                default_variable_value: default_value,
            }),
        );
        if !json_equal(actual.as_ref(), expected, &schema.variable_type) {
            errors.push(ReportError::expectation(
                "variable",
                vec![json!("expectedVariables"), json!(variable_key)],
                expected.clone(),
                actual
                    .map(|value| value.to_json())
                    .unwrap_or(JsonValue::Null),
            ));
        }
    }
}

fn compare_child_variables(
    errors: &mut Vec<ReportError>,
    feature_key: &str,
    assertion: &JsonValue,
    child: &FeaturevisorChild,
) {
    let Some(expected_variables) = assertion
        .get("expectedVariables")
        .and_then(JsonValue::as_object)
    else {
        return;
    };
    for (variable_key, expected) in expected_variables {
        let default_value = assertion
            .get("defaultVariableValues")
            .and_then(|values| values.get(variable_key))
            .map(|value| crate::VariableValue::from_json(value.clone()));
        let actual = child.get_variable(
            feature_key,
            variable_key,
            None,
            Some(&OverrideOptions {
                default_variation_value: None,
                default_variable_value: default_value,
            }),
        );
        if actual
            .as_ref()
            .map(crate::VariableValue::to_json)
            .unwrap_or(JsonValue::Null)
            != *expected
        {
            errors.push(ReportError::expectation(
                "variable",
                vec![json!("expectedVariables"), json!(variable_key)],
                expected.clone(),
                actual
                    .map(|value| value.to_json())
                    .unwrap_or(JsonValue::Null),
            ));
        }
    }
}

fn compare_children(
    errors: &mut Vec<ReportError>,
    feature_key: &str,
    assertion: &JsonValue,
    sdk: &Featurevisor,
) {
    let Some(children) = assertion.get("children").and_then(JsonValue::as_array) else {
        return;
    };

    for (index, child) in children.iter().enumerate() {
        let child_context = context_from_json(child.get("context"));
        let child_sdk = sdk.spawn(
            child_context,
            SpawnOptions {
                sticky_features: child
                    .get("stickyFeatures")
                    .and_then(|value| serde_json::from_value(value.clone()).ok()),
                sticky_variables: child
                    .get("stickyVariables")
                    .and_then(|value| serde_json::from_value(value.clone()).ok()),
            },
        );
        let error_start = errors.len();
        if let Some(expected) = child
            .get("expectedToBeEnabled")
            .and_then(JsonValue::as_bool)
        {
            let actual = child_sdk.is_enabled(feature_key, None);
            if actual != expected {
                errors.push(ReportError::expectation(
                    "flag",
                    vec![json!("expectedToBeEnabled")],
                    json!(expected),
                    json!(actual),
                ));
            }
        }
        if let Some(expected) = child.get("expectedVariation") {
            let actual = child_sdk.get_variation(feature_key, None, None);
            if json!(actual) != *expected {
                errors.push(ReportError::expectation(
                    "variation",
                    vec![json!("expectedVariation")],
                    expected.clone(),
                    json!(actual),
                ));
            }
        }
        compare_child_variables(errors, feature_key, child, &child_sdk);
        compare_child_evaluations(errors, feature_key, child, &child_sdk);
        for error in &mut errors[error_start..] {
            *error = error.clone().prefixed(&[json!("children"), json!(index)]);
        }
        child_sdk.close();
    }
}

struct AssertionExecution<'a> {
    options: &'a TestOptions,
    set: Option<&'a str>,
    target_keys: &'a [String],
    datafiles: &'a HashMap<String, crate::DatafileContent>,
    segments: &'a HashMap<String, Segment>,
    coverage: Option<&'a Arc<Mutex<BTreeSet<CoverageSelection>>>>,
    assertion_index: usize,
}

fn message_errors(messages: Vec<String>) -> Vec<ReportError> {
    messages.into_iter().map(ReportError::message).collect()
}

fn authored_check_base(
    scenario: bool,
    assertion_index: usize,
    child_index: Option<usize>,
) -> Vec<JsonValue> {
    let mut path = if scenario {
        Vec::new()
    } else {
        vec![
            JsonValue::String("assertions".to_string()),
            JsonValue::from(assertion_index),
        ]
    };
    if let Some(child_index) = child_index {
        path.push(JsonValue::String("children".to_string()));
        path.push(JsonValue::from(child_index));
    }
    path.push(JsonValue::String("checks".to_string()));
    path
}

fn check_report_errors(
    outcome: CheckAssertionOutcome,
    authored_base: &[JsonValue],
) -> Vec<ReportError> {
    let CheckAssertionOutcome {
        failures,
        report_failures,
        had_error,
    } = outcome;
    let _ = (failures, had_error);
    report_failures
        .into_iter()
        .map(|failure| {
            let path = failure.check_index.map(|index| {
                let mut path = authored_base.to_vec();
                path.push(JsonValue::from(index));
                path
            });
            let evaluated = failure
                .evaluated
                .into_iter()
                .map(|leaf| {
                    let mut value = serde_json::to_value(leaf).unwrap_or(JsonValue::Null);
                    if let Some(object) = value.as_object_mut() {
                        let relative = object
                            .get("path")
                            .and_then(JsonValue::as_array)
                            .cloned()
                            .unwrap_or_default();
                        let mut full_path = authored_base.to_vec();
                        full_path.extend(relative);
                        object.insert("path".to_string(), JsonValue::Array(full_path));
                    }
                    value
                })
                .collect::<Vec<_>>();
            let mut details = Map::new();
            if let Some(index) = failure.check_index {
                details.insert("checkIndex".to_string(), JsonValue::from(index));
            }
            if let Some(key) = failure.check_key {
                details.insert("checkKey".to_string(), JsonValue::String(key));
            }
            if let Some(description) = failure.check_description {
                details.insert(
                    "checkDescription".to_string(),
                    JsonValue::String(description),
                );
            }
            details.insert("evaluated".to_string(), JsonValue::Array(evaluated));
            ReportError {
                message: failure.message,
                error_type: Some("check".to_string()),
                path: path.or_else(|| Some(authored_base.to_vec())),
                expected: Some(failure.expected),
                actual: Some(failure.actual),
                details: Some(JsonValue::Object(details)),
            }
        })
        .collect()
}

fn run_assertion(
    test: &JsonValue,
    assertion: &JsonValue,
    execution: &AssertionExecution<'_>,
) -> Result<Vec<ReportError>, String> {
    let options = execution.options;
    let set = execution.set;
    let target_keys = execution.target_keys;
    let datafiles = execution.datafiles;
    let segments = execution.segments;
    let coverage = execution.coverage;
    let discriminator_count = ["feature", "segment", "variable", "scenario", "schema"]
        .into_iter()
        .filter(|key| test.get(*key).is_some())
        .count();
    if discriminator_count != 1 {
        return Ok(vec![ReportError::message(
            "test must contain exactly one of feature, segment, variable, scenario, or schema",
        )]);
    }
    let feature_key = test.get("feature").and_then(JsonValue::as_str);
    let segment_key = test.get("segment").and_then(JsonValue::as_str);
    let variable_key = test.get("variable").and_then(JsonValue::as_str);
    let scenario_key = test.get("scenario").and_then(JsonValue::as_str);
    let environment = assertion.get("environment").and_then(JsonValue::as_str);
    let target = assertion.get("target").and_then(JsonValue::as_str);

    if let Some(target) = target {
        if !target_keys.is_empty() && !target_keys.iter().any(|key| key == target) {
            return Ok(Vec::new());
        }
    }

    if let Some(schema) = test.get("schema").and_then(JsonValue::as_str) {
        return Ok(schema_assertion(
            schema,
            assertion,
            datafiles.get(&datafile_key(environment, target)),
            execution.assertion_index,
        ));
    }

    if let Some(segment_key) = segment_key {
        let context = context_from_json(assertion.get("context"));
        let compiled = authored_check_segments(test)?;
        let fallback = if test.get("_segments").is_some() {
            &compiled
        } else {
            segments
        };
        let selected = datafiles.get(&datafile_key(environment, target));
        if selected.is_none() && (environment.is_some() || target.is_some()) {
            return Err("No selected datafile available for segment assertion".into());
        }
        let segment_datafile = selected.cloned().unwrap_or_else(|| crate::DatafileContent {
            schema_version: "4".into(),
            revision: "tester".to_string(),
            ..Default::default()
        });
        super::test_checks::validate_segment_dependencies(
            segment_key,
            &segment_datafile,
            fallback,
        )?;
        let f = crate::create_featurevisor(FeaturevisorOptions {
            datafile: Some(input(segment_datafile)),
            context: Some(context.clone()),
            log_level: Some(log_level(options)),
            sticky_features: assertion
                .get("stickyFeatures")
                .map(|v| serde_json::from_value(v.clone()).unwrap_or_default()),
            sticky_variables: assertion
                .get("stickyVariables")
                .map(|v| serde_json::from_value(v.clone()).unwrap_or_default()),
            modules: vec![Arc::new(TestModule {
                at: assertion.get("at").and_then(JsonValue::as_f64),
                coverage: coverage.cloned(),
                set: set.map(str::to_string),
                environment: environment.map(str::to_string),
                target: target.map(str::to_string),
            })],
            ..Default::default()
        });
        let actual = f.segment_matches(segment_key, fallback, &context, None)?;
        let expected = assertion
            .get("expectedToMatch")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let result = if actual == expected {
            Vec::new()
        } else {
            vec![ReportError::expectation(
                "segment",
                vec![
                    json!("assertions"),
                    json!(execution.assertion_index),
                    json!("expectedToMatch"),
                ],
                json!(expected),
                json!(actual),
            )]
        };
        f.close();
        return Ok(result);
    }

    if variable_key.is_some() || scenario_key.is_some() {
        let selected_key = datafile_key(environment, target);
        let datafile = datafiles.get(&selected_key);
        let Some(datafile) = datafile else {
            return Err(format!(
                "No datafile available for {} assertion {}",
                if scenario_key.is_some() {
                    "scenario"
                } else {
                    "variable"
                },
                scenario_key.or(variable_key).unwrap_or("unknown")
            ));
        };
        if options.common.show_datafile {
            eprintln!(
                "{}",
                serde_json::to_string_pretty(datafile).unwrap_or_default()
            );
        }
        let diagnostics = CheckDiagnosticCollector::default();
        let root_context = context_from_json(assertion.get("context"));
        let segment_evaluator = create_check_segment_evaluator(test)?;
        let f = crate::create_featurevisor(FeaturevisorOptions {
            datafile: Some(input(datafile.clone())),
            context: Some(root_context.clone()),
            sticky_variables: assertion
                .get("stickyVariables")
                .and_then(|value| serde_json::from_value(value.clone()).ok()),
            sticky_features: assertion
                .get("stickyFeatures")
                .and_then(|value| serde_json::from_value(value.clone()).ok()),
            log_level: Some(log_level(options)),
            on_diagnostic: Some(diagnostics.handler()),
            modules: vec![Arc::new(TestModule {
                at: assertion.get("at").and_then(JsonValue::as_f64),
                coverage: coverage.cloned(),
                set: set.map(str::to_string),
                environment: environment.map(str::to_string),
                target: target.map(str::to_string),
            })],
        });
        let root_resolver = NativeCheckResolver::parent(&f, diagnostics.clone())
            .with_segments(&segment_evaluator, &root_context);
        let preflight_errors = preflight_assertion_tree(
            assertion,
            variable_key,
            &root_resolver,
            datafile,
            scenario_key.is_some(),
            execution.assertion_index,
        );
        if !preflight_errors.is_empty() {
            drop(root_resolver);
            f.close();
            segment_evaluator.close();
            return Ok(preflight_errors);
        }
        let mut errors = Vec::new();
        let mut messages = Vec::new();
        let scenario = scenario_key.is_some();
        let scenario_children: &[JsonValue] = if scenario_key.is_some() {
            match assertion.get("children") {
                Some(value) => match value.as_array() {
                    Some(children) => children,
                    None => {
                        messages.push("scenario children must be an array".to_string());
                        &[]
                    }
                },
                None => &[],
            }
        } else {
            &[]
        };
        if scenario_key.is_some()
            && assertion.get("checks").is_none()
            && scenario_children.is_empty()
        {
            messages.push("scenario assertion needs checks or children".to_string());
        }
        if let Some(variable_key) = variable_key {
            let evaluation_options = OverrideOptions {
                default_variable_value: assertion
                    .get("defaultVariableValue")
                    .cloned()
                    .map(crate::VariableValue::from_json),
                ..Default::default()
            };
            let evaluation =
                f.evaluate_global_variable(variable_key, None, Some(&evaluation_options));
            compare_global_variable_evaluation(
                &mut errors,
                variable_key,
                assertion,
                &evaluation,
                None,
            );
        }
        errors.extend(message_errors(std::mem::take(&mut messages)));
        errors.extend(check_report_errors(
            evaluate_assertion_checks_detailed(
                assertion,
                variable_key,
                &root_resolver,
                datafile,
                "",
            ),
            &authored_check_base(scenario, execution.assertion_index, None),
        ));
        if let Some(children) = assertion.get("children").and_then(JsonValue::as_array) {
            for (child_index, child_assertion) in children.iter().enumerate() {
                if !child_assertion.is_object() {
                    errors.push(ReportError::message(format!(
                        "children[{child_index}]: child assertion must be an object"
                    )));
                    continue;
                }
                if scenario_key.is_some() && child_assertion.get("checks").is_none() {
                    errors.push(ReportError::message(format!(
                        "children[{child_index}].checks: expected a nonempty array"
                    )));
                }
                let child = f.spawn(
                    context_from_json(child_assertion.get("context")),
                    SpawnOptions {
                        sticky_features: child_assertion
                            .get("stickyFeatures")
                            .and_then(|value| serde_json::from_value(value.clone()).ok())
                            .or_else(|| Some(Default::default())),
                        sticky_variables: child_assertion
                            .get("stickyVariables")
                            .and_then(|value| serde_json::from_value(value.clone()).ok())
                            .or_else(|| Some(Default::default())),
                    },
                );
                let mut child_context = root_context.clone();
                child_context.extend(context_from_json(child_assertion.get("context")));
                if let Some(variable_key) = variable_key {
                    let child_options = OverrideOptions {
                        default_variable_value: child_assertion
                            .get("defaultVariableValue")
                            .cloned()
                            .map(crate::VariableValue::from_json),
                        ..Default::default()
                    };
                    let child_evaluation =
                        child.evaluate_global_variable(variable_key, None, Some(&child_options));
                    compare_global_variable_evaluation(
                        &mut errors,
                        variable_key,
                        child_assertion,
                        &child_evaluation,
                        Some(child_index),
                    );
                    errors.extend(message_errors(std::mem::take(&mut messages)));
                }
                errors.extend(check_report_errors(
                    evaluate_assertion_checks_detailed(
                        child_assertion,
                        variable_key,
                        &NativeCheckResolver::child(&child, diagnostics.clone())
                            .with_segments(&segment_evaluator, &child_context),
                        datafile,
                        &format!("children[{child_index}]."),
                    ),
                    &authored_check_base(scenario, execution.assertion_index, Some(child_index)),
                ));
                child.close();
            }
        }
        f.close();
        segment_evaluator.close();
        return Ok(errors
            .into_iter()
            .map(|error| error.prefixed(&[json!("assertions"), json!(execution.assertion_index)]))
            .collect());
    }

    let Some(feature_key) = feature_key else {
        return Ok(vec![ReportError::message(
            "test has no feature, segment, or variable",
        )]);
    };
    let selected_key = datafile_key(environment, target);
    let datafile = datafiles.get(&selected_key);
    let Some(datafile) = datafile else {
        return Err(format!(
            "No datafile available for feature assertion {feature_key}"
        ));
    };
    if options.common.show_datafile {
        eprintln!(
            "{}",
            serde_json::to_string_pretty(datafile).unwrap_or_default()
        );
    }

    let context = context_from_json(assertion.get("context"));
    let sticky = assertion
        .get("stickyFeatures")
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .unwrap_or_default();
    let module = Arc::new(TestModule {
        at: assertion.get("at").and_then(JsonValue::as_f64),
        coverage: coverage.cloned(),
        set: set.map(str::to_string),
        environment: environment.map(str::to_string),
        target: target.map(str::to_string),
    });
    let f = crate::create_featurevisor(FeaturevisorOptions {
        datafile: Some(input(datafile.clone())),
        context: Some(context),
        sticky_features: Some(sticky),
        sticky_variables: assertion
            .get("stickyVariables")
            .and_then(|value| serde_json::from_value(value.clone()).ok()),
        log_level: Some(log_level(options)),
        modules: vec![module],
        ..Default::default()
    });
    let mut errors = Vec::new();

    if let Some(expected) = assertion
        .get("expectedToBeEnabled")
        .and_then(JsonValue::as_bool)
    {
        let actual = f.is_enabled(feature_key, None);
        if actual != expected {
            errors.push(ReportError::expectation(
                "flag",
                vec![json!("expectedToBeEnabled")],
                json!(expected),
                json!(actual),
            ));
        }
    }
    if let Some(expected) = assertion.get("expectedVariation") {
        let options = OverrideOptions {
            default_variation_value: assertion
                .get("defaultVariationValue")
                .and_then(JsonValue::as_str)
                .map(str::to_string),
            default_variable_value: None,
        };
        let actual = f.get_variation(feature_key, None, Some(&options));
        if json!(actual) != *expected {
            errors.push(ReportError::expectation(
                "variation",
                vec![json!("expectedVariation")],
                expected.clone(),
                json!(actual),
            ));
        }
    }
    compare_variables(&mut errors, feature_key, assertion, &f);
    compare_evaluations(&mut errors, feature_key, assertion, &f);
    compare_children(&mut errors, feature_key, assertion, &f);
    f.close();
    Ok(errors
        .into_iter()
        .map(|error| error.prefixed(&[json!("assertions"), json!(execution.assertion_index)]))
        .collect())
}

fn preflight_assertion_tree(
    assertion: &JsonValue,
    owner_variable: Option<&str>,
    resolver: &dyn super::test_checks::CheckResolver,
    datafile: &crate::DatafileContent,
    scenario: bool,
    assertion_index: usize,
) -> Vec<ReportError> {
    let mut errors = Vec::new();
    let children = match assertion.get("children") {
        Some(JsonValue::Array(children)) => children.as_slice(),
        Some(_) => {
            errors.push(ReportError::message("children: expected an array"));
            &[]
        }
        None => &[],
    };
    if scenario && assertion.get("checks").is_none() && children.is_empty() {
        errors.push(ReportError::message(
            "scenario assertion needs checks or children",
        ));
    }
    errors.extend(check_report_errors(
        preflight_assertion_checks(assertion, owner_variable, resolver, datafile, ""),
        &authored_check_base(scenario, assertion_index, None),
    ));
    for (child_index, child) in children.iter().enumerate() {
        if !child.is_object() {
            errors.push(ReportError::message(format!(
                "children[{child_index}]: child assertion must be an object"
            )));
            continue;
        }
        if scenario && child.get("checks").is_none() {
            errors.push(ReportError::message(format!(
                "children[{child_index}].checks: expected a nonempty array"
            )));
            continue;
        }
        errors.extend(check_report_errors(
            preflight_assertion_checks(
                child,
                owner_variable,
                resolver,
                datafile,
                &format!("children[{child_index}]."),
            ),
            &authored_check_base(scenario, assertion_index, Some(child_index)),
        ));
    }
    errors
}

fn build_test_datafiles(
    project: &Path,
    environments: &[Option<String>],
    target_keys: &[String],
    inflate: u32,
    set: Option<&str>,
) -> Result<HashMap<String, crate::DatafileContent>, String> {
    let mut datafiles = HashMap::new();
    for environment in environments {
        let base = build_datafile_for_set(project, environment.as_deref(), None, inflate, set)?;
        datafiles.insert(datafile_key(environment.as_deref(), None), base);
        for target in target_keys {
            let datafile = build_datafile_for_set(
                project,
                environment.as_deref(),
                Some(target),
                inflate,
                set,
            )?;
            datafiles.insert(datafile_key(environment.as_deref(), Some(target)), datafile);
        }
    }
    Ok(datafiles)
}

fn project_environments(project: &Path) -> Result<Vec<Option<String>>, String> {
    let config = json_command(project, "config", Vec::new())?;
    let configured = config
        .get("environments")
        .and_then(JsonValue::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(JsonValue::as_str)
                .map(str::to_string)
                .map(Some)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    if configured.is_empty() {
        Ok(vec![None])
    } else {
        Ok(configured)
    }
}

fn project_segments(project: &Path, set: Option<&str>) -> Result<HashMap<String, Segment>, String> {
    let mut args = vec!["--segments".to_string()];
    if let Some(set) = set {
        args.push(format!("--set={set}"));
    }
    let value = json_command(project, "list", args)?;
    let items = value
        .as_array()
        .ok_or_else(|| "Expected segments JSON array".to_string())?;
    let mut segments = HashMap::new();
    for item in items {
        let Some(key) = item.get("key").and_then(JsonValue::as_str) else {
            continue;
        };
        let segment = serde_json::from_value::<Segment>(item.clone())
            .map_err(|error| format!("Could not parse segment {key}: {error}"))?;
        segments.insert(key.to_string(), segment);
    }
    Ok(segments)
}

fn authored_check_segments(test: &JsonValue) -> Result<HashMap<String, Segment>, String> {
    let Some(value) = test.get("_segments") else {
        return Ok(HashMap::new());
    };
    let object = value
        .as_object()
        .ok_or_else(|| "Test _segments must be an object".to_string())?;
    object
        .iter()
        .map(|(key, value)| {
            let mut segment = serde_json::from_value::<Segment>(value.clone())
                .map_err(|error| format!("Could not parse authored segment {key:?}: {error}"))?;
            if segment.key.is_none() {
                segment.key = Some(key.clone());
            }
            Ok((key.clone(), segment))
        })
        .collect()
}

fn create_check_segment_evaluator(test: &JsonValue) -> Result<Featurevisor, String> {
    Ok(crate::create_featurevisor(FeaturevisorOptions {
        datafile: Some(input(crate::DatafileContent {
            schema_version: "4".to_string(),
            revision: "tester-check-segments".to_string(),
            segments: authored_check_segments(test)?,
            ..Default::default()
        })),
        log_level: Some(LogLevel::Error),
        ..Default::default()
    }))
}

struct SetExecution {
    target_keys: Vec<String>,
    datafiles: HashMap<String, crate::DatafileContent>,
    segments: HashMap<String, Segment>,
}

fn metadata(test: &JsonValue) -> Result<(String, Option<String>, String), String> {
    let value = test
        .get("_test")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| "Node test listing did not include requested _test metadata".to_string())?;
    let source = value
        .get("source")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "Test _test.source must be a string".to_string())?
        .replace('\\', "/");
    let set = match value.get("set") {
        None | Some(JsonValue::Null) => None,
        Some(value) => Some(
            value
                .as_str()
                .ok_or_else(|| "Test _test.set must be a string or null".to_string())?
                .to_string(),
        ),
    };
    let entity_type = value
        .get("entityType")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "Test _test.entityType must be a string".to_string())?
        .to_string();
    Ok((source, set, entity_type))
}

fn case_metadata(assertion: &JsonValue) -> Result<(String, JsonValue, usize), String> {
    let value = assertion
        .get("_case")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| "Node test listing did not include requested _case metadata".to_string())?;
    let id = value
        .get("id")
        .and_then(JsonValue::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Test _case.id must be a nonempty string".to_string())?;
    let matrix_values = value
        .get("matrixValues")
        .cloned()
        .filter(JsonValue::is_object)
        .ok_or_else(|| "Test _case.matrixValues must be an object".to_string())?;
    let assertion_index = value
        .get("assertionIndex")
        .and_then(JsonValue::as_u64)
        .and_then(|index| usize::try_from(index).ok())
        .ok_or_else(|| "Test _case.assertionIndex must be a nonnegative integer".to_string())?;
    Ok((id.to_string(), matrix_values, assertion_index))
}

const CARGO_RERUN_COMMAND: &str = "cargo run --features cli --bin featurevisor --";

fn native_rerun_command() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.into_os_string().into_string().ok())
        .filter(|path| !path.is_empty())
        .unwrap_or_else(|| {
            if super::schema_validator().is_some() {
                CARGO_SCHEMAS_RERUN_COMMAND
            } else {
                CARGO_RERUN_COMMAND
            }
            .to_string()
        })
}

/// The command of the CLI built from featurevisor-schemas, which runs schema specs.
const CARGO_SCHEMAS_RERUN_COMMAND: &str =
    "cargo run -p featurevisor-schemas --features cli --bin featurevisor --";

fn rerun(id: &str, project: Option<&str>, set: Option<&str>, targets: &[String]) -> Rerun {
    let mut args = vec!["test".to_string(), format!("--case={id}")];
    if let Some(project) = project {
        args.push(format!("--projectDirectoryPath={project}"));
    }
    if let Some(set) = set {
        args.push(format!("--set={set}"));
    }
    args.extend(targets.iter().map(|target| format!("--target={target}")));
    Rerun {
        command: native_rerun_command(),
        args,
    }
}

fn entity_keys(value: JsonValue, kind: &str) -> Result<Vec<String>, String> {
    let items = value
        .as_array()
        .ok_or_else(|| format!("Expected uncovered {kind} JSON array"))?;
    let mut keys = items
        .iter()
        .filter_map(|item| item.get("key").and_then(JsonValue::as_str))
        .map(str::to_string)
        .collect::<Vec<_>>();
    keys.sort();
    keys.dedup();
    Ok(keys)
}

fn uncovered_for_sets(
    project: &Path,
    sets: &BTreeSet<Option<String>>,
) -> Result<Vec<Uncovered>, String> {
    let mut gaps = Vec::new();
    for set in sets {
        let mut feature_args = vec!["--features".to_string(), "--without-tests".to_string()];
        let mut variable_args = vec!["--variables".to_string(), "--without-tests".to_string()];
        if let Some(set) = set {
            feature_args.push(format!("--set={set}"));
            variable_args.push(format!("--set={set}"));
        }
        gaps.push(Uncovered {
            set: set.clone(),
            features: entity_keys(json_command(project, "list", feature_args)?, "features")?,
            variables: entity_keys(json_command(project, "list", variable_args)?, "variables")?,
        });
    }
    Ok(gaps)
}

/// Whether the Node.js CLI lists schema specs, which one from before them does not.
static LISTS_SCHEMA_SPECS: AtomicBool = AtomicBool::new(true);

fn list_tests_for_set(
    project: &Path,
    options: &TestOptions,
    set: Option<&str>,
    case_id: Option<&str>,
) -> Result<Vec<JsonValue>, String> {
    // Schema specs come too, validated with the schemas package the CLI was built with.
    let mut args = vec![
        "--tests".to_string(),
        "--execution-protocol".to_string(),
        "--apply-matrix".to_string(),
        "--execution-metadata".to_string(),
    ];
    if LISTS_SCHEMA_SPECS.load(Ordering::Relaxed) {
        args.push("--with-schemas".to_string());
    }
    if let Some(entity_type) = &options.entity_type {
        args.push(format!("--entityType={entity_type}"));
    }
    if let Some(set) = set {
        args.push(format!("--set={set}"));
    }
    if let Some(case_id) = case_id {
        args.push(format!("--case={case_id}"));
    }
    let listed = match json_command(project, "list", args.clone()) {
        // A CLI from before schema specs rejects the option, and has none to list.
        Err(error)
            if args.iter().any(|arg| arg == "--with-schemas")
                && error.contains("Unknown argument")
                && error.contains("with-schemas") =>
        {
            LISTS_SCHEMA_SPECS.store(false, Ordering::Relaxed);
            args.retain(|arg| arg != "--with-schemas");
            json_command(project, "list", args)?
        }
        listed => listed?,
    };
    parse_test_execution_protocol(listed)
}

/// A schema spec's assertion: validates its value with the registered schemas package
/// against the datafile its environment and Target build, under its context, as the
/// JavaScript CLI does, so a test proves what applications see.
fn schema_assertion(
    schema: &str,
    assertion: &JsonValue,
    datafile: Option<&crate::DatafileContent>,
    assertion_index: usize,
) -> Vec<ReportError> {
    let mut errors = Vec::new();
    let mut fail = |message: String, expected: JsonValue, actual: Option<JsonValue>| {
        errors.push(ReportError {
            message,
            error_type: Some("schema".into()),
            path: Some(vec![json!("assertions"), json!(assertion_index)]),
            expected: Some(expected),
            actual,
            details: None,
        });
    };
    let environment = assertion.get("environment").and_then(JsonValue::as_str);
    let target = assertion.get("target").and_then(JsonValue::as_str);
    let Some(datafile) = datafile else {
        let message = match (environment, target) {
            (Some(environment), Some(target)) => {
                format!("datafile not found for environment \"{environment}\" and target \"{target}\"")
            }
            (Some(environment), None) => format!("datafile not found for environment \"{environment}\""),
            (None, Some(target)) => format!("datafile not found for target \"{target}\""),
            (None, None) => "No datafile without an environment. When the project configures environments, add environment to the assertion.".to_string(),
        };
        fail(message, json!("datafile"), None);
        return errors;
    };
    let expected_constraints = assertion
        .get("expectedConstraints")
        .and_then(JsonValue::as_array)
        .cloned()
        .unwrap_or_default();
    let mut found: Vec<JsonValue> = Vec::new();
    let mut excluded_found: Vec<JsonValue> = Vec::new();
    if !datafile
        .sections
        .get("schemas")
        .and_then(JsonValue::as_object)
        .is_some_and(|schemas| schemas.contains_key(schema))
    {
        fail(
            undelivered_schema_message(schema, environment, target, datafile),
            json!(schema),
            None,
        );
    } else if let Some(validate) = super::schema_validator() {
        let f = crate::create_featurevisor(FeaturevisorOptions {
            datafile: Some(input(datafile.clone())),
            context: Some(context_from_json(assertion.get("context"))),
            sticky_features: assertion
                .get("stickyFeatures")
                .and_then(|value| serde_json::from_value(value.clone()).ok()),
            sticky_variables: assertion
                .get("stickyVariables")
                .and_then(|value| serde_json::from_value(value.clone()).ok()),
            log_level: Some(LogLevel::Fatal),
            ..Default::default()
        });
        let paths: Vec<JsonValue> = expected_constraints
            .iter()
            .map(|expected| expected.get("path").cloned().unwrap_or(JsonValue::Null))
            .collect();
        let checked = validate(
            &f,
            schema,
            assertion.get("value").unwrap_or(&JsonValue::Null),
            &paths,
        );
        f.close();
        found = checked.constraints;
        excluded_found = checked.excluded;
        check_issues(assertion, &checked.issues, &mut fail);
    } else {
        fail(
            "Schema specs need featurevisor-schemas. Run the CLI from it, with cargo run -p featurevisor-schemas --features cli --bin featurevisor.".into(),
            json!("featurevisor-schemas"),
            None,
        );
        return errors;
    }
    if let Some(expected) = assertion.get("expectedExcluded") {
        // Every field listed, and no other, in any order.
        let expected = expected.as_array().cloned().unwrap_or_default();
        let text = |path: &JsonValue| path.to_string();
        let found_text: Vec<String> = excluded_found.iter().map(text).collect();
        let expected_text: Vec<String> = expected.iter().map(text).collect();
        let mut lines: Vec<String> = expected_text
            .iter()
            .filter(|path| !found_text.contains(path))
            .map(|path| format!("       missing: {path}"))
            .collect();
        lines.extend(
            found_text
                .iter()
                .filter(|path| !expected_text.contains(path))
                .map(|path| format!("       unexpected: {path}")),
        );
        if !lines.is_empty() {
            fail(
                format!(
                    "The excluded fields differ from expectedExcluded:\n{}",
                    lines.join("\n")
                ),
                JsonValue::Array(expected),
                Some(JsonValue::Array(excluded_found.clone())),
            );
        }
    }
    if !expected_constraints.is_empty() {
        let lines = constraint_lines(&expected_constraints, &found);
        if !lines.is_empty() {
            fail(
                format!(
                    "The constraints differ from expectedConstraints:\n{}",
                    lines.join("\n")
                ),
                JsonValue::Array(expected_constraints),
                Some(JsonValue::Array(found)),
            );
        }
    }
    errors
}

/// Why an assertion's datafile lacks the schema it tests, for each way it can.
fn undelivered_schema_message(
    schema: &str,
    environment: Option<&str>,
    target: Option<&str>,
    datafile: &crate::DatafileContent,
) -> String {
    if let Some(target) = target {
        if datafile.schema_version == "2" {
            return format!("Target \"{target}\" builds datafiles with schema \"2\", which carry no schemas. Test schema \"{schema}\" without a target, or with one that builds schema \"4\".");
        }
        return format!("Target \"{target}\" does not deliver schema \"{schema}\". Tag the schema for it, or list it in its includeSchemas.");
    }
    // A datafile without a target carries every schema, so this one could not be read.
    let environment = environment
        .map(|environment| format!(" for environment \"{environment}\""))
        .unwrap_or_default();
    format!("The datafile{environment} lacks schema \"{schema}\", since its file could not be read. Run lint to see why.")
}

/// The constraints a spec can expect, in the order the contract lists them.
const CONSTRAINT_MEMBERS: [&str; 9] = [
    "required",
    "minLength",
    "maxLength",
    "min",
    "max",
    "step",
    "multiple",
    "minItems",
    "maxItems",
];

/// How each constraint a spec expects differs from what a form reads, with `undefined` for one
/// the field does not have, one line each, indented as the issues' lines are.
fn constraint_lines(expected: &[JsonValue], found: &[JsonValue]) -> Vec<String> {
    let mut lines = Vec::new();
    for (index, entry) in expected.iter().enumerate() {
        let Some(entry) = entry.as_object() else {
            continue;
        };
        if found.get(index).is_some_and(JsonValue::is_null) {
            lines.push(format!(
                "       {} names no field",
                entry.get("path").unwrap_or(&JsonValue::Null)
            ));
            continue;
        }
        let actual = found.get(index).and_then(JsonValue::as_object);
        let mut members: Vec<&str> = CONSTRAINT_MEMBERS.to_vec();
        members.extend(
            entry
                .keys()
                .map(String::as_str)
                .filter(|member| *member != "path" && !CONSTRAINT_MEMBERS.contains(member)),
        );
        for member in members {
            let Some(want) = entry.get(member) else {
                continue;
            };
            let mut got = actual.and_then(|actual| actual.get(member));
            if member == "required" && got.is_none() {
                got = Some(&JsonValue::Bool(false));
            }
            if got.is_some_and(|got| issue_value_equal(got, want)) {
                continue;
            }
            lines.push(format!(
                "       {} {member}: expected {want}, found {}",
                entry.get("path").unwrap_or(&JsonValue::Null),
                got.map_or_else(|| "undefined".to_string(), JsonValue::to_string)
            ));
        }
    }
    lines
}

/// Compares what the schemas package found with what an assertion expects of its validity and its issues.
fn check_issues(
    assertion: &JsonValue,
    issues: &[JsonValue],
    fail: &mut dyn FnMut(String, JsonValue, Option<JsonValue>),
) {
    let valid = issues.is_empty();
    if let Some(expected) = assertion
        .get("expectedToBeValid")
        .and_then(JsonValue::as_bool)
    {
        if expected != valid {
            let message = if valid {
                "Expected the value to be invalid, and it is valid.".to_string()
            } else {
                let count = if issues.len() == 1 {
                    "an issue".to_string()
                } else {
                    format!("{} issues", issues.len())
                };
                let lines: Vec<String> = issues
                    .iter()
                    .map(|issue| format!("       {}", issue_json(issue)))
                    .collect();
                format!(
                    "Expected the value to be valid, and it has {count}:\n{}",
                    lines.join("\n")
                )
            };
            fail(message, json!(expected), Some(json!(valid)));
        }
    }
    if let Some(expected_issues) = assertion
        .get("expectedIssues")
        .and_then(JsonValue::as_array)
    {
        // Each expected issue pairs with one issue found, and every issue found must be expected.
        let mut left = issues.to_vec();
        let mut missing = Vec::new();
        for expected in expected_issues {
            match left
                .iter()
                .position(|actual| issue_matches(expected, actual))
            {
                Some(index) => {
                    left.remove(index);
                }
                None => missing.push(expected),
            }
        }
        if !missing.is_empty() || !left.is_empty() {
            let lines: Vec<String> = missing
                .iter()
                .map(|issue| format!("       missing: {issue}"))
                .chain(
                    left.iter()
                        .map(|issue| format!("       unexpected: {}", issue_json(issue))),
                )
                .collect();
            fail(
                format!(
                    "The issues differ from expectedIssues:\n{}",
                    lines.join("\n")
                ),
                JsonValue::Array(expected_issues.clone()),
                Some(JsonValue::Array(issues.to_vec())),
            );
        }
    }
}

/// Whether an issue has every field an expected issue gives, params by JSON equality.
fn issue_matches(expected: &JsonValue, actual: &JsonValue) -> bool {
    let Some(expected) = expected.as_object() else {
        return false;
    };
    for field in ["path", "code", "mutation", "message"] {
        if let Some(value) = expected.get(field) {
            if !issue_value_equal(value, actual.get(field).unwrap_or(&JsonValue::Null)) {
                return false;
            }
        }
    }
    let Some(params) = expected.get("params").and_then(JsonValue::as_object) else {
        return true;
    };
    params.iter().all(|(name, value)| {
        actual
            .get("params")
            .and_then(|params| params.get(name))
            .is_some_and(|actual| issue_value_equal(value, actual))
    })
}

/// JSON equality, with numbers equal by value, as JavaScript compares them.
fn issue_value_equal(left: &JsonValue, right: &JsonValue) -> bool {
    match (left, right) {
        (JsonValue::Number(a), JsonValue::Number(b)) => a.as_f64() == b.as_f64(),
        (JsonValue::Array(a), JsonValue::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| issue_value_equal(a, b))
        }
        (JsonValue::Object(a), JsonValue::Object(b)) => {
            a.len() == b.len()
                && a.iter().all(|(key, value)| {
                    b.get(key)
                        .is_some_and(|other| issue_value_equal(value, other))
                })
        }
        _ => left == right,
    }
}

/// An issue's JSON, with its fields in the order the JavaScript CLI writes them.
fn issue_json(issue: &JsonValue) -> String {
    let parts: Vec<String> = ["path", "code", "mutation", "message", "params"]
        .into_iter()
        .filter_map(|key| {
            issue
                .get(key)
                .map(|value| format!("{}:{value}", json!(key)))
        })
        .collect();
    format!("{{{}}}", parts.join(","))
}

fn parse_test_execution_protocol(value: JsonValue) -> Result<Vec<JsonValue>, String> {
    let envelope = value
        .as_object()
        .ok_or_else(|| "Test execution protocol must be an object".to_string())?;
    if envelope.get("kind").and_then(JsonValue::as_str) != Some("featurevisor.test-execution") {
        return Err("Invalid test execution protocol kind".to_string());
    }
    if envelope.get("schemaVersion").and_then(JsonValue::as_u64) != Some(1) {
        return Err(format!(
            "Unsupported test execution protocol schemaVersion {}",
            envelope.get("schemaVersion").unwrap_or(&JsonValue::Null)
        ));
    }
    let tests = envelope
        .get("tests")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| "Test execution protocol tests must be an array".to_string())?;
    if let Some((index, _)) = tests.iter().enumerate().find(|(_, test)| !test.is_object()) {
        return Err(format!(
            "Test execution protocol tests[{index}] must be an object"
        ));
    }
    Ok(tests.clone())
}

fn list_tests(
    project: &Path,
    options: &TestOptions,
    sets: &[Option<String>],
) -> Result<Vec<JsonValue>, String> {
    if let Some(case_id) = options.case_id.as_deref() {
        if sets.len() == 1 {
            return list_tests_for_set(project, options, sets[0].as_deref(), Some(case_id));
        }
        for set in sets {
            let tests = list_tests_for_set(project, options, set.as_deref(), None)?;
            let matched = tests.iter().any(|test| {
                test.get("assertions")
                    .and_then(JsonValue::as_array)
                    .into_iter()
                    .flatten()
                    .any(|assertion| {
                        assertion
                            .get("_case")
                            .and_then(|value| value.get("id"))
                            .and_then(JsonValue::as_str)
                            == Some(case_id)
                    })
            });
            if matched {
                return list_tests_for_set(project, options, set.as_deref(), Some(case_id));
            }
        }
        return list_tests_for_set(project, options, sets[0].as_deref(), Some(case_id));
    }
    let mut tests = Vec::new();
    for set in sets {
        tests.extend(list_tests_for_set(project, options, set.as_deref(), None)?);
    }
    Ok(tests)
}

fn execute(options: &TestOptions) -> Result<TestReport, String> {
    let project = project_path(options.common.project_directory_path());
    let key_pattern = compile_pattern("--keyPattern", options.key_pattern.as_deref())?;
    let assertion_pattern =
        compile_pattern("--assertionPattern", options.assertion_pattern.as_deref())?;
    let requested_sets = project_sets(&project, options.set.as_deref())?;
    let tests = list_tests(&project, options, &requested_sets)?;
    let sets = requested_sets.into_iter().collect::<BTreeSet<_>>();

    let environments = project_environments(&project)?;
    let mut executions = HashMap::new();
    for set in &sets {
        let available = list_targets_for_set(&project, set.as_deref())?;
        let target_keys = if options.common.target.is_empty() {
            available
        } else {
            let selected = unique_targets(options.common.target.clone());
            for target in &selected {
                if !available.contains(target) {
                    return Err(format!("Unknown target \"{target}\""));
                }
            }
            selected
        };
        executions.insert(
            set.clone(),
            SetExecution {
                segments: project_segments(&project, set.as_deref())?,
                datafiles: build_test_datafiles(
                    &project,
                    &environments,
                    &target_keys,
                    options.common.inflate,
                    set.as_deref(),
                )?,
                target_keys,
            },
        );
    }

    let coverage = options
        .coverage
        .then(|| Arc::new(Mutex::new(BTreeSet::<CoverageSelection>::new())));
    let mut summary = Summary::default();
    let mut results = Vec::new();

    for test in tests {
        let (source, set, entity_type) = metadata(&test)?;
        let key = authored_test_key(&test, &entity_type);
        if key_pattern
            .as_ref()
            .is_some_and(|pattern| !pattern.is_match(key))
        {
            continue;
        }
        let execution = executions
            .get(&set)
            .ok_or_else(|| format!("Missing native execution state for set {set:?}"))?;
        let mut cases = Vec::new();
        let assertions = test
            .get("assertions")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| format!("Test {key:?} needs an assertions array"))?;

        // A spec lint refuses fails every case without building, reading or evaluating anything for
        // it, with the refusals of the case's own `_case.refusal`, or the spec's where it has none.
        let spec_refusal = test.get("_test").and_then(|meta| meta.get("refusal"));
        let spec_refused = spec_refusal
            .and_then(JsonValue::as_array)
            .is_some_and(|entries| !entries.is_empty());
        let refusals = |list: Option<&JsonValue>| -> Vec<(Vec<JsonValue>, String)> {
            list.and_then(JsonValue::as_array)
                .map(|entries| {
                    entries
                        .iter()
                        .map(|entry| {
                            let path: Vec<JsonValue> = entry
                                .get("path")
                                .and_then(JsonValue::as_array)
                                .cloned()
                                .unwrap_or_default();
                            let message = entry
                                .get("message")
                                .and_then(JsonValue::as_str)
                                .unwrap_or_default();
                            let place = path
                                .iter()
                                .map(|part| {
                                    part.as_str()
                                        .map_or_else(|| part.to_string(), str::to_string)
                                })
                                .collect::<Vec<_>>()
                                .join(".");
                            let text = if place.is_empty() {
                                format!("{source}: {message}")
                            } else {
                                format!("{source}, {place}: {message}")
                            };
                            (path, text)
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let refusal = refusals(spec_refusal);
        let refused = |path: Vec<JsonValue>, message: String| ReportError {
            message,
            error_type: Some("spec".into()),
            path: Some(path),
            expected: None,
            actual: None,
            details: Some(json!({ "code": "invalid_test_spec" })),
        };

        for assertion in assertions {
            if spec_refused {
                let (id, matrix_values, _) = case_metadata(assertion)?;
                let own = refusals(assertion.get("_case").and_then(|case| case.get("refusal")));
                let own = if own.is_empty() { refusal.clone() } else { own };
                cases.push(CaseResult {
                    id: id.clone(),
                    description: assertion
                        .get("description")
                        .and_then(JsonValue::as_str)
                        .map(str::to_string),
                    environment: None,
                    target: None,
                    context: JsonValue::Object(Map::new()),
                    matrix_values,
                    passed: false,
                    errors: own
                        .iter()
                        .map(|(path, text)| refused(path.clone(), text.clone()))
                        .collect(),
                    rerun: rerun(
                        &id,
                        options.common.project_directory_path.as_deref(),
                        set.as_deref(),
                        &unique_targets(options.common.target.clone()),
                    ),
                });
                continue;
            }
            if assertion
                .get("target")
                .and_then(JsonValue::as_str)
                .is_some_and(|target| !execution.target_keys.iter().any(|key| key == target))
            {
                continue;
            }
            if assertion_pattern.as_ref().is_some_and(|pattern| {
                !pattern.is_match(
                    assertion
                        .get("description")
                        .and_then(JsonValue::as_str)
                        .unwrap_or(""),
                )
            }) {
                continue;
            }
            let (id, matrix_values, assertion_index) = case_metadata(assertion)?;
            let errors = run_assertion(
                &test,
                assertion,
                &AssertionExecution {
                    options,
                    set: set.as_deref(),
                    target_keys: &execution.target_keys,
                    datafiles: &execution.datafiles,
                    segments: &execution.segments,
                    coverage: coverage.as_ref(),
                    assertion_index,
                },
            )?;
            let passed = errors.is_empty();
            cases.push(CaseResult {
                id: id.clone(),
                description: assertion
                    .get("description")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string),
                environment: assertion
                    .get("environment")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string),
                target: assertion
                    .get("target")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string),
                context: assertion
                    .get("context")
                    .cloned()
                    .filter(JsonValue::is_object)
                    .unwrap_or_else(|| JsonValue::Object(Map::new())),
                matrix_values,
                passed,
                errors,
                rerun: rerun(
                    &id,
                    options.common.project_directory_path.as_deref(),
                    set.as_deref(),
                    &unique_targets(options.common.target.clone()),
                ),
            });
        }
        if cases.is_empty() && spec_refused {
            // A spec without an expanded assertion fails as one case.
            cases.push(CaseResult {
                id: String::new(),
                description: None,
                environment: None,
                target: None,
                context: JsonValue::Object(Map::new()),
                matrix_values: JsonValue::Object(Map::new()),
                passed: false,
                errors: refusal
                    .iter()
                    .map(|(path, text)| refused(path.clone(), text.clone()))
                    .collect(),
                rerun: rerun(
                    "",
                    options.common.project_directory_path.as_deref(),
                    set.as_deref(),
                    &unique_targets(options.common.target.clone()),
                ),
            });
        }
        if cases.is_empty() {
            continue;
        }
        let passed = cases.iter().all(|case| case.passed);
        let passed_cases = cases.iter().filter(|case| case.passed).count();
        let failed_cases = cases.len() - passed_cases;
        let spec_counts = if entity_type == "scenario" {
            &mut summary.scenario_specs
        } else {
            &mut summary.entity_specs
        };
        if passed {
            spec_counts.passed += 1;
            summary.specs.passed += 1;
        } else {
            spec_counts.failed += 1;
            summary.specs.failed += 1;
        }
        let case_counts = if entity_type == "scenario" {
            &mut summary.scenario_cases
        } else {
            &mut summary.entity_assertions
        };
        case_counts.passed += passed_cases;
        case_counts.failed += failed_cases;
        summary.assertions.passed += passed_cases;
        summary.assertions.failed += failed_cases;
        results.push(SpecResult {
            key: key.to_string(),
            entity_type,
            source,
            set,
            passed,
            cases,
        });
    }

    let mut errors = Vec::new();
    if summary.specs.passed + summary.specs.failed == 0 {
        errors.push(ReportError::message(
            "No test specs matched the requested filters",
        ));
    }
    let selections = coverage.as_ref().map(|values| {
        values
            .lock()
            .map(|values| values.iter().cloned().collect())
            .unwrap_or_default()
    });
    let passed = summary.specs.failed == 0 && errors.is_empty();
    Ok(TestReport {
        schema_version: 1,
        runner: "rust",
        passed,
        summary,
        results,
        errors,
        uncovered: if options.uncovered {
            Some(uncovered_for_sets(&project, &sets)?)
        } else {
            None
        },
        coverage: selections.map(|selections| Coverage {
            mode: "observed-selections",
            selections,
        }),
    })
}

fn empty_report(message: &str, options: &TestOptions) -> TestReport {
    TestReport {
        schema_version: 1,
        runner: "rust",
        passed: false,
        summary: Summary::default(),
        results: Vec::new(),
        errors: vec![ReportError::message(message)],
        uncovered: options.uncovered.then(Vec::new),
        coverage: options.coverage.then(|| Coverage {
            mode: "observed-selections",
            selections: Vec::new(),
        }),
    }
}

fn shell_arg(value: &str) -> String {
    if value
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || "_-./=:".contains(character))
    {
        value.to_string()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

#[cfg(windows)]
fn power_shell_arg(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn format_human_path(path: &[JsonValue]) -> String {
    path.iter()
        .map(|part| {
            part.as_u64()
                .map(|number| (number + 1).to_string())
                .or_else(|| part.as_str().map(str::to_string))
                .unwrap_or_else(|| part.to_string())
        })
        .collect::<Vec<_>>()
        .join(".")
}

fn humanise_child_message(message: &str) -> String {
    let Some(start) = message.find("children[") else {
        return message.to_string();
    };
    let index_start = start + "children[".len();
    let Some(offset) = message[index_start..].find(']') else {
        return message.to_string();
    };
    let end = index_start + offset;
    let Ok(index) = message[index_start..end].parse::<usize>() else {
        return message.to_string();
    };
    let rest = &message[end + 1..];
    let rest = rest
        .strip_prefix('.')
        .map(|value| format!(", {value}"))
        .unwrap_or_else(|| rest.to_string());
    format!("{}Child {}{rest}", &message[..start], index + 1)
}

fn format_case_label(case: &CaseResult, index: usize) -> String {
    let mut label = case
        .description
        .clone()
        .unwrap_or_else(|| format!("assertion {}", index + 1));
    let mut details = Vec::new();
    if let Some(values) = case.matrix_values.as_object() {
        if !values.is_empty() {
            details.push(format!(
                "matrix {}",
                values
                    .iter()
                    .map(|(key, value)| format!("{key}={value}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    if let Some(target) = &case.target {
        details.push(format!("target {target}"));
    }
    if !details.is_empty() {
        label.push_str(&format!(" ({})", details.join("; ")));
    }
    label
}

fn format_coverage_selection(selection: &CoverageSelection) -> String {
    let mut owner = if let Some(feature) = &selection.feature_key {
        format!("feature {feature}")
    } else {
        format!(
            "global variable {}",
            selection.variable_key.as_deref().unwrap_or("")
        )
    };
    if selection.feature_key.is_some() {
        if let Some(variable) = &selection.variable_key {
            owner.push_str(&format!(" variable {variable}"));
        }
    }
    let scope = [
        selection.set.as_ref().map(|value| format!("set {value}")),
        selection
            .environment
            .as_ref()
            .map(|value| format!("environment {value}")),
        selection
            .target
            .as_ref()
            .map(|value| format!("target {value}")),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    if !scope.is_empty() {
        owner.push_str(&format!(" ({})", scope.join(", ")));
    }
    let mut parts = Vec::new();
    if let Some(rule) = &selection.rule_key {
        parts.push(format!("rule {rule}"));
    }
    if let Some(variation) = &selection.variation {
        parts.push(format!("variation {}", json!(variation)));
    }
    if let Some(path) = &selection.override_path {
        parts.push(format!("override {}", path.join(" > ")));
    } else if let Some(index) = selection.override_index {
        parts.push(format!("override {}", index + 1));
    }
    format!("{owner}: {}", parts.join(", "))
}

fn shell_rerun_command(command: &str) -> String {
    if command == CARGO_RERUN_COMMAND {
        command.to_string()
    } else {
        shell_arg(command)
    }
}

fn print_human(report: &TestReport, options: &TestOptions) {
    if !options.common.quiet {
        for result in &report.results {
            if !result.passed || !options.only_failures {
                let label = if result.entity_type == "scenario" {
                    "scenario "
                } else {
                    ""
                };
                println!(
                    "{} {label}{}{}",
                    if result.passed { "PASS" } else { "FAIL" },
                    result.key,
                    result
                        .set
                        .as_ref()
                        .map(|set| format!(" [set {set}]"))
                        .unwrap_or_default()
                );
            }
            for (index, case) in result.cases.iter().enumerate() {
                if options.only_failures && case.passed {
                    continue;
                }
                let mark = if case.passed { "✔" } else { "✘" };
                eprintln!("  {mark} {}", format_case_label(case, index));
                for error in &case.errors {
                    let check = error
                        .details
                        .as_ref()
                        .and_then(|details| details.get("checkKey"))
                        .and_then(JsonValue::as_str);
                    let path = error.path.as_ref().map(|path| format_human_path(path));
                    if error.error_type.as_deref() == Some("check") {
                        let label = check
                            .map(|key| format!("check \"{key}\""))
                            .unwrap_or_else(|| "check".to_string());
                        eprintln!("    => {label}: {}", humanise_child_message(&error.message));
                    } else {
                        eprintln!("    => {}", humanise_child_message(&error.message));
                    }
                    if let Some(path) = path {
                        eprintln!("       at {path}");
                    }
                }
                if !case.passed {
                    #[cfg(windows)]
                    eprintln!(
                        "  Rerun (PowerShell): {} {}",
                        power_shell_arg(&case.rerun.command),
                        case.rerun
                            .args
                            .iter()
                            .map(|arg| power_shell_arg(arg))
                            .collect::<Vec<_>>()
                            .join(" ")
                    );
                    #[cfg(not(windows))]
                    eprintln!(
                        "  Rerun (POSIX shell): {} {}",
                        shell_rerun_command(&case.rerun.command),
                        case.rerun
                            .args
                            .iter()
                            .map(|arg| shell_arg(arg))
                            .collect::<Vec<_>>()
                            .join(" ")
                    );
                }
            }
        }
    }
    println!("\n---");
    println!(
        "Entity specs: {} passed, {} failed",
        report.summary.entity_specs.passed, report.summary.entity_specs.failed
    );
    println!(
        "Entity assertions: {} passed, {} failed",
        report.summary.entity_assertions.passed, report.summary.entity_assertions.failed
    );
    println!(
        "Scenario specs: {} passed, {} failed",
        report.summary.scenario_specs.passed, report.summary.scenario_specs.failed
    );
    println!(
        "Scenario cases: {} passed, {} failed",
        report.summary.scenario_cases.passed, report.summary.scenario_cases.failed
    );
    println!(
        "Total cases: {} passed, {} failed",
        report.summary.assertions.passed, report.summary.assertions.failed
    );
    if let Some(uncovered) = &report.uncovered {
        println!("\nDefinitions without associated specs (not evaluation coverage):");
        for entry in uncovered {
            if let Some(set) = &entry.set {
                println!("  Set: {set}");
            }
            println!(
                "  Features: {}",
                if entry.features.is_empty() {
                    "none".to_string()
                } else {
                    entry.features.join(", ")
                }
            );
            println!(
                "  Global variables: {}",
                if entry.variables.is_empty() {
                    "none".to_string()
                } else {
                    entry.variables.join(", ")
                }
            );
        }
    }
    if let Some(coverage) = &report.coverage {
        println!("\nObserved rule and override selections (not branch coverage):");
        if coverage.selections.is_empty() {
            println!("  No selections observed");
        }
        for selection in &coverage.selections {
            println!("  {}", format_coverage_selection(selection));
        }
    }
}

pub fn run(options: TestOptions) -> Result<(), String> {
    let result = execute(&options);
    let report = match result {
        Ok(report) => report,
        Err(error) => {
            if options.json {
                let report = empty_report(&error, &options);
                let output = if options.pretty {
                    serde_json::to_string_pretty(&report)
                } else {
                    serde_json::to_string(&report)
                }
                .map_err(|serialization| serialization.to_string())?;
                println!("{output}");
            }
            return Err(error);
        }
    };
    if options.json {
        let output = if options.pretty {
            serde_json::to_string_pretty(&report)
        } else {
            serde_json::to_string(&report)
        }
        .map_err(|error| error.to_string())?;
        println!("{output}");
    } else {
        print_human(&report, &options);
    }
    if report.passed {
        Ok(())
    } else {
        Err(report
            .errors
            .first()
            .map(|error| error.message.clone())
            .unwrap_or_else(|| format!("{} test specs failed", report.summary.specs.failed)))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_constraint_path_that_names_no_field_fails() {
        let expected = [json!({"path":["nmae"]})];
        assert_eq!(
            super::constraint_lines(&expected, &[serde_json::Value::Null]),
            [r#"       ["nmae"] names no field"#]
        );
        assert!(super::constraint_lines(&expected, &[json!({})]).is_empty());
    }

    use super::{
        authored_check_base, authored_test_key, check_report_errors, compile_pattern,
        format_case_label, format_coverage_selection, format_human_path, humanise_child_message,
        native_rerun_command, parse_test_execution_protocol, preflight_assertion_tree,
        shell_rerun_command, CaseResult, CoverageSelection, Rerun, CARGO_RERUN_COMMAND,
    };
    use crate::cli::test_checks::{
        CheckAssertionOutcome, CheckFailure, CheckResolver, EvaluatedCheck,
    };
    use crate::{DatafileContent, VariableValue};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct NoGetterResolver(AtomicUsize);

    #[test]
    fn segment_owners_use_sdk_dependencies_compiled_paths_target_specialization_and_real_coverage()
    {
        use super::{datafile_key, run_assertion, AssertionExecution, CoverageSelection};
        use clap::Parser;
        use std::collections::{BTreeSet, HashMap};
        use std::sync::{Arc, Mutex};
        let cli = crate::cli::Cli::try_parse_from(["featurevisor", "test"]).unwrap();
        let Some(crate::cli::Command::Test(options)) = cli.command else {
            panic!("test options");
        };
        let datafile: DatafileContent = serde_json::from_value(json!({
            "schemaVersion":"4","revision":"segment-sdk","segments":{"specialized":{"conditions":"*"}},
            "features":{"gate":{"bucketBy":"userId","traffic":[{"key":"half","conditions":"*","percentage":50000}]}},
            "variables":{"policy":{"type":"object","defaultValue":{"limit":1}}}
        })).unwrap();
        let datafiles = [(
            datafile_key(Some("production"), Some("web")),
            datafile.clone(),
        )]
        .into();
        let fallback = HashMap::new();
        let coverage = Arc::new(Mutex::new(BTreeSet::<CoverageSelection>::new()));
        let execution = AssertionExecution {
            options: &options,
            set: None,
            target_keys: &[],
            datafiles: &datafiles,
            segments: &fallback,
            coverage: Some(&coverage),
            assertion_index: 0,
        };
        let spec = json!({"segment":"eligible","_segments":{
            "eligible":{"conditions":["alias",{"variable":"policy","path":["limit"],"operator":"equals","value":1}]},
            "alias":{"conditions":{"feature":"gate"}},
            "specialized":{"conditions":{"attribute":"country","operator":"equals","value":"nl"}}
        }});
        let mut assertion = json!({"environment":"production","target":"web","context":{"country":"us"},"at":25,"expectedToMatch":true});
        assert!(run_assertion(&spec, &assertion, &execution)
            .unwrap()
            .is_empty());
        assertion["at"] = json!(75);
        assertion["expectedToMatch"] = json!(false);
        assert!(run_assertion(&spec, &assertion, &execution)
            .unwrap()
            .is_empty());
        assertion["stickyFeatures"] = json!({"gate":{"enabled":true}});
        assertion["expectedToMatch"] = json!(true);
        assert!(run_assertion(&spec, &assertion, &execution)
            .unwrap()
            .is_empty());
        let mut specialized = spec.clone();
        specialized["segment"] = json!("specialized");
        assert!(run_assertion(&specialized, &assertion, &execution)
            .unwrap()
            .is_empty());
        assert!(coverage
            .lock()
            .unwrap()
            .iter()
            .all(|s| s.feature_key.as_deref() == Some("gate")));
        assert!(!coverage.lock().unwrap().is_empty());
        let mut missing = spec;
        missing["_segments"]["alias"]["conditions"] = json!({"feature":"missing"});
        assert!(run_assertion(&missing, &assertion, &execution)
            .unwrap_err()
            .contains("absent from the selected datafile"));
    }

    #[test]
    fn ordinary_assertions_report_typed_values_and_authored_paths() {
        use super::{datafile_key, run_assertion, AssertionExecution, TestOptions};
        use clap::Parser;
        let cli = crate::cli::Cli::try_parse_from(["featurevisor", "test"]).unwrap();
        let Some(crate::cli::Command::Test(options)) = cli.command else {
            panic!("test options")
        };
        let options: TestOptions = options;
        let datafile: DatafileContent = serde_json::from_value(json!({
            "schemaVersion":"2", "revision":"report", "segments":{"all":{"conditions":"*"}},
            "features":{"subject":{"bucketBy":"userId","traffic":[],
                "force":[{"segments":"*","enabled":true,"variation":"control"}],
                "variations":[{"value":"control"}],
                "variablesSchema":{"limit":{"type":"integer","defaultValue":12}}
            }},
            "variables":{"message":{"type":"string","defaultValue":"actual"}}
        }))
        .unwrap();
        let datafiles = [(datafile_key(None, None), datafile.clone())].into();
        let execution = AssertionExecution {
            options: &options,
            set: None,
            target_keys: &[],
            datafiles: &datafiles,
            segments: &datafile.segments,
            coverage: None,
            assertion_index: 4,
        };
        let expectation = json!({
            "expectedToBeEnabled":false, "expectedVariation":"treatment",
            "expectedVariables":{"limit":99},
            "expectedEvaluations":{"flag":{"enabled":false},"variation":{"variation":{"value":"treatment"}},
                "variables":{"limit":{"variableValue":99}}}
        });
        let mut assertion = expectation.clone();
        assertion["children"] = json!([expectation]);
        let errors = run_assertion(&json!({"feature":"subject"}), &assertion, &execution).unwrap();
        assert_eq!(errors.len(), 12);
        for (child, offset) in [(false, 0), (true, 6)] {
            let mut base = vec![json!("assertions"), json!(4)];
            if child {
                base.extend([json!("children"), json!(0)]);
            }
            for (index, kind, suffix, expected, actual) in [
                (
                    0,
                    "flag",
                    json!(["expectedToBeEnabled"]),
                    json!(false),
                    json!(true),
                ),
                (
                    1,
                    "variation",
                    json!(["expectedVariation"]),
                    json!("treatment"),
                    json!("control"),
                ),
                (
                    2,
                    "variable",
                    json!(["expectedVariables", "limit"]),
                    json!(99),
                    json!(12),
                ),
                (
                    3,
                    "evaluation",
                    json!(["expectedEvaluations", "flag", "enabled"]),
                    json!(false),
                    json!(true),
                ),
                (
                    4,
                    "evaluation",
                    json!(["expectedEvaluations", "variation", "variation"]),
                    json!({"value":"treatment"}),
                    json!({"value":"control"}),
                ),
                (
                    5,
                    "evaluation",
                    json!(["expectedEvaluations", "variables", "limit", "variableValue"]),
                    json!(99),
                    json!(12),
                ),
            ] {
                let error = serde_json::to_value(&errors[offset + index]).unwrap();
                assert_eq!(error["type"], kind);
                assert_eq!(error["expected"], expected);
                assert_eq!(error["actual"], actual);
                let path: Vec<_> = base
                    .iter()
                    .chain(suffix.as_array().unwrap())
                    .cloned()
                    .collect();
                assert_eq!(error["path"], json!(path));
            }
        }
        let errors = run_assertion(
            &json!({"segment":"all"}),
            &json!({"expectedToMatch":false}),
            &execution,
        )
        .unwrap();
        let error = serde_json::to_value(&errors[0]).unwrap();
        assert_eq!(error["type"], "segment");
        assert_eq!(error["path"], json!(["assertions", 4, "expectedToMatch"]));
        assert_eq!(
            (error["expected"].clone(), error["actual"].clone()),
            (json!(false), json!(true))
        );

        let expectation =
            json!({"expectedValue":"wanted","expectedEvaluation":{"variableValue":"wanted"}});
        let mut assertion = expectation.clone();
        assertion["children"] = json!([expectation]);
        let errors = run_assertion(&json!({"variable":"message"}), &assertion, &execution).unwrap();
        assert_eq!(errors.len(), 4);
        for (index, error) in errors.iter().enumerate() {
            let error = serde_json::to_value(error).unwrap();
            let mut path = vec![json!("assertions"), json!(4)];
            if index >= 2 {
                path.extend([json!("children"), json!(0)]);
            }
            if index % 2 == 0 {
                path.push(json!("expectedValue"));
            } else {
                path.extend([json!("expectedEvaluation"), json!("variableValue")]);
            }
            assert_eq!(error["path"], json!(path));
            assert_eq!(
                error["type"],
                if index % 2 == 0 {
                    "variable"
                } else {
                    "evaluation"
                }
            );
            assert_eq!(error["expected"], "wanted");
            assert_eq!(error["actual"], "actual");
        }
    }

    impl CheckResolver for NoGetterResolver {
        fn global_variable(&self, _variable: &str) -> Result<Option<VariableValue>, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }
        fn feature_variable(
            &self,
            _feature: &str,
            _variable: &str,
        ) -> Result<Option<VariableValue>, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }
        fn feature_enabled(&self, _feature: &str) -> Result<bool, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(false)
        }
        fn feature_variation(&self, _feature: &str) -> Result<Option<String>, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        }
    }

    #[test]
    fn execution_protocol_rejects_unversioned_and_malformed_envelopes() {
        assert_eq!(
            parse_test_execution_protocol(json!({
                "kind":"featurevisor.test-execution", "schemaVersion":1, "tests":[{}]
            }))
            .unwrap()
            .len(),
            1
        );
        for invalid in [
            json!([]),
            json!({}),
            json!({"kind":null,"schemaVersion":1,"tests":[]}),
            json!({"kind":"wrong","schemaVersion":1,"tests":[]}),
            json!({"kind":"featurevisor.test-execution","tests":[]}),
            json!({"kind":"featurevisor.test-execution","schemaVersion":null,"tests":[]}),
            json!({"kind":"featurevisor.test-execution","schemaVersion":"1","tests":[]}),
            json!({"kind":"featurevisor.test-execution","schemaVersion":2,"tests":[]}),
            json!({"kind":"featurevisor.test-execution","schemaVersion":1,"tests":null}),
            json!({"kind":"featurevisor.test-execution","schemaVersion":1,"tests":[null]}),
        ] {
            assert!(parse_test_execution_protocol(invalid).is_err());
        }
    }

    #[test]
    fn assertion_tree_preflight_rejects_children_and_skipped_references_without_getters() {
        let datafile: DatafileContent = serde_json::from_value(json!({
            "schemaVersion":"2", "revision":"preflight", "segments":{},
            "features":{"checkout":{"bucketBy":"userId","traffic":[]}},
            "variables":{"subject":{"type":"string","defaultValue":"ready"}}
        }))
        .unwrap();
        let assertions = [
            json!({
                "expectedValue":"ready",
                "checks":[{"operator":"exists"}],
                "children":[{"checks":[{"feature":"missing","enabled":false}]}]
            }),
            json!({"checks":[{"feature":"omitted","enabled":false}]}),
            json!({"checks":[{"operator":"equals","compareTo":{"variable":"missing"}}]}),
            json!({"checks":[{"or":[
                {"operator":"exists"},
                {"not":[{"feature":"missing","enabled":false}]}
            ]}]}),
            json!({"checks":[{"operator":"exists"}],"children":["invalid"]}),
        ];
        for assertion in assertions {
            let resolver = NoGetterResolver(AtomicUsize::new(0));
            let errors = preflight_assertion_tree(
                &assertion,
                Some("subject"),
                &resolver,
                &datafile,
                false,
                0,
            );
            assert!(!errors.is_empty(), "{assertion}");
            assert_eq!(resolver.0.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn test_filters_are_case_insensitive_regular_expressions() {
        let pattern = compile_pattern("--keyPattern", Some(r"^features\.pricing$")).unwrap();
        assert!(pattern.unwrap().is_match("FEATURES.PRICING"));
    }

    #[test]
    fn key_pattern_matches_authored_entity_key_instead_of_transport_key() {
        let test = json!({
            "key": "variables.mutationConformance.spec",
            "variable": "mutationConformance"
        });
        let key = authored_test_key(&test, "variable");
        let pattern = compile_pattern("--keyPattern", Some(r"^mutationConformance$"))
            .unwrap()
            .unwrap();

        assert_eq!(key, "mutationConformance");
        assert!(pattern.is_match(key));
        assert!(!pattern.is_match(test["key"].as_str().unwrap()));
    }

    #[test]
    fn invalid_test_filter_is_reported_before_running_the_command() {
        let error = compile_pattern("--keyPattern", Some("[")).unwrap_err();
        assert!(error.starts_with("Invalid --keyPattern:"));
    }

    #[test]
    fn reruns_use_an_unambiguous_shell_safe_native_launcher() {
        assert_ne!(native_rerun_command(), "featurevisor");
        assert_eq!(
            shell_rerun_command("/tmp/native runner/featurevisor"),
            "'/tmp/native runner/featurevisor'"
        );
        assert_eq!(
            shell_rerun_command(CARGO_RERUN_COMMAND),
            CARGO_RERUN_COMMAND
        );
    }

    #[test]
    fn human_report_uses_one_based_paths_and_readable_labels() {
        assert_eq!(
            humanise_child_message("children[0].expectedValue expected 1, got 2"),
            "Child 1, expectedValue expected 1, got 2"
        );
        let case = CaseResult {
            id: "opaque".to_string(),
            description: Some("runs".to_string()),
            environment: None,
            target: Some("beta".to_string()),
            context: json!({}),
            matrix_values: json!({"country": "nl"}),
            passed: false,
            errors: vec![],
            rerun: Rerun {
                command: "featurevisor".to_string(),
                args: vec![],
            },
        };
        assert_eq!(
            format_case_label(&case, 0),
            "runs (matrix country=\"nl\"; target beta)"
        );
        assert_eq!(
            format_human_path(&[json!("assertions"), json!(0), json!("checks"), json!(2)]),
            "assertions.1.checks.3"
        );
        let selection = CoverageSelection {
            set: None,
            environment: None,
            target: None,
            feature_key: Some("checkout".to_string()),
            variable_key: Some("label".to_string()),
            rule_key: Some("all".to_string()),
            variation: None,
            override_path: None,
            override_index: Some(1),
        };
        assert_eq!(
            format_coverage_selection(&selection),
            "feature checkout variable label: rule all, override 2"
        );
    }

    #[test]
    fn structured_check_paths_do_not_depend_on_literal_names() {
        let outcome = || CheckAssertionOutcome {
            failures: vec!["entity checks[1] failed".to_string()],
            report_failures: vec![CheckFailure {
                message: "entity checks[1] failed".to_string(),
                expected: json!(true),
                actual: json!(false),
                check_index: Some(0),
                check_key: Some("named checks[1]".to_string()),
                check_description: None,
                evaluated: vec![EvaluatedCheck {
                    path: vec![json!(0), json!("and"), json!(1)],
                    key: None,
                    description: None,
                    reference: json!({"variable":"minimum"}),
                    property: None,
                    operator: "lessThanOrEquals".to_string(),
                    expected: json!(10),
                    actual: json!(12),
                    actual_missing: Some(false),
                    expected_missing: Some(false),
                    compare_to: Some(json!({"variable":"maximum"})),
                }],
            }],
            had_error: false,
        };
        let errors = check_report_errors(outcome(), &authored_check_base(false, 3, None));
        assert_eq!(
            errors[0].path,
            Some(vec![
                json!("assertions"),
                json!(3),
                json!("checks"),
                json!(0)
            ])
        );
        assert_eq!(
            errors[0].details.as_ref().unwrap()["evaluated"][0]["path"],
            json!(["assertions", 3, "checks", 0, "and", 1])
        );

        let scenario_errors = check_report_errors(outcome(), &authored_check_base(true, 3, None));
        assert_eq!(
            scenario_errors[0].path,
            Some(vec![json!("checks"), json!(0)])
        );
        assert_eq!(
            scenario_errors[0].details.as_ref().unwrap()["evaluated"][0]["path"],
            json!(["checks", 0, "and", 1])
        );
        assert_eq!(
            scenario_errors[0].details.as_ref().unwrap()["checkKey"],
            json!("named checks[1]")
        );
    }

    #[test]
    fn constraints_that_differ_are_told_by_member_with_undefined_for_what_a_field_lacks() {
        let expected = vec![
            json!({"path": ["taxId"], "required": true, "maxLength": 10}),
            json!({"path": ["name"], "required": false, "min": 1.0}),
        ];
        let found = vec![json!({"maxLength": 10.0}), json!({"min": 1})];
        assert_eq!(
            super::constraint_lines(&expected, &found),
            ["       [\"taxId\"] required: expected true, found false"]
        );
        let missing = super::constraint_lines(&expected, &[]);
        assert_eq!(
            missing,
            [
                "       [\"taxId\"] required: expected true, found false",
                "       [\"taxId\"] maxLength: expected 10, found undefined",
                "       [\"name\"] min: expected 1.0, found undefined",
            ]
        );
    }
}
