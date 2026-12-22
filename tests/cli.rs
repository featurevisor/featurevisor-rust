#![cfg(feature = "cli")]

use clap::Parser;
use featurevisor::cli::{Cli, Command};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command as ProcessCommand;

#[test]
fn legacy_flags_are_accepted_and_targets_are_repeatable() {
    let cli = Cli::try_parse_from([
        "featurevisor",
        "test",
        "--with-scopes",
        "--with-tags",
        "--schemaVersion",
        "1",
        "--target",
        "web",
        "--target",
        "mobile",
    ])
    .unwrap();
    match cli.command.unwrap() {
        Command::Test(options) => {
            assert!(options.common.with_scopes);
            assert!(options.common.with_tags);
            assert_eq!(options.common.schema_version.as_deref(), Some("1"));
            assert_eq!(
                options.common.target,
                vec!["web".to_string(), "mobile".to_string()]
            );
        }
        _ => panic!("expected test command"),
    }
}

#[test]
fn benchmark_rejects_variation_and_variable_together() {
    let result = Cli::try_parse_from([
        "featurevisor",
        "benchmark",
        "--feature",
        "checkout",
        "--variation",
        "--variable",
        "title",
    ]);
    assert!(result.is_err());
}

#[test]
fn scenario_entity_filter_is_parsed() {
    let cli = Cli::try_parse_from([
        "featurevisor",
        "test",
        "--entityType=scenario",
        "--set=staging",
        "--json",
        "--pretty",
        "--case=case-id",
        "--coverage",
        "--uncovered",
    ])
    .unwrap();
    match cli.command.unwrap() {
        Command::Test(options) => {
            assert_eq!(options.entity_type.as_deref(), Some("scenario"));
            assert_eq!(options.set.as_deref(), Some("staging"));
            assert!(options.json);
            assert!(options.pretty);
            assert_eq!(options.case_id.as_deref(), Some("case-id"));
            assert!(options.coverage);
            assert!(options.uncovered);
        }
        _ => panic!("expected test command"),
    }
}

