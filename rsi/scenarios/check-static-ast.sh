#!/bin/sh
# Check: syn/AST static analysis via `spawn-check` across new/core workspace targets
# and workspace manifests (vacuous tests, build-time smuggling, impure core IO).
set -eu

cargo run --offline --quiet -p spawn-check -- audit-manifests \
    crates/spawn-check/Cargo.toml \
    crates/spawn-sandbox/Cargo.toml \
    crates/spawn-gate/Cargo.toml \
    crates/spawn-dsl/Cargo.toml \
    crates/spawn-sim/Cargo.toml \
    crates/spawn-eval/Cargo.toml

cargo run --offline --quiet -p spawn-check -- audit-tests \
    crates/spawn-check/tests/static_checks.rs \
    crates/spawn-sandbox/tests/sandbox_plans.rs \
    crates/spawn-gate/tests/gate_contract.rs \
    crates/spawn-gate/tests/gate_engine.rs \
    crates/spawn-dsl/tests/dsl_pipeline.rs \
    crates/spawn-sim/tests/causal_chaos.rs \
    crates/spawn-eval/tests/observer_golden.rs \
    crates/spawn-core/tests/gemini_driver.rs
