#![cfg(all(feature = "cli", unix))]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn flat_project_set_arguments_are_delegated_including_empty_values() {
    let directory = std::env::temp_dir().join(format!(
        "featurevisor-rust-flat-sets-{}",
        std::process::id()
    ));
    fs::create_dir_all(&directory).unwrap();
    let npx = directory.join("npx");
    fs::write(&npx, r#"#!/bin/sh
printf '%s\n' "$*" >> calls.log
for arg do
  case "$arg" in --set=*) echo 'This project does not use Sets. Omit --set' >&2; exit 7 ;; esac
done
case "$2" in
  config) printf '%s\n' '{"sets":false}' ;;
  list)
    case "$*" in
      *--tests*) printf '%s\n' '{"kind":"featurevisor.test-execution","schemaVersion":1,"tests":[{"key":"smoke","scenario":"smoke","_test":{"source":"tests/scenarios/smoke.spec.yml","set":null,"entityType":"scenario"},"assertions":[{"_case":{"id":"case-smoke","assertionIndex":0,"matrixIndex":null,"matrixValues":{}},"checks":[{"variable":"marker","operator":"equals","value":"ready"}]}]}]}' ;;
      *) printf '%s\n' '[]' ;;
    esac ;;
  build) printf '%s\n' '{"schemaVersion":"2","revision":"1","segments":{},"features":{},"variables":{"marker":{"type":"string","defaultValue":"ready"}}}' ;;
  *) exit 19 ;;
esac
"#).unwrap();
    fs::set_permissions(npx, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(std::iter::once(directory.clone()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    for command in ["test", "benchmark", "assess-distribution"] {
        for flags in [
            vec![],
            vec!["--set=unexpected"],
            vec!["--set="],
            vec!["--set", ""],
        ] {
            fs::write(directory.join("calls.log"), "").unwrap();
            let mut process = Command::new(env!("CARGO_BIN_EXE_featurevisor"));
            process.args([
                command,
                &format!("--projectDirectoryPath={}", directory.display()),
            ]);
            if command != "test" {
                process.args(["--feature=checkout", "--n=1"]);
            }
            let output = process.args(&flags).env("PATH", &path).output().unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                output.status.success(),
                flags.is_empty(),
                "{command} {flags:?}: {stdout}\n{stderr}"
            );
            let calls = fs::read_to_string(directory.join("calls.log")).unwrap();
            if flags.is_empty() {
                assert!(!calls.contains("--set="));
            } else {
                assert!(format!("{stdout}{stderr}").contains("Omit --set"));
                assert!(calls.contains(if flags == ["--set=unexpected"] {
                    "--set=unexpected"
                } else {
                    "--set="
                }));
            }
        }
    }
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn evaluation_commands_delegate_selections_and_propagate_errors() {
    let directory = std::env::temp_dir().join(format!(
        "featurevisor-rust-selection-{}",
        std::process::id()
    ));
    fs::create_dir_all(&directory).unwrap();
    for set in ["alpha", "beta"] {
        fs::create_dir_all(directory.join("sets").join(set)).unwrap();
    }
    let npx = directory.join("npx");
    fs::write(&npx, r#"#!/bin/sh
printf '%s\n' "$*" >> calls.log
case "$2" in
  config) cat config.json ;;
  list)
    case "$*" in
      *--tests*) printf '%s\n' '{"kind":"featurevisor.test-execution","schemaVersion":1,"tests":[{"key":"smoke","scenario":"smoke","_test":{"source":"tests/scenarios/smoke.spec.yml","set":null,"entityType":"scenario"},"assertions":[{"_case":{"id":"case-smoke","assertionIndex":0,"matrixIndex":null,"matrixValues":{}},"checks":[{"feature":"checkout","enabled":true}]}]}]}' ;;
      *) printf '%s\n' '[]' ;;
    esac ;;
  build)
    case "$*" in
      *--target=bad*|*--set=bad*) echo 'delegated selection error' >&2; exit 7 ;;
    esac
    printf '%s\n' '{"schemaVersion":"2","revision":"1","segments":{},"features":{"checkout":{"bucketBy":"userId","traffic":[{"key":"all","segments":"*","percentage":100000,"enabled":true}]}},"variables":{"subject":{"type":"string","defaultValue":"ready"}}}' ;;
  *) exit 8 ;;
