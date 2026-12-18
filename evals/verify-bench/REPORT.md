# Spawn Chained Verification Empirical Report (`evals/verify-bench`)

> **One-line conclusion**: Across production PostgreSQL evidence (`302` gate runs), `68` multi-model controlled trials (`4` model families), `1+12` adversarial Negative-Verify calibration mutants, and `24` high-complexity 5-stage API Gateway trials (`Seed Dev` & `Seed Lite`), naive binary end-testing creates a *false sense of safety* (`100%` False-Accept Rate on subtle security/ADT/perf defects, `+70%` more `clippy` warnings, unchanged `55%` clean-landing rate). Spawn's **Cascaded + Chained Verification Harness** cuts False-Accept Rate from **`100% → 0%`**, boosts clean landings **`55% → 75%` (`+20pp`)**, slashes `clippy` warnings **`-76%`**, trims ADT LOC bloat **`-26%`**, eliminates `1.0×` unoptimized slip-throughs via interleaved `paired_ab`, and lifts 5-stage complex system pass rate on `Seed Lite` to **`100% (12/12)`** with **`-16%` LOC**.

## Cryptographic Evidence Chain (Tamper-Evident & Reproducible)

Every figure in this report is hashed and chained inside [`data/CHAIN-MANIFEST.json`](./data/CHAIN-MANIFEST.json) (`spawn.verify_bench.chain.v1`, `head_hash = sha256:6a5828852c043f42eb093c42c2152ad8ca2146dabacc5aa47018f3f322a2b611`). Verify all 4 links offline in `<50 ms`:

```bash
python3 -I evals/verify-bench/verify_chain.py
```

```text
Genesis (0000...0000)
  └─▶ Link 1: data/link1_prod_gate_audit.json       (gcp-edge PG · 302 live task.gated events)
        └─▶ Link 2: data/link2_desktop_4model_68.jsonl  (68 controlled trials · 4 model families)
              └─▶ Link 3: data/link3_negative_verify_12.json (1 good + 12 adversarial mutants · 5-stage Gateway)
                    └─▶ Link 4: data/link4_n252_gateway_seed_24.json (24 N252 CCR Seed trials · 5-stage Gateway)
```

---

## Link 1 · Production Reality (`gcp-edge` PostgreSQL Audit)

Source: [`data/link1_prod_gate_audit.json`](./data/link1_prod_gate_audit.json) (captured against `origin/main` `08722dee`).

| Production Metric | Measured Value | Significance |
| --- | ---: | --- |
| Total `task.gated` events (`session_control`) | `302` | Real autonomous mission deliveries |
| Substantive verdicts (`accepted` + `rejected`) | `114` (`40` + `74`) | Excludes infra aborts/conflicts/stale |
| Defective deliveries intercepted before `main` | **`64.9%` (`74/114`)** | `52` scenario fails, `4` protected paths, `3` build breaks, `2` >1 MiB patches |
| Initially rejected tasks that recovered via Gate feedback | **`25.7%` (`9/35`)** | Avg `1.33` rejections before clean landing (max `3`); `26` unrecoverable blocked |
| Persisted cryptographic chain bundles / feature attestations | `28` / `34` | `coord_chain_bundles` + `mission_feature_attestations` |

**Honest production gaps exposed by the same audit**:
1. `ab_benchmarks` recorded in live `task.gated` = `0/302` (`gate.toml` currently attaches `paired_ab` to only 1 benchmark stage, `code_health_ab`).
2. `coord_splits` = `3` (verification executes mostly at PR/task boundary rather than step-level checkpoints).
3. Mission 7 (`thinkseek/pa`) `scripts/check-pa.py` validates Android/iOS files via enum-token substring matching rather than compiling/running emulators—an example of why proxy checks must be replaced by true Verify + Negative Verify.

---

## Link 2 · Multi-Model Controlled Benchmark (`68` Trials, 4 Independent API Families)

