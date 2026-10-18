use super::options::CommonOptions;
use crate::{DatafileContent, DatafileInput};
use serde_json::Value as JsonValue;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) fn project_sets(
    project: &Path,
    selected: Option<&str>,
) -> Result<Vec<Option<String>>, String> {
    if let Some(selected) = selected {
        return Ok(vec![Some(selected.to_string())]);
    }
    let config = json_command(project, "config", Vec::new())?;
    if config.get("sets").and_then(JsonValue::as_bool) != Some(true) {
        return Ok(vec![None]);
    }
    let directory = config
        .get("setsDirectoryPath")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| {
            "Project config needs setsDirectoryPath when sets are enabled".to_string()
        })?;
    let mut sets = std::fs::read_dir(directory)
        .map_err(|error| format!("Could not list project sets: {error}"))?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .map(Some)
        .collect::<Vec<_>>();
    sets.sort();
    if sets.is_empty() {
        return Err(format!("No sets found in {directory}."));
    }
    Ok(sets)
}

/// The project's own Node CLI. Node starts the local package entry directly, which
/// works the same on every platform. Without a local package, npx resolves the CLI
/// as before. Windows needs its npx.cmd wrapper, because Command only adds .exe.
pub(crate) fn node_command(project: &Path) -> (String, String) {
    let start = if project.is_absolute() {
        project.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|directory| directory.join(project))
            .unwrap_or_else(|_| project.to_path_buf())
    };
    for directory in start.ancestors() {
        let entry = directory.join("node_modules/@featurevisor/cli/bin.js");
        if entry.is_file() {
            return ("node".into(), entry.to_string_lossy().into_owned());
        }
    }
    let npx = if cfg!(windows) { "npx.cmd" } else { "npx" };
    (npx.into(), "featurevisor".into())
}

pub(crate) fn run_node(project: &Path, command: &str, args: &[String]) -> Result<String, String> {
    let (program, first) = node_command(project);
    let mut process = Command::new(program);
    process
        .arg(first)
        .arg(command)
        .args(args)
        .current_dir(project);
    let output = process.output().map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "npx featurevisor {command} failed ({}): {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim(),
            String::from_utf8_lossy(&output.stdout).trim(),
        ));
    }
    if !output.stderr.is_empty() {
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub(crate) fn json_command(
    project: &Path,
    command: &str,
    mut args: Vec<String>,
) -> Result<JsonValue, String> {
    args.push("--json".to_string());
    let output = run_node(project, command, &args)?;
    serde_json::from_str(&output)
        .map_err(|error| format!("Could not parse {command} output: {error}"))
}

pub(crate) fn project_path(value: &str) -> PathBuf {
    PathBuf::from(value)
}

pub(crate) fn list_targets_for_set(
    project: &Path,
    set: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut args = vec!["--targets".to_string()];
    if let Some(set) = set {
        args.push(format!("--set={set}"));
    }
    let value = json_command(project, "list", args)?;
    Ok(unique_targets(
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| {
                item.get("key")
                    .and_then(JsonValue::as_str)
                    .map(str::to_string)
            })
            .collect(),
    ))
}

pub(crate) fn unique_targets(targets: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    targets
        .into_iter()
        .filter(|target| seen.insert(target.clone()))
        .collect()
}

pub(crate) struct EvaluationSelection {
    pub set: Option<String>,
    pub target: Option<String>,
}

pub(crate) fn evaluation_selections(
    project: &Path,
    options: &CommonOptions,
    set: Option<&str>,
    n: u64,
) -> Result<Vec<EvaluationSelection>, String> {
    if n == 0 || options.inflate == 0 {
        return Err("--n and --inflate must be positive integers".to_string());
    }
    let config = json_command(project, "config", Vec::new())?;
    match (config.get("environments"), options.environment.as_deref()) {
        (Some(JsonValue::Array(environments)), Some(environment)) => {
            if !environments
                .iter()
                .any(|value| value.as_str() == Some(environment))
            {
                return Err(format!("Unknown environment \"{environment}\""));
            }
        }
        (Some(JsonValue::Array(_)), None) => {
            return Err(
                "--environment is required for a project with configured environments".to_string(),
            );
        }
        (None, Some(_)) => {
            return Err(
                "--environment cannot be used in a project without environments".to_string(),
            );
        }
        (None, None) => {}
        _ => return Err("Invalid configured environments".to_string()),
    }
    let sets = project_sets(project, set)?;
    let targets = if options.target.is_empty() {
        vec![None]
    } else {
        unique_targets(options.target.clone())
            .into_iter()
            .map(Some)
            .collect()
    };
    Ok(sets
        .into_iter()
        .flat_map(|set| {
            targets.iter().map(move |target| EvaluationSelection {
                set: set.clone(),
                target: target.clone(),
            })
        })
        .collect())
}

