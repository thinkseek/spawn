#!/bin/sh
# Check: syn/AST static analysis via `spawn-check` across new/core workspace targets
# and workspace manifests (vacuous tests, build-time smuggling, impure core IO).
set -eu

cargo run --offline --quiet -p spawn-check -- audit-manifests \
    crates/spawn-check/Cargo.toml

cargo run --offline --quiet -p spawn-check -- audit-tests \
    crates/spawn-check/tests/static_checks.rs