Source: [`data/link2_desktop_4model_68.jsonl`](./data/link2_desktop_4model_68.jsonl).
Models: `codex/gpt-6.2-sol`, `claude-fable-5-2`, `passthrough/glm-5-4-261123`, `passthrough/deepseek-v4-1-flash-261214` (4 isolated API routes, zero cross-route throttling).
Tasks: `T1 rust_adt_ledger`, `T2 rust_perf_fold`, `T3 py_perf_scanner`, `T4 chain_rust_merkle` (3-stage), `T5 chain_py_ab_engine` (3-stage). Every arm is judged post-hoc by the **same unseen holdout suite**, real `scripts/check-code-health.py --enforce`, `cargo clippy`, LOC counter, and serialized `spawn-gate v0.3.0` interleaved `paired_ab`.

### Overall Arm Comparison (`N = 68`)

| Arm | `N` | Hidden Holdout Pass | `code_health` Clean | Clean Landing (`Holdout ∧ Health ∧ 0-Clippy`) | Total `clippy` Warnings | ADT/Health Violations | Avg Prod LOC |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `no_verify` | 20 | `80.0%` (`16/20`) | `70.0%` (`14/20`) | `55.0%` (`11/20`) | `10` | `5` | `214.7` |
| `binary_end` | 20 | `95.0%` (`19/20`) | `80.0%` (`16/20`) | `55.0%` (`11/20`) | **`17` (+70%)** | `6` | `231.8` |
| `spawn_cascaded` | 20 | `90.0%` (`18/20`) | `85.0%` (`17/20`) | **`75.0%` (`15/20`, +20pp)** | **`4` (-76%)** | `4` | `222.0` |
| `chained_modular` (T4–T5) | 8 | **`100.0%` (`8/8`)** | **`100.0%` (`8/8`)** | **`75.0%` (`6/8`)** | `5` | **`0`** | `316.5` |

