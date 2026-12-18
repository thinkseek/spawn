# Spawn Verify Benchmark Suite (`evals/verify-bench`)

Controlled multi-arm benchmark & Negative-Verify calibration suite measuring the causal impact of
Spawn's Verification Harness (`spawn-gate v0.3.0`, `scripts/check-code-health.py --enforce`,
`clippy -D warnings`, interleaved `paired_ab` performance gates, `GateStageProgress`/`ProgressDelta`
gradients, and modular SHA-256-locked chained verification).

- **Full Traceable Empirical Report**: [`REPORT.md`](./REPORT.md)
- **Cryptographic Evidence Chain**: [`data/CHAIN-MANIFEST.json`](./data/CHAIN-MANIFEST.json)
- **Offline Chain Verifier**: `python3 -I evals/verify-bench/verify_chain.py`

## Arms
- `no_verify`: Single-pass generation with zero gate feedback.
- `binary_end`: Sparse 0/1 pass/fail end-only smoke check (up to 3 rounds).
- `spawn_cascaded`: Full `spawn-gate v0.3.0` cascaded DAG (`L1` LOC ceiling → `L1.5`
  `check-code-health.py` + `clippy` → `L2` unit/invariant tests → `L2.5` interleaved
  `paired_ab`) with structured `stage_progress` + `progress_delta` gradient feedback.
- `chained_modular`: Sequential link-by-link `spawn-gate` verification with per-link local
  retry and immutable SHA-256 upstream module locks.

## Suites
1. **Tier-1 (`tasks.py` + `runner.py`)**: 5 tasks (`rust_adt_ledger`, `rust_perf_fold`,
   `py_perf_scanner`, `chain_rust_merkle`, `chain_py_ab_engine`) with unseen holdouts.
2. **Tier-2 (`gateway_bench.py`)**: High-complexity 5-stage Universal API Gateway (~750–1,000 LOC)
   plus **12 pre-fabricated adversarial mutants** for Negative-Verify calibration (`0%` FAR, `100%` Precision).

## Usage
```bash
# Verify chained evidence artifacts offline (<50 ms)
python3 -I evals/verify-bench/verify_chain.py

# Run 12-mutant Negative Verify calibration (~50 s, zero LLM cost)
python3 -u evals/verify-bench/gateway_bench.py --mode negative_verify --work-root /tmp/verify-calib

# Run Tier-1 or Tier-2 live multi-arm LLM experiments
python3 -u evals/verify-bench/runner.py --work-root /data01/tmp/spawn-verify-bench --workers 8 --repeats 2 --models <model>
python3 -u evals/verify-bench/gateway_bench.py --mode live_gen --work-root /data01/tmp/spawn-gw-bench --workers 6 --repeats 3 --models <model>
```
