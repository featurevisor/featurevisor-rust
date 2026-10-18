#!/usr/bin/env bash
set -euo pipefail
repository=$(cd "$(dirname "$0")/.." && pwd)
consumer=$(mktemp -d)
trap 'rm -rf "$consumer"' EXIT
cp -R "$repository/tests/fixtures/stacker-consumer/." "$consumer/"
cargo add --manifest-path "$consumer/Cargo.toml" featurevisor --path "$repository"
cargo update --manifest-path "$consumer/Cargo.toml" -p stacker
cargo tree --manifest-path "$consumer/Cargo.toml" -i psm
cargo run --locked --manifest-path "$consumer/Cargo.toml"
