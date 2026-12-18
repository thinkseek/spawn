# Spawn Verify Benchmark Suite (`evals/verify-bench`)

Controlled multi-arm benchmark measuring the causal impact of Spawn's Verification Harness
(`spawn-gate v0.3.0`, `scripts/check-code-health.py --enforce`, `clippy -D warnings`,
interleaved `paired_ab` performance gates, `GateStageProgress`/`ProgressDelta` gradients,
and modular chained link locks) across functional correctness, code quality/bloat, runtime
performance, and cost.

## Arms
- `no_verify`: Single-pass generation with zero gate feedback.
- `binary_end`: Sparse 0/1 pass/fail end-only smoke check (up to 3 rounds).
- `spawn_cascaded`: Full `spawn-gate v0.3.0` cascaded DAG (`L1` LOC ceiling -> `L1.5`
  `check-code-health.py` + `clippy` -> `L2` unit/invariant tests -> `L2.5` interleaved
  `paired_ab`) with structured `stage_progress` + `progress_delta` gradient feedback.
- `chained_modular` (multi-step tasks): Sequential link-by-link `spawn-gate` verification
  with per-link local retry and immutable SHA-256 upstream module locks.

## Tasks (5)
1. `rust_adt_ledger`: Rust state machine, internally tagged serde ADTs, lease/idempotency invariants.
2. `rust_perf_fold`: Rust hot-path event folding optimization (`paired_ab` benchmarked).
3. `py_perf_scanner`: Python Rust-source lexer & ADT auditor optimization (`paired_ab` benchmarked).
4. `chain_rust_merkle`: 3-link chained Rust cryptographic verification pipeline (`codec -> merkle -> chain`).
5. `chain_py_ab_engine`: 3-link chained Python A/B statistics & Amdahl rollup engine (`parser -> stats -> rollup`).

Every arm is evaluated post-hoc by the exact same **unseen holdout test suite**, real
`check-code-health.py --enforce`, `cargo clippy`, LOC counter, and serialized `spawn-gate`
interleaved `paired_ab` runner.

## Usage
```bash
python3 evals/verify-bench/runner.py \
  --work-root /data01/tmp/spawn-verify-bench \
  --spawn-gate /data01/tmp/spawn-gate-v0.3.0 \
  --workers 8 \
  --repeats 2 \
  --models model_api/seed-serving-dev-test-20261128
```
