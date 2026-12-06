<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="./docs/assets/spawn-banner-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="./docs/assets/spawn-banner-light.png">
    <img alt="Spawn" src="./docs/assets/spawn-banner-dark.png" width="760">
  </picture>
</p>

<div align="center">

Autonomous coding agents in isolated workspaces, backed by one crash-safe PostgreSQL event log.

English · [简体中文](./README.zh-CN.md) · [Architecture](./docs/architecture.md) · [API](./docs/api.md) · [Config](./docs/config.md) · [Quick start](#quick-start)

</div>

Spawn runs coding agents inside isolated D6 workspaces and records every transcript, terminal screen, decision, and landing in one PostgreSQL event log. Because the log is the sole source of truth, any control-plane process can crash and rebuild its view without losing state. Three engine drivers ship built in — `claude` (default, enabled alone when `SPAWN_ENGINES` is unset), `agy` (Antigravity CLI), and `codex` (OpenAI Codex CLI) — selectable via `SPAWN_ENGINES`.

## The Spawn ecosystem

| Repository | Role |
| --- | --- |
| [`thinkseek/spawn`](https://github.com/thinkseek/spawn) (this repo) | Rust core: the `spawn` CLI, event log, Bridge/Observer, missions, landing gate, dashboard, and HTTP API |
| [`thinkseek/spawn-node`](https://github.com/thinkseek/spawn-node) | Go `spawn-node`: worker-node daemon plus the database-free edge, node-gateway, and outbound fronts talking to `spawn serve --ipc` over a local socket |
| [`thinkseek/spawn-android`](https://github.com/thinkseek/spawn-android) | Android client for the dashboard API: briefing, feature map, nodes, and read-only agent views |
| [`thinkseek/spawn-gate`](https://github.com/thinkseek/spawn-gate) [`v0.1.0`](https://github.com/thinkseek/spawn-gate/releases/tag/v0.1.0) | Standalone gate and static-analysis tools: `spawn-gate` and `spawn-check`, built as static musl binaries for Linux x86_64 and aarch64 from commit `46fd90466cc9c50ba9d4f02e169d48f1237c7f7c` |
| [`thinkseek/spawn-dsl`](https://github.com/thinkseek/spawn-dsl) [`v0.1.1`](https://github.com/thinkseek/spawn-dsl/releases/tag/v0.1.1) | Standalone DSL release with static musl binaries for Linux x86_64 and aarch64 |

The standalone repositories have no path/git Cargo dependency or submodule edge into this workspace. `scripts/rsi/gate-fetch.sh spawn-gate` (or `spawn-check`) resolves the host binary against [`deploy/gate/pin-manifest.json`](./deploy/gate/pin-manifest.json): exact byte size and SHA-256 are mandatory, verified cache entries work offline, and downloads are installed atomically as non-symlink `0755` files.

## How it works

![Spawn architecture overview](./docs/assets/spawn-architecture.png)

- **Command queue:** A caller queues a typed command (`start`, `input`, `resume`, `stop`) in PostgreSQL.
- **Bridge & terminal isolation:** The Bridge (`spawn tick` / `spawn loop`) claims work, materializes the D6 workspace, and launches engines in an embedded Herdr terminal (`spawn-hc` / `herdr-core`) that holds zero database credentials.
- **Typed event log & Observer:** Transcripts, terminal screens, and exits become typed events; the **Observer** classifies each session (`ready`, `working`, `blocked`, `failed`) and writes its judgement back to the log.
- **Missions & single landing gate:** Missions decompose objectives for workers, and `spawn integrate` judges every accepted candidate through one gate before pushing.
- **Shared context plane:** `spawn_core::coord` stores task contracts, owner/supervisor decisions, and sealed worker handoffs as content-addressed records inside D6's `context` namespace and remote Git-backed context packs.
- **Verifiable chains, DAG plans & drift checks:** `spawn_core::coord::{chain, dag}` (`spawn context export-chain|verify-chain|plan-waves|verify-dag`) validates causal acceptance chains and wave plans, mirror-backed backlogs and FeatureMaps read straight from a mission source's `main` mirror, and `main` or sibling drift is caught immediately rather than at the gate.

## Core capabilities

| Area | What Spawn provides |
| --- | --- |
| Engines | `claude` (`DEFAULT`, enabled alone when `SPAWN_ENGINES` is unset); `agy` and `codex` (`crates/spawn-core/src/driver_codex.rs`) are registered in `crates/spawn-core/src/driver.rs` (`command.rs` accepts all three) and enabled via `SPAWN_ENGINES` |
| Sandbox | `agy` runs only inside a `bwrap` filesystem view (`SPAWN_ENGINE_VIEW=required`); `SPAWN_CLAUDE_SANDBOX=1` isolates Claude Code the same way |
| Workspaces | Pure-Rust `d6` (`D6Workspace`: CAS Merkle trees, PG `RefLedger`, optional bounded `tmpfs` L1; see [Storage](#storage-backends)) |
| Missions & landing | `spawn project up` provisions resident + gated objective missions per FeatureMap domain (`local\|remote` placement); `spawn follow-up` schedules Wake-on-Record reminders; `spawn integrate` runs `scripts/rsi/gate.sh`, stall watchdogs, `main_red` repair tracking, and gate-abort backoff with bounded auto-resume before compare-and-swap push |
| Context plane | Contracts (`spawn task assign --contract-file` / `spawn task contract`) arrive under `.spawn/context/`, externalized `> 6144` B remote briefs ride in the ContextPack (`brief.md`) keeping grants `<= 8 KiB`, and `.spawn/handoff.json` seals results with Phase 2A Git-backed packs and portable resident memory; `spawn decide` and `spawn context` inspect and verify chains/DAGs, and `session.compacted` re-injects coordinator views |
| Task grading | Three difficulty tiers (`l1`/`l2`/`l3`) route tasks to the cheapest graded preset and escalate on repeated rework ([docs/agent-grading.md](./docs/agent-grading.md)) |
| Feature map | `spawn features` syncs `docs/feature-map/registry.json` and checks Rust/TypeScript/Python/Go dependencies (`check --deps enforce`); `implemented` derives from `main` history, mirror-backed missions read `main`, and `/api/features` adds `iteration` tags (`iterating`/`stable`/`pending`) |
| Nodes | Outbound-only Go `spawn-node` v1 workers join via `spawn node enroll-token`, support drain/revoke/one-at-a-time auto-upgrade (`spawn node release`), and run remote gates (`SPAWN_GATE_REMOTE=node` or fail-closed `node-required`) plus live remote agents (`spawn task remote`, `spawn remote-agent`, D6 CAS sync, drain-refund & auto-undegrade recovery, terminal bridge; [docs/ar-5b-remote-agent-contract.md](./docs/ar-5b-remote-agent-contract.md)) |
| Dashboard & API | `spawn serve` serves the bilingual PWA and HTTP API ([docs/api.md](./docs/api.md)); `--ipc` exposes the same API over a `0600` Unix socket for `spawn-node front` |
| Web UI | Cockpit Overview (`/api/home`, link telemetry, instant cache, honest supervisor attention, semantic names), Missions, Agents (live `@xterm` attach with native ttyd-style input/IME/resize + quick-key bar for operators on controllable local & remote terminals, fail-closed observe mode for viewers, mobile Fit/1:1 scaling), `#/terminal/<addr>`, Features (Mind Map, Dependencies, States, Coverage), Cost, Hardware (`/api/hardware`), Diagnostics, and Sessions |
| Access | Off-loopback requires `SPAWN_SERVE_TOKEN`; `spawn serve viewer-token` mints short-lived read-only tokens; `spawn serve device-token` or the console binds revocable persistent device cookies (`/api/auth/*`) |

## Requirements

| Tool | Version | Used for |
| --- | --- | --- |
| Rust | 1.95 | Build (`rust-toolchain.toml`) |
| PostgreSQL | 16+ | Event log, command queue, views |
| git | 2.43+ (checked at start) | Merges of main, landings, mission sources |
| Claude Code | current | Default engine |
| `agy`, `codex`, `bwrap` | optional | Alternative engines and sandbox view |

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
| `SPAWN_ENGINES` | `claude` | Enabled engines (comma-separated); registered drivers are `claude` (default), `agy`, and `codex` (`crates/spawn-core/src/driver_codex.rs`) |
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
| Missions & context | `mission`, `task` (incl. `commits`, `diff`, `land`, `contract`, `remote`), `resident`, `project` (`project up`), `objective`, `verify`, `follow-up`, `decide`, `context` (`show`, `export-chain`, `verify-chain`, `plan-waves`, `verify-dag`, `preflight`) |
| Grading & code map | `grade`, `features` (incl. `graph`, `plan-waves`), `prov` |
| Nodes & storage | `node` (incl. `enroll-token`, `release`, `drain`, `revoke`), `remote-agent` (`enqueue`, `status`, `recover`), `storage` (incl. `disks`, `reconcile`, `gc`, `verify-bundle`), `gc` (`--host`, `--all`), `backup`, `store`, `source`, `scratch`, `commit-map`, `mask`, `mask-hook` |

Node releases: `spawn node release <tag>` / `spawn node release off` stages and controls one-at-a-time fleet auto-upgrade offers over the heartbeat protocol (`#464`); `scripts/fleet-build-manifest.sh` stages a `spawn-node` (or full Spawn) build and writes its checksummed `release.manifest`; `scripts/fleet-sync-node.sh --manifest <file|url>` pulls it onto a node, verifies checksums, swaps binaries, restarts units and rolls back on a failed health check. `spawn node list` shows each node's reported version and build SHA (`--json`: `node_version`, `build_sha`).

## Development

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace            # PostgreSQL tests need SPAWN_TEST_DATABASE_URL
spawn features check --deps enforce
python3 -I scripts/check-docs.py  # Docs links, anchors, EN/ZH parity, checksums, registry
```

The landing gate runs every check on one tree: `scripts/rsi/gate.sh $PWD/.git HEAD HEAD $PWD/rsi/scenarios` (build, clippy, tests, `scripts/e2e.sh`, black-box scenarios, web build); [`scripts/rsi/layer2-e2e/`](./scripts/rsi/layer2-e2e/README.md) runs the Layer-2 end-to-end acceptance harness.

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
| [docs/ar-5b-remote-agent-contract.md](./docs/ar-5b-remote-agent-contract.md) | Remote `JobKind::Agent` contract (`AR-5B` stage 1 contract + `AR-5C` / Phase 2A / Phase 3A live delivery status) |
| [deploy/systemd/README.md](./deploy/systemd/README.md) | User units, socket activation, drain and reload, deploys |
| [docs/rsi.md](./docs/rsi.md), [docs/upgrading.md](./docs/upgrading.md), [docs/glossary.md](./docs/glossary.md) | Self-improvement loop (Chinese), upgrades, shared vocabulary |

## Documentation map

The table above indexes the core contracts. This map adds the specialized public guides for the web console and view layer, storage and benchmarks, observe3 presence, the encrypted end-to-end channel and the feature map. Every link is relative.

| Document | Content |
| --- | --- |
| [docs/ui-blueprint.md](./docs/ui-blueprint.md) | Web console blueprint: information architecture, the four layers every UI change is checked against, and the nine headless-Chromium browser journeys (`J-UI-01`–`J-UI-09`) |
| [docs/view-architecture.md](./docs/view-architecture.md) | View-layer read-model design (written in Chinese): the L0–L4 layers, granularity, primary keys, sort keys and freshness of the SQL read views |
| [docs/storage-benchmark.md](./docs/storage-benchmark.md) | Storage benchmark: end-to-end checkpoint/CAS host-adapter exercises plus the large real-agent fleet golden benchmark |
| [docs/recoverable-storage-keys.md](./docs/recoverable-storage-keys.md) | `fm-cas/v1` specification for recoverable content-addressed storage and deterministic keys, exposed through `spawn backup cas` |
| [docs/always-on-benchmark.md](./docs/always-on-benchmark.md) | Always-On production benchmark suite and go/no-go scorecard under a constrained 1 CPU / 1 GiB / PostgreSQL 16 envelope |
| [docs/observe3-agent-presence.md](./docs/observe3-agent-presence.md) | observe3 agent-presence exporter: a sanitized fleet-presence document built from the local page service for the read-only viewer |
| [docs/observe3-presence-upload.md](./docs/observe3-presence-upload.md) | observe3 presence upload: outbound-only HTTPS delivery of the presence document, off by default with strict configuration and token gates |
| [docs/spawn-e2e-v2.md](./docs/spawn-e2e-v2.md) | `spawn-e2e-v2` end-to-end encrypted browser/node channel and the PKCS#8 Ed25519 key-format matrix (Phase 0 frozen contract) |
| [docs/feature-map-mindmap.md](./docs/feature-map-mindmap.md) | Feature Map mind map: the interactive capability graph, its pure graph/layout engine and the React canvas seams |
| [docs/feature-map/coverage-spec.md](./docs/feature-map/coverage-spec.md) | Feature registry coverage specification: wild-file accounting, sibling-registry parity and release-triple binding |
| [deploy/backup/README.md](./deploy/backup/README.md) | Off-host PostgreSQL backups, encrypted bundles, Cloudflare R2 object lock and restore drills |
| [scripts/rsi/layer2-e2e/README.md](./scripts/rsi/layer2-e2e/README.md) | Layer-2 end-to-end acceptance harness, telemetry contract and five-gate verdict semantics |

## License

Apache-2.0