esac
"#).unwrap();
    fs::set_permissions(npx, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(std::iter::once(directory.clone()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    let sets =
        serde_json::json!({"sets": true, "setsDirectoryPath": directory.join("sets")}).to_string();
    for command in ["benchmark", "assess-distribution"] {
        for (name, config, args, success, builds, expected) in [
            ("flat", "{}", vec![], true, 1, ""),
            (
                "configured",
                r#"{"environments":["production"]}"#,
                vec!["--environment=production"],
                true,
                1,
                "--environment=production",
            ),
            (
                "missing environment",
                r#"{"environments":["production"]}"#,
                vec![],
                false,
                0,
                "",
            ),
            (
                "unknown environment",
                r#"{"environments":["production"]}"#,
                vec!["--environment=typo"],
                false,
                0,
                "",
            ),
            (
                "unexpected environment",
                "{}",
                vec!["--environment=production"],
                false,
                0,
                "",
            ),
            ("sets", &sets, vec![], true, 2, "--set=beta"),
            (
                "selected set",
                &sets,
                vec!["--set=alpha"],
                true,
                1,
                "--set=alpha",
            ),
            (
                "targets",
                &sets,
                vec![
                    "--set=alpha",
                    "--target=web",
                    "--target=mobile",
                    "--target=web",
                ],
                true,
                2,
                "--target=mobile",
            ),
            (
                "bad target",
                "{}",
                vec!["--target=bad"],
                false,
                1,
                "--target=bad",
            ),
            ("bad set", &sets, vec!["--set=bad"], false, 1, "--set=bad"),
            ("zero n", "{}", vec!["--n=0"], false, 0, ""),
            ("zero inflate", "{}", vec!["--inflate=0"], false, 0, ""),
            ("array context", "{}", vec!["--context=[]"], false, 0, ""),
            ("null context", "{}", vec!["--context=null"], false, 0, ""),
            ("broken context", "{}", vec!["--context={"], false, 0, ""),
            ("broken config", "{", vec![], false, 0, ""),
        ] {
            fs::write(directory.join("config.json"), config).unwrap();
            fs::write(directory.join("calls.log"), "").unwrap();
            let mut process = Command::new(env!("CARGO_BIN_EXE_featurevisor"));
            process
                .env("PATH", &path)
                .args([command, "--feature=checkout"]);
            if !args.iter().any(|arg| arg.starts_with("--n=")) {
                process.arg("--n=1");
            }
            let output = process
                .arg(format!("--projectDirectoryPath={}", directory.display()))
                .args(args)
                .output()
                .unwrap();
            assert_eq!(
                output.status.success(),
                success,
                "{command}/{name}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            if !success {
                assert!(
                    !output.stderr.is_empty(),
                    "{command}/{name}: missing diagnostic"
                );
            }
            let calls = fs::read_to_string(directory.join("calls.log")).unwrap();
            assert_eq!(
                calls.matches("featurevisor build").count(),
                builds,
                "{command}/{name}: {calls}"
            );
            assert!(calls.contains(expected), "{command}/{name}: {calls}");
            if name == "flat" {
                assert!(!calls.contains("--environment"));
            }
        }
    }
    fs::write(directory.join("config.json"), "{}").unwrap();
    for command in ["benchmark", "assess-distribution", "test"] {
        let mut arguments = vec![vec![], vec!["--inflate".to_string()]];
        for value in ["1", "2", "0", "-1", "1.5", "invalid", ""] {
            arguments.push(vec![format!("--inflate={value}")]);
            arguments.push(vec!["--inflate".to_string(), value.to_string()]);
        }
        for extra in arguments {
            fs::write(directory.join("calls.log"), "").unwrap();
            let value = extra
                .last()
                .map(|value| value.trim_start_matches("--inflate="));
            let valid = matches!(value, None | Some("1" | "2"));
            let mut process = Command::new(env!("CARGO_BIN_EXE_featurevisor"));
            process
                .env("PATH", &path)
                .arg(command)
                .arg(format!("--projectDirectoryPath={}", directory.display()));
            if command != "test" {
                process.args(["--feature=checkout", "--n=1"]);
            }
            let output = process.args(&extra).output().unwrap();
            let calls = fs::read_to_string(directory.join("calls.log")).unwrap();
            assert_eq!(
                output.status.success(),
                valid,
                "{command}/{extra:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            if valid {
                assert_eq!(
                    calls.matches("featurevisor build").count(),
                    1,
                    "{command}/{extra:?}: {calls}"
                );
                if extra.is_empty() {
                    assert!(!calls.contains("--inflate"));
                }
                if value == Some("2") {
                    assert!(calls.contains("--inflate=2"));
                }
            } else {
                assert!(calls.is_empty(), "invalid inflation reached Node: {calls}");
                assert!(
                    !output.stderr.is_empty(),
                    "missing diagnostic: {command}/{extra:?}"
                );
            }
        }
    }
    fs::remove_dir_all(directory).unwrap();
}
