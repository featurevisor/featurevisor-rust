# Featurevisor Schemas for Rust

This crate validates data against the [schemas](https://featurevisor.com/docs/schemas/) a Featurevisor datafile carries, with the same rules, messages and conditions as `@featurevisor/schemas` in JavaScript.

Schemas are experimental, so their API may change in a minor release, as in JavaScript.

## Installation

```toml
[dependencies]
featurevisor = "2.0"
featurevisor-schemas = "2.0"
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

Handles describe a schema's fields for rendering a form, and checks in code run after the rules. See the [Rust SDK documentation](https://featurevisor.com/docs/sdks/rust/#schemas) for handles, messages, refinements and option sources.

## License

MIT