#[test]
fn native_runner_dispatches_scenarios_and_returns_failure_exit_code() {
    let temp = std::env::temp_dir().join(format!(
        "featurevisor-rust-cli-checks-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&temp);
    fs::create_dir_all(&temp).unwrap();
    let npx = temp.join("npx");
    let log = temp.join("calls.log");
    fs::write(
        &npx,
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$RUNNER_LOG"
emit_tests() { printf '{"kind":"featurevisor.test-execution","schemaVersion":1,"tests":%s}\n' "$1"; }
case "$*" in
  *"config --json"*) printf '%s\n' '{"environments":["production"]}' ;;
  *"list --segments --json"*) printf '%s\n' '[]' ;;
  *"list --targets --json"*) printf '%s\n' '[{"key":"checkout"}]' ;;
  *"list --features --without-tests --json"*) printf '%s\n' '[{"key":"unused"}]' ;;
  *"list --variables --without-tests --json"*) printf '%s\n' '[{"key":"unusedValue"}]' ;;
  *"list --tests"*)
    case "$*" in *"--execution-protocol"*) ;; *) exit 16 ;; esac
    if [ "$RUNNER_CASE" = old-cli ]; then case "$*" in *"--with-schemas"*) printf '%s\n' '{"error":{"code":"invalid_cli_arguments","message":"Unknown arguments: with-schemas, withSchemas","details":{}}}' >&2; exit 1 ;; esac; fi
    if [ "$RUNNER_CASE" = protocol ]; then printf '%s\n' '[]'; exit 0; fi
    if [ "$RUNNER_CASE" = report ]; then case "$*" in *"--case=case-native"*) ;; *) exit 15 ;; esac; fi
    if [ "$RUNNER_CASE" = malformed ]; then emit_tests '[{"key":"scenario-native","scenario":"native","_test":{"source":"tests/scenarios/native.spec.yml","set":null,"entityType":"scenario"},"assertions":[{"environment":"production","_case":{"id":"case-malformed","assertionIndex":0,"matrixIndex":null,"matrixValues":{}}}]}]'; exit 0; fi
    if [ "$RUNNER_CASE" = refused ]; then emit_tests '[{"key":"scenario-native","scenario":"native","_test":{"source":"tests/scenarios/native.spec.yml","set":null,"entityType":"scenario","refusal":[{"path":["assertions",0,"description"],"message":"Unknown matrix value \"row.plan\""}]},"assertions":[{"environment":"production","description":"The ${{ row.plan }} plan","_case":{"id":"case-refused","assertionIndex":0,"matrixIndex":null,"matrixValues":{},"refusal":[{"path":["assertions",0,"description"],"message":"Unknown matrix value \"row.plan\""}]},"checks":[{"variable":"subject","operator":"equals","value":"ready"}]},{"environment":"production","description":"The free plan","_case":{"id":"case-other","assertionIndex":1,"matrixIndex":null,"matrixValues":{},"refusal":[{"path":["assertions",1],"message":"Not run, since lint refuses this spec at assertions.0.description"}]},"checks":[{"variable":"subject","operator":"equals","value":"ready"}]}]}]'; exit 0; fi
    if [ "$RUNNER_CASE" = empty ]; then emit_tests '[{"key":"scenario-native","scenario":"native","_test":{"source":"tests/scenarios/native.spec.yml","set":null,"entityType":"scenario"},"assertions":[]}]'; exit 0; fi
    if [ "$RUNNER_CASE" = mixed ]; then emit_tests '[{"key":"scenario-native","scenario":"native","variable":"subject","_test":{"source":"tests/scenarios/native.spec.yml","set":null,"entityType":"scenario"},"assertions":[{"environment":"production","_case":{"id":"case-mixed","assertionIndex":0,"matrixIndex":null,"matrixValues":{}},"checks":[{"variable":"subject","operator":"equals","value":"ready"}]}]}]'; exit 0; fi
    if [ "$RUNNER_CASE" = variable ]; then emit_tests '[{"key":"subject","variable":"subject","_segments":{"root-context":{"conditions":{"attribute":"custom","operator":"equals","value":"literal custom value"}},"merged-child":{"conditions":{"and":[{"attribute":"custom","operator":"equals","value":"literal custom value"},{"attribute":"mode","operator":"equals","value":"child"}]}}},"_test":{"source":"tests/subject.yml","set":null,"entityType":"variable"},"assertions":[{"environment":"production","target":"checkout","context":{"custom":"literal custom value"},"_case":{"id":"case-variable-segments","assertionIndex":0,"matrixIndex":null,"matrixValues":{}},"checks":[{"segment":"root-context","matches":true}],"children":[{"context":{"mode":"child"},"checks":[{"segment":"merged-child","matches":true}]}]}]}]'; exit 0; fi
    if [ "$RUNNER_CASE" = failure ]; then expected=wrong; else expected=ready; fi
    if [ "$RUNNER_CASE" = segment-failure ]; then segment_expected=false; else segment_expected=true; fi
    tests=$(printf '[{"key":"scenario-native","scenario":"native","_segments":{"root-context":{"conditions":{"attribute":"custom","operator":"equals","value":"literal custom value"}},"merged-child":{"conditions":{"and":[{"attribute":"custom","operator":"equals","value":"literal custom value"},{"attribute":"mode","operator":"equals","value":"child"}]}}},"_test":{"source":"tests/scenarios/native.spec.yml","set":null,"entityType":"scenario"},"assertions":[{"environment":"production","description":"native scenario","context":{"custom":"literal custom value","checks":"literal check value"},"_case":{"id":"case-native","assertionIndex":0,"matrixIndex":null,"matrixValues":{}},"checks":[{"key":"parent-ready","description":"Parent is ready","variable":"subject","operator":"equals","value":"%s"},{"key":"checkout-ready","feature":"checkout","enabled":true},{"key":"root-segment","segment":"root-context","matches":%s}],"children":[{"context":{"mode":"child"},"stickyVariables":{"subject":"child"},"checks":[{"variable":"subject","operator":"equals","value":"child"},{"segment":"merged-child","matches":true}]}]}]}]' "$expected" "$segment_expected"); emit_tests "$tests" ;;
  *"build --environment=production"*) printf '%s\n' '{"schemaVersion":"2","revision":"1","segments":{},"features":{"checkout":{"bucketBy":"userId","traffic":[{"key":"all","segments":"*","percentage":100000,"enabled":true}]}},"variables":{"subject":{"type":"string","defaultValue":"ready"}}}' ;;
  *) exit 14 ;;
