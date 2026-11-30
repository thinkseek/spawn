# Always-On gates

Spawn may start running unattended (Always-On) only once the owner's four
Go/No-Go gates pass. `scripts/always-on/` measures them on real machines and
writes one machine-readable JSON per gate plus a human summary. The
thresholds live in one versioned file,
[`scripts/always-on/thresholds.json`](../scripts/always-on/thresholds.json);
no script carries a threshold of its own.

("Scorecard" already names `spawn scorecard`, the fleet's eight-dimension
report, [design.md §15](design.md). These are the *Always-On gates*.)

| # | Dimension | Harness | Environment |
| --- | --- | --- | --- |
| 1 | D6 storage & concurrent branches | `d6.sh` | Linux bare metal (N252): D6 + L1 tmpfs + FastCDC + CAS Merkle, 8 and 16 branches |
| 2 | Control plane on 1C/1G PG17 & sharding | `control_plane.sh` | PostgreSQL 17 in a 1 CPU / 1 GiB cgroup, `max_connections=30` |
| 3 | Cross-node ops | `cross_node.sh` | control plane + N252 + n199 + R2 restore; **blocked** (below) |
| 4 | Context & work-hour completeness | `provenance.sh` | simulated Bridge-driven tasks → `prov_*` + cost views |

`run.sh` runs them in that order (4 before 3) and writes the summary.

## Running it

Linux, bash ≥ 4.4, python3, the toolchain (`cargo`), and one PostgreSQL 17
installation (`initdb`, `postgres`, `pg_ctl`, `pg_isready`, `createdb`,
`psql`; `pg_dump`, `pg_restore`, `gpg` and `curl` for the R2 round-trip).
No Docker. From a checkout of the commit under test:

```sh
scripts/always-on/run.sh --self-test     # scorer fixtures + mutations; no PostgreSQL, no cargo

scripts/always-on/run.sh \
  --scratch /data00/ao \
  --out /data00/ao/report-$(date -u +%Y%m%dT%H%M%SZ) \
  --pg-bin <postgresql-17>/bin \
  --l1-root /dev/shm
```

`--scratch` is an existing directory on disk, its path under 64 bytes (a
Unix socket lives below it). `--l1-root` is a tmpfs for D6's L1 layers.
Add `--r2-env-file <r2.env>` for the opt-in R2 round-trip of dimension 3.

On N252, load the toolchain first (`source /data00/spawn-toolchain/env`; its
PostgreSQL is 16, so pass the PostgreSQL 17 build with `--pg-bin`). A
runner whose commands die with its shell should start it detached and read
the files afterwards: `setsid -f nohup scripts/always-on/run.sh ... > run.log
2>&1 < /dev/null`. One dimension alone: `--only d6` (or call `d6.sh` with the
same flags). Exit status: 0 every gate GO, 1 some NO-GO, 3 none failed but
something did not run, 2 a usage or build error.

### Isolation

Every harness makes one new `ao.XXXXXX` directory under `--scratch` and
removes it at exit (`--keep` leaves it). Its PostgreSQL servers listen on no
TCP port, only on a socket inside that directory, run under `timeout
--lifetime`, and are stopped by the process id the harness recorded. Every
inherited `PG*` and `SPAWN_*DATABASE_URL*` variable is unset first, so
nothing reaches a live database. The only path outside `--scratch` a harness
may create is a new `ao-l1.XXXXXX` under an explicit `--l1-root`. It never
touches live units, `/` or existing data directories.

### The 1 CPU / 1 GiB envelope (`--pg-limit`)

- `systemd` (what `auto` picks when it works): postgres runs in a transient
  user scope, `systemd-run --user --scope -p CPUQuota=100% -p MemoryMax=1G
  -p MemorySwapMax=0`. The harness reads the limits back from the
  postmaster's own cgroup (v1 or v2). This is the only mode in which
  dimension 2 can be GO (`accepted_envelopes`).