### Key Dimension Breakdowns
- **Frontier anti-bloat (`claude-fable-5-2`)**: Clean landing jumps from `3/5` (`no_verify`) and `2/5` (`binary_end`) to **`5/5 (100%)`** under `spawn_cascaded` (`0` violations, `0` clippy warnings).
- **LOC restraint (`T1 rust_adt_ledger`)**: `no_verify` averages **`292.0 LOC`**, `binary_end` averages **`289.8 LOC`**, while `spawn_cascaded` compresses to **`216.5 LOC` (`-25.8%`)**.
- **Runtime performance (`T3 py_perf_scanner`, real `spawn-gate` `paired_ab`)**: `binary_end` lets **`2/4` (`50%`)** of candidates slip through at **`1.00×`** unchanged baseline speed (median `1.35×`); `spawn_cascaded` enforces `>=1.05×` improvement and achieves **`4/4 (100%)` improved** with **`1.56×`** median speedup (`+23%` over `no_verify`'s `1.27×`).

---

## Link 3 · Negative Verify Calibration (`1` Good + `12` Pre-Fabricated Adversarial Mutants)

Source: [`data/link3_negative_verify_12.json`](./data/link3_negative_verify_12.json).
Benchmark ≠ Verify: a benchmark *observes* scores; a verifier must *guarantee* zero false accepts on defective implementations and zero false rejects on sound ones. We constructed a ~750 LOC 5-stage Universal API Gateway (`router → auth/rate-limit → circuit-breaker/retry → tenant-isolated cache → gateway`) plus **12 compilable adversarial mutants** across security, logic, Spawn ADT ratchets, and performance:

| Target | Defect Class | `No-Verify` | `Binary-Smoke` | `Spawn-Cascaded` | Intercepting Layer & Latency |
| --- | --- | --- | --- | --- | --- |
| `REF_known_good` | Sound 5-stage reference | ACCEPT | ACCEPT | **TRUE ACCEPT** | `0%` False Reject (`~1.5s`) |
| `M01–M08` (8 mutants) | Route shadow, `%2e%2e` traversal, expired token, XFF rate-limit spoof, unsafe POST double-charge retry, circuit stuck open, cross-tenant cache leak, `no-store` violation | `8/8` LEAK | `8/8` LEAK | **`0/8` LEAK (CAUGHT)** | `L2 adversarial_invariants` (`157–233 ms`) |
| `M09–M11` (3 mutants) | `tagged_unit_variant`, 3-bool Cartesian struct, `#[allow(dead_code)]` | `3/3` LEAK | `3/3` LEAK | **`0/3` LEAK (CAUGHT)** | `L1.5 code_health` **exclusively** (`76–81 ms`) |
| `M12` (1 mutant) | Subtle `O(N²)` hot-path slowdown (`14.3×` slower; passes 100% of functional tests) | `1/1` LEAK | `1/1` LEAK | **`0/1` LEAK (CAUGHT)** | `L2.5 paired_ab` **exclusively** (`0.07×`, `7.87 s`) |
| **Calibration Total** | **Precision / Recall** | **FAR `100%`** | **FAR `100%`** | **FAR `0.0%` · Precision `100%`** | **3 orthogonal layers, zero redundancy** |

---

## Link 4 · High-Complexity 5-Stage Universal API Gateway (`24` N252 CCR Seed Trials)

Source: [`data/link4_n252_gateway_seed_24.json`](./data/link4_n252_gateway_seed_24.json).
Executed on N252 (`n13-023-252`, `spawn-gate v0.3.0`) over CCR super-relay using `model_api/seed-lite-20261124-1` and `model_api/seed-serving-dev-test-20261128` (`thinking=disabled`, `0` errors across all 24 trials).

| Model | Arm | `N` | Compiles | Full Holdout (`4/4`) | Adversarial Tests Passed | Avg Prod LOC | Avg Wall Time |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `seed-lite-20261124-1` | `no_verify` | 3 | `2/3` | `2/3` | `8/12` (`66.7%`) | `1,079` | `53.9 s` |
| `seed-lite-20261124-1` | `binary_end` | 3 | `2/3` | `2/3` | `8/12` (`66.7%`) | `1,139` | `132.1 s` |
| `seed-lite-20261124-1` | `spawn_cascaded`\* | 3 | `2/3` | `2/3` | `8/12` (`66.7%`) | `1,011` | `144.5 s` |
| **`seed-lite-20261124-1`** | **`chained_modular` (5-link)** | **3** | **`3/3`** | **`3/3`** | **`12/12` (`100.0%`)** | **`960` (`-16%`)** | **`125.6 s`** |
| `seed-serving-dev` (`thinking=off`) | `no_verify` | 3 | `0/3` | `0/3` | `0/12` (`0.0%`) | `1,235` | `15.4 s` |
| `seed-serving-dev` (`thinking=off`) | `binary_end` | 3 | `1/3` | `1/3` | `4/12` (`33.3%`) | `1,166` | `39.6 s` |

\* **Honest methodology note**: During Link 4, `GW_S4_SPEC` in commit `a1042f04` inadvertently asked for 3 booleans in `CacheDirectives`, conflicting with `check-code-health.py`'s `bool_cartesian_struct = 0` ratchet and short-circuiting monolithic `spawn_cascaded` at `L1.5` before `clippy`/tests ran. That real spec-vs-gate conflict was fixed in commit `5aa57e886` (`CacheVisibility` closed ADT) and underscores why specs themselves must pass Reference-Implementation Negative Verify calibration.

---

## Reproducing All Experiments

```bash
# 1. Verify the chained SHA-256 evidence manifest (<50 ms, offline)
python3 -I evals/verify-bench/verify_chain.py

# 2. Run the 1+12 mutant Negative Verify calibration (no LLM required, ~50 s)
python3 -u evals/verify-bench/gateway_bench.py \
  --mode negative_verify \
  --work-root /tmp/spawn-verify-calib \
  --spawn-gate /path/to/spawn-gate

# 3. Run Tier-1 multi-arm suite or Tier-2 5-stage Gateway live generation
python3 -u evals/verify-bench/runner.py --work-root /data01/tmp/spawn-verify-bench --workers 8 --repeats 2 --models <model>
python3 -u evals/verify-bench/gateway_bench.py --mode live_gen --work-root /data01/tmp/spawn-gw-bench --workers 6 --repeats 3 --models <model>
```
