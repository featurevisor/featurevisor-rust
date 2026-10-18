#[path = "fixtures/dependency_smoke.rs"]
mod dependency_smoke;

#[test]
fn dependency_failures_and_deep_tls_callbacks_on_a_small_host_stack() {
    std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(dependency_smoke::run)
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn dependency_errors_are_silent_in_unwind_and_abort_subprocesses() {
    for profile in ["dev", "dependency-abort"] {
        let build = std::process::Command::new(env!("CARGO"))
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args([
                "build",
                "--offline",
                "--locked",
                "-p",
                "featurevisor",
                "--example",
                "dependency_smoke",
                "--profile",
                profile,
                "--message-format=json",
            ])
            .output()
            .unwrap();
        assert!(
            build.status.success(),
            "{profile}: {}",
            String::from_utf8_lossy(&build.stderr)
        );
        let executable = String::from_utf8(build.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|item| {
                item["reason"] == "compiler-artifact"
                    && item["target"]["name"] == "dependency_smoke"
            })
            .and_then(|item| item["executable"].as_str().map(str::to_owned))
            .expect("built smoke executable");
        let output = std::process::Command::new(executable)
            .arg(profile)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{profile}: {:?}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.stderr.is_empty(),
            "{profile}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty(), "{profile}: unexpected stdout");
    }
}

#[test]
fn dependency_failures_report_once_for_each_public_call() {
    use featurevisor::{create_featurevisor, DatafileInput, FeaturevisorOptions, LogLevel};
    use std::sync::{Arc, Mutex};

    let mut features = serde_json::Map::new();
    for index in 0..300 {
        let conditions = if index == 0 {
            serde_json::json!("*")
        } else {
            serde_json::json!(format!("[{{\"feature\":\"f{}\"}}]", index - 1))
        };
        features.insert(
            format!("f{index}"),
            serde_json::json!({"bucketBy":"userId","traffic":[{"key":"all","conditions":conditions,"percentage":100000}]}),
        );
    }
    let data = serde_json::json!({"schemaVersion":"4","revision":"depth","segments":{},"features":features});
    let errors = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&errors);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(data.to_string())),
        log_level: Some(LogLevel::Error),
        on_diagnostic: Some(Arc::new(move |diagnostic| {
            if diagnostic.level == LogLevel::Error {
                seen.lock().unwrap().push(diagnostic.code.clone());
            }
        })),
        ..Default::default()
    });
    let context = featurevisor::Context::from([(
        "userId".to_string(),
        featurevisor::AttributeValue::from("u"),
    )]);
    assert!(f.is_enabled("f256", Some(&context)));
    assert!(!f.is_enabled("f299", Some(&context)));
    assert!(f.get_variation("f299", Some(&context), None).is_none());
    assert_eq!(
        *errors.lock().unwrap(),
        vec!["evaluation_error", "evaluation_error"]
    );
}

#[test]
fn composition_dependency_failures_report_once_at_the_256_boundary() {
    use featurevisor::{create_featurevisor, DatafileInput, FeaturevisorOptions, LogLevel};
    use std::sync::{Arc, Mutex};

    let mut variables = serde_json::Map::new();
    for index in 0..300 {
        variables.insert(
            format!("v{index}"),
            serde_json::json!({"type":"object","compose":format!("v{}", index + 1)}),
        );
    }
    variables.insert(
        "v300".into(),
        serde_json::json!({"type":"integer","defaultValue":1}),
    );
    let data = serde_json::json!({"schemaVersion":"4","revision":"depth","segments":{},"features":{},"variables":variables});
    let errors = Arc::new(Mutex::new(0));
    let seen = Arc::clone(&errors);
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(data.to_string())),
        log_level: Some(LogLevel::Error),
        on_diagnostic: Some(Arc::new(move |diagnostic| {
            if diagnostic.level == LogLevel::Error {
                *seen.lock().unwrap() += 1;
            }
        })),
        ..Default::default()
    });
    assert!(f.get_global_variable("v0", None, None).is_none());
    assert_eq!(*errors.lock().unwrap(), 1);
    assert!(f.get_global_variable("v44", None, None).is_some());
    assert_eq!(*errors.lock().unwrap(), 1);
}
