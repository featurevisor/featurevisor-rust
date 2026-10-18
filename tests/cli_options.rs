#![cfg(feature = "cli")]

use clap::Parser;
use featurevisor::cli::{Cli, Command};
use std::process::Command as Process;

#[test]
fn aliases_and_value_forms_are_equivalent() {
    for (old, new, value) in [
        (
            "projectDirectoryPath",
            "project-directory-path",
            "a path/'quoted'",
        ),
        (
            "projectDirectoryPath",
            "root-directory-path",
            "a path/'quoted'",
        ),
        (
            "projectDirectoryPath",
            "rootDirectoryPath",
            "a path/'quoted'",
        ),
        ("keyPattern", "key-pattern", "^some key$"),
        ("assertionPattern", "assertion-pattern", "^some assertion$"),
        ("entityType", "entity-type", "scenario"),
    ] {
        let expected =
            Cli::try_parse_from(["featurevisor", "test", &format!("--{old}={value}")]).unwrap();
        for args in [
            vec![format!("--{new}={value}")],
            vec![format!("--{new}"), value.into()],
        ] {
            let actual = Cli::try_parse_from(
                ["featurevisor", "test"]
                    .into_iter()
                    .map(str::to_string)
                    .chain(args),
            )
            .unwrap();
            assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
        }
    }
    for (old, new) in [
        ("onlyFailures", "only-failures"),
        ("showDatafile", "show-datafile"),
    ] {
        let expected = Cli::try_parse_from(["featurevisor", "test", &format!("--{old}")]).unwrap();
        let actual = Cli::try_parse_from(["featurevisor", "test", &format!("--{new}")]).unwrap();
        assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
    }
}

#[test]
fn repeated_values_keep_order_and_short_iterations_accept_both_forms() {
    for command in ["benchmark", "assess-distribution"] {
        for n in [
            vec!["--n=2"],
            vec!["--n", "2"],
            vec!["-n=2"],
            vec!["-n", "2"],
        ] {
            let mut args = vec![
                "featurevisor",
                command,
                "--feature=flag",
                "--target=web",
                "--target",
                "space target",
                "--target=web",
            ];
            args.extend(n);
            if command == "assess-distribution" {
                args.extend([
                    "--populateUuid=first",
                    "--populate-uuid",
                    "second",
                    "--populate-uuid=third",
                    "--populateUuid",
                    "fourth",
                ]);
            }
            let cli = Cli::try_parse_from(args).unwrap();
            let (iterations, common) = match cli.command.unwrap() {
                Command::Benchmark(o) => (o.n, o.common),
                Command::AssessDistribution(o) => {
                    assert_eq!(o.populate_uuid, ["first", "second", "third", "fourth"]);
                    (o.n, o.common)
                }
                _ => unreachable!(),
            };
            assert_eq!(iterations, 2);
            assert_eq!(common.target, ["web", "space target", "web"]);
        }
    }
}

#[test]
fn help_is_successful_and_scoped_without_required_options() {
    for command in [
        None,
        Some("test"),
        Some("benchmark"),
        Some("assess-distribution"),
    ] {
        for flag in ["--help", "-h"] {
            let output = Process::new(env!("CARGO_BIN_EXE_featurevisor"))
                .args(command)
                .arg(flag)
                .output()
                .unwrap();
            assert!(output.status.success());
            assert!(output.stderr.is_empty());
            assert!(String::from_utf8_lossy(&output.stdout).contains("Usage:"));
        }
    }
}

#[test]
fn usage_errors_fail_before_node_delegation() {
    for args in [
        vec!["benchmark", "--feature="],
        vec!["benchmark", "--variable="],
        vec!["assess-distribution", "--feature="],
    ] {
        assert!(Cli::try_parse_from(std::iter::once("featurevisor").chain(args)).is_err());
    }
    let missing_project =
        std::env::temp_dir().join("featurevisor-missing-option-validation-project");
    for (command, extras) in [
        ("test", vec!["--entity-type=unknown"]),
        ("test", vec!["--feature=ignored"]),
        ("test", vec!["--environment=ignored"]),
        ("test", vec!["--target"]),
        ("test", vec!["--unknown"]),
        ("test", vec!["--only-failures", "extra"]),
        ("benchmark", vec!["--n=0"]),
        ("benchmark", vec!["-n", "-1"]),
        ("benchmark", vec!["--n=1.5"]),
        ("benchmark", vec!["--n=invalid"]),
        ("benchmark", vec!["--n"]),
        ("benchmark", vec!["--context=[]"]),
        ("benchmark", vec!["--context={"]),
        ("benchmark", vec!["--json"]),
        ("benchmark", vec!["--quiet"]),
        ("benchmark", vec!["--variation", "--variable=title"]),
        ("assess-distribution", vec!["--populate-uuid"]),
        (
            "assess-distribution",
            vec!["--populate-uuid=userId", "ignored"],
        ),
        ("assess-distribution", vec!["--variable=ignored"]),
    ] {
        let mut process = Process::new(env!("CARGO_BIN_EXE_featurevisor"));
        process.arg(command).arg(format!(
            "--project-directory-path={}",
            missing_project.display()
        ));
        if command != "test" {
            process.arg("--feature=flag");
        }
        let output = process.args(&extras).output().unwrap();
        assert!(!output.status.success(), "{command} {extras:?}");
        assert!(output.stdout.is_empty());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!error.is_empty());
        assert!(!error.contains("No such file"), "delegated: {error}");
    }
    for pattern in ["--key-pattern=[", "--assertion-pattern=["] {
        let output = Process::new(env!("CARGO_BIN_EXE_featurevisor"))
            .args(["test", "--json", pattern])
            .arg(format!(
                "--project-directory-path={}",
                missing_project.display()
            ))
            .output()
            .unwrap();
        assert!(!output.status.success());
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["passed"], false);
        assert!(String::from_utf8_lossy(&output.stderr).contains("Invalid"));
    }
}

