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
