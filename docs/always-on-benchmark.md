# Always-On Production Benchmark Suite & Go/No-Go Scorecard

`scripts/bench-always-on.sh` validates the Spawn Always-On architecture under a kernel-enforced constrained production envelope (**1 CPU / 1 GiB RAM, PostgreSQL 16 `max_connections=30`**) across four dimensions with fail-closed anti-fake-green gates before long-running deployment.

## Architecture, Dimensions & Anti-Fake-Green Enforcement

- **Dimension A — D6 (`crates/spawn-host/examples/storage_benchmark.rs`)**: measures `AtomicU64` logical bytes on actual writes, injects variable front shift-edits into `oversized_shift.bin` to
  prove `cdc_dedup_ratio >= 2.00x` vs `cdc_fixed_block_dedup_ratio < 1.20x`, runs L1 tmpfs + `--pg-pool-size 12` + barrier-synchronized `--land-branches` (`measure_landing_closure_bytes`), and runs
  multi-process SIGKILL + torn-tail + post-torn `D6Workspace::commit` heal + PG16 restart verification (`--internal-crash-verify --inject-torn-tail`).
- **Dimension B — PG16 Control Plane (`crates/spawn-host/examples/always_on_control_plane_bench.rs`)**: **B1** stresses `8` writers / `16` sessions / `1,024` events with `xid8` cursor checks, `>= 4`
  deterministic `(commit_xid, id)` inversions, and `>= 2` `xmin` holdbacks (`0` leaks); **B2** stresses `4` `BridgeShard::Partition` workers on `256` cmds (`0` dup/unclaimed/wrong/deadlock).
- **Dimension C — Attribution (`always_on_control_plane_bench.rs`)**: runs `16` ephemeral tasks through real `Bridge::work()`/`poll()` (`LocalTranscriptArchive`, `cost_record`/`cost_window`,
  `scorecard_facts`), cross-verifies 6 independent raw sources (`RawTaskObservation`), and passes a 12-case raw-observation falsification suite.
- **Dimension D — 1C/1G Envelope & Scorer (`scripts/bench-always-on.sh`)**: enforces 1 CPU / 1 GiB RAM PG16 (`max_connections=30`, `fsync=on`) via Docker/systemd cgroups (`UNCONSTRAINED` fails
  `NO-GO`), polls `/proc` RSS + `pg_stat_activity` every 500 ms (`samples >= 3`, `probe_errors == 0`), and ships `--self-test` (7 docker-swap + 27 scorer negative cases).

## Go/No-Go Gates (12/12 Required)