#[cfg(unix)]
mod process_tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    struct Fixture(PathBuf);
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
    impl Fixture {
        fn new() -> Self {
            let directory = std::env::temp_dir().join(format!(
                "featurevisor-alias-{} 'quoted' $path",
                std::process::id()
            ));
            fs::create_dir_all(&directory).unwrap();
            let npx = directory.join("npx");
            fs::write(&npx, include_str!("fixtures/cli_npx.sh")).unwrap();
            fs::set_permissions(npx, fs::Permissions::from_mode(0o755)).unwrap();
            Self(directory)
        }
        fn run(&self, args: &[String]) -> String {
            fs::write(self.0.join("calls.log"), "").unwrap();
            let path = std::env::join_paths(std::iter::once(self.0.clone()).chain(
                std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
            ))
            .unwrap();
            let output = Process::new(env!("CARGO_BIN_EXE_featurevisor"))
                .args(args)
                .env("PATH", path)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stderr).contains("delegated warning"));
            let calls = fs::read_to_string(self.0.join("calls.log")).unwrap();
            let targets: Vec<_> = calls
                .lines()
                .filter(|line| line.starts_with("--target="))
                .collect();
            assert_eq!(targets, ["--target=space target", "--target=web"]);
            String::from_utf8(output.stdout).unwrap()
        }
    }
    fn option(name: &str, value: &str, equals: bool) -> Vec<String> {
        if equals {
            vec![format!("--{name}={value}")]
        } else {
            vec![format!("--{name}"), value.into()]
        }
    }

    #[test]
    fn aliases_delegate_atomically_and_preserve_json_context_and_target_order() {
        let fixture = Fixture::new();
        for directory in [
            "projectDirectoryPath",
            "project-directory-path",
            "rootDirectoryPath",
            "root-directory-path",
        ] {
            for equals in [false, true] {
                for camel in [false, true] {
                    let (key, assertion, entity, failures, datafile) = if camel {
                        (
                            "keyPattern",
                            "assertionPattern",
                            "entityType",
                            "onlyFailures",
                            "showDatafile",
                        )
                    } else {
                        (
                            "key-pattern",
                            "assertion-pattern",
                            "entity-type",
                            "only-failures",
                            "show-datafile",
                        )
                    };
                    let mut args = vec![
                        "test".into(),
                        "--json".into(),
                        format!("--{failures}"),
                        format!("--{datafile}"),
                        "--target=space target".into(),
                        "--target".into(),
                        "web".into(),
                        "--target=space target".into(),
                    ];
                    args.extend(option(directory, fixture.0.to_str().unwrap(), equals));
                    args.extend(option(key, "^smoke$", equals));
                    args.extend(option(assertion, "^ready$", equals));
                    args.extend(option(entity, "scenario", equals));
                    let report: serde_json::Value =
                        serde_json::from_str(&fixture.run(&args)).unwrap();
                    assert_eq!(report["passed"], true);
                    assert!(report["summary"]["assertions"]["passed"].as_u64().unwrap() > 0);
                }
            }
        }
        let context =
            serde_json::json!({"country": "Café 'quoted' $HOME; space", "nested": {"x": "a b"}});
        for command in ["benchmark", "assess-distribution"] {
            for n in [
                vec!["--n=2"],
                vec!["--n", "2"],
                vec!["-n=2"],
                vec!["-n", "2"],
            ] {
                let mut args = vec![
                    command.into(),
                    "--root-directory-path".into(),
                    fixture.0.to_str().unwrap().into(),
                    "--feature=checkout".into(),
                    "--context".into(),
                    context.to_string(),
                    "--target=space target".into(),
                    "--target".into(),
                    "web".into(),
                    "--target=space target".into(),
                ];
                args.extend(n.into_iter().map(str::to_string));
                if command == "assess-distribution" {
                    args.extend(
                        [
                            "--verbose",
                            "--populateUuid=first",
                            "--populate-uuid",
                            "second",
                            "--populate-uuid=third",
                            "--populateUuid",
                            "fourth",
                        ]
                        .into_iter()
                        .map(str::to_string),
                    );
                }
                let output = fixture.run(&args);
                assert!(output.contains("Iterations: 2"));
                assert!(output.contains("Environment: false"));
                let contexts: Vec<_> = output
                    .lines()
                    .filter_map(|line| line.strip_prefix("Context: "))
                    .collect();
                if command == "assess-distribution" {
                    assert_eq!(contexts.len(), 4);
                    for line in contexts {
                        let actual: serde_json::Value = serde_json::from_str(line).unwrap();
                        assert_eq!(actual["country"], context["country"]);
                        assert_eq!(actual["nested"], context["nested"]);
                        for key in ["first", "second", "third", "fourth"] {
                            assert!(actual[key].is_string());
                        }
                    }
                } else {
                    assert!(output.contains(&format!("Context: {context}")));
                }
            }
        }
    }
}
