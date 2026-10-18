use std::fs;
use std::process::Command;

#[test]
fn evaluates_datafile_and_preserves_failure_behaviour() {
    let path = "featurevisor-all.json";
    let fixture = r#"{"schemaVersion":"2","revision":"readme","segments":{},"variables":{},"features":{"checkout":{"key":"checkout","bucketBy":"userId","traffic":[{"key":"all","segments":"*","percentage":100000,"enabled":true}]}}}"#;
    for (datafile, expected) in [
        (fixture.to_owned(), "true"),
        (
            fixture.replace("\"enabled\":true", "\"enabled\":false"),
            "false",
        ),
        ("{".to_owned(), "false"),
    ] {
        fs::write(path, &datafile).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_readme-initialization-fixture"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(stdout.lines().any(|line| line == expected), "{stdout}");
    }
    fs::remove_file(path).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_readme-initialization-fixture"))
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "missing file must propagate from main"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("Error:"));
}