| Gate ID | Dimension | Metric | Red-Line SLO |
| :--- | :--- | :--- | :--- |
| `D6_8_LAND_DELTA` | A: D6 8-Branch | `max_bytes_per_landing` | `< 52,428,800 B (50.0 MiB)` & `8/8` verified |
| `D6_16_LAND_DELTA` | A: D6 16-Branch | `max_bytes_per_landing` | `< 52,428,800 B (50.0 MiB)` & `16/16` verified |
| `D6_8_DEDUP_RATIO` | A: D6 8-Branch | `cdc_dedup_ratio vs fixed_block` | `cdc >= 2.00x & fixed < 1.20x & 8/8 shifted` |
| `D6_16_DEDUP_RATIO` | A: D6 16-Branch | `cdc_dedup_ratio vs fixed_block` | `cdc >= 2.00x & fixed < 1.20x & 16/16 shifted` |
| `D6_8_CHECKPOINT_P95` | A: D6 8-Branch | `checkpoint_changed p95_ms` | `<= 500.00 ms` |
| `D6_16_CHECKPOINT_P95` | A: D6 16-Branch | `checkpoint_changed p95_ms` | `<= 1000.00 ms` |
| `D6_16_LAND_P95` | A: D6 16-Branch | `land_main p95_ms` | `<= 500.00 ms` & `n=16` |
| `D6_CRASH_RESTART_ZERO_LOSS` | A: Crash-Restart | `SIGKILL + torn_heal + post_torn_commit + pg_restart` | `0/0/0`, `SIGKILL=true`, `torn_heal_commit=true`, `post_torn_reconcile=true`, `pg_restart=true` |
| `PG16_XID8_WATERMARK_INTEGRITY` | B: 1C/1G PG16 | `session OOO / dup / miss / deadlock` | `0 / 0 / 0 / 0`, `write_errors=0`, `xid8_reorders>=4 (det>=4)`, `xmin_holdback>=2/2`, `xmin_leaks=0` |
| `PG16_SHARD_CLAIM_INTEGRITY` | B: 1C/1G PG16 | `dup / unclaimed / wrong_shard / deadlock` | `0 / 0 / 0 / 0` and full claim |
| `PG16_RESOURCE_ENVELOPE` | B: 1C/1G PG16 | `samples / cgroup / pg16 / rss / conn / deadlocks` | `samples>=3`, `probe_err=0`, `PG>=16`, `max_conn=30`, `1C/1G cgroup`, `conn<=27`, `RSS<900MiB` |
| `ATTRIBUTION_COMPLETENESS` | C: Attribution | `completeness_pct & field_gaps` | `100.00%`, `gaps=0`, `unpriced=0`, `bridge=true`, `neg=12/12` |

## Running the Suite

Both benchmark binaries read `SPAWN_BENCH_DATABASE_URL` pointing to a disposable PostgreSQL 16 database (never `SPAWN_DATABASE_URL`) and automatically drop their disposable schemas on exit via `BenchSchemaGuard`.

```bash
bash scripts/bench-always-on.sh --self-test
bash scripts/bench-always-on.sh --out-dir /tmp/always-on-bench --pg-mode auto
SPAWN_BENCH_DATABASE_URL="$BENCH_URL" cargo run --release -p spawn-host --example storage_benchmark -- \
  --backend d6 --concurrency 16 --pg-pool-size 12 --tmpfs-root /dev/shm/spawn-bench-l1 --tmpfs-budget-mb 2048 \
  --iterations 12 --warmup 2 --files 128 --file-bytes 4096 --edits 4 --oversized-file-bytes 5242880 --land-branches --crash-restart-drill
SPAWN_BENCH_DATABASE_URL="$BENCH_URL" cargo run --release -p spawn-host --example always_on_control_plane_bench -- \
  --sessions 16 --events-per-session 64 --shards 4 --commands-per-session 16 --writer-pool 8 --attribution-tasks 16
```

## N252 Baseline Scorecard (1 CPU / 1 GiB RAM PG16 Envelope)

- **Generated (UTC)**: `2026-11-28T07:01:36Z`
- **Verdict**: **GO** (**12/12** gates passed)
- **Measured Code Revision**: `d75894440777c76b6b0505d99eb5e753e31a7218` (Round-4 final Rust/Bash build prior to this baseline table update)
- **Host / PG16 Envelope**: `x86_64` (192 cores host), PG `16.16` in `systemd` mode — `1 CPU / 1 GiB RAM (systemd-v1 cfs=100000/100000us, memory.limit_in_bytes=1073741824B, MemorySwapMax=0)` (`max_connections=30`)
- **PG16 Monitor (`61` samples, `0` probe errors)**: peak `14/30` connections (active peak `12`), RSS peak `499.61 MiB`, PG deadlocks delta `0`

