<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./docs/assets/spawn-banner-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="./docs/assets/spawn-banner-light.png">
    <img alt="Spawn" src="./docs/assets/spawn-banner-dark.png" width="760">
  </picture>
</p>

<div align="center">

Autonomous coding agents backed by a **chained verification harness** (`100% → 0%` false-accept rate on 12 adversarial mutants; `64.9%` (`74/114` substantive deliveries) pre-`main` defect interception across `302` prod `task.gated` runs), a **pure-Rust Git-compatible content-addressed code manager (D6)** (`O(1)` workspace forks, zero `git` subprocesses), and **one crash-safe PostgreSQL event log**.

English · [简体中文](./README.zh-CN.md) · [Verify Benchmarks](./evals/verify-bench/REPORT.md) · [Design Manual (SSOT)](./docs/SPAWN-MANUAL.tree.md) · [API](./docs/api.md) · [Ops](./docs/ops.md) · [Zero-key tryout](#zero-key-local-tryout-no-llm-api-key)

</div>

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./docs/assets/spawn-ui-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="./docs/assets/spawn-ui-light.png">
    <img alt="Spawn Cockpit UI (Desktop — adapts to dark/light mode)" src="./docs/assets/spawn-ui-dark.png" width="710">
  </picture>
  &nbsp;
  <img alt="Spawn Cockpit UI (Mobile 390×844)" src="./docs/assets/spawn-ui-mobile.png" width="185">
</p>

Spawn runs fleets of coding agents (`claude`, `codex`, `agy`, `gemini`) inside isolated **D6 workspaces** and records every transcript, terminal screen, contract, gate verdict, and landing in a single PostgreSQL event log. Any control-plane process can crash and rebuild its full view without losing state, and nothing reaches `main` without passing Spawn's deterministic verification chain.

## Why Spawn

Most agent frameworks wrap LLMs around `git worktree` and a single pass/fail test script. In production, that breaks in three ways: agents bloat code and smuggle subtle security/performance regressions past happy-path tests, concurrent `git` worktrees burn disk and lock contention on large repos, and crashes leave half-merged state scattered across hosts.

Spawn solves all three at the systems layer:

| Core Pillar | What It Replaces | Concrete Engineering Guarantee |
| --- | --- | --- |
| **Chained & Cascaded Verification** (`spawn-gate v0.3.0` + `verify-chain`) | Ad-hoc binary smoke tests | 4-layer orthogonal gate (`L1` LOC/hygiene → `L1.5` static ADT/bloat ratchets → `L2` adversarial invariants in `bwrap`+PG16 → `L2.5` interleaved `paired_ab`) + `ProgressDelta` rework gradients + Ed25519/Merkle proof chains ([Report](./evals/verify-bench/REPORT.md)) |
| **D6 Content-Addressed Code Manager** (`crates/spawn-cas` + `D6Workspace` + `GraftPrimary`) | Per-agent `.git` checkouts & pack bloat | Pure-Rust (`#![forbid(unsafe_code)]`) SHA-256 Merkle trees, zero `git` subprocesses in the workspace path, `O(1)` branch forks, `FICLONE` COW reflinks, FastCDC large-file chunking, bounded `tmpfs` L1, **100% bijective Git border**, and drop-in Git upstream replacement ([`docs/storage.md`](./docs/storage.md#d6-cas-v1)) |
| **Crash-Safe Event Log & Isomorphic Fleet** (`spawn-postgres` + `spawn-hc` + `spawn-node`) | Fragile in-memory orchestrators | Single PostgreSQL truth (`spawn_events`), credential-free Herdr PTY isolation (`spawn-hc`), outbound-only Go `spawn-node` workers, and cryptographic FeatureMap single truth ([`docs/SPAWN-MANUAL.tree.md`](./docs/SPAWN-MANUAL.tree.md)) |

## Non-Goals

Spawn is built for multi-agent engineering teams that need deterministic landing gates and crash-safe fleet state. Do **not** adopt Spawn if you want:

- **A single-prompt IDE copilot or chat wrapper:** If you only run one interactive session on one laptop, use `claude`, `codex`, or `gemini` directly.
- **A zero-database script runner:** Spawn requires PostgreSQL 16+ for its append-only event log, command queue, and `RefLedger`. There is no SQLite or in-memory fallback.
- **A hosted SaaS or LLM-as-a-judge leaderboard:** You run the control plane and outbound `spawn-node` workers on your own hosts; landing decisions come from deterministic builds, static ratchets, sandbox invariants, and interleaved `paired_ab` benchmarks.
- **A generic VCS abstraction over SVN/Mercurial/Perforce:** D6 is content-addressed and 100% bijective at the Git / Graft boundary only.

## Chained Verification Harness & Empirical Benchmarks

### Cascaded + Chained Verification Architecture

Spawn treats **evaluation** (observing benchmark scores) and **verification** (deterministic proof that defective candidates cannot land) as separate disciplines:

```text
Candidate Edit
  ├─ L1   (<50 ms)   Contract preflight, protected-path guard, max_prod_net_loc bloat ceiling
  ├─ L1.5 (~80 ms)   check-code-health.py ratchets (dead_code=0, tagged_unit_variant=0, bool_cartesian_struct=0) + docs
  ├─ L2   (0.2–60 s) Scoped build, clippy -D warnings, black-box & adversarial invariants in bwrap + tmpfs + PG16
  ├─ L2.5 (interleaved) Native spawn-gate paired_ab (warmup + 5 runs): Improved (>=1.05x) | NeutralPlateau | Regressed (<0.95x)
  └─ L3   (chained)  GateStageProgress (10..100) + ProgressDelta rework feedback + Ed25519/Merkle verify-chain
```

### Traceable Benchmark Results

All data below is cryptographically chained in [`evals/verify-bench/data/CHAIN-MANIFEST.json`](./evals/verify-bench/data/CHAIN-MANIFEST.json) (`head_hash = sha256:6a5828852c043f42eb093c42c2152ad8ca2146dabacc5aa47018f3f322a2b611`) and verified offline in `<50 ms` via `python3 -I evals/verify-bench/verify_chain.py`. Full methodology, per-model breakdowns, and honest caveats live in [`evals/verify-bench/REPORT.md`](./evals/verify-bench/REPORT.md).

| Evidence Link | Scope | Baseline (`No-Verify` / `Binary-End`) | Spawn Verify (`Cascaded` / `Chained`) | Measured Delta |
| --- | --- | --- | --- | --- |
| [**Link 1** · Prod PG](./evals/verify-bench/data/link1_prod_gate_audit.json) | `302` live `task.gated` runs (`114` substantive) | Unverified direct landing | `74/114` defective deliveries blocked; `9/35` recovered via Gate feedback | **`64.9%`** pre-`main` defect interception |
| [**Link 2** · 4-Model Bench](./evals/verify-bench/data/link2_desktop_4model_68.jsonl) | `68` controlled trials (`gpt-6.2-sol`, `claude-fable-5-2`, `glm-5-4`, `deepseek-v4-1-flash`) | Clean landing (`Holdout ∧ Health ∧ 0-Clippy`): `55.0%` (`11/20`) on **both** `no_verify` & `binary_end`; `binary_end` piled up `17` clippy warnings & `290 LOC` on T1 | `spawn_cascaded`: **`75.0%`** clean landing, `4` clippy warnings, `217 LOC` on T1; `chained_modular`: **`100%` (`8/8`)** holdout & `0` health violations | **`+20 pp`** clean landing · **`-76%`** clippy · **`-26%`** T1 LOC |
| [**Link 2** · Hot-Path `paired_ab`](./evals/verify-bench/data/link2_desktop_4model_68.jsonl) | Python Rust-lexer hot-path (`T3`, real `spawn-gate` `paired_ab`) | `no_verify`: `1.27×` median (`3/4` improved); `binary_end`: `1.35×` (`2/4` slipped through at `1.00×` unchanged!) | `spawn_cascaded`: **`1.56×`** median, **`4/4` (`100%`)** improved | **`+23%`** median speedup · **`0%`** `1.0×` slip-through |
| [**Link 3** · Negative Verify](./evals/verify-bench/data/link3_negative_verify_12.json) | `1` sound ref + `12` compilable adversarial mutants on 5-stage API Gateway (`~750 LOC`) | `No-Verify` FAR: **`12/12` (`100%`)**; `Binary-Smoke` FAR: **`12/12` (`100%`)** | `Spawn-Cascaded` FAR: **`0/12` (`0.0%`)**, Ref True-Accept: **`1/1` (`100%`)** (`L1.5` catches `M09–M11` in `76–81 ms`, `L2` catches `M01–M08` in `157–233 ms`, `L2.5` catches `14.3×` perf regression `M12`) | **`100% → 0%`** False-Accept Rate · **`100%`** Precision |
| [**Link 4** · 5-Stage Gateway](./evals/verify-bench/data/link4_n252_gateway_seed_24.json) | `24` N252 CCR trials (`Seed Lite` + `Seed Dev`) on 5-module ~1,000 LOC API Gateway | `Seed Lite` `no_verify` & `binary_end`: `8/12` (`66.7%`) adversarial pass, `1,079–1,139 LOC`, `132.1 s` | `Seed Lite` 5-link `chained_modular`: **`12/12` (`100%`)** pass, **`960 LOC`**, **`125.6 s`** | **`+33 pp`** pass rate · **`-16%`** LOC · faster than monolithic retry |

```bash
# Verify the 4-link SHA-256 evidence chain offline (<50 ms)
python3 -I evals/verify-bench/verify_chain.py
# Run the 12-mutant Negative Verify calibration (~50 s, zero LLM calls)
python3 -u evals/verify-bench/gateway_bench.py --mode negative_verify --work-root /tmp/verify-calib
```

## D6: Self-Built Content-Addressed Code Manager (Git-Compatible & Drop-In Replacement)

### Why D6 Instead of Per-Agent Git Worktrees

Running dozens of concurrent coding agents on a monorepo turns traditional `git` worktrees into a bottleneck: index lock contention, duplicated `.git` metadata, slow full-tree snapshots on every turn, and packfile explosion whenever agents touch build artifacts or large binary fixtures.

Spawn ships **D6** ([`crates/spawn-cas/`](./crates/spawn-cas/) + [`crates/spawn-host/src/d6_workspace.rs`](./crates/spawn-host/src/d6_workspace.rs)), a **pure-Rust (`#![forbid(unsafe_code)]`), zero-`git`-subprocess** workspace & version-control store engineered for autonomous agent swarms:

- **Immutable SHA-256 Merkle CAS (`d6-cas-v1` / `commit-v2`)**: Every directory tree (`spawn-tree-v1`) and checkpoint (`spawn-snapshot-v1`) is content-addressed in `<root>/.d6/cas`, with refs coordinated transactionally in PostgreSQL `RefLedger` (`spawn_refs`) + `fsync`-backed `refs.journal`.
- **`O(1)` branch forks & COW materialization**: Forking an agent workspace (`start {from}`) creates a new ref without copying object packs; working trees materialize via kernel `FICLONE` reflinks (`clone_or_copy`) with zero hard-links into CAS and zero per-agent `.git` directories.
- **Stat-cached incremental turn checkpoints & pure-Rust 3-way Merkle merge**: Each agent turn commits an immutable snapshot (`artifact.committed`) by scanning stat metadata rather than re-hashing unchanged files; `merkle_merge::merge_snapshots` performs 3-way merges honoring `.gitattributes` directly on Merkle trees.
- **FastCDC v1 large-file chunking (`256 KiB–4 MiB`)**: Files above `4 MiB` split deterministically into content-defined chunks (`spawn-chunks-v1`) so datasets, weights, and large binaries deduplicate cleanly without Git pack bloat.
- **Optional bounded L1 `tmpfs` RAM layer**: Setting `SPAWN_D6_TMPFS_ROOT` runs active agent workspaces in memory under a strict host reserve floor (`SPAWN_D6_TMPFS_BUDGET_MB`), automatically flushing to CAS at `>= 80%` usage or `>= 60 s` and falling back seamlessly to disk under memory pressure.

### Bijective Git Compatibility & Graft Primary Replacement

D6 is **100% consistent with Git at the repository boundary** and can operate either alongside Git/GitHub or as a **direct drop-in replacement** for Git upstream:

- **Exact Git OID projection (`crates/spawn-cas/src/git_oid.rs` + `GitBorderAdapter`)**: Every blob `<= 100 MiB` projects to its exact Git SHA-1 blob OID (`> 100 MiB` projects cleanly to `spawn-pointer-v1`), tracked bijectively in `spawn_commit_map`.
- **Standard Git tooling works untouched**: `GitBorderAdapter` exports `git fsck --full --strict` bundles and clean non-FF first-parent landing commits so `git log --first-parent main`, `git bisect --first-parent`, `git revert -m 1`, and GitHub PRs work seamlessly.
- **Drop-in Git upstream replacement (`UpstreamPolicy::GraftPrimary`)**: Via scope-safe `SPAWN_GRAFT_CONFIG` (`off` / `mirror` / `primary` per `<owner>/<repo>` or `<owner>/*`), Spawn routes landings directly through Graft CAS (`refs/for/main` + cryptographic `policy_hash` proofs) instead of GitHub, with zero overhead when disabled.

See [`docs/storage.md#d6-cas-v1`](./docs/storage.md#d6-cas-v1) for the frozen binary format, cross-language golden vectors, GC fence, and crash-recovery contract.

## The Spawn Ecosystem

| Repository | Role |
| --- | --- |
| [`thinkseek/spawn`](https://github.com/thinkseek/spawn) (this repo) | Rust core: `spawn` CLI, D6 CAS code manager, event log, Bridge/Observer, missions, landing gate, dashboard, and HTTP API |
| [`thinkseek/spawn-node`](https://github.com/thinkseek/spawn-node) | Go `spawn-node`: worker-node daemon plus database-free edge, node-gateway, and outbound fronts talking to `spawn serve --ipc` over a local socket |
| [`thinkseek/spawn-android`](https://github.com/thinkseek/spawn-android) | Android client for the dashboard API: briefing, feature map, nodes, and read-only agent views |
| [`thinkseek/spawn-gate`](https://github.com/thinkseek/spawn-gate) [`v0.3.0`](https://github.com/thinkseek/spawn-gate/releases/tag/v0.3.0) | Standalone declarative verification DAG & paired A/B runner: `spawn-gate` and `spawn-check`, built as static musl binaries for Linux x86_64 and aarch64 from commit `ca45fbf026bb5eb2c70bd2e63b9a6fa81bb69ae6` |

The standalone repositories have no path/git Cargo dependency or submodule edge into this workspace. `scripts/rsi/gate-fetch.sh spawn-gate` (or `spawn-check`) resolves the host binary against [`deploy/gate/pin-manifest.json`](./deploy/gate/pin-manifest.json): exact byte size and SHA-256 are mandatory, verified cache entries work offline, and downloads are installed atomically as non-symlink `0755` files.

## How It Works

![Spawn architecture overview](./docs/assets/spawn-architecture.png)

- **Command queue:** A caller queues a typed command (`start`, `input`, `resume`, `stop`) in PostgreSQL.
- **Bridge & terminal isolation:** The Bridge (`spawn tick` / `spawn loop`) claims work, materializes the D6 workspace, and launches engines in an embedded Herdr terminal (`spawn-hc` / `herdr-core`) that holds zero database credentials.
- **Typed event log & Observer:** Transcripts, terminal screens, and exits become typed events; the **Observer** classifies each session (`ready`, `working`, `blocked`, `failed`) and writes its judgement back to the log.
- **Missions & single landing gate:** Missions decompose objectives for workers, and `spawn integrate` judges every candidate through `spawn-gate` + `scripts/rsi/gate.sh` before compare-and-swap landing.
- **Shared context plane:** `spawn_core::coord` stores task contracts, owner/supervisor decisions, and sealed worker handoffs as content-addressed records inside D6's `context` namespace and remote Git-backed context packs.
- **Verifiable chains, DAG plans & drift checks:** `spawn_core::coord::{chain, dag}` (`spawn context export-chain|verify-chain|plan-waves|verify-dag`) validates causal acceptance chains and wave plans, mirror-backed backlogs and FeatureMaps read straight from `main`, and drift is caught immediately before gate execution.

## Core Capabilities

| Area | What Spawn provides |
| --- | --- |
| Engines | `claude` (`DEFAULT`, enabled alone when `SPAWN_ENGINES` is unset); `agy`, `codex`, and `gemini` are registered in `crates/spawn-core/src/driver.rs` (`command.rs` accepts all four) and enabled via `SPAWN_ENGINES` |
| Sandbox | `agy`, `codex`, and `gemini` run inside a `bwrap` filesystem view (`SPAWN_ENGINE_VIEW=required`); `SPAWN_CLAUDE_SANDBOX=1` isolates Claude Code the same way |
| Workspaces | Pure-Rust `d6` (`D6Workspace`: SHA-256 CAS Merkle trees, FastCDC chunking, PG `RefLedger`, optional bounded `tmpfs` L1, bijective `GitBorderAdapter`, optional `GraftPrimary`; see [Storage backends](#storage-backends)) |
| Verification & landing | Declarative [`gate.toml`](./gate.toml) (`spawn-gate v0.3.0`), `scripts/check-code-health.py --enforce`, `GateStageProgress` + `ProgressDelta` rework gradients, interleaved `paired_ab` benchmarks, `spawn integrate` (`scripts/rsi/gate.sh`), and traceable [`evals/verify-bench/`](./evals/verify-bench/REPORT.md) |
| Context plane | Contracts (`spawn task assign --contract-file` / `spawn task contract`) arrive under `.spawn/context/`, externalized `> 6144` B remote briefs ride in the ContextPack (`brief.md`) keeping grants `<= 8 KiB`, and `.spawn/handoff.json` seals results with Git-backed packs and portable resident memory; `spawn decide` and `spawn context` inspect and verify chains/DAGs |
| Task grading | Three difficulty tiers (`l1`/`l2`/`l3`) route tasks to the cheapest graded preset and escalate on repeated rework ([docs/SPAWN-MANUAL.tree.md](./docs/SPAWN-MANUAL.tree.md)) |
| Feature map | `spawn features` syncs `docs/feature-map/registry.json`, checks Rust/TS/Python/Go dependencies (`check --deps enforce`), and builds cryptographic bottom-up proof rollups (`spawn features verify`) |
| Nodes | Outbound-only Go `spawn-node` v1 workers join via `spawn node enroll-token`, support drain/revoke/one-at-a-time auto-upgrade (`spawn node release`), host per-node guardians (`guardian.ensure`), and run remote gates (`SPAWN_GATE_REMOTE=node` or `node-required`) plus live remote agents (`spawn-node-bridge.v1`; [docs/node-protocol-v1.md](./docs/node-protocol-v1.md)) |
| Dashboard & API | `spawn serve` serves the bilingual PWA and HTTP API ([docs/api.md](./docs/api.md)); `--ipc` exposes the same API over a `0600` Unix socket for `spawn-node front` |
| Web UI | Five-entry console: Cockpit Overview (`#/fleet`), Projects (`#/missions` & `#/features` Mind Map / Spine / Architecture / Columns / Coverage), Two-Screen Agents Swarm Console (`#/agents` overview; `#/agents?terminal=<node>/<local>` standalone full-bleed `xterm.js` PTY), Sessions (`#/sessions`), Automation (`#/automation`), and Settings (`#/settings` read-only Keep truth, `#/cost`, `#/hardware`, `#/grading`, `#/scorecard`) |
| Access | Off-loopback requires `SPAWN_SERVE_TOKEN`; `spawn serve viewer-token` mints short-lived read-only tokens; `spawn serve device-token` or the console binds revocable persistent device cookies (`/api/auth/*`) |

## Requirements

| Tool | Version | Used for |
| --- | --- | --- |
| Rust | 1.95 | Build (`rust-toolchain.toml`) |
| PostgreSQL | 16+ | Event log, command queue, `RefLedger`, views |
| git | 2.43+ (checked at start) | Git border projection, external mirrors, landings |
| Claude Code | current | Default engine |
| `agy`, `codex`, `gemini`, `bwrap` | optional | Alternative engines and sandbox view |

## Install

```bash
cargo install --path crates/spawn-cli   # spawn
cargo install --path crates/spawn-hc    # spawn-hc, installed beside spawn
```

## Quick Start

### Zero-Key Local Tryout (No LLM API Key)

You can inspect the schema, host diagnostics, CLI status, and live Web UI locally with a local **PostgreSQL 16+** instance (with a pre-created `spawn` role and database) plus **Node.js + pnpm** to build the Web UI once — no LLM API keys, no remote nodes, and no `SPAWN_SERVE_TOKEN` required on loopback:

```bash
# 1. Point at a local PostgreSQL 16+ database (password required for derived restricted roles)
export SPAWN_DATABASE_URL=postgres://spawn:demo_local_pass@127.0.0.1:5432/spawn

# 2. Install the event-log & mission schema, probe host capabilities, and inspect live status
spawn init-db
spawn doctor
spawn status

# 3. Build the Web UI once and launch the local dashboard on loopback
(cd web && pnpm install --frozen-lockfile && pnpm build)
spawn serve --address 127.0.0.1:8787 --web web/dist
# Open http://127.0.0.1:8787/#/fleet in your browser
```

### Run Your First Agent

```bash
# The password is required: restricted logins derive theirs from it.
export SPAWN_DATABASE_URL=postgres://spawn:PASSWORD@localhost/spawn
spawn init-db

spawn submit --agent agent_demo --session session_demo --key demo-1 \
  --action '{"type":"start","engine":"claude","prompt":"say hello"}'
spawn tick --repo /data/spawn/repo.git --root /data/spawn/ws   # one Bridge + Observer pass
spawn status                                                   # sessions, open tasks, alerts
spawn say agent_demo "please also add a test"                  # type into the live session
```

In production, run the persistent services instead of one-shot `tick`:

- **`spawn-hc.service`** ([`deploy/systemd/spawn-hc.service`](./deploy/systemd/spawn-hc.service)): independent `herdr-core` terminal host so restarting `spawn-loop` never interrupts live agent PTYs.
- **`spawn loop`**: runs Bridge, Observer, dispatcher, and (with `SPAWN_SUPERVISOR=1`) the supervisor.
- **`spawn integrate`**: gates candidates and lands accepted work.
- **`spawn serve`**: serves the Web UI and HTTP/IPC API.
- **Systemd user units:** matching units live in [`deploy/systemd/`](./deploy/systemd/); opt-in `.socket` units preserve listening sockets across restarts, drain on SIGTERM, and reload limits in place via `systemctl --user reload` ([deploy/systemd/README.md](./deploy/systemd/README.md), "Socket activation, drain and reload").

## Configuration

Configuration is environment first. A `spawn.toml` can supply the same settings: `spawn config init --data-dir <dir>` writes one, `spawn config check` validates it, and `spawn --config spawn.toml <command>` (or `SPAWN_CONFIG`) applies it. Secrets in it must be `{ from_env = "..." }` or `{ from_file = "..." }`. `spawn doctor` probes the host (kernel, git, herdr, bwrap, …) and the configuration.

| Variable | Default | Meaning |
| --- | --- | --- |
| `SPAWN_DATABASE_URL` | required | PostgreSQL connection string |
| `SPAWN_GIT_REPO` | required | Bare repository for agents no mission owns |
| `SPAWN_WORKSPACE_ROOT` | required | Root for workspaces (`--root` overrides) |
| `SPAWN_ENGINES` | `claude` | Enabled engines (comma-separated); registered drivers are `claude` (default), `agy`, `codex`, and `gemini` (`crates/spawn-core/src/driver.rs`) |
| `SPAWN_AGY_MODEL` | unset | Model for agy; a start of agy is refused without it |
| `SPAWN_ENGINE_VIEW` | `required` | Sandbox policy: `required`, `container` or `off` |
| `SPAWN_WORKSPACE_BACKEND` | `d6` | `d6` (or unset/empty) only; retired values (`git`, `auto`, `cow`, `overlay`, `d6-shadow`) fail closed |
| `SPAWN_GRAFT_CONFIG` | unset | Optional `0400`/`0600` JSON enabling per-repo `GraftPrimary` / `mirror` upstream routing (zero overhead when unset) |
| `SPAWN_HERDR_MODE` | `core` | `core` only (embedded sibling `spawn-hc`; `legacy` retired) |
| `SPAWN_JUDGE_URL` | unset | Optional judge service; without it the rules judge alone |
| `SPAWN_SERVE_ADDRESS` | `127.0.0.1:8787` | `spawn serve` bind address |
| `SPAWN_SERVE_TOKEN` | unset | Bearer token; required off loopback |

`SPAWN_TERMINAL_BACKEND` accepts only `herdr`; `tmux` is refused. A SIGHUP reload reads the file in `SPAWN_RELOAD_FILE` (set by each unit) again and changes only the limits [docs/ops.md](./docs/ops.md) lists ("Limits a SIGHUP reload changes in place"); any other change refuses the reload. Module-specific variables live in their owning contract sheets ([docs/ops.md](./docs/ops.md), [docs/storage.md](./docs/storage.md), [docs/node-protocol-v1.md](./docs/node-protocol-v1.md), and [docs/SPAWN-MANUAL.tree.md](./docs/SPAWN-MANUAL.tree.md)).

## Storage Backends

| Backend | What it is |
| --- | --- |
| `d6` (default, only backend) | Pure-Rust content-addressed code manager: SHA-256 objects, FastCDC chunking (`256 KiB–4 MiB`) for large files, Merkle trees, refs in PostgreSQL `RefLedger` + `.gc-fence`, optional bounded `tmpfs` L1 (`SPAWN_D6_TMPFS_ROOT`), a `context` namespace for coordination records, bijective Git border export (`GitBorderAdapter`), and optional `GraftPrimary` upstream replacement ([docs/storage.md#d6-cas-v1](./docs/storage.md#d6-cas-v1)) |

A workspace root records `<root>/.spawn-workspace-backend` (`d6`) on first start; retired backend values/markers (`git`, `auto`, `cow`, `overlay`, `d6-shadow`) and unmarked legacy roots fail closed ([docs/ops.md#deploying](./docs/ops.md#deploying)). Opt-in: `SPAWN_SHARED_BUILD_CACHES=1` shares npm, pip, uv, Go, ccache, sccache and zig caches across workspaces.

`spawn loop` watches free space across the workspace root, `TMPDIR`, root disk, and every data disk once a minute. `spawn storage disks [--json]` reports RAM (L0 tier), disks, and placement findings. `spawn gc` cleans the database and old releases; `spawn gc --host` sweeps host scratch, RAM first (`--all`: both), dry-run unless `--apply` ([docs/storage.md](./docs/storage.md), "Disk room" and "Systemic Auto-GC").

## Commands

`spawn --help` lists every command; `spawn <command> --help` prints its verbs and flags without opening a store.

| Group | Commands |
| --- | --- |
| Setup & health | `init-db`, `config`, `doctor`, `auth`, `version`, `ops` (`upgrade`, `watchdog`, `controller`, `maintenance`, `patrol`, `credential-health`, `relay`) |
| Run the fleet | `tick`, `loop`, `integrate`, `serve [--ipc]` (and `serve viewer-token`, `serve device-token`); `run` is what the Bridge starts in a terminal |
| Talk to agents | `submit`, `say`, `ack`, `agent` (Herdr terminals: `ls`, `snapshot`, `events`, `send`, `keys`, `interrupt`, `wait`, `queue`) |
| Inspect | `status`, `fleet`, `tail`, `alerts`, `alert`, `scorecard` |
| Missions & context | `mission`, `task` (incl. `commits`, `diff`, `land`, `contract`, `remote`), `resident`, `project` (`project up`), `objective`, `verify`, `follow-up`, `decide`, `context` (`show`, `export-chain`, `verify-chain`, `plan-waves`, `verify-dag`, `preflight`) |
| Grading & code map | `grade`, `features` (incl. `graph`, `plan-waves`, `verify`), `prov` |
| Nodes & storage | `node` (incl. `enroll-token`, `release`, `drain`, `revoke`), `remote-agent` (`enqueue`, `status`, `recover`), `storage` (incl. `disks`, `reconcile`, `gc`, `verify-bundle`), `gc` (`--host`, `--all`), `backup`, `store`, `source`, `scratch`, `commit-map`, `mask`, `mask-hook` |

Node releases: `spawn node release <tag>` / `spawn node release off` stages and controls one-at-a-time fleet auto-upgrade offers over the heartbeat protocol (`#464`); `scripts/fleet-build-manifest.sh` stages a `spawn-node` (or full Spawn) build and writes its checksummed `release.manifest`; `scripts/fleet-sync-node.sh --manifest <file|url>` pulls it onto a node, verifies checksums, swaps binaries, restarts units and rolls back on a failed health check. `spawn node list` shows each node's reported version and build SHA (`--json`: `node_version`, `build_sha`).

## Development

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace            # PostgreSQL tests need SPAWN_TEST_DATABASE_URL
spawn features check --purity enforce --deps enforce
python3 -I scripts/check-docs.py  # Docs links, anchors, EN/ZH parity, checksums, registry
python3 -I scripts/check-code-health.py --enforce
python3 -I evals/verify-bench/verify_chain.py
```

The landing gate runs every check on one tree: `scripts/rsi/gate.sh $PWD/.git HEAD HEAD $PWD/rsi/scenarios` (build, clippy, tests, `scripts/e2e.sh`, black-box scenarios, web build), and incremental PR checks run via `spawn-gate verify --manifest gate.toml --profile ab-pr --git-base origin/main`.

## Documentation

[`docs/SPAWN-MANUAL.tree.md`](./docs/SPAWN-MANUAL.tree.md) is the **sole design authority (SSOT)** for `thinkseek/spawn`, accompanied by 5 orthogonal contract sheets enforced by `scripts/check-docs.py` (see [`AGENTS.md`](./AGENTS.md) for coding-agent workflow rules).

| Document | Content |
| --- | --- |
| [docs/SPAWN-MANUAL.tree.md](./docs/SPAWN-MANUAL.tree.md) | **Sole Design Manual (SSOT)**: canonical domain ADTs, thin control plane & isomorphic nodes, per-node guardians, L0–L4 event log views, Web UI Two-Screen constitution, legacy tombstones, and 12-crate boundaries |
| [evals/verify-bench/REPORT.md](./evals/verify-bench/REPORT.md) | **Chained Verification Empirical Report**: 4-link SHA-256 traceable dataset (`302` prod PG runs, `68` 4-model trials, `12`-mutant Negative Verify calibration, `24` 5-stage API Gateway trials) |
| [evals/runtime-stress/README.md](./evals/runtime-stress/README.md) | Zero-mock end-to-end runtime stress suite (`S1–S6`) against live `spawn`, `spawn-hc`, PG16, and D6 workspaces |
| [docs/api.md](./docs/api.md) | Control-plane interface contract: every HTTP route (`37` GET + `15` POST + out-of-table endpoints), local UDS IPC (`core.sock`, `spawn-ipc-v1`) static Route → PG Role → Pool matrix, and CLI twins |
| [docs/node-protocol-v1.md](./docs/node-protocol-v1.md) | `spawn-node` v1 signed wire protocol, `GuardianBeat`, `spawn-node-bridge.v1` terminal bridge (`guardian.ensure`), remote `JobKind::Agent` (AR-5B/5C), and `spawn-e2e-v2` / PKCS#8 Ed25519 matrix |
| [docs/storage.md](./docs/storage.md) | Unified storage contract: Pure-D6 content-addressed code manager, D6 CAS binary/Merkle/FastCDC v1 format & bounded L1 `tmpfs` (`#d6-cas-v1`), disk guards, 3-layer Auto-GC (`spawn gc`), encrypted R2 backups, and `fm-cas/v1` recoverable keys |
| [docs/feature-map.md](./docs/feature-map.md) | FeatureMap 4-state evidence ladder, Mind Map graph engine, coverage/wild-file boundary, and `spawn prov` universal file provenance |
| [docs/ops.md](./docs/ops.md) | Operations contract: engine configuration (`claude`/`agy`/`codex`/`gemini`), model pinning, connection pools, SIGHUP-reloadable limits, Bridge sharding, hot/cold upgrade boundaries, Expand-Contract compatibility, and smooth self-upgrade/rollback runbook |
| [deploy/systemd/README.md](./deploy/systemd/README.md) | User systemd units, socket activation, Keep credential migration, drain/reload, and deploys |
| [deploy/backup/README.md](./deploy/backup/README.md) | Off-host PostgreSQL dumps, encrypted bundles, Cloudflare R2 object lock, and restore drills |

## License

Apache-2.0
