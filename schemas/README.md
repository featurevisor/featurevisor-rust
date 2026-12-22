# Featurevisor Schemas for Rust

This crate validates data against the [schemas](https://featurevisor.com/docs/schemas/) a Featurevisor datafile carries, with the same rules, messages and conditions as `@featurevisor/schemas` in JavaScript.

Schemas are experimental, so their API may change in a minor release, as in JavaScript.

## Installation

```toml
[dependencies]
featurevisor = "3.2"
featurevisor-schemas = "3.2"
```

The crate requires Rust 1.74 or newer, as the base Featurevisor crate does, and the same version of `featurevisor`.

## Usage

```rust
use featurevisor_schemas::Schemas;

let schemas = Schemas::new(&f);

let result = schemas.validate("signUp", &body, None);
if !result.is_valid() {
    println!("{}", serde_json::to_string(&result.flatten())?);
}

let sign_up: SignUp = schemas.parse("signUp", &body, None)?;
```

`SchemasOptions` and `HandleOptions` are built with `new()` and their methods. Validation follows at most 128 references inside one another, which limits how deep a value can nest through them, and a check that returns an error or panics reports one `schema_check_error` diagnostic per schema and check key. A key `required` lists is required without `properties` too, and a check's input in a field's handle is the field's value. Rust has no "no value" for a field's handle, since `null` is a value.

A validation answers through the SDK's module API as an evaluation of the schema, so modules' `after_evaluation` and `observe_evaluation` see it, with its reason and each issue's path, code and mutation, never a value or a message. Handles describe a schema's fields for rendering a form, and checks in code run after the rules and their evaluation. `dependents(path)` gives what reads the field, what reads around it and what reads inside it, so a form that saves a group or removes a row validates the right fields again. A field's handle runs a check in code that reads only inside that field, and a check that reads another field runs on the schema's handle. See the [Rust SDK documentation](https://featurevisor.com/docs/sdks/rust/#schemas) for handles, messages, refinements and option sources.

## License

MIT
