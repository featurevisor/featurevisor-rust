use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

struct FixtureDirectory(PathBuf);

impl Drop for FixtureDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn readme_initialization() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let readme = fs::read_to_string(root.join("README.md")).unwrap();
    let section = readme
        .split_once("## Create an instance\n")
        .expect("create an instance heading")
        .1
        .split_once("\n### ")
        .expect("end of initialization")
        .0;
    let source = section
        .split_once("```rust\n")
        .expect("initialization fence")
        .1
        .split_once("\n```")
        .expect("closing fence")
        .0;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let directory = FixtureDirectory(std::env::temp_dir().join(format!(
        "featurevisor-readme-{}-{nonce}",
        std::process::id()
    )));
    fs::create_dir_all(directory.0.join("src")).unwrap();
    fs::create_dir_all(directory.0.join("tests")).unwrap();
    fs::write(directory.0.join("src/main.rs"), source).unwrap();
    // Use the current source and lockfile, without adding dependencies or touching
    // the repository's build output from this isolated consumer test.
    let manifest = format!(
        "[package]\nname = \"readme-initialization-fixture\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\
         [workspace]\n[dependencies]\nfeaturevisor = {{ path = {} }}\n",
        serde_json::to_string(&root.to_string_lossy()).unwrap()
    );
    fs::write(directory.0.join("Cargo.toml"), manifest).unwrap();
    fs::copy(root.join("Cargo.lock"), directory.0.join("Cargo.lock")).unwrap();
    fs::write(
        directory.0.join("tests/initialization.rs"),
        include_str!("fixtures/readme_initialization.rs"),
    )
    .unwrap();
    let output = Command::new(env!("CARGO"))
        .args(["test", "--offline", "--quiet", "--test", "initialization"])
        .arg("--manifest-path")
        .arg(directory.0.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(directory.0.join("target"))
        .current_dir(&directory.0)
        .output()
        .expect("run isolated README consumer tests");
    assert!(
        output.status.success(),
        "README consumer failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