- `taskset` (the fallback when no user scope can be made, e.g. no user
  systemd session): postgres is pinned to one CPU and bounded only by its own
  memory settings (`shared_buffers=128MB`, `work_mem=4MB`,
  `maintenance_work_mem=32MB`). That measures everything else, but with no
  kernel memory cap `cp.envelope` fails: the run is NO-GO by design. To get a
  GO on such a host, enable lingering (`loginctl enable-linger <user>`) so
  `systemd-run --user` works.
- `none`: unconstrained, for debugging.

Dimensions 1, 3 and 4 run their servers in the same envelope and record it,
but do not judge it.

## What each check means

Every check is `pass`, `fail` or `not_run` (with a reason). A dimension is
**GO** when every check passes, **NO-GO** when any fails, **INCOMPLETE** when
none fails and some did not run. A raw file that is missing or malformed
fails every check that reads it. `harness.steps` fails when any step of the
harness exited non-zero.

**1. D6** (`storage_benchmark`, `--repeats` runs at each branch count, each
with concurrent landings and a SIGKILL + torn-journal drill, then a
PostgreSQL restart and a fresh-process re-verify with a new torn tail):

| Check | Roadmap line |
| --- | --- |
| `d6.zero_data_loss` | zero data loss: 0 lost refs and commits in every drill and after the restart |
| `d6.zero_corruption` | zero journal or tree corruption: 0 corrupt objects; torn tail healed on disk, one new entry, reconciled with the PG ledger |
| `d6.force_kill_self_heal` | force-kill/restart self-heals with 0 errors: SIGKILL (signal 9) after ≥ 6 commits, restart with an injected torn tail |
| `d6.<n>.bytes_per_landing` | `bytes_per_landing < 50 MB`: the largest per-landing closure of every run |
| `d6.<n>.checkpoint_p95`, `merge_p95`, `land_p95` | checkpoint/merge p95: ceilings per branch count |
| `d6.<n>.p95_stable` | "p95 stable": largest / smallest p95 across the repeats (needs `--repeats` ≥ 2) |
| `d6.<n>.landings_verified`, `d6.<n>.fastcdc_effective`, `d6.l1_tmpfs` | the setup is what it claims: all landings merged and verified, FastCDC beats fixed blocks on shifted edits, L1 on tmpfs |