| Status | Gate | Dimension | Metric | Red-Line SLO | Measured (N252) |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **PASS** | `D6_8_LAND_DELTA` | A: D6 8-Branch | `max_bytes_per_landing` | `< 52,428,800 B (50.0 MiB) & 8/8 verified` | `5,459,806 B (5.207 MiB), landed=8/8, verified=8` |
| **PASS** | `D6_16_LAND_DELTA` | A: D6 16-Branch | `max_bytes_per_landing` | `< 52,428,800 B (50.0 MiB) & 16/16 verified` | `5,460,909 B (5.208 MiB), landed=16/16, verified=16` |
| **PASS** | `D6_8_DEDUP_RATIO` | A: D6 8-Branch | `cdc_dedup_ratio vs fixed_block` | `cdc >= 2.00x & fixed < 1.20x & 8/8 shifted` | `cdc=3.08x vs fixed=1.00x (files=8/8, total=2.72x)` |
| **PASS** | `D6_16_DEDUP_RATIO` | A: D6 16-Branch | `cdc_dedup_ratio vs fixed_block` | `cdc >= 2.00x & fixed < 1.20x & 16/16 shifted` | `cdc=3.62x vs fixed=1.00x (files=16/16, total=3.03x)` |
| **PASS** | `D6_8_CHECKPOINT_P95` | A: D6 8-Branch | `checkpoint_changed p95_ms` | `<= 500.00 ms` | `33.00 ms` |
| **PASS** | `D6_16_CHECKPOINT_P95` | A: D6 16-Branch | `checkpoint_changed p95_ms` | `<= 1000.00 ms` | `135.78 ms` |
| **PASS** | `D6_16_LAND_P95` | A: D6 16-Branch | `land_main p95_ms` | `<= 500.00 ms & n=16` | `218.45 ms (n=16, retries=86)` |
| **PASS** | `D6_CRASH_RESTART_ZERO_LOSS` | A: Crash-Restart | `SIGKILL + torn_heal + post_torn_commit + pg_restart` | `0/0/0, SIGKILL=true, torn_heal_commit=true, post_torn_reconcile=true, pg_restart=true` | `8b=(0/0/0), 16b=(0/0/0), post_torn_heal_16b=True/True, pg_restart=True (snaps=24)` |
| **PASS** | `PG16_XID8_WATERMARK_INTEGRITY` | B: 1C/1G PG16 | `session OOO / dup / miss / deadlock` | `0 / 0 / 0 / 0, write_errors=0, xid8_reorders>=4 (det>=4), xmin_holdback>=2/2, xmin_leaks=0` | `0 / 0 / 0 / 0 (1024/1024 events, xid8_reorders=7 [det=4], xmin_holdback=2/2, xmin_leaks=0)` |
| **PASS** | `PG16_SHARD_CLAIM_INTEGRITY` | B: 1C/1G PG16 | `dup / unclaimed / wrong_shard / deadlock` | `0 / 0 / 0 / 0 and full claim` | `0 / 0 / 0 / 0 (256/256)` |
| **PASS** | `PG16_RESOURCE_ENVELOPE` | B: 1C/1G PG16 | `samples / cgroup / pg16 / rss / conn / deadlocks` | `samples>=3, probe_err=0, PG>=16, max_conn=30, 1C/1G cgroup, conn<=27, RSS<900MiB` | `14/30 conns, 499.61 MiB RSS, 0 deadlocks, samples=61` |
| **PASS** | `ATTRIBUTION_COMPLETENESS` | C: Attribution | `completeness_pct & field_gaps` | `100.00%, gaps=0, unpriced=0, bridge=true, neg=12/12` | `100.00% (16/16), gaps=0, bridge=True, neg=12/12, dur_ms=856, usd=0.7320` |

### Measured Dimension Breakdown (N252)

