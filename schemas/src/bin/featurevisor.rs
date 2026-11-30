//! The featurevisor CLI with schema specs, which validate their values with this
//! crate as the JavaScript CLI does: `cargo run -p featurevisor-schemas --features cli --bin featurevisor -- test`.

use clap::Parser;
use featurevisor::cli::{register_schema_validator, run, Cli};
use featurevisor::Featurevisor;
use featurevisor_schemas::{PathPart, Schemas};
use serde_json::{json, Map, Value};

/// The issues a value has, as a test result shows them, without the schema key every issue repeats.
fn validate(f: &Featurevisor, schema: &str, value: &Value) -> Vec<Value> {
    let schemas = Schemas::new(f);
    let issues = schemas
        .validate(schema, value, None)
        .issues
        .into_iter()
        .map(|issue| {
            let path = issue
                .path
                .iter()
                .map(|part| match part {
                    PathPart::Key(key) => json!(key),
                    PathPart::Index(index) => json!(index),
                })
                .collect();
            let mut described = Map::new();
            described.insert("path".into(), Value::Array(path));
            described.insert("code".into(), json!(issue.code));
            if let Some(mutation) = issue.mutation {
                described.insert("mutation".into(), json!(mutation));
            }
            described.insert("message".into(), json!(issue.message));
            described.insert("params".into(), Value::Object(issue.params));
            Value::Object(described)
        })
        .collect();
    schemas.close();
    issues
}

fn main() {
    register_schema_validator(validate);
    let cli = Cli::try_parse().unwrap_or_else(|error| error.exit());
    if let Err(error) = run(cli) {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