esac
"#,
    )
    .unwrap();
    let mut permissions = fs::metadata(&npx).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&npx, permissions).unwrap();

    let run = |test_case: &str, entity_type: &str| {
        let mut command = ProcessCommand::new(env!("CARGO_BIN_EXE_featurevisor"));
        command.args([
            "test",
            &format!("--projectDirectoryPath={}", temp.display()),
            &format!("--entityType={entity_type}"),
            "--onlyFailures",
        ]);
        let path = std::env::var_os("PATH").unwrap_or_default();
        command.env(
            "PATH",
            std::env::join_paths(
                std::iter::once(PathBuf::from(&temp)).chain(std::env::split_paths(&path)),
            )
            .unwrap(),
        );
        if !test_case.is_empty() {
            command.env("RUNNER_CASE", test_case);
        }
        command.env("RUNNER_LOG", &log);
        command.output().unwrap()
    };
    let passing = run("", "scenario");
    assert!(
        passing.status.success(),
        "{}",
        String::from_utf8_lossy(&passing.stderr)
    );
    assert!(String::from_utf8_lossy(&passing.stdout).contains("Total cases: 1 passed, 0 failed"));
    // A CLI from before schema specs rejects the option, so the runner asks again without it.
    fs::write(&log, "").unwrap();
    let old_cli = run("old-cli", "scenario");
    assert!(
        old_cli.status.success(),
        "{}",
        String::from_utf8_lossy(&old_cli.stderr)
    );
    let calls = fs::read_to_string(&log).unwrap();
    let listings: Vec<&str> = calls
        .lines()
        .filter(|line| line.contains("list --tests"))
        .collect();
    assert_eq!(listings.len(), 2, "{calls}");
    assert!(listings[0].contains("--with-schemas"));
    assert!(!listings[1].contains("--with-schemas"));
    let variable = run("variable", "variable");
    assert!(
        variable.status.success(),
        "{}",
        String::from_utf8_lossy(&variable.stderr)
    );
    let failing = run("failure", "scenario");
    assert!(!failing.status.success());
    assert!(String::from_utf8_lossy(&failing.stderr).contains("checks.1"));
    assert!(String::from_utf8_lossy(&failing.stderr).contains("parent-ready"));
    let failure_output = String::from_utf8_lossy(&failing.stderr);
    assert!(failure_output.contains("check"));
    assert!(failure_output.contains("Rerun (POSIX shell):"));
    assert!(failure_output.contains("test --case=case-native"));
    assert!(!failure_output.contains("Rerun (POSIX shell): featurevisor "));
    let segment_failure = run("segment-failure", "scenario");
    assert!(!segment_failure.status.success());
    assert!(String::from_utf8_lossy(&segment_failure.stderr).contains("root-context"));
    // A spec lint refuses fails every case with one error per refusal, and builds nothing for it.
    fs::write(&log, "").unwrap();
    let refused = run("refused", "scenario");
    assert!(!refused.status.success());
    let refused_output = String::from_utf8_lossy(&refused.stderr);
    assert!(
        refused_output.contains(
            "tests/scenarios/native.spec.yml, assertions.0.description: Unknown matrix value \"row.plan\""
        ),
        "{refused_output}"
    );
    // Each case carries its own refusals, and not the spec's other ones.
    assert!(
        refused_output.contains(
            "tests/scenarios/native.spec.yml, assertions.1: Not run, since lint refuses this spec at assertions.0.description"
        ),
        "{refused_output}"
    );
    assert!(!fs::read_to_string(&log).unwrap().contains("get_feature"));
    for malformed in ["malformed", "empty", "mixed"] {
        let output = run(malformed, "scenario");
        assert!(
            !output.status.success(),
            "{malformed}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("failed"));
    }
    fs::write(&log, "").unwrap();
    let protocol = run("protocol", "scenario");
    assert!(!protocol.status.success());
    let protocol_output = format!(
        "{}{}",
        String::from_utf8_lossy(&protocol.stdout),
        String::from_utf8_lossy(&protocol.stderr)
    );
    assert!(protocol_output
        .to_ascii_lowercase()
        .contains("test execution protocol"));
    assert!(!fs::read_to_string(&log).unwrap().contains("build "));

    let mut report_command = ProcessCommand::new(env!("CARGO_BIN_EXE_featurevisor"));
    report_command.args([
        "test",
        &format!("--projectDirectoryPath={}", temp.display()),
        "--entityType=scenario",
        "--keyPattern=^native$",
        "--case=case-native",
        "--json",
        "--pretty",
        "--coverage",
        "--uncovered",
    ]);
    let path = std::env::var_os("PATH").unwrap_or_default();
    report_command.env(
        "PATH",
        std::env::join_paths(
            std::iter::once(PathBuf::from(&temp)).chain(std::env::split_paths(&path)),
        )
        .unwrap(),
    );
    report_command.env("RUNNER_CASE", "report");
    report_command.env("RUNNER_LOG", &log);
    let output = report_command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["schemaVersion"], 1);
    assert_eq!(report["runner"], "rust");
    assert_eq!(report["summary"]["scenarioCases"]["passed"], 1);
    assert_eq!(report["results"][0]["cases"][0]["id"], "case-native");
    assert_eq!(
        report["results"][0]["cases"][0]["context"],
        serde_json::json!({
            "custom": "literal custom value",
            "checks": "literal check value"
        })
    );
    let rerun_command = report["results"][0]["cases"][0]["rerun"]["command"]
        .as_str()
        .unwrap();
    assert_ne!(rerun_command, "featurevisor");
    assert!(rerun_command.ends_with("featurevisor"));
    assert!(report["results"][0]["cases"][0]["rerun"]["args"]
        .as_array()
        .unwrap()
        .iter()
        .any(|arg| arg == &format!("--projectDirectoryPath={}", temp.display())));
    assert_eq!(report["uncovered"][0]["features"][0], "unused");
    assert!(report["coverage"]["selections"]
        .as_array()
        .unwrap()
        .iter()
        .any(|selection| selection["featureKey"] == "checkout" && selection["ruleKey"] == "all"));

    let mut segment_report_command = ProcessCommand::new(env!("CARGO_BIN_EXE_featurevisor"));
    segment_report_command.args([
        "test",
        &format!("--projectDirectoryPath={}", temp.display()),
        "--entityType=scenario",
        "--json",
    ]);
    let path = std::env::var_os("PATH").unwrap_or_default();
    segment_report_command.env(
        "PATH",
        std::env::join_paths(
            std::iter::once(PathBuf::from(&temp)).chain(std::env::split_paths(&path)),
        )
        .unwrap(),
    );
    segment_report_command.env("RUNNER_CASE", "segment-failure");
    segment_report_command.env("RUNNER_LOG", &log);
    let output = segment_report_command.output().unwrap();
    assert!(!output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let evidence = &report["results"][0]["cases"][0]["errors"][0]["details"]["evaluated"][0];
    assert_eq!(
        evidence["reference"],
        serde_json::json!({"segment":"root-context"})
    );
    assert_eq!(evidence["property"], "matches");
    assert_eq!(evidence["operator"], "equals");
    assert_eq!(evidence["expected"], false);
    assert_eq!(evidence["actual"], true);
    let _ = fs::remove_dir_all(&temp);
}
