mod assess_distribution;
mod benchmark;
mod options;
mod project;
#[cfg(test)]
mod semver_tests;
mod test;
mod test_checks;

pub use options::{
    AssessDistributionOptions, BenchmarkOptions, Cli, Command, CommonOptions, TestOptions,
};

use std::sync::OnceLock;

/// What a schemas package found for a value, for schema specs.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct SchemaChecked {
    /// The issues found, each an object of `path`, `code`, `mutation` when a mutation
    /// set the rule, `message` and `params`, in the order validation found them.
    pub issues: Vec<serde_json::Value>,
    /// The constraints a form reads at each field a spec expects some for, as an object with
    /// the names a spec uses: `required`, `minLength`, `maxLength`, `min`, `max`, `step`, `multiple`,
    /// `minItems` and `maxItems`, or null for a path that names no field.
    pub constraints: Vec<serde_json::Value>,
    /// The fields the view of the value leaves out, each a path of keys and row indexes.
    pub excluded: Vec<serde_json::Value>,
}

impl SchemaChecked {
    /// What was found: the issues, and the constraints at each path asked for.
    pub fn new(issues: Vec<serde_json::Value>, constraints: Vec<serde_json::Value>) -> Self {
        Self {
            issues,
            constraints,
            excluded: Vec::new(),
        }
    }

    /// The same with the fields the view of the value leaves out.
    pub fn with_excluded(mut self, excluded: Vec<serde_json::Value>) -> Self {
        self.excluded = excluded;
        self
    }
}

/// Validates a value with a schema of an instance's datafile, for schema specs. The last
/// argument lists the fields a spec expects constraints for, each a path of keys and row
/// indexes, and is empty when it expects none.
pub type SchemaValidator =
    fn(&crate::Featurevisor, &str, &serde_json::Value, &[serde_json::Value]) -> SchemaChecked;

static SCHEMA_VALIDATOR: OnceLock<SchemaValidator> = OnceLock::new();

/// Gives the CLI a schemas package to run schema specs with. The
/// featurevisor-schemas crate's CLI registers one, so this crate does not depend on it.
pub fn register_schema_validator(validator: SchemaValidator) {
    let _ = SCHEMA_VALIDATOR.set(validator);
}

pub(crate) fn schema_validator() -> Option<SchemaValidator> {
    SCHEMA_VALIDATOR.get().copied()
}

pub fn run(cli: Cli) -> Result<(), String> {
    match cli.command {
        Some(options::Command::Test(options)) => {
            if options.common.environment.is_some() {
                return Err(
                    "--environment is not supported by test; environments come from assertions"
                        .into(),
                );
            }
            test::run(options)
        }
        Some(options::Command::Benchmark(options)) => {
            validate_output_options(&options.common, false)?;
            benchmark::run(options)
        }
        Some(options::Command::AssessDistribution(options)) => {
            validate_output_options(&options.common, true)?;
            assess_distribution::run(options)
        }
        None => {
            println!("Learn more at https://featurevisor.com/docs/sdks/rust/");
            Ok(())
        }
    }
}

fn validate_output_options(options: &CommonOptions, distribution: bool) -> Result<(), String> {
    if options.quiet || options.show_datafile || (options.verbose && !distribution) {
        return Err("--quiet and --show-datafile are test options; --verbose is supported by test and assess-distribution".into());
    }
    Ok(())
}