pub(crate) fn build_datafile_for_set(
    project: &Path,
    environment: Option<&str>,
    target: Option<&str>,
    inflate: u32,
    set: Option<&str>,
) -> Result<DatafileContent, String> {
    let mut args = Vec::new();
    if let Some(environment) = environment {
        args.push(format!("--environment={environment}"));
    }
    if let Some(target) = target {
        args.push(format!("--target={target}"));
    }
    if inflate > 1 {
        args.push(format!("--inflate={inflate}"));
    }
    if let Some(set) = set {
        args.push(format!("--set={set}"));
    }
    let value = json_command(project, "build", args)?;
    serde_json::from_value(value)
        .map_err(|error| format!("Could not parse generated datafile: {error}"))
}

pub(crate) fn datafile_key(environment: Option<&str>, target: Option<&str>) -> String {
    serde_json::json!([environment, target]).to_string()
}

pub(crate) fn input(datafile: DatafileContent) -> DatafileInput {
    DatafileInput::Content(datafile)
}

#[cfg(test)]
mod tests {
    use super::{datafile_key, unique_targets};

    #[test]
    fn datafile_keys_encode_nullable_selections() {
        assert_eq!(datafile_key(None, None), "[null,null]");
        assert_eq!(
            datafile_key(Some("production"), None),
            r#"["production",null]"#
        );
        assert_eq!(datafile_key(None, Some("checkout")), r#"[null,"checkout"]"#);
        assert_eq!(
            datafile_key(Some("production"), Some("checkout")),
            r#"["production","checkout"]"#
        );
    }

    #[test]
    fn datafile_keys_round_trip_without_collisions() {
        let values = [
            None,
            Some(""),
            Some("false"),
            Some("__no_environment__"),
            Some("prod"),
            Some("prod-target-web"),
            Some("web"),
            Some("web-target-mobile"),
            Some("mobile"),
            Some("東京\"\\🦀"),
        ];
        let mut cache = std::collections::HashMap::new();
        for environment in values {
            for target in values {
                let key = datafile_key(environment, target);
                let decoded: [Option<String>; 2] = serde_json::from_str(&key).unwrap();
                assert_eq!(decoded[0].as_deref(), environment);
                assert_eq!(decoded[1].as_deref(), target);
                assert!(cache.insert(key, (environment, target)).is_none());
            }
        }
        assert_eq!(cache.len(), values.len() * values.len());
    }

    #[test]
    fn target_values_are_deduplicated_without_reordering() {
        assert_eq!(
            unique_targets(vec![
                "web".to_string(),
                "mobile".to_string(),
                "web".to_string(),
            ]),
            vec!["web".to_string(), "mobile".to_string()]
        );
    }
}

#[cfg(test)]
mod node_command_tests {
    use super::node_command;

    #[test]
    fn runs_the_nearest_local_cli_entry_with_node_then_falls_back_to_npx() {
        let root =
            std::env::temp_dir().join(format!("featurevisor-node-cli-{}", std::process::id()));
        let project = root.join("packages").join("flags");
        std::fs::create_dir_all(&project).unwrap();
        let npx = if cfg!(windows) { "npx.cmd" } else { "npx" };
        assert_eq!(node_command(&project), (npx.into(), "featurevisor".into()));
        let entry = root.join("node_modules/@featurevisor/cli/bin.js");
        std::fs::create_dir_all(entry.parent().unwrap()).unwrap();
        std::fs::write(&entry, "").unwrap();
        assert_eq!(
            node_command(&project),
            ("node".into(), entry.to_string_lossy().into_owned())
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
