# Featurevisor Rust SDK <!-- omit in toc -->

The Featurevisor Rust SDK evaluates flags, variations and variables in Rust applications, from a datafile it holds in memory. It is synchronous and thread safe.

## Table of contents <!-- omit in toc -->

- [Install](#install)
- [Create an instance](#create-an-instance)
  - [Concurrency](#concurrency)
- [Context](#context)
- [Check a flag](#check-a-flag)
- [Get a variation](#get-a-variation)
- [Get a variable](#get-a-variable)
  - [Typed methods](#typed-methods)
  - [Composed variables](#composed-variables)
- [Default values](#default-values)
- [Evaluate everything at once](#evaluate-everything-at-once)
  - [Hand results from server to client](#hand-results-from-server-to-client)
- [Sticky values](#sticky-values)
- [Update the datafile](#update-the-datafile)
  - [Merge or replace](#merge-or-replace)
  - [Refresh on an interval](#refresh-on-an-interval)
- [Child instances](#child-instances)
- [Events](#events)
  - [`datafile_set`](#datafile_set)
  - [`context_set`](#context_set)
  - [`sticky_features_set`](#sticky_features_set)
  - [`sticky_variables_set`](#sticky_variables_set)
  - [`error`](#error)
- [Diagnostics](#diagnostics)
  - [Evaluation errors](#evaluation-errors)
- [Evaluation details](#evaluation-details)
  - [Evaluation reasons](#evaluation-reasons)
- [Modules](#modules)
  - [Dependency evaluations](#dependency-evaluations)
  - [Register a module](#register-a-module)
  - [Read the datafile from a module](#read-the-datafile-from-a-module)
- [Schemas](#schemas)
  - [Create a schemas instance](#create-a-schemas-instance)
  - [Validate a value](#validate-a-value)
  - [Read the issues](#read-the-issues)
  - [Get a handle](#get-a-handle)
  - [Read constraints and choices](#read-constraints-and-choices)
  - [Read annotations](#read-annotations)
  - [Start a form](#start-a-form)
  - [Follow the values typed so far](#follow-the-values-typed-so-far)
  - [Leave out what does not apply](#leave-out-what-does-not-apply)
  - [Show what is left](#show-what-is-left)
  - [Validate again at the right time](#validate-again-at-the-right-time)
  - [Choose the messages](#choose-the-messages)
  - [Check in code](#check-in-code)
  - [Options from your application](#options-from-your-application)
  - [Read form data](#read-form-data)
  - [Validate on the server](#validate-on-the-server)
  - [Listen for changes](#listen-for-changes)
  - [Values in other shapes](#values-in-other-shapes)
  - [Patterns](#patterns)
  - [When validation fails closed](#when-validation-fails-closed)
- [Close](#close)
- [OpenFeature](#openfeature)
- [CLI usage](#cli-usage)
  - [Test](#test)
  - [Benchmark](#benchmark)
  - [Assess distribution](#assess-distribution)
- [GitHub repositories](#github-repositories)
- [Development of this package](#development-of-this-package)
- [License](#license)

<!-- FEATUREVISOR_DOCS_BEGIN -->

## Install

```toml
[dependencies]
featurevisor = "3.3"
```

The SDK supports Rust 1.74 and later. On Rust 1.74, run `cargo update -p psm --precise 0.1.26` if dependency resolution selects a `psm` release that needs a newer compiler. Upgrading an existing application? Follow the [Rust migration guide](https://featurevisor.com/docs/migrations/v4/rust/).

The [CLI](#cli-usage) is behind the `cli` feature:

```toml
featurevisor = { version = "3.3", features = ["cli"] }
```

## Create an instance

Read a [datafile](https://featurevisor.com/docs/building-datafiles/) and create an instance with it:

```rust
use featurevisor::{context, create_featurevisor, DatafileInput, FeaturevisorOptions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let datafile = std::fs::read_to_string("featurevisor-all.json")?;
    let f = create_featurevisor(FeaturevisorOptions {
        datafile: Some(DatafileInput::Json(datafile)),
        ..Default::default()
    });
    let context = context! { "userId" => "user-4" };
    println!("{}", f.is_enabled("checkout", Some(&context)));
    f.close();
    Ok(())
}
```

This example closes the instance at once. In a long running service, keep it for every evaluation and close it at shutdown. `datafile` takes `DatafileInput::Json` with the text, or `DatafileInput::Content` with a parsed `DatafileContent`. Every option is optional, so an instance can start without a datafile and [receive one later](#update-the-datafile):

| Option                                | Sets                             |
| ------------------------------------- | -------------------------------- |
| `datafile`                            | The datafile to evaluate         |
| `context`                             | The [instance context](#context) |
| `sticky_features`, `sticky_variables` | [Sticky values](#sticky-values)  |
| `log_level`, `on_diagnostic`          | [Diagnostics](#diagnostics)      |
| `modules`                             | [Modules](#modules)              |

Create one instance and reuse it. On a server that handles many users, give each request a [child instance](#child-instances).

### Concurrency

`Featurevisor` is `Clone`, `Send` and `Sync`, and evaluations are safe from many threads. Apply changes, such as `set_datafile`, `set_context`, `set_sticky_features`, `set_sticky_variables`, `add_module`, `remove_module` and `close`, from one thread at a time, never during evaluations. Callbacks run without internal locks, so they can call the instance again.

An evaluation is not pinned to one datafile: a definition already selected finishes with it, and later dependency reads can see an update a callback made. Deep dependency chains grow the stack on the calling thread with `stacker`, so evaluation stays synchronous and keeps thread local context. WebAssembly is unsupported, since it cannot grow the stack.

## Context

Context is a map of [attribute](https://featurevisor.com/docs/attributes/) values, which the `context!` macro builds. The instance keeps a context of its own, and each evaluation can add to it.

Set it when creating the instance:

```rust
let f = create_featurevisor(FeaturevisorOptions {
    datafile: Some(DatafileInput::Json(datafile)),
    context: Some(context! { "country" => "nl" }),
    ..Default::default()
});
```

Add to it later with `set_context`, or replace it by passing `true` as the second argument:

```rust
f.set_context(context! { "userId" => "user-4" }, false);

f.set_context(
    context! {
        "userId" => "user-2",
        "country" => "nl",
    },
    true,
);
```

Context passed to an evaluation is merged over the instance context for that call only:

```rust
let context = context! {
    "userId" => "user-4",
    "country" => "nl",
};

f.is_enabled("checkout", Some(&context));
```

`get_context(None)` returns the instance context, and `get_context(Some(&context! { "country" => "de" }))` shows it merged with extra values without storing them.

## Check a flag

`is_enabled` reads a [flag](https://featurevisor.com/docs/flags/). Dutch users have the new `checkout`:

```rust
let context = context! {
    "userId" => "user-4",
    "country" => "nl",
};

if f.is_enabled("checkout", Some(&context)) {
    // show the new checkout
}
```

## Get a variation

`get_variation` returns the [variation](https://featurevisor.com/docs/variations/) of a feature, or `None` if the feature is disabled or has none:

```rust
if f.get_variation("pricing", Some(&context), None).as_deref() == Some("treatment") {
    // show the new pricing
}
```

For `user-4` it returns `"control"`, and for `user-2` it returns `"treatment"`.

## Get a variable

`get_variable` reads a [feature variable](https://featurevisor.com/docs/variables/#feature-variables) with a feature key and a variable key. For `user-4`, the `netherlands` rule sets the buy button's label to `"Nu kopen"`:

```rust
let label = f.get_variable("buyButton", "label", Some(&context), None);
```

`get_global_variable` reads a [global variable](https://featurevisor.com/docs/variables/#global-variables) instead, since Rust has no overloading. `supportEmail` returns `"support-nl@example.com"` for `user-4`:

```rust
let email = f.get_global_variable("supportEmail", Some(&context), None);
```

A value is a `VariableValue`, which serializes as JSON with `serde`.

### Typed methods

Each typed method returns `None` when the value has another type, and never parses a string. `get_variable_integer` returns `None` for the string `"1"`, and `get_variable_boolean` returns `None` for `"true"`.

| Method                 | Returns                                  |
| ---------------------- | ---------------------------------------- |
| `get_variable_boolean` | `Option<bool>`                           |
| `get_variable_string`  | `Option<String>`                         |
| `get_variable_integer` | `Option<i64>`                            |
| `get_variable_double`  | `Option<f64>`                            |
| `get_variable_array`   | `Option<Vec<VariableValue>>`             |
| `get_variable_object`  | `Option<HashMap<String, VariableValue>>` |
| `get_variable_json`    | `Option<VariableValue>`                  |

Each has a global form, such as `get_global_variable_string`:

```rust
let settings = f.get_global_variable_object("checkoutSettings", Some(&context), None);
// {"currency": "EUR", "paymentMethods": ["card"]}
```

### Composed variables

Read a [composed global variable](https://featurevisor.com/docs/variables/#compose-values) like any other global variable. For a string `compose` alias, choose the getter for the source's type, such as `get_global_variable_string` for an alias of `supportEmail`. It returns what the source's own getter returns, including decoded JSON and `None`.

A composition is evaluated in this order:

1. A sticky value for the whole variable, which skips everything after it.
2. Root `conditions`. When they miss, no source is read and no override runs. The result is `disabledValue` when supplied, otherwise `None`, with reason `conditions_unmet`.
3. The sources, with their own sticky values, the context and modules taking part as usual.
4. The [overrides](https://featurevisor.com/docs/variables/#override-composed-values), which run as they do for any global variable.

Compositions have no `defaultValue` or `useDefaultWhenDisabled`. With no override match, the reason is `variable_composed`, and a match reports `variable_override_rule`, with `variable_override_paths` listing every override that changed the value. Cycles, and chains of more than 256 dependencies, fail the whole evaluation.

## Default values

Pass `default_variation_value` or `default_variable_value` in `OverrideOptions` for when an evaluation produces no value, such as a feature missing from the datafile:

```rust
use featurevisor::OverrideOptions;

let label = f.get_variable(
    "buyButton",
    "label",
    Some(&context),
    Some(&OverrideOptions {
        default_variable_value: Some("Buy".into()),
        ..Default::default()
    }),
);
```

A default counts as given whenever it is `Some`, so `""`, `0`, `false` and `VariableValue::Null` are all valid defaults.

A failed variation or variable gives the default too, whatever failed. The detailed evaluation carries it with reason `Error`.

## Evaluate everything at once

`get_feature_evaluations` evaluates every loaded feature, or only the keys you pass:

```rust
let keys = ["checkout", "pricing", "buyButton"].map(String::from);
let evaluations = f.get_feature_evaluations(Some(&context), &keys, None);
// checkout:  enabled
// pricing:   enabled, variation "control"
// buyButton: enabled, variation "treatment", variables {"label": "Nu kopen"}
```

`get_global_variable_evaluations` does the same for global variables:

```rust
let keys = ["supportEmail", "checkoutSettings"].map(String::from);
let variables = f.get_global_variable_evaluations(Some(&context), &keys, None);
```

Pass an empty slice to evaluate them all. To see what is loaded without evaluating anything:

- `get_feature_keys()` lists every feature in the datafile, enabled or not.
- `get_global_variable_keys()` lists global variables, and `get_variable_keys("buyButton")` lists that feature's variables.
- `has_variations("pricing")` is `true` when a feature has variations, and `false` for an unknown feature.

### Hand results from server to client

Both results serialize to the shape [sticky values](#sticky-values) take. A server can evaluate once per request and pass the results to its client, so the first render matches what the server saw. The JavaScript SDK's [sticky values](https://featurevisor.com/docs/sdks/javascript/#hand-results-from-server-to-client) read them in a browser.

## Sticky values

Sticky values take precedence over the datafile. Use them to keep a user's result fixed, to answer before a datafile has loaded, or in unit tests:

```rust
use std::collections::HashMap;
use featurevisor::EvaluatedFeature;

let f = create_featurevisor(FeaturevisorOptions {
    sticky_features: Some(HashMap::from([
        ("checkout".to_string(), EvaluatedFeature { enabled: true, variation: None, variables: None }),
        ("pricing".to_string(), EvaluatedFeature {
            enabled: true,
            variation: Some("treatment".to_string()),
            variables: None,
        }),
    ])),
    sticky_variables: Some(HashMap::from([
        ("supportEmail".to_string(), "support@example.com".into()),
    ])),
    ..Default::default()
});
```

A sticky feature can also set `variables`. Change sticky values later with `set_sticky_features` and `set_sticky_variables`. Both merge when the second argument is `false`, and replace the whole map when it is `true`:

```rust
f.set_sticky_features(
    HashMap::from([(
        "checkout".to_string(),
        EvaluatedFeature { enabled: false, variation: None, variables: None },
    )]),
    true,
);
```

## Update the datafile

`set_datafile` gives the instance a newer datafile:

```rust
let accepted = f.set_datafile(DatafileInput::Json(datafile_json), false);
```

It returns `true` when the datafile is accepted, even if nothing changed, and `false` when it is rejected or the instance is closed. A rejected datafile leaves the previous one in place and is reported through [diagnostics](#diagnostics).

### Merge or replace

With `false`, the new datafile is merged into the current one:

- Its features, segments and global variables replace those with the same keys.
- Definitions it does not contain are kept.
- Its `revision` and `schemaVersion` are taken.

Pass `true` to replace the current datafile entirely. Do this when refreshing a complete datafile, so definitions removed from it do not linger:

```rust
f.set_datafile(DatafileInput::Json(datafile_json), true);
```

Merging is what lets one instance hold datafiles for several [targets](https://featurevisor.com/docs/targets/), loaded as each part of the application needs them. See [Loading datafiles on demand](https://featurevisor.com/docs/use-cases/on-demand-datafiles/).

### Refresh on an interval

The SDK starts no timer of its own. Refresh from your runtime's scheduler, such as a Tokio interval:

```rust
let refresher = f.clone();
tokio::spawn(async move {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(5 * 60));
    loop {
        interval.tick().await;
        match reqwest::get(DATAFILE_URL).await {
            Ok(response) if response.status().is_success() => {
                if let Ok(text) = response.text().await {
                    refresher.set_datafile(DatafileInput::Json(text), true);
                }
            }
            _ => eprintln!("Could not refresh datafile"),
        }
    }
});
```

A failed fetch keeps the previous datafile. `set_datafile` does not panic for an invalid datafile, it reports it through diagnostics. Abort the task when you stop, since `close()` does not stop it. Each accepted update emits [`datafile_set`](#datafile-set).

## Child instances

A server handles many users at once, so give each request a child with its own context:

```rust
let child = f.spawn(
    context! {
        "userId" => "user-4",
        "country" => "nl",
    },
    Default::default(),
);

child.is_enabled("checkout", None);
```

- The child copies the parent's context keys when it is spawned, and its own values win. Keys the parent adds later still reach it.
- Sticky values are not inherited. Pass them in `SpawnOptions` when the child needs some.
- A child has the parent's evaluation methods, plus `get_context`, `set_context`, `set_sticky_features`, `set_sticky_variables`, `on` and `close`.
- `close()` removes the child's listeners, including the ones it registered on its parent.

## Events

`on` subscribes to an `EventName` with an `EventHandler` and returns an `Unsubscribe`, safe to call more than once. The handler receives `EventDetails`, an enum with a variant per event.

### `datafile_set`

Emitted for every accepted datafile:

```rust
use std::sync::Arc;
use featurevisor::{EventDetails, EventName};

let unsubscribe = f.on(EventName::DatafileSet, Arc::new(|details: &EventDetails| {
    if let EventDetails::DatafileSet(set) = details {
        // set.revision, set.previous_revision, set.revision_changed, set.replaced,
        // set.features, set.variables and set.segments
        // evaluate the listed features and variables again
    }
}));

unsubscribe();
```

`DatafileSetDetails` is `#[non_exhaustive]`, so read its fields rather than build it. `replaced` says whether the datafile replaced the previous one or merged into it. `features` and `variables` list the keys whose results may have changed: those added, updated or removed, and those that depend on them through conditions, segments and composition sources, however indirectly. Evaluate those again and you have everything that changed.

`segments` lists the segments whose definitions were added, changed or, on a replace, removed. If a new datafile has the `netherlands` segment take Belgium too, `segments` is `["netherlands"]`, and `features` and `variables` include `checkout` and `supportEmail`, whose conditions read it. The first datafile lists every feature, global variable and segment. `sections` lists the changed entries of each [datafile section](#read-the-datafile-from-a-module), such as `schemas`.

### `context_set`

Emitted by `set_context`:

```rust
let unsubscribe = f.on(EventName::ContextSet, Arc::new(|details: &EventDetails| {
    if let EventDetails::ContextSet(set) = details {
        // set.context is the new instance context
        // set.keys lists the top level keys whose values changed
    }
}));
```

`keys` compares values, so a key set again to the value it already holds is not listed. Starting from the instance context `{"userId": "user-4", "country": "nl"}`:

```rust
use featurevisor::{AttributeValue, Context};

f.set_context(
    Context::from([("country".to_string(), AttributeValue::from("de"))]),
    false,
);
// keys: ["country"]

f.set_context(
    Context::from([
        ("country".to_string(), AttributeValue::from("de")),
        ("plan".to_string(), AttributeValue::from("paid")),
    ]),
    false,
);
// keys: ["plan"]

f.set_context(
    Context::from([
        ("userId".to_string(), AttributeValue::from("user-4")),
        ("country".to_string(), AttributeValue::from("de")),
    ]),
    true,
);
// keys: ["plan"]
```

A replace also lists the keys it removed, as `plan` above. Objects and arrays compare item by item, and numbers by value, so `Integer(30)` and `Double(30.0)` are the same. `keys` is sorted. `ContextSetDetails` is `#[non_exhaustive]` too.

### `sticky_features_set`

Emitted by `set_sticky_features`, with `features`, every feature that had a sticky value before the call or has one after it, and `replaced`.

### `sticky_variables_set`

Emitted by `set_sticky_variables`, with `variables` and `replaced`.

### `error`

Emitted for every diagnostic at `error`, with `EventDetails::Error` holding the `diagnostic`.

## Diagnostics

The SDK reports what happens during evaluation as diagnostics, at one of five levels: `Fatal`, `Error`, `Warn`, `Info` and `Debug`. By default, those at `Info` and above go to the console with a `[Featurevisor]` prefix.

`Debug` shows how each value was evaluated, which helps when a result surprises you. Set the level when creating the instance, or later with `set_log_level`. To send diagnostics somewhere other than the console, pass a handler:

```rust
use std::sync::Arc;
use featurevisor::{Diagnostic, LogLevel};

let f = create_featurevisor(FeaturevisorOptions {
    log_level: Some(LogLevel::Warn),
    on_diagnostic: Some(Arc::new(|diagnostic: &Diagnostic| {
        // send diagnostic.level, code, message and details to your observability system
    })),
    ..Default::default()
});

f.set_log_level(LogLevel::Debug);
```

The Rust SDK does not report `condition_read_missing`, the optional `Debug` diagnostic for a comparison that [reads its other side](https://featurevisor.com/docs/conditions/#compare-with-another-value) and finds nothing on one side.

Every diagnostic has a `level`, a `code`, a `message` and a `details` object. Values about an evaluation, such as `featureKey`, `variableKey`, `reason` and `evaluation`, are in `details`. The module, module name and original error say where an error came from, when known.

### Evaluation errors

`conditions_parse_error` is an `Error` diagnostic for malformed stringified conditions. It fires once per selector per datafile load, on first read for v4 datafiles and during `set_datafile` for v3 datafiles. Its `details` contain `conditions` with the raw string, `entityType` and `entityKey`.

Replacing an entity, either in a full replacement or a partial merge, allows its diagnostic to fire again. Retained entities do not repeat it.

The whole malformed selector evaluates to `false`, even under `not`, while other entities keep working and `set_datafile` returns `true` for an otherwise valid datafile. A malformed root gate is unmet and reports `conditions_unmet`.

`condition_unsupported` is a `Warn` diagnostic for conditions written for a newer release than the SDK, such as an operator or a `valueFrom` source it does not know. Its `details` contain `entityType`, `entityKey`, `construct`, naming what the SDK did not know, and the datafile's `featurevisorVersion`. It fires once per definition and datafile, and a package's conditions, such as a schema's, report it too. The whole conditions block that holds the construct evaluates to `false`, even under `not`, as a parse failure does. Upgrade the SDK, or keep the construct out of the datafile with [`engines`](https://featurevisor.com/docs/targets/#applications-on-older-sdks) on its target.

A comparison of a kind the SDK knows but written wrongly, such as one with no `operator`, an `operator` that is not text, or a feature leaf whose `enabled` is not `true` or `false`, never stops a datafile loading. It does not match and does not fail the evaluation, so the next rule is tried, and `not` around it matches. A negative number or a fraction in a variable's path finds nothing. The one exception is a variable's path that was not compiled, such as `"path": "a.b"`, which fails the evaluation that reaches it with reason `error`, even under `not`. No build writes these, and lint refuses them.

Regular expression conditions use the `regex` crate, which supports Featurevisor's portable subset. Lookaround and backreferences cannot run there, so they report `condition_match_error` rather than match. Lint your project before shipping its datafiles.

Dependency cycles fail the whole evaluation with reason `error`. SDK evaluation errors return the ordinary false or `None` result, and other entities keep working.

## Evaluation details

The `evaluate` methods return how a value was reached, not only the value:

```rust
f.evaluate_flag("checkout", Some(&context));
f.evaluate_variation("pricing", Some(&context), None);
f.evaluate_variable("buyButton", "label", Some(&context), None);
f.evaluate_global_variable("supportEmail", Some(&context), None);
```

For `user-4`, `evaluate_flag` returns an `Evaluation` with these fields set:

| Field             | Value               |
| ----------------- | ------------------- |
| `evaluation_type` | `Flag`              |
| `key`             | `"checkout"`        |
| `feature_key`     | `"checkout"`        |
| `reason`          | `Rule`              |
| `bucket_key`      | `"user-4.checkout"` |
| `bucket_value`    | `89312`             |
| `rule_key`        | `"netherlands"`     |
| `enabled`         | `true`              |

Every evaluation has a type, a `key` and a reason. `key` names the datafile entry it read: the feature's key, or the one a module's `before_evaluation` redirected to, a global variable's own key, or a package entry's key. The others are `None` unless they apply:

- `feature_key`, empty for global variables and package evaluations
- `bucket_key` and `bucket_value`, from 0 to 100,000, and the `rule_key` that matched
- `enabled`, `variation` and `variation_value`
- `variable_key`, `variable_value`, `variable_schema` and the global variable's definition
- `variable_override_key` and `variable_override_index` when a keyed override matched, and `variable_override_path` for a nested one
- `variable_override_paths`, every override path matched in order, for [accumulating overrides](https://featurevisor.com/docs/mutations/#accumulate-overrides). The singular fields describe the last match
- `conditions` when a [root gate](https://featurevisor.com/docs/conditions/) stopped the evaluation
- `error` when evaluation failed
- `details`, a package's answer, such as a [schema](#schemas) validation's, shared behind an `Arc`

### Evaluation reasons

[Test specs](https://featurevisor.com/docs/testing/) can assert them, written as JSON writes them.

| Reason                        | Meaning                                                                          |
| ----------------------------- | -------------------------------------------------------------------------------- |
| `feature_not_found`           | The feature is not in the datafile                                               |
| `disabled`                    | The feature is disabled                                                          |
| `no_variations`               | A variation was requested from a feature without variations                      |
| `variation_disabled`          | A disabled feature returned its `disabledVariationValue`                         |
| `variable_not_found`          | The feature variable or global variable is not in the datafile                   |
| `variable_default`            | The variable returned its default value                                          |
| `variable_composed`           | A global variable read its composition sources with no override match            |
| `variable_disabled`           | A disabled feature returned the variable's disabled value                        |
| `variable_override_variation` | A feature variable override matched inside a variation                           |
| `variable_override_rule`      | A feature variable override or global variable override matched                  |
| `conditions_unmet`            | Root conditions did not match. See `conditions`                                  |
| `no_match`                    | No rule, allocation or variation matched, or the bucket fell outside the rollout |
| `forced`                      | A `force` entry supplied the result                                              |
| `sticky`                      | A sticky value supplied the result                                               |
| `rule`                        | A matching rule supplied the result                                              |
| `allocated`                   | Bucketing allocated the result                                                   |
| `error`                       | Evaluation failed. See `error`                                                   |

A package's evaluation has its own reasons as `EvaluationReason::Package`, such as a schema validation's `valid`, `invalid` and `schema_not_found`, and `error` as every type has it.

## Modules

A module hooks into evaluation. It can change the context before an evaluation, change the result after it, or decide how users are bucketed. Implement the parts you need of the `FeaturevisorModule` trait:

```rust
use featurevisor::{
    ConfigureBucketValueOptions, EvaluateOptions, Evaluation, FeaturevisorModule, ModuleApi,
    ObserveEvaluationOptions,
};

struct AuditModule;

impl FeaturevisorModule for AuditModule {
    fn name(&self) -> Option<&str> {
        Some("audit")
    }

    fn setup(&self, api: &ModuleApi) {
        println!("Ready for revision {}", api.get_revision());
    }

    fn before_evaluation(&self, mut options: EvaluateOptions) -> EvaluateOptions {
        // evaluation_type, feature_key, variable_key and context
        options.context.insert("plan".into(), "paid".into());
        options
    }

    fn after_evaluation(&self, evaluation: Evaluation, _options: &EvaluateOptions) -> Evaluation {
        evaluation
    }

    fn observe_evaluation(&self, evaluation: &Evaluation, options: &ObserveEvaluationOptions<'_>) {
        // options.source is Application, Dependency or Bulk
        println!("{} {} {:?}", evaluation.type_name(), evaluation.key, options.source);
    }

    // between 0 and 100,000
    fn bucket_value(&self, options: ConfigureBucketValueOptions) -> u32 {
        options.bucket_value
    }

    fn close(&self) {
        // clean up when the instance closes
    }
}
```

`before_evaluation` and `after_evaluation` run for flags, variations and both kinds of variable, every module in registration order. A variable evaluation without a feature key is a global one. `before_evaluation` gets its own copy of the options, made once for the phase, and returns them changed: the phase applies whole or not at all, so return every change rather than keeping one elsewhere. `after_evaluation` runs only for an evaluation that completes, so one that failed skips it, one that failed while evaluating included, such as when a bucket key hook panicked, though the call's default still applies to it. What `after_evaluation` returns replaces the evaluation. A package's details may be shared between evaluations and are read only, so give new ones.

They run for a package's evaluations too, such as a [schema](#schemas) validation, whose type is `EvaluationType::Entry`. `EvaluateOptions::entry()` names the schema, its `kind` `schema` and its `key`, instead of a feature key, so context `before_evaluation` adds reaches the schema's conditions too, and the evaluation's `type_name()` is `schema`. A module that changes every evaluation in `after_evaluation` changes the validation's answer too, so check the type before changing one. `type_name()` names every evaluation's type as JavaScript does, `flag`, `variation`, `variable` or a package's own.

`observe_evaluation` sees every evaluation the caller gets, errors included, once each, after `after_evaluation`. It cannot change the answer, and a panic in it is caught and reported once per module and datafile revision as `module_observer_error`, while the modules after it still observe. `options.source` is `Application` for a getter, a child's or a package's method, `Dependency` for an evaluation another one asked for, observed before the one that asked, and `Bulk` for the reads `get_feature_evaluations` and `get_global_variable_evaluations` make. `options.context` is the context after every `before_evaluation`. A dependency that failed is not observed, since its failure reaches the evaluation that asked for it.

The trait cannot tell which methods a module overrides, so every module takes part in evaluations. One that only sets up, such as a package's, returns `false` from `takes_part_in_evaluations`, and evaluations skip it and cost what they did without it.

The before evaluation, after evaluation and observe phases each use the module membership at the start of that phase, and the bucket key and bucket value phases each use their own. Adding or removing a module during a phase does not change the iteration already in progress.

### Dependency evaluations

[Conditions](https://featurevisor.com/docs/conditions/) and [composition members](https://featurevisor.com/docs/variables/#compose-values) are evaluated through modules too. Their options carry `dependency_of`, naming the requesting evaluation, and `dependency_purpose`, `condition` for an eligibility check and `composition` for a consumed member value. Direct calls have neither.

When tracking consumed evaluations, skip eligibility checks, not every read with `dependency_of`, since a variation read through a composition can be an experiment exposure. Within one call, an evaluation that reads a dependency again with the same inputs and purpose gets it from memory, so callbacks can run fewer times than there are reads. Two evaluations that read the same dependency each have it evaluated and observed, since a module may answer each of them differently. Return the same result for the same input during one evaluation, and pass values that change through the context.

### Register a module

Pass modules when creating the instance, or add them later:

```rust
use std::sync::Arc;

let f = create_featurevisor(FeaturevisorOptions {
    modules: vec![Arc::new(AuditModule)],
    ..Default::default()
});

let remove = f.add_module(Arc::new(TrackingModule));

// later
if let Some(remove) = remove {
    remove();
}
f.remove_module("audit");
```

`add_module` returns `None` for a module whose name is already registered, and reports `duplicate_module`.

### Read the datafile from a module

A package, such as [schemas](#schemas), reads the datafile through the `ModuleApi` `setup` receives:

- `get_generation()` counts what evaluations read: the number grows with every new datafile, context, sticky value and module, before any listener hears of the change. A package that keeps what it worked out keeps this number beside it, and works it out again once the number is another.
- `get_entry(section, key)` returns an entry of a section, a top level key besides Featurevisor's own whose value is an object, such as `schemas`, and `get_entry_keys(section)` lists a section's keys.
- `match_conditions(conditions, context, options)` answers the package's own conditions with the instance's engine, segments and feature leaves included. `MatchConditionsOptions` readers answer leaves only the package knows, such as `input`. [`valueFrom`](https://featurevisor.com/docs/conditions/#compare-with-another-value) reads either side from them, `{"input": "email"}`, or from the context and variables as any comparison does, so an attribute compares with a field, and a field with a global variable. A condition that cannot be answered does not match and reports `condition_match_error` or `evaluation_error`, and one the SDK does not know reports `condition_unsupported`. Conditions given as JSON text, as Core writes them, are parsed and checked once per text, up to 1,000 texts per datafile, after which the cache starts over. Conditions given as a JSON object or array are checked on each call.
- `evaluate(&PackageEvaluationRequest::new(kind, key).with_context(context), |scope| ...)` answers for the package's own entry as a getter evaluates a flag. Every module's `before_evaluation` runs first, with `EvaluateOptions::entry()` naming the entry, and the conditions the closure answers with `scope.match_conditions(conditions, readers)` read the context the modules leave, in one dependency session. The closure answers `PackageAnswer::new(reason).with_details(details)`, and the evaluation built from it, with the request's key, goes through `after_evaluation` and is observed. Build the package's result from the evaluation that comes back. A panic in `before_evaluation`, in the closure or in `after_evaluation`, `PackageAnswer::failed(error)`, or a condition that cannot be answered answers `error` with one `evaluation_error`, and `after_evaluation` never sees it. An observer's panic changes nothing. Once a condition has failed every later one answers `false` and `scope.failed()` is `true`, so the closure can stop, and it can never answer in part. A closure that answers `PackageAnswer::new("error")` fails the same way, so answer `PackageAnswer::failed(error)` with the error instead.
- `read(&request, |scope| ...)` reads the entry the same way without answering for it, such as for a field's description, and returns the closure's result as it is. No `after_evaluation` runs, nothing is observed, and a condition that cannot be answered fails only itself. It was named `evaluate` before.

Feature and variable leaves reach modules as dependencies, whose `dependency_of` has `EvaluationType::Entry` and names the package's entry in `entry`. `ModuleApi` can be cloned and kept, and `has_module(name)` on the instance says whether a module of that name is registered.

## Schemas

Schemas validate data against the [schemas](https://featurevisor.com/docs/schemas/#validate-application-data) your datafiles deliver, with the instance you already have, and the same rules, messages and conditions as `@featurevisor/schemas` in JavaScript.

Schemas are experimental, so their API may change in a minor release, as in JavaScript. [What stays the same](https://featurevisor.com/docs/schemas/#what-stays-the-same) lists what only a major release changes.

The examples validate `signUp` as [Test the rules](https://featurevisor.com/docs/schemas/mutations/#test-the-rules) shows it whole. It words a few issues itself and gives no field a title. Where an example reads annotations or choices, it adds those of [Schema annotations](https://featurevisor.com/docs/schemas/annotations/), and says so. The conveniences `result.flattened()`, `SchemaIssue::field()`, `FieldConstraints::attributes()`, `SchemaOption::title()` and the `read` of a check are this SDK's own, which JavaScript lacks.

### Create a schemas instance

The schemas package is a separate crate, released with the same version as the SDK:

```toml
[dependencies]
featurevisor = "3.3"
featurevisor-schemas = "3.3"
```

Create it from the SDK instance. Call it `s`, as the SDK instance is `f`:

```rust
use featurevisor_schemas::Schemas;

let s = Schemas::new(&f);
```

It holds no copy of the schemas. Every call reads the datafile `f` has now, so a [new datafile](#update-the-datafile) applies at the next validation. Validate once `f` has its datafile, as you would evaluate flags. Compiled schemas are kept until a datafile changes them, and nothing is built from text. `Schemas` and its handles are cheap to clone, safe to share between threads, and close when the last of them is dropped, or with `close()`.

### Validate a value

```rust
let value = serde_json::json!({
    "email": "user-1@example.com",
    "confirmEmail": "user-1@example.com",
    "displayName": "A",
    "country": "nl",
    "accountType": "personal",
});

let result = s.validate("signUp", &value, None);

if !result.is_valid() {
    // show result.issues beside the form's fields
}
```

- `s.validate(key, &value, context)` returns a `SchemaResult` with its `issues`, and `result.value(&value)` when there are none. It never coerces or fills defaults.
- The rules [read what people enter](https://featurevisor.com/docs/schemas/#read-what-people-enter) first, so an empty field counts as missing. `result.value(&value)` is the value as they read it, without what the schema [leaves out](https://featurevisor.com/docs/schemas/#send-what-was-checked) and with text trimmed. With nothing to leave out or trim, it is the one you gave, which is not copied and never changes. A value the rules change comes back as the maps and lists the package works with.
- `s.is_valid(key, &value, context)` returns a boolean.
- `s.parse::<T>(key, &value, context)` validates and then deserializes that same `value` into your own type, or returns `ParseError::Invalid` with the issues.
- `context` is merged over the instance's, for the [conditions](https://featurevisor.com/docs/schemas/mutations/#read-the-context) a schema's rules read.
- A validation runs as the schema's own evaluation, so a [module](#modules)'s `before_evaluation` sees it, with `EvaluateOptions::entry()` naming the schema, and context the module adds reaches every condition, as it does for flags. `after_evaluation` and `observe_evaluation` see it too, with reason `valid`, `invalid` or `schema_not_found`, and `details` with `valid`, the schema's `hash` and each issue's `path`, `code` and `mutation`, never a value or a message. The result follows what comes back: `valid` passes the value, and `error`, or `invalid` with no issues, fails it closed with one `refineError`. Checks in code run after the evaluation.
- `s.keys()` lists the schemas the datafile has, in name order by code point, and `s.has(key)` says whether it has one.

A key the datafile does not have fails closed, with one `schemaNotFound` issue, and a `schema_not_found` [diagnostic](#diagnostics) at `Warn`, once per key until the next datafile. A target that forgot to deliver a schema is noticed rather than letting everything through.

### Read the issues

Every issue has a `message`, a `path` of object keys and array indices, the `code` of the rule that failed, its `params` and the `schema` validated. It serializes to JSON for an error response:

```json
{
  "message": "Use at least 2 characters",
  "path": ["displayName"],
  "code": "minLength",
  "params": { "minLength": 2, "length": 1 },
  "schema": "signUp"
}
```

An item of a list without a title of its own takes its list's, the nearest list's where lists nest, in `params["title"]` and in the default words. Validation reports every issue it finds, so a form can mark every field at once. This message is the schema's own, from its [messages](https://featurevisor.com/docs/schemas/#word-the-issues). An issue the schema does not word has a default message in English, such as `Value at "displayName" must be at most 40 characters long (got 41).`, or `Display name must be at most 40 characters long.` where the field has a title. An issue about a field with a [title](https://featurevisor.com/docs/schemas/annotations/#title-the-fields) carries it in `params["title"]`, and one whose rule a [mutation](https://featurevisor.com/docs/schemas/mutations/) set names it in `mutation`.

| Code                                   | Raised when                                                                                | Params                                                                                                      |
| -------------------------------------- | ------------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------- |
| `type`                                 | The value has another type                                                                 | `type`, `received`                                                                                          |
| `const`, `enum`                        | The value is not one allowed                                                               | `const`, or `options` and `titles`, or `optionSource`                                                       |
| `minimum`, `maximum`                   | A number is out of range                                                                   | The limit and `value`                                                                                       |
| `exclusiveMinimum`, `exclusiveMaximum` | A number is at or past a limit it must stay within                                         | The limit and `value`                                                                                       |
| `multipleOf`                           | An integer is not a whole multiple                                                         | `multipleOf` and `value`                                                                                    |
| `minLength`, `maxLength`               | A string is too short or too long                                                          | The limit and `length`                                                                                      |
| `pattern`, `format`                    | A string has the wrong shape                                                               | `pattern` or `format`                                                                                       |
| `minItems`, `maxItems`                 | An array has too few or too many items                                                     | The limit and `count`                                                                                       |
| `uniqueItems`                          | An array repeats an item                                                                   | `index` of the first repeat                                                                                 |
| `required`, `additionalProperties`     | A key is missing, or there is one it does not allow                                        | `key`, and `dependentOn`, the key that [brings it](https://featurevisor.com/docs/schemas/#require-keys-together) |
| `oneOf`                                | No branch matches, or more than one does                                                   | `matches`                                                                                                   |
| `refine`                               | An `issues` entry matches, or a [check in code](#check-in-code) fails                      | `refine`, the entry's key, and the entry's own `params`                                                     |
| `refineError`                          | A check in code fails with an error, a limit has no value, or the schema cannot be applied | `refine`, for a check in code                                                                               |
| `schemaNotFound`                       | The datafile has no such schema or field                                                   | `schema`, and `field`                                                                                       |

A `required` issue's path is the missing key's, and an `additionalProperties` issue's is the extra key's, so a form shows both beside the field they are about.

`result.flattened()` groups the messages by field, in the shape of Zod's `flattenError`:

```rust
if !result.is_valid() {
    // { "formErrors": [], "fieldErrors": { "displayName": ["Use at least 2 characters"] } }
    return (StatusCode::UNPROCESSABLE_ENTITY, Json(result.flattened()));
}
```

Issues, flattened issues, constraints, options and progress serialize to JSON as JavaScript's do: an issue is `{ "message", "path", "code", "params", "schema", "mutation"? }` with `mutation` left out when no mutation set the rule, and constraints use `required`, `minLength`, `maxLength`, `min`, `max`, `step` and `multiple`, leaving out what is unset.

Your own issues, such as `That email is registered` from a unique index, go through the same functions. `SchemaIssue::new(path, code, message)` builds one with an empty schema and params, and `flatten_issues` groups any list of them:

```rust
use featurevisor_schemas::{flatten_issues, order_issues, SchemaIssue};

let mut issues = result.issues;
issues.push(SchemaIssue::new(["email"], "taken", "That email is registered"));
let body = flatten_issues(&order_issues(&issues, &s.get("signUp")));
```

Codes and render kinds have constants, `IssueCode::REQUIRED` and `RenderAs::SELECT`, with `IssueCode::ALL` and `RenderAs::ALL` listing them, so a typo fails to compile. They are `&'static str`, so `issue.code == IssueCode::REQUIRED` compares as text, and a code of your own works as before.

Validation promises no order. `order_issues` sorts issues as people read the form, by a handle's fields in their [order](#read-annotations), for a summary at the top or for focusing the first field with one:

```rust
use featurevisor_schemas::order_issues;

let ordered = order_issues(&result.issues, &s.get("signUp").with_input(&value, None));
```

### Get a handle

`s.get(key)` gives the schema's handle:

```rust
let sign_up = s.get("signUp");
```

A handle is one schema as an object your code holds: it validates, and describes the schema's fields, constraints, choices and annotations for a form. It is stable, and reads the current datafile whenever it is used, so keep one for the life of the application. A handle per call works too, and costs a lookup.

| Member                                          | What it is                                                                                                                 |
| ----------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------- |
| `validate`, `is_valid`, `parse`                 | As on `s`, without the key                                                                                                 |
| `field(path)`                                   | The handle of one field, such as `field("displayName")`                                                                    |
| `fields()`                                      | An object's fields' handles, in [order](#read-annotations), each with its `name()`                                         |
| `constraints()`, `field_constraints()`          | HTML validation attributes, by field path from `field_constraints()`, [below](#read-constraints-and-choices)               |
| `options()`, `field_options()`, `option(value)` | Its choices, by field path from `field_options()`, and one choice by value                                                 |
| `render_as()`                                   | What its rules say the field renders as, such as `Some(RenderAs::SELECT)`                                                       |
| `annotations()`                                 | Its [annotations](#read-annotations)                                                                                       |
| `with_input(&input, context)`                   | The same handle with an [input](#follow-the-values-typed-so-far)                                                           |
| `starting_values(saved, context)`               | The values [a form starts with](#start-a-form)                                                                             |
| `from_form_data(data, context)`, `from_form_body(body, context)` | A value read from [form data](#read-form-data)                                                                             |
| `excluded()`                                    | Whether the field [does not apply](#leave-out-what-does-not-apply) now                                                     |
| `payload()`                                     | With an input, that input [as the rules read it](#leave-out-what-does-not-apply)                                           |
| `progress()`                                    | The fields required now, and those [without a value](#show-what-is-left)                                                   |
| `reads()`                                       | The fields its rules and checks in code read                                                                               |
| `dependents(path)`                              | The fields to [validate again](#validate-again-at-the-right-time) when one changes                                         |
| `version()`, `hash()`                           | Text that changes when the same value could [validate otherwise](#validate-again-at-the-right-time), and the schema's hash |
| `subscribe(listener)`                           | A call when `version()` [changes](#listen-for-changes)                                                                     |
| `key()`, `path()`, `name()`                     | The schema's key, and the field's path and own name                                                                        |

`field` takes a field name as form libraries write it: `address.city`, `items.0.name` or `items[0].name`, and `items[].name` for every item alike. A key a path would read otherwise, one that holds a dot or a bracket, is empty or `*`, or is digits that read as an index, is written quoted in brackets, `labels["member.joined"]`, in every path a handle writes: an issue's `field()`, the keys of flattened issues, `reads()`, `dependents()`, `progress()`, constraints and messages. The reader takes such a key back whatever it holds. It follows references, and goes into a nullable object and the [branches one field tells apart](https://featurevisor.com/docs/schemas/#tell-objects-apart). It stops at any other `oneOf`. A field's handle reports issues with paths relative to the field, and a path the schema lacks fails closed with `schemaNotFound`.

Form libraries validate an empty field by passing no value, and Rust has none apart from `Value::Null`. So a field's handle reads `Value::Null` as the rules read it, as missing, as [Count an empty input as missing](https://featurevisor.com/docs/schemas/#count-an-empty-input-as-missing) says, unless the field says `blank: value`. `sign_up.field("taxId").validate(&Value::Null, None)` passes, `sign_up.field("displayName").validate(&Value::Null, None)` reports `required`, since `signUp` requires a display name, and `sign_up.field("password").validate(&Value::Null, None)` reports `type`, since its `blank: value` keeps null as a value, which is not text. Before the datafile has arrived, or when its target does not deliver the schema, `hash()` is `None`, so a form can wait for it.

### Read constraints and choices

`constraints()` are named after HTML attributes:

```rust
let constraints = sign_up.field("displayName").constraints();
// required: true, min_length: Some(2), max_length: Some(40)

sign_up.field_constraints()["password"].min_length; // Some(8)

constraints.attributes();
// [("required", ""), ("minlength", "2"), ("maxlength", "40")], for a template
```

- `required`, when the key is required, so an input left empty fails
- `min_length` and `max_length`, from the same rules on a string
- `min` and `max`, from a number's limits, so an `integer` with `exclusiveMinimum: 0` has `min: 1`
- `step`, an `f64` like `min` and `max`, for an `integer`: its `multipleOf`, or 1. A `number` has none
- `multiple`, for an array, such as a multiple select
- `min_items` and `max_items`, for an array, so an add button can stop at the limit and a counter say "3 of 20"

An input left empty fails only some fields. A nullable field reads it as `null`, an unchecked box as `false` and a list with nothing chosen as `[]`, so those leave `required` out. `pattern` is left out too, since browsers compile patterns their own way, and validation still checks it.

`options()` lists a field's choices in the order of its rules, each with what its [annotations](https://featurevisor.com/docs/schemas/annotations/#label-the-choices) say, and `option(value)` finds one, for showing a value saved earlier:

```rust
let country = sign_up.field("country");

country.options();                                          // nl, de and be
country.option(&"nl".into()).and_then(|o| o.title().map(String::from)); // Some("Netherlands")
country.option(&"fr".into());                               // None
```

A schema the datafile lacks has no constraints and no choices, so a form renders before its datafile arrives. `render_as()` answers the switch every generic form writes, from the field's rules alone:

| `render_as()`                        | From                                              |
| ------------------------------------ | ------------------------------------------------- |
| `RenderAs::TEXT`                     | `type: string`, or a nullable one                 |
| `RenderAs::DATE`, `RenderAs::DATE_TIME` | A string with that `format`                    |
| `RenderAs::VERSION`                  | A string with `format: semver`                    |
| `RenderAs::NUMBER`                   | `type: integer` or `type: number`                 |
| `RenderAs::BOOLEAN`                  | `type: boolean`, or `const: true`                 |
| `RenderAs::SELECT`                   | Any other `enum`, `const` or `oneOf` of constants |
| `RenderAs::MULTISELECT`              | An array whose items are choices                  |
| `RenderAs::OBJECT`, `RenderAs::LIST` | An object, or any other array                     |

Any other `oneOf` has no `render_as()`, and the handle answers `None`. Your own annotation, such as `input: select`, still wins over it.

### Read annotations

A handle's `annotations()` are its node's own, and `fields()` gives an object's fields in its `order`:

```rust
// With the annotations of Schema annotations:
sign_up.annotations().get("title"); // Some("Create your account")

sign_up.fields().iter().map(|field| field.path()).collect::<Vec<_>>();
// ["displayName", "email", "country", "accountType", "address", ...]
```

`readOnly` on an object reaches every field inside it, so each field's `annotations()` say `readOnly: true`. `default` is the value a form starts a field with, and a handle from `with_input` has the one a [mutation sets](https://featurevisor.com/docs/schemas/annotations/#start-a-field-with-a-value). The fields `order` lists come first, and the rest follow in name order by Unicode code point, as in every SDK. A field or schema the datafile lacks has no annotations. [Schema annotations](https://featurevisor.com/docs/schemas/annotations/) writes them.

### Start a form

`starting_values` gives the values a form starts with, each field's [`default`](https://featurevisor.com/docs/schemas/annotations/#start-a-field-with-a-value), and `starting_values(Some(&saved), None)` puts a saved record's own values over them:

```rust
sign_up.starting_values(None, None);
// { "country": "nl" }

let saved = serde_json::json!({ "id": 7, "displayName": "Ada", "accountType": null });

sign_up.starting_values(Some(&saved), None);
// { "displayName": "Ada", "country": "nl" }
```

- A key the schema does not have is left out, such as the record's `id`, since it would fail the whole form.
- A field saved as `null` starts empty, never from its default, so nobody's cleared answer comes back. A record saved as `null` starts from the defaults, as no record does.
- A default follows the [mutations](https://featurevisor.com/docs/schemas/mutations/) that match, in the context and for the values the form starts with. Give a context second to use another.
- `sign_up.field("invites[]").starting_values(None, None)` is what a new row of a list starts with.
- An object the object around it does not require, and nothing was saved for, never starts from defaults alone. Reading treats an optional object that holds no value once read as absent, in `validate`, in a view's `payload` and in form data alike, so a form can be sent without a co-applicant nobody asked for.

It checks nothing and changes nothing you give it. Before the datafile has arrived it gives `{}`.

### Follow the values typed so far

A handle's constraints and choices describe the schema's own rules, with the mutations whose conditions read only the context applied, such as a rollout's or a country's. `with_input(&input, context)` gives the same handle with an input, such as a form's values, with the [mutations](https://featurevisor.com/docs/schemas/mutations/) that match it applied, so a tax ID shows as required once a business account is chosen:

```rust
let values = serde_json::json!({
    "accountType": "business",
    "country": "nl",
});

sign_up.field("taxId").constraints().required;                         // false
sign_up.with_input(&values, None).field("taxId").constraints().required; // true
```

Every member follows the input, at every depth: `constraints()`, `options()`, `render_as()`, `annotations()`, `fields()` and `field`. Make one where you render rather than keeping one. A view follows the instance's context too, and a context given to `with_input` goes over it. `with_input` on a field of a view keeps the view's whole input and replaces only that field's value, so the mutations of the objects around it still see the rest. On a field with no view around it, nothing around the field excludes it, so it is judged rather than let through. A handle outside a view applies the mutations whose conditions read no input, answered with the instance's context, and those that read the input only in a view.

A field's handle from a view also runs the `issues` entries of the objects around it whose path is the field or lies inside it, judged on the view's whole input with the value in the field's place, so `confirmPassword` fails when it differs from `password` before the form is sent. Their issues have paths from the field. `reads()` lists the fields the conditions of a handle's mutations and issues read, so a form can validate again only when one of them changes.

### Leave out what does not apply

A field the schema [excludes](https://featurevisor.com/docs/schemas/#leave-out-what-does-not-apply) stays in `fields()`, so your form chooses whether to hide it or keep its place. `excluded()` says which, and `payload()` is the input as the rules read it:

```rust
let view = sign_up.with_input(
    &serde_json::json!({
        "email": "user-1@example.com",
        "displayName": "Ada",
        "accountType": "personal",
        "taxId": "NL123456789B01",
    }),
    None,
);

view.field("taxId").excluded(); // true
view.payload();
// Some({ "email": "user-1@example.com", "displayName": "Ada", "accountType": "personal" })
```

`payload()` also leaves out what is empty and trims what the schema trims, and the fields of a variant the input has not chosen. It validates nothing, so it suits a draft.

To send or store a value, use `result.value(&value)` of what `validate` returns, which leaves out the same and passed every rule. Nothing checks an excluded field, and a request can hold anything in one, so never store the body itself.

### Show what is left

`progress()` lists every field required now, and those of them without a value, for "2 of 6 filled" or a list of what is missing. It follows the values, inside the objects and rows they hold, and validates nothing:

```rust
let progress = sign_up
    .with_input(&serde_json::json!({ "accountType": "business", "displayName": "Ada" }), None)
    .progress();

progress.required; // ["email", "confirmEmail", "displayName", "country", "accountType", "taxId"]
progress.missing;  // ["email", "confirmEmail", "country", "taxId"]
```

`progress()` counts the fields that take a value, never an object: a required object's own required fields count, whether it holds a value yet or not. A list with nothing in it is missing, and so is a value, or every item of a list of choices, that is no longer one of the field's choices, a list a lookup gives included. Fields come in the order the rules list them, then those other keys bring, and then those the fields hold, by name and rows by index.

### Validate again at the right time

One field's change can make another wrong. `dependents` gives the fields to validate again when a field changes, whether or not the rules that read it match now, so a form checks those and no others:

```rust
sign_up.dependents("accountType"); // ["taxId"]
sign_up.dependents("email"); // ["confirmEmail", "displayName"]
sign_up.dependents("invites.2.admin"); // ["invites.2.name"]
```

What a [check in code](#check-in-code) or an [option source](#options-from-your-application) says it reads is in `reads()` too, and the field it checks is one of their dependents. So a city looked up by country is looked up again when the country changes.

`dependents` keeps one promise: validate the field that changed and those it names, and every issue is right again. Some of the names can surprise:

| When this changes                    | This is a dependent                           | Why                                                 |
| ------------------------------------ | --------------------------------------------- | --------------------------------------------------- |
| `lines.0.qty`                        | The field of a check that reads `lines`       | What is inside a list or a group is part of it      |
| `other.city`                         | A field required while `other` exists         | Filling in the city makes the group exist           |
| `address.city`, in an optional group | `address.zip`, which the group requires       | A group nobody filled in requires nothing           |
| `tags.0`                             | `tags`, when its items may not repeat         | The list holds that issue, not the item             |
| `country`, which sets postcode rules | The field of a check that reads the postcode  | A check waits while a field it reads is malformed   |
| `invites.0.email`                    | `invites[].email`, checked for a unique email | A check's field keeps its `[]`, for every other row |
| Any field                            | `""`, when a check has no path                | It judges the whole value                           |

It names what reads the field itself first, then what reads the groups around it, the nearest first, then what reads the fields inside it, and last the fields of checks in code. It leaves out the fields at or inside the one that changed, since validating it covers them.

The rules can change while a form is open too. `version()` changes when the same value could validate otherwise: with a datafile that changes the schema, and with what the context or the sticky values its rules read now answer, such as a limit your application fetched late. It holds the schema's hash and a digest of those answers, never the context, so a language switch changes nothing:

```rust
let before = order.version();

f.set_context(context! { "depositLimit" => 500 }, false);

order.version() != before; // true
```

### Choose the messages

`SchemasOptions` words every schema's issues, per code, as a template or a function with `Message::function`:

```rust
use featurevisor_schemas::SchemasOptions;

let s = Schemas::with_options(&f, SchemasOptions::new().message("required", "This field is required"));
```

`SchemasOptions` and `HandleOptions` are built with `new()` and their methods, since they may gain fields. `HandleOptions::new().message("password", "minLength", "...")` with `s.get_with` words one form, by field and code. A form's messages can be written the way a schema's [messages](https://featurevisor.com/docs/schemas/#word-the-issues) are too, with `HandleOptions::new().messages(&json)`: a key that holds a map is a field's path, as `field` reads one, and a key that holds text is an issue code. So `message("address.city", "required", "Which city?")` words the same field as `messages(&json!({ "address": { "city": { "required": "Which city?" } } }))`, and an item is `[]` at any index. For each issue, the first of these that words it wins:

1. A check in code's own message, then the form's.
2. The schema's own, and then the `message` of its [issues](https://featurevisor.com/docs/schemas/#issues) entry.
3. The application's, from `SchemasOptions`.
4. The default, in English.

A key an open object requires, such as `en` in a map of translations, is worded by its own key in `messages`, and its values by `"*"`, the same when the whole value is validated and when a field's handle validates one. A form's messages win over both.

`translate` on `SchemasOptions` gets each issue, with the message chosen and the context, and returns what the issue says, or `None` to keep it.

With translations, a project writes every message as text or every one as a key, such as `errors.required`, and `translate` turns each key into text. A key reaches `translate` as written, since the package fills a message's `{placeholders}` and changes nothing else, and `translate` is the last step, so it hands a key on unchanged. Titles and choices' titles can be keys too, which your components translate as they render them. An issue's `params["title"]` and `params["titles"]` hold them as written, so translate those keys before a message names them.

### Check in code

Some checks need your application, such as whether a display name is taken. Give them to a handle in `HandleOptions::refine`, each a `Refinement` with a key, a path and a check, and a message and `reads` as it needs them:

```rust
use featurevisor_schemas::{HandleOptions, Refinement};

let sign_up = s.get_with(
    "signUp",
    HandleOptions::new().refine(
        Refinement::new("nameAvailable", "displayName", |value, _info| {
            Ok(names.is_available(value.as_str().unwrap_or_default()))
        })
        .message("That display name is taken"),
    ),
);

let result = sign_up.validate(&value, None);
```

- A check gets the value at its path, and a `CheckInfo` with the whole `input` and the `context`. It returns `Ok(true)` when the value passes. With `Refinement::answering` it returns a `CheckAnswer` instead, and `CheckAnswer::FailWith(params)` fails the value with params that join its issue's and fill its message, such as the slug that is taken, never over `refine` or `title`.
- It runs after the schema's rules, and only when nothing at or inside its path has an issue already, so a name that is too short never reaches your database.
- With an empty path, the check gets the whole value, and runs only when the value has no issue at all. `.reads(["items"])` names other fields whose issues hold it back too, such as `items` for a check of an order's total.
- Its issue has code `refine` and the `refine` param `"nameAvailable"`, with the field's title. A check that returns an error or panics gives `refineError`, validation fails closed, and one `schema_check_error` diagnostic per schema and check key says why, with `schemaKey`, `check` and `path` in its details.
- In the handle of a field, a check's `input` is the field's value. In a view made from the schema's root with `with_input`, it is the whole input with the field's value in its place.
- A check runs only for a field the value's rules have now, so none runs in a variant the context does not offer. A check that reads its own field across rows, such as a unique email, lists the other rows' fields among each row's `dependents()`.
- A field's handle runs a check with `reads` only when every field it reads is inside that field, since the handle holds nothing else. A check of `emergencyContacts` that reads `emergencyContacts[].primary` runs on `sign_up.field("emergencyContacts")`. On the handle of one row, `[]` names the other rows, so it does not. A check that reads another field runs on the schema's handle, and on a field's handle from `with_input`, which holds the whole input.
- Checks run in order, synchronously, and the checks that reach one place run lookups first and stop at the first that fails, so a typo the first finds is never sent to the service the second asks. `reads()` and `dependents()` list the fields a check or an option source names in `reads`, with the field it checks among their dependents, so a form validates it again when they change.

A check runs once for every row or value its path reaches, one after another, so a list of 1,000 rows calls it 1,000 times. A check that calls a service can keep its answers by value.

### Options from your application

Some lists only your application can answer for, such as cities for a `city` field. Give a handle an `OptionSource` in `HandleOptions::option_sources`, with a key, a path, and a `search`, a `lookup` or both:

```rust
use featurevisor_schemas::OptionSource;

let cities = OptionSource::new("cities", "city")
    .reads(["country"])
    .search(|query, info| Ok(city_index.search(&info.input["country"], query)))
    .lookup(|city, info| Ok(city_index.find(&info.input["country"], city)))
    .message("Choose a city from the list");

let sign_up = s.get_with("signUp", HandleOptions::new().option_source(cities));
let city = sign_up.with_input(&serde_json::json!({ "country": "nl" }), None).field("city");

let suggestions = city.search("am", None)?;
// Amsterdam and Amersfoort
```

- `search` returns choices as `SchemaOption`s. A handle's `search` passes it the values given to `with_input`, so the cities follow the country. `can_search()` says whether a field has one.
- A limit looked up by another field, such as a salary's bounds by role, waits while that field has no value and says nothing, unless `ifMissing` gives a value to use.
- `lookup` returns what the source says about a value, `Some` with its fields when found, or `None` when there is none. A handle's `lookup(&value, None)` returns the schema's own choice first, then the source's.
- Validation runs `lookup` as a [check in code](#check-in-code), after the schema's rules, only for a value that is there, and not while a field `reads` names has an issue. A value it cannot find has code `enum`, worded by its message.

### Read form data

A form posted to a server arrives as names and texts, both text. Validation never coerces, so read them by the schema's types first. `from_form_data` takes anything that iterates `(name, text)` pairs, in the order a browser posted them, such as what a form decoder gives, and `from_form_body` takes the raw `application/x-www-form-urlencoded` body as text. It reads it as `URLSearchParams` does: a plus is a space, a bad escape stays as written, bytes that are not UTF-8 read as U+FFFD, and an empty pair names no field:

```rust
let value = sign_up.from_form_data(posted, None); // Vec<(String, String)>
let value = sign_up.from_form_body("displayName=Ada&country=nl", None);
let result = sign_up.validate(&value, None);
```

| Form data                                        | Value                                                                                  |
| ------------------------------------------------ | -------------------------------------------------------------------------------------- |
| Names such as `address.city` or `items.0.name`   | Nested objects and arrays                                                              |
| A name given several times, or `tags[]`          | An array, for an array field                                                           |
| An empty string                                  | Missing, or `null` for a nullable field that is no list                                |
| An `integer` field                               | The number its sign and digits spell, so `55.000` and `1e3` stay text its type refuses |
| A `number` field                                 | The decimal its text spells, with a point and an exponent, or the text                 |
| A number too large to hold, such as an ID        | The text, which the field's type refuses                                               |
| `on` or `true` in a `boolean` field              | `true`                                                                                 |
| `false`, or a box left unchecked                 | `false`, as a checkbox sends nothing                                                   |
| A name the schema does not describe              | Left out, such as a submit button's                                                    |
| A required list with nothing chosen              | `[]`, as a multiple select sends nothing                                               |
| A row of objects with every input empty          | `{}`, so the row posted stays                                                          |
| An empty text named by its index in a list       | An empty string, so it keeps its place                                                 |
| A `__proto__`, `prototype` or `constructor` step | Left out, so no name reaches a prototype                                               |

Unchecked boxes and empty required lists read this way at every depth, inside a required object no input names too. An optional object no input names stays absent, whatever it requires, as a form that never opened it leaves it. So a form that sends nothing for the `notifications` of [Rendering forms](https://featurevisor.com/docs/use-cases/rendering-forms/#add-a-group-and-a-list) has no `notifications`, and one that ticks a box in it reads the other as `false`. Text a field cannot take, such as `yes` for a boolean, stays text, and validation reports its `type`. A list's rows come in index order and are numbered from 0, so a form that removed a row reads the rest, and `labels["member.joined"]` is one key, in form data and in `field`. An index has no cap, since the rows read are the rows posted.

Where the schema has mutations or variants, `from_form_data` reads again under a view of what it read, so each name is found as validating walks to it: every row and every value of an open object under the mutations its own value brings, and a field several variants share by the variant the value chooses, so `0042` stays text for a bank and is 42 for a card. It stops at the first reading it has seen before, and always starts from its own place with no input. Only a box reads a missing answer as `false`: a question that is an `enum` of `true` and `false` stays missing, and an optional object nothing was posted for is absent. The keys of an object that allows any value are read as text.

### Validate on the server

`parse` validates a request and deserializes it into your own type, with the issues when it fails:

```rust
#[derive(serde::Deserialize)]
struct SignUp {
    #[serde(rename = "displayName")]
    display_name: String,
}

async fn sign_up(Json(body): Json<serde_json::Value>) -> Response {
    match s.parse::<SignUp>("signUp", &body, None) {
        Ok(sign_up) => create_account(sign_up).await.into_response(),
        Err(ParseError::Invalid(result)) => {
            (StatusCode::UNPROCESSABLE_ENTITY, Json(result.flattened())).into_response()
        }
        Err(error) => (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
    }
}
```

A schema whose conditions read who is asking, such as `longerNames` reading `plan`, needs the request's context: pass it as the third argument of `parse`, built from the request. A router that has none validates without it, so validate in the handler.

```rust
let context = context! { "plan" => plan_of(&request) };
let value = s.parse::<SignUp>("signUp", &body, Some(&context))?;
```

A rule changed in your project reaches the browser and the server at their next datafile, so the two never disagree. JavaScript also has `formAction`, which answers a form posted to a server action, and generated types per schema. Neither has a counterpart in this SDK.

### Listen for changes

`subscribe` calls back when the handle's `version()` changes: when a new datafile changes the schema, through a schema it references too, and when a context or sticky change moves an answer its rules read. One that nothing reads, such as a locale, calls nothing, and a datafile that keeps its revision but changes a segment, flag or variable the rules read changes the version too. It returns an `Unsubscribe` that stops it:

```rust
let stop = s.get("signUp").field("country").subscribe(|| render_choices());
```

A datafile whose schema is unchanged calls nothing. `s.close()` stops every listener the instance started and removes its module from the Featurevisor instance.

### Values in other shapes

An issue about a value of an open object, worded under `"*"`, carries the value's key in `params["key"]`, never over a `key` the issue has of its own.

A value is a `serde_json::Value`, so what is not JSON becomes JSON before it gets here. A struct or a record goes through `serde_json::to_value`, a decimal as whatever its `Serialize` writes, and a symbol or any other key as the text serde writes for it. Two keys that serialize to the same text are the caller's to keep apart, since `serde_json` keeps the later one. An integer too large for a double is read as the double it is, so two that a double cannot tell apart are the same and one beyond what a double holds fails `type`.

A key `required` lists is required whether or not the object has `properties`, so an object with `additionalProperties` only reports each missing key as `required`, and an unknown `type` fails every value with a `type` issue. Rust has no "no value" for a field's handle, since `validate` takes a JSON value and `null` is one.

### Patterns

Schema patterns are JavaScript regular expressions with the `u` flag, and they mean the same here: `$` is the end of the value, `\s` is JavaScript's whitespace, and `.` reads an emoji as one character, as lengths do. A pattern that does not compile with `u`, or that the `regex` crate cannot compile, such as one with lookbehind, fails every value with one `schema_pattern_unsupported` diagnostic. Patterns that use Unicode property escapes, such as `\p{L}`, fail closed in the same way, since lint keeps them out of the schemas a target delivers and the `regex` crate reads them by its own tables. A pattern never takes more than linear time.

### When validation fails closed

A schema that cannot be applied fails the value instead of letting it through, with the issue [Read the issues](#read-the-issues) lists for it, and reports through the same [diagnostics](#diagnostics), so it shows up where flags' errors do:

| Code                         | Reported when                                                                                                                                              |
| ---------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `schema_not_found`           | A key the datafile does not have is validated, at `warn`                                                                                                   |
| `schema_pattern_unsupported` | A pattern does not compile                                                                                                                                 |
| `schema_mutation_error`      | A mutation cannot be applied, or an operation reaches nothing, with the error in `originalError`                                                                                            |
| `schema_reference_depth`     | A value nests a schema's references to itself more than 128 deep                                                                                           |
| `schema_check_error`         | A [check in code](#check-in-code) or a lookup fails, with its error                                                                                        |
| `schema_read_missing`        | A [limit read from elsewhere](https://featurevisor.com/docs/schemas/mutations/#read-limits-from-elsewhere) has no value, and no `ifMissing`                |
| `schema_read_invalid`        | A limit reads a value it cannot use, such as text for a `maximum`                                                                                          |
| `schema_keyword_unsupported` | The schema has a rule or a `format` this release of the package does not know, or a mutation or an `issues` entry whose conditions hold a construct the SDK does not know, with `keyword: "conditions"` and the `construct` in its details                                                                              |
| `schema_read_skipped`        | `ifMissing: skip` let a value pass without its limit, at `debug`                                                                                           |

Each but the last fails the value closed. They are reported once until the next datafile, for each schema and what went wrong in it. `schema_read_skipped` is reported every time, so telemetry can count what passed without its limit. `schema_pattern_unsupported` holds only the `pattern` and is reported once for each pattern.

What a request can make validation do is bounded. A form name has at most 256 steps, and a row is placed at most 1,024 past the end of its list, where a field further out is judged alone. A field's path has at most 256 steps too. References nest at most 128 deep, so a tree whose nodes each reference the tree's schema can be 128 levels deep, and the 129th fails closed. A `oneOf` branch judges a value once in a validation, and a schema keeps at most 256 combinations of its mutations. A handle keeps at most 1,024 field handles, and a schema reports at most 1,024 missing keys, then starts again. A value `serde_json` parses is at most 128 levels deep, which a thread with 256 KB of stack or more holds. A value built in code has no such bound, and copying one that is thousands of levels deep can overflow the stack and abort the process, so bound its depth where a request shapes it.

## Close

`close()` removes event listeners and closes modules, on the instance and on a child:

```rust
f.close();
```

Closing more than once does nothing more. Close an instance or a child when you finish with it, above all when your callbacks capture it, since Rust reference counting does not collect ownership cycles. Dropping an `Unsubscribe` does not unsubscribe, so call it. Evaluations already in progress finish with the datafile they read.

## OpenFeature

The OpenFeature provider is published as a separate crate. Applications that only use the Featurevisor SDK do not compile or link OpenFeature, Tokio, or the provider code.

The provider supports the official OpenFeature Rust SDK 0.3.0 and requires Rust 1.80.1 or newer. The base Featurevisor crate continues to support Rust 1.74 or newer.

```toml
[dependencies]
featurevisor = "3.3"
featurevisor-openfeature = "3.3"
open-feature = "0.3"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Create a provider that owns its Featurevisor instance:

```rust
use featurevisor::{DatafileInput, FeaturevisorOptions};
use featurevisor_openfeature::{FeaturevisorProvider, FeaturevisorProviderOptions};
use open_feature::{EvaluationContext, OpenFeature};

async fn configure(datafile: String) -> Result<(), Box<dyn std::error::Error>> {
    let provider = FeaturevisorProvider::new(FeaturevisorProviderOptions {
        featurevisor_options: FeaturevisorOptions {
            datafile: Some(DatafileInput::Json(datafile)),
            ..Default::default()
        },
        ..Default::default()
    })?;

    let mut api = OpenFeature::singleton_mut().await;
    api.set_provider(provider).await;
    let client = api.create_client();
    drop(api);

    let enabled = client
        .get_bool_value(
            "checkout",
            Some(&EvaluationContext::default().with_targeting_key("user-4")),
            None,
        )
        .await?;

    println!("Checkout enabled: {enabled}");
    Ok(())
}
```

Pass an existing Featurevisor instance for the provider to borrow. The provider does not close it:

```rust
use featurevisor_openfeature::FeaturevisorProvider;

let provider = FeaturevisorProvider::from_featurevisor(f.clone())?;
```

OpenFeature uses one flag key while Featurevisor supports flags, variations, feature variables, and global variables:

| OpenFeature key         | Featurevisor evaluation                    |
| ----------------------- | ------------------------------------------ |
| `checkout`              | Flag for feature `checkout`                |
| `checkout:variation`    | Variation for feature `checkout`           |
| `buyButton:label`       | Variable `title` inside feature `checkout` |
| `variable:supportEmail` | Global variable `supportEmail`             |

`targeting_key_field`, `key_separator`, `variation_key`, and `global_variable_prefix` customize this mapping. The targeting key maps to `userId` by default. The global variable prefix defaults to `variable` and cannot contain the separator.

The provider implements boolean, integer, float, string, and structure resolution. The OpenFeature Rust SDK represents top level object values with `StructValue`. Arrays can be nested in those objects, but its provider contract does not expose a separate top level array resolver.

The upstream structure value type cannot represent null. Resolving a null structure reports a type mismatch so the OpenFeature client can use its supplied default. Null object properties and array members are omitted during structure conversion, including in composed values.

Featurevisor evaluation reasons, variation values, revision, schema version, rule keys, bucket information, and override information are mapped to OpenFeature resolution details and flag metadata. Missing definitions, type mismatches, invalid contexts, and invalid datafiles use standard OpenFeature errors. Replacing an invalid datafile with a valid one recovers the provider.

An unmet root condition keeps the Featurevisor reason `conditions_unmet` and maps to OpenFeature `DISABLED`. Composed values map to `TARGETING_MATCH`, including matched composed overrides. The provider does not decode composed JSON values again.

The OpenFeature Rust SDK does not currently expose provider tracking or provider event callbacks. Featurevisor modules and diagnostics continue to work inside the Featurevisor instance.

The provider status accessor reports `Error` for an invalid initial datafile, independently of the diagnostic log level, and `Ready` after a valid update. The upstream Rust initialization method has no error return value. Evaluations report `ParseError` while the datafile is unhealthy. Borrowed instances remain owned by the caller.

See the [OpenFeature provider guide](https://featurevisor.com/docs/sdks/openfeature/) for the shared key convention and providers for other languages.

## CLI usage

Install the optional CLI with Cargo, from `featurevisor-schemas` so schema specs validate their values with the [schemas](#schemas) crate as the JavaScript CLI does:

```bash
cargo install featurevisor-schemas --version "^2.0" --features cli
```

`cargo install featurevisor --features cli` installs the same CLI without schemas, where each schema spec case fails asking for them. Both binaries are named `featurevisor`, so in this repository build them one package at a time. `make build` does not build the one with schema specs, so use `cargo build -p featurevisor-schemas --features cli` for it.

The native test runner requires Node.js 24 or later. Install the Node.js CLI in your Featurevisor project:

```bash
npm install --save-dev @featurevisor/cli@^4.0.0
```

Project parsing, test definitions, execution protocol, matrix expansion and datafile generation use `npx featurevisor`. Evaluations run through this Rust SDK. Use the Node.js CLI directly for authoring commands. This native CLI provides only test, benchmark and distribution commands. The SDK runtime has no Node.js dependency.

Options use kebab case, such as `--project-directory-path`. The camelCase forms from earlier releases still work, and `--root-directory-path` is an alias for `--project-directory-path`. Pass values as `--name=value` or `--name value`. Repeat `--target` to select several targets in order. Run `<command> --help` to list every option.

Duplicate targets are evaluated once, at their first position.

### Test

```bash
featurevisor test \
  --project-directory-path=/path/to/featurevisor-project \
  --only-failures
```

See [Testing](https://featurevisor.com/docs/testing/) for authoring specs and [Checks](https://featurevisor.com/docs/testing/#checks) for check syntax and operators.

Useful test options:

- `--key-pattern=<pattern>` and `--assertion-pattern=<pattern>` filter tests.
- `--entity-type=scenario` selects scenarios, and `--entity-type=schema` schema specs. `--set=<set>` selects one project set. Omitting `--set` runs all sets.
- A schema spec's assertion can expect `expectedConstraints`, which may name `minItems` and `maxItems` for a list field, and `expectedExcluded`, the fields the view of its value leaves out, each a path of keys and row indexes, `[]` for none, reached by walking keys and indexes and never by joining them with dots. A difference is reported as `missing` and `unexpected` paths. A spec lint refuses fails each case with that case's own refusals, which the listing gives in `_case.refusal`. `list --tests --execution-protocol` refuses a spec lint refuses, with its error, and stops.
- `--case=<id>` reruns one expanded case. Copy the opaque ID or rerun command from a failure report.
- `--json --pretty` produces an indented JSON report.
- `--coverage` reports observed rule and override selections. `--uncovered` lists features and global variables without associated specs.
- `--only-failures`, `--quiet`, `--verbose` and `--show-datafile` control diagnostic output.

### Benchmark

The examples below use a project without environments. Add `--environment=<name>` if your project configures environments. In a sets project, omit `--set` to run every set or pass `--set=<name>`. Repeat `--target=<key>` to evaluate specific target datafiles. The Node.js CLI validates these options and builds the datafiles. Rust evaluates them. Replace `checkout` with a feature defined in your project.

```bash
featurevisor benchmark \
  --project-directory-path=/path/to/featurevisor-project \
  --feature=checkout \
  --context='{"country":"nl"}' \
  --n=1000
```

Use `--variation` for a variation or `--variable=<key>` for a feature variable. Omit `--feature` to benchmark a global variable. Do not combine `--variation` with `--variable`. See [Benchmarking](https://featurevisor.com/docs/cli/#benchmarking).

### Assess distribution

```bash
featurevisor assess-distribution \
  --project-directory-path=/path/to/featurevisor-project \
  --feature=checkout \
  --populate-uuid=userId \
  --n=1000
```

Repeat `--populate-uuid=<key>` or `--populate-uuid <key>` to generate UUID values for multiple context attributes. Add `--verbose` to print generated contexts. Both measurement commands accept `--n=1000`, `--n 1000`, `-n=1000` and `-n 1000`. Counts must be positive integers. Quote JSON context and paths containing spaces as one shell argument. See [Assess distribution](https://featurevisor.com/docs/cli/#assess-distribution).

The legacy `--with-scopes`, `--with-tags`, `--schemaVersion` and `--schema-version` options are accepted and ignored.

## GitHub repositories

- SDK: [featurevisor/featurevisor-rust](https://github.com/featurevisor/featurevisor-rust)
- Example application: [featurevisor/featurevisor-example-rust](https://github.com/featurevisor/featurevisor-example-rust)

<!-- FEATUREVISOR_DOCS_END -->

<a id="requirements-and-accumulation"></a>

See [Composed variables](#composed-variables).

<a id="getting-all-evaluations"></a>

<a id="getting-evaluations"></a>

The aggregate evaluation reference has moved to [Evaluate everything at once](#evaluate-everything-at-once).

## Development of this package

The base SDK supports Rust 1.74 or newer. The complete workspace requires Rust 1.80.1 or newer because it includes the OpenFeature provider. With a current stable toolchain, run:

```bash
make check
make test-example-1
```

The package uses `cargo fmt`, `cargo clippy`, and `cargo test`. `Cargo.lock` is committed so library, CLI, and provider dependency resolution stays reproducible.

The native tests cover runtime conformance and project integration.

Run `cargo test --offline -p featurevisor --test readme_initialization` to compile and execute the actual initialization snippet in an isolated consumer using cached dependencies. The check also runs in the ordinary SDK suite and CI.

The repository publishes three crates with the same version:

- `featurevisor`
- `featurevisor-openfeature`
- `featurevisor-schemas`

To release, update all three versions, run the checks, merge the change, and tag the matching version. The release workflow checks that the tag and the three versions agree, then publishes the base crate first, and the provider and the schemas crate after it, so their exact Featurevisor dependency is available on crates.io.

Cargo can only package the provider and the schemas crate after that exact base crate version is visible on crates.io. Pull request checks therefore build, test, lint, and document them. The tagged release performs the final package inspection of each after publishing the base crate.

Each release's notes are in [RELEASE_NOTES.md](RELEASE_NOTES.md).

## License

MIT © [Fahad Heylaal](https://fahad19.com)