**2. Control plane** (`always_on_control_plane_bench` and the
1000-concurrent-request `spawn serve` test against one server, sampled every
0.5 s; the cgroup's limits read at the start, its OOM counter at the end):

| Check | Roadmap line |
| --- | --- |
| `cp.envelope`, `cp.pg_version`, `cp.max_connections` | isolated 1 CPU / 1 GiB PostgreSQL 17, `max_connections=30` |
| `cp.no_deadlocks` | 0 deadlocks: the writers, the claimers and `pg_stat_database` |
| `cp.event_delivery`, `cp.xid8_watermark` | 0 missed reads, 0 duplicate events, verified against the `xid8` watermark (forced `(commit_xid, id)` inversions and `xmin` holdbacks) |
| `cp.shard_claim_integrity`, `cp.shard_claim_throughput` | multi-shard Bridge claims: every command claimed once, at the target rate over ≥ 2 shards |
| `cp.peak_connections` | peak connections `< 22/30` (client backends, the sampler's own excluded) |
| `cp.no_oom` | no OOM: postmaster alive, cgroup `oom_kill` = 0, no OOM line in the server log |
| `cp.serve_burst_1000`, `cp.monitor` | 1000 concurrent HTTP requests with no failure and no "too many clients"; the sampler itself worked |

**4. Provenance** (16 tasks through the real `Bridge::work()`/`poll()`,
each field read back from independent sources and cross-checked, 12
mutated observations that must be caught): `prov.field.<name>` for each of
`agent_id`, `execution_id`, `task_id`, `model_label`, `transcript_ref`,
`duration_ms`, `cost_or_tokens`, `landing_record`; `prov.completeness`
(100%), `prov.real_duration`, `prov.tokens_and_cost` (0 unpriced),
`prov.falsification`, `prov.bridge_driven`. **Not yet measured:**
`prov.commit_v2_chain`: the bench's landing evidence is the `task.landed`
control record, not a D6 CommitV2 into `prov_changes`; it is `not_run` until
the bench lands through CommitV2, so this dimension reads INCOMPLETE.

**3. Cross-node:** `xn.graceful_upgrade_in_flight` and `xn.watchdog` are
`not_run`, blocked on hot-reload PR-B (#333) and PR-C1/C2. `xn.r2_roundtrip`
runs when `--r2-env-file` is given: `spawn init-db` and 2000 seeded events on
a disposable server, the real `spawn backup dump` (encrypted with a key made
for the run) under `SPAWN_BACKUP_PREFIX=locktest/always-on/<run>/`, then
`spawn backup verify` restores it into a second disposable server and
compares it with its record. On the fleet's bucket `locktest/` is locked for
a day and expires after two ([deploy/backup/README.md](../deploy/backup/README.md));
elsewhere its cleanup is the operator's.

## Reading the JSON

`<out>/<dimension>.json`:

```json
{
  "dimension": "control_plane", "verdict": "GO | NO-GO | INCOMPLETE", "blocked_on": [],
  "git": {"sha": "...", "branch": "...", "dirty": false},
  "thresholds_version": "2026-11-30.1", "thresholds_sha256": "...",
  "provisional_thresholds": {"control_plane.claims_per_sec_min": "why it is provisional"},
  "environment": {"host": {...}, "tools": {"postgres": "...", "cargo": "..."}, "binaries": {"<name>": {"path": "...", "sha256": "..."}}},
  "inputs": {"pg_limit": "systemd", "sessions": "16", ...},
  "counts": {"pass": 13, "fail": 0, "not_run": 0},
  "checks": [{"id": "cp.peak_connections", "status": "pass", "threshold": "...", "measured": {"peak": 14, "per_phase": {...}}}],
  "measured": {"claims_per_sec": 123.7, "append_latency": {...}},
  "raw_dir": "<out>/raw/control_plane"
}
```

`summary.json` holds the overall verdict and each dimension's verdict,
counts and commit. `summary.md` is the same as tables. `raw/<dimension>/`
keeps every benchmark report, the sampler's JSON lines, the cgroup facts,
the server log and `steps.jsonl` (each step's exit code and seconds), so any
verdict can be re-scored: `python3 scripts/always-on/score.py dim <name>
--raw <out>/raw/<name> --out /tmp/x.json`.

Thresholds marked in `provisional` are the harness's placeholders where the
roadmap gave no number (shard-claim rate, merge p95 ceiling, p95 spread);
changing one is a reviewed edit of `thresholds.json` with a new
`thresholds_version`.

## Expected cost of a run (estimates, not yet measured)

| Dimension | Wall time | Resources |
| --- | --- | --- |
| build (cold) | 5–20 min | the release examples and the `spawn` test binary |
| 1. D6, `--repeats 3` | 5–15 min | ~2–4 cores; up to ~3 GB scratch disk; up to 2 GiB tmpfs budget per run (~0.5 GB used); one 1C/1G server |
| 2. Control plane | 2–5 min after the build | one 1C/1G server; ~8 client cores for the 1000-request burst |
| 4. Provenance | ~1 min | one server; < 100 MB |
| 3. Cross-node (R2 only) | 1–3 min | two servers, network to R2, a few MB uploaded |

## History

This replaces `scripts/bench-always-on.sh` (PR #268): same benchmarks
(`crates/spawn-host/examples/storage_benchmark.rs`,
`always_on_control_plane_bench.rs`), now one harness per gate, PostgreSQL 17
instead of 16, thresholds in data, explicit not-run states, and no Docker
mode. Its last N252 baseline (PostgreSQL 16, 12/12 GO on `d7589444`,
2026-11-28) is kept in git: `git show de50df6b:docs/always-on-benchmark.md`.
