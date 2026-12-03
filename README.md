# Spawn

English · [简体中文](./README.zh-CN.md)

Spawn runs coding agents in isolated workspaces and records everything they do in one PostgreSQL event log. The engine registry ships three registered drivers: `claude` (Claude Code, the default), `agy` (the Antigravity CLI) and `codex` (the OpenAI Codex CLI — `crates/spawn-core/src/driver_codex.rs`; `command.rs` accepts `agy`/`codex`, and `driver.rs` registers all three). The shipped default enabled engines are `claude` and `agy`, i.e. `SPAWN_ENGINES=claude,agy`; `codex` is a registered alternative that is selectable via `SPAWN_ENGINES` (for example `SPAWN_ENGINES=claude,agy,codex`). The log is the only state: every process rebuilds its view from it, so a crash loses nothing.

## The Spawn ecosystem

| Repository | Role |
| --- | --- |
| [`thinkseek/spawn`](https://github.com/thinkseek/spawn) (this repo) | Rust core: the `spawn` CLI, event log, Bridge/Observer, missions, landing gate, dashboard and HTTP API |
| [`thinkseek/spawn-node`](https://github.com/thinkseek/spawn-node) | Go `spawn-node`: worker-node daemon plus the database-free edge, node-gateway and outbound fronts that talk to `spawn serve --ipc` over a local socket |
| [`thinkseek/spawn-android`](https://github.com/thinkseek/spawn-android) | Android client for the dashboard API: briefing, feature map, nodes, read-only agent views |
| [`thinkseek/spawn-gate`](https://github.com/thinkseek/spawn-gate) [`v0.1.0`](https://github.com/thinkseek/spawn-gate/releases/tag/v0.1.0) | Standalone gate and static-analysis tools: `spawn-gate` and `spawn-check`, built as static musl binaries for Linux x86_64 and aarch64 from commit `46fd90466cc9c50ba9d4f02e169d48f1237c7f7c` |
| [`thinkseek/spawn-dsl`](https://github.com/thinkseek/spawn-dsl) [`v0.1.1`](https://github.com/thinkseek/spawn-dsl/releases/tag/v0.1.1) | Standalone DSL release with static musl binaries for Linux x86_64 and aarch64 |

The standalone repositories have no path/git Cargo dependency or submodule edge into this workspace. `scripts/rsi/gate-fetch.sh spawn-gate` (or `spawn-check`) resolves the host binary against [`deploy/gate/pin-manifest.json`](./deploy/gate/pin-manifest.json): exact byte size and SHA-256 are mandatory, verified cache entries work offline, and downloads are installed atomically as non-symlink `0755` files.

## How it works

- A caller queues a command (`start`, `input`, `resume`, `stop`) in PostgreSQL.
- The **Bridge** (`spawn tick` / `spawn loop`) claims it, prepares the agent's workspace and starts the engine in a Herdr terminal (embedded `herdr-core` via the sibling `spawn-hc` binary).
- Transcripts, terminal screens and exit status become typed events. The engine's terminal holds no database login.
- The **Observer** judges each session (ready, working, blocked, failed) and writes the judgement back as an event.
- Above that, **missions** split work into tasks for workers; `spawn integrate` lands accepted work through one gate.
- A **shared context plane** (`spawn_core::coord`) gives workers what they need without long prompts: a task's contract, the supervisor's and owner's decisions and each worker's sealed handoff are content-addressed records in the log, copied into D6's `context` namespace. When main or a sibling task moves under an open task, Spawn judges the drift then, not at the task's gate.

## Core capabilities

| Area | What Spawn provides |
| --- | --- |
| Engines | `claude` (default) and `agy`, enabled with `SPAWN_ENGINES=claude,agy` (the shipped default quickstart); `codex` is a third registered engine (`crates/spawn-core/src/driver_codex.rs`) and can be selected by naming it in `SPAWN_ENGINES`; a start action or `spawn task assign --engine` picks one |
| Sandbox | Engines without their own deny rules (agy) run only inside a `bwrap` filesystem view (`SPAWN_ENGINE_VIEW=required`, the default); `SPAWN_CLAUDE_SANDBOX=1` puts Claude Code in it too |
| Workspaces | Pure-Rust `d6` (`D6Workspace`: CAS Merkle trees, PG `RefLedger`, optional bounded `tmpfs` L1; see [Storage](#storage-backends)) |
| Missions & landing | Supervisor plans and assigns tasks; `spawn integrate` judges each candidate with `scripts/rsi/gate.sh` and lands it with a compare-and-swap push |
| Context plane | `spawn task assign --contract-file` / `spawn task contract` give a task a contract (goal, base, leases, invariants, acceptance); the worker gets it as `.spawn/context/` files and a short stub prompt, and hands off through `.spawn/handoff.json`, which Spawn seals and records. `spawn decide` records a decision; `spawn context show <digest>` prints any record. When the supervisor's Claude session compacts (`session.compacted`), the dispatcher types the coordinator view in again |
| Task grading | Three tiers (`l1`/`l2`/`l3`): tasks route to the cheapest preset graded for their difficulty and step up on repeated rework ([docs/agent-grading.md](./docs/agent-grading.md)) |
| Feature map | `spawn features` keeps `docs/feature-map/registry.json` in sync with the code; `check --deps enforce` checks declared feature dependencies against a Rust/TypeScript/Python/Go code graph |
| Nodes | `spawn node enroll-token` lets a Go `spawn-node` v1 worker join (outbound only, no ssh); `spawn node` also lists, drains and revokes nodes. `SPAWN_GATE_REMOTE=node` sends gates to a node and, when no node gives a believable verdict, judges on this host; `node-required` refuses that fallback. Remote agent jobs are a contract only so far ([docs/ar-5b-remote-agent-contract.md](./docs/ar-5b-remote-agent-contract.md)) |
| Dashboard & API | `spawn serve`: web UI (Chinese and English, served as a PWA) plus HTTP API ([docs/api.md](./docs/api.md)); `--ipc` serves the same API over a `0600` Unix socket for `spawn-node front` |
| Web UI | Fleet, Missions (objectives and gate results), Agents (live terminals), Features; Cost, Hardware (node CPU, memory and token telemetry, `/api/hardware`); Scorecard and Grading under Diagnostics; Sessions |
| Access | Off loopback a bearer token (`SPAWN_SERVE_TOKEN`); `spawn serve viewer-token` mints a short-lived read-only token; `spawn serve device-token` or the page mints a persistent, revocable per-device cookie (`/api/auth/*`) |

## Requirements

| Tool | Version | Used for |
| --- | --- | --- |
| Rust | 1.95 | Build (`rust-toolchain.toml`) |
| PostgreSQL | 16+ | Event log, command queue, views |
| git | 2.43+ (checked at start) | Merges of main, landings, mission sources |
| Claude Code | current | Default engine |
| `agy`, `bwrap` | optional | Second engine and its sandbox |

## Install

```bash
cargo install --path crates/spawn-cli   # spawn
cargo install --path crates/spawn-hc    # spawn-hc, installed beside spawn
```

## Quick start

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

In production run the long-lived processes instead of `tick`: `spawn loop` (Bridge, Observer, dispatcher; `SPAWN_SUPERVISOR=1` adds the supervisor), `spawn integrate` (gate and landing) and `spawn serve`. Matching user units live in [`deploy/systemd/`](./deploy/systemd/). With their opt-in `.socket` units, `spawn-serve`, `spawn-core` (`serve --ipc`) and `spawn-node-gateway` keep their port across restarts, drain on SIGTERM, and reload some limits in place on `systemctl --user reload` ([deploy/systemd/README.md](./deploy/systemd/README.md), "Socket activation, drain and reload").

## Configuration

Configuration is environment first. A `spawn.toml` can supply the same settings: `spawn config init --data-dir <dir>` writes one, `spawn config check` validates it, and `spawn --config spawn.toml <command>` (or `SPAWN_CONFIG`) applies it. Secrets in it must be `{ from_env = "..." }` or `{ from_file = "..." }`. `spawn doctor` probes the host (kernel, git, herdr, bwrap, …) and the configuration.

| Variable | Default | Meaning |
| --- | --- | --- |
| `SPAWN_DATABASE_URL` | required | PostgreSQL connection string |
| `SPAWN_GIT_REPO` | required | Bare repository for agents no mission owns |
| `SPAWN_WORKSPACE_ROOT` | required | Root for workspaces (`--root` overrides) |
| `SPAWN_ENGINES` | `claude` | Default enabled engines: `claude`, `agy`; registered drivers also include `codex` (`crates/spawn-core/src/driver_codex.rs`) |
| `SPAWN_AGY_MODEL` | unset | Model for agy; a start of agy is refused without it |
| `SPAWN_ENGINE_VIEW` | `required` | Sandbox policy: `required`, `container` or `off` |
| `SPAWN_WORKSPACE_BACKEND` | `d6` | `d6` (or unset/empty) only; retired values (`git`, `auto`, `cow`, `overlay`, `d6-shadow`) fail closed |
| `SPAWN_HERDR_MODE` | `core` | `core` only (embedded sibling `spawn-hc`; `legacy` retired) |
| `SPAWN_JUDGE_URL` | unset | Optional judge service; without it the rules judge alone |
| `SPAWN_SERVE_ADDRESS` | `127.0.0.1:8787` | `spawn serve` bind address |
| `SPAWN_SERVE_TOKEN` | unset | Bearer token; required off loopback |

`SPAWN_TERMINAL_BACKEND` accepts only `herdr`; `tmux` is refused. A SIGHUP reload reads the file in `SPAWN_RELOAD_FILE` (set by each unit) again and changes only the limits [docs/config.md](./docs/config.md) lists ("Limits a SIGHUP reload changes in place"); any other change refuses the reload. Every other variable is documented where it is read: [docs/config.md](./docs/config.md), [docs/fleet-architecture.md](./docs/fleet-architecture.md), [docs/storage.md](./docs/storage.md), [docs/upgrading.md](./docs/upgrading.md).

## Storage backends

| Backend | What it is |
| --- | --- |
| `d6` (default, only backend) | Content-addressed store: SHA-256 objects, FastCDC chunking for large files, Merkle trees, refs in PostgreSQL + `.gc-fence`, optional bounded `tmpfs` layer (`SPAWN_D6_TMPFS_ROOT`), a `context` namespace for coordination records, and external Git border export ([docs/d6-cas-v1.md](./docs/d6-cas-v1.md)) |

A workspace root records `<root>/.spawn-workspace-backend` (`d6`) on first start; retired backend values/markers (`git`, `auto`, `cow`, `overlay`, `d6-shadow`) and unmarked legacy roots fail closed ([docs/upgrading.md](./docs/upgrading.md)). Opt-in: `SPAWN_SHARED_BUILD_CACHES=1` shares npm, pip, uv, Go, ccache, sccache and zig caches across workspaces.

`spawn loop` watches the free space of the workspace root, `TMPDIR`, the root disk and every data disk once a minute. `spawn storage disks [--json]` shows RAM (the L0 tier), each disk as root or data, and placement findings: a heavy path on the root disk while a data disk is much roomier, or an ephemeral path on disk while RAM sits idle. `spawn gc` cleans the database and old releases; `spawn gc --host` sweeps the host's scratch, RAM first (`--all`: both), dry-run unless `--apply` ([docs/storage.md](./docs/storage.md), "Disk room" and "Systemic Auto-GC").

## Commands

`spawn --help` lists every command; `spawn <command> --help` prints its verbs and flags without opening a store.

| Group | Commands |
| --- | --- |
| Setup & health | `init-db`, `config`, `doctor`, `auth`, `version` |
| Run the fleet | `tick`, `loop`, `integrate`, `serve [--ipc]` (and `serve viewer-token`, `serve device-token`); `run` is what the Bridge starts in a terminal |
| Talk to agents | `submit`, `say`, `ack`, `agent` (Herdr terminals: `ls`, `snapshot`, `events`, `send`, `keys`, `interrupt`, `wait`, `queue`) |
| Inspect | `status`, `fleet`, `tail`, `alerts`, `alert`, `scorecard` |
| Missions & context | `mission`, `task` (incl. `task commits`, `task diff`, `task land`, `task contract`), `resident`, `objective`, `verify`, `decide`, `context show` |
| Grading & code map | `grade`, `features`, `prov` |
| Nodes & storage | `node`, `storage` (incl. `storage disks`), `gc` (`--host`, `--all`), `backup`, `store`, `source`, `scratch`, `commit-map`, `mask`, `mask-hook` |

Node releases: `scripts/fleet-build-manifest.sh` stages a `spawn-node` (or full Spawn) build and writes its checksummed `release.manifest`; `scripts/fleet-sync-node.sh --manifest <file|url>` pulls it onto a node, verifies checksums, swaps binaries, restarts units and rolls back on a failed health check. `spawn node list` shows each node's reported version and build SHA (`--json`: `node_version`, `build_sha`).

## Development

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace            # PostgreSQL tests need SPAWN_TEST_DATABASE_URL
spawn features check --deps enforce
```

The landing gate runs every check on one tree: `scripts/rsi/gate.sh $PWD/.git HEAD HEAD $PWD/rsi/scenarios` (build, clippy, tests, `scripts/e2e.sh`, black-box scenarios, web build).

## Documentation

| Document | Content |
| --- | --- |
| [docs/architecture.md](./docs/architecture.md), [docs/design.md](./docs/design.md) | Architecture and design (Chinese) |
| [docs/fleet-architecture.md](./docs/fleet-architecture.md) | Observation, control, missions, landing, nodes, alerts |
| [docs/api.md](./docs/api.md) | Every HTTP route and its CLI twin |
| [docs/config.md](./docs/config.md) | Engine configuration (model pinning, default-isolated Claude Code directory `SPAWN_CLAUDE_CONFIG_DIR`), connection pools, limits a SIGHUP reload changes, Bridge throughput |
| [docs/storage.md](./docs/storage.md), [docs/d6-cas-v1.md](./docs/d6-cas-v1.md) | Storage, workspace backends, CAS format |
| [docs/agent-grading.md](./docs/agent-grading.md) | Task grading and routing |
| [docs/feature-map.md](./docs/feature-map.md), [docs/provenance.md](./docs/provenance.md) | Feature registry and dependency checks; file provenance (`spawn prov`) |
| [docs/node-protocol-v1.md](./docs/node-protocol-v1.md), [docs/spawn-ipc-v1.md](./docs/spawn-ipc-v1.md) | `spawn-node` wire protocol and local IPC contract |
| [docs/ar-5b-remote-agent-contract.md](./docs/ar-5b-remote-agent-contract.md) | Remote agent jobs and `RemoteRequired` gates: the stage-1 contract |
| [deploy/systemd/README.md](./deploy/systemd/README.md) | User units, socket activation, drain and reload, deploys |
| [docs/rsi.md](./docs/rsi.md), [docs/upgrading.md](./docs/upgrading.md), [docs/glossary.md](./docs/glossary.md) | Self-improvement loop (Chinese), upgrades, shared vocabulary |

## Documentation map

The table above indexes the core contracts. This map adds the specialized public guides for the web console and view layer, storage and benchmarks, observe3 presence, the encrypted end-to-end channel and the feature map. Every link is relative.

| Document | Content |
| --- | --- |
| [docs/ui-blueprint.md](./docs/ui-blueprint.md) | Web console blueprint: information architecture, the four layers every UI change is checked against, and the eight headless-Chromium browser journeys (`J-UI-01`–`J-UI-08`) |
| [docs/view-architecture.md](./docs/view-architecture.md) | View-layer read-model design (written in Chinese): the L0–L4 layers, granularity, primary keys, sort keys and freshness of the SQL read views |
| [docs/storage-benchmark.md](./docs/storage-benchmark.md) | Storage benchmark: end-to-end checkpoint/CAS host-adapter exercises plus the large real-agent fleet golden benchmark |
| [docs/recoverable-storage-keys.md](./docs/recoverable-storage-keys.md) | `fm-cas/v1` specification for recoverable content-addressed storage and deterministic keys, exposed through `spawn backup cas` |
| [docs/always-on-benchmark.md](./docs/always-on-benchmark.md) | Always-On production benchmark suite and go/no-go scorecard under a constrained 1 CPU / 1 GiB / PostgreSQL 16 envelope |
| [docs/observe3-agent-presence.md](./docs/observe3-agent-presence.md) | observe3 agent-presence exporter: a sanitized fleet-presence document built from the local page service for the read-only viewer |
| [docs/observe3-presence-upload.md](./docs/observe3-presence-upload.md) | observe3 presence upload: outbound-only HTTPS delivery of the presence document, off by default with strict configuration and token gates |
| [docs/spawn-e2e-v2.md](./docs/spawn-e2e-v2.md) | `spawn-e2e-v2` end-to-end encrypted browser/node channel and the PKCS#8 Ed25519 key-format matrix (Phase 0 frozen contract) |
| [docs/feature-map-mindmap.md](./docs/feature-map-mindmap.md) | Feature Map mind map: the interactive capability graph, its pure graph/layout engine and the React canvas seams |

## License

Apache-2.0