- **Dimension A · D6 (8 concurrent branches)**: `checkpoint_changed` p50=`15.70 ms` / p95=`33.00 ms` / p99=`42.08 ms` (`n=96`); `merge_base` p50=`63.52 ms` / p95=`102.83 ms` (`n=16`); `land_main` p50=`39.20 ms` / p95=`207.19 ms` (`n=8`, `cas_retries=22`); shift-edit `cdc_dedup_ratio=3.08x` vs `cdc_fixed_block_dedup_ratio=1.00x` (`8/8` shifted files, `41,948,820 B` logical / `13,605,838 B` FastCDC unique vs `41,948,820 B` fixed-block); total `dedup=2.72x` (`50,730,670 B` measured logical / `18,664,802 B` CAS); mean/max land delta=`5,459,396` / `5,459,806 B`; crash-restart recovery=`571.29 ms` (`SIGKILL=true`, `torn_tail_present_before_commit=true`, `torn_tail_healed_on_disk=true`, `torn_tail_healed_and_committed=true`, `post_torn_commit_reconciled=true`, `reconcile_refs_journal` seq `173 -> 174`, `0/0/0` loss across `15` snapshots / `315` blobs).
- **Dimension A · D6 (16 concurrent branches)**: `checkpoint_changed` p50=`43.15 ms` / p95=`135.78 ms` / p99=`209.27 ms` (`n=192`); `merge_base` p50=`145.46 ms` / p95=`210.54 ms` / p99=`216.09 ms` (`n=32`); `land_main` p50=`88.64 ms` / p95=`218.45 ms` (`n=16`, `cas_retries=86`); shift-edit `cdc_dedup_ratio=3.62x` vs `cdc_fixed_block_dedup_ratio=1.00x` (`16/16` shifted files, `83,903,848 B` logical / `23,168,570 B` FastCDC unique vs `83,903,848 B` fixed-block); total `dedup=3.03x` (`95,700,354 B` measured logical / `31,549,868 B` CAS); mean/max land delta=`5,459,972` / `5,460,909 B`; crash-restart recovery=`1,491.19 ms` (`SIGKILL=true`, `torn_tail_healed_and_committed=true`, `post_torn_commit_reconciled=true`, seq `333 -> 334`) plus fresh-process post-PG16-restart verification (`1,279.46 ms`, `inject_torn_tail=true`, `torn_tail_healed_on_disk=true`, `post_torn_commit_reconciled=true`, seq `334 -> 335`, `0/0/0` loss across `24` snapshots / `492` blobs).
- **Dimension B · `xid8` Watermark Stress**: `1,024/1,024` events across `16` sessions / `8` writers at `390.3 events/s`; `append` p50=`3.59 ms` / p95=`87.05 ms` / p99=`93.43 ms` (`n=1024`); `read_global` p50=`6.50 ms` / p95=`93.69 ms` / p99=`101.65 ms` (`n=75`); `7` `(commit_xid, id)` reorderings (`3` concurrent + `4` deterministic multi-transaction) and `2` explicit `xid8` `xmin` watermark holdback probes (`xmin_holdbacks_attempted=2`, `xmin_holdbacks_verified=2`, `xmin_premature_leaks=0`) verified with `0` session OOO, `0` dupes, `0` misses, `0` unexpected reads, and `0` deadlocks.
- **Dimension B · 4-Shard Bridge Claim**: `256/256` commands claimed at `123.7 claims/s` under active PR #265 shard-topology guard + `shard_coverage()` check; `claim` p50=`3.77 ms` / p95=`83.71 ms` / p99=`88.79 ms` (`n=256`); `finish` p50=`2.63 ms` / p95=`87.20 ms` / p99=`93.24 ms` (`n=256`); balanced partition counts `{"shard_0": 64, "shard_1": 64, "shard_2": 64, "shard_3": 64}`.
- **Dimension C · Bridge-Driven Attribution**: `16/16` tasks (`100.00%`), `bridge_driven=true` (zero `record_change` self-copy), `RawTaskObservation` cross-verified across 6 independent sources (`negative_cases_total=12`, `negative_cases_caught=12`), field gaps=`0` (`agent_id`, `execution_id`, `task_id`, `model_label`, `transcript_ref`, `duration_ms`, `cost_or_tokens`, `landing_record`), work duration total=`856 ms`, tokens=`243,200` (`unpriced=0`), cost=`$0.7320`.
