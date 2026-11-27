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

/// Validates a value with a schema of an instance's datafile, for schema specs:
/// the issues found, each an object of `path`, `code`, `mutation` when a mutation
/// set the rule, `message` and `params`, in the order validation found them.
pub type SchemaValidator =
    fn(&crate::Featurevisor, &str, &serde_json::Value) -> Vec<serde_json::Value>;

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
