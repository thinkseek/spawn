# Storage: one place, by kind of object

Everything Spawn knows lives in the store that fits its shape: durable across crashes, branchable per agent, checkpointed per tool call, and mergeable cleanly.
Large files over the workspace cap stay out of checkpoints to avoid git-style bloat.

## Kinds of object

| Kind | Examples | Branch / merge | Store | Built |
| --- | --- | --- | --- | --- |
| Facts | events, commands, missions, tasks, gate verdicts, landings | append-only single truth, folded | PostgreSQL (`spawn_events` + folds) | yes |
| Source text | code, docs, configs, scenarios, backlog | branch/agent; 3-way merge w/ `main` `.gitattributes` | Git mission source repo | yes |
| Workspace snapshots | full agent tree per tool call | immutable D6 Merkle snapshot + CAS ref; O(1) fork | `.d6/cas` + PG `spawn_refs` (`RefLedger`); exported via `GitBorderAdapter` | yes |
| Large / binary files | weights, datasets, images | chunked D6 CAS; border `100 MiB` | `.d6/cas` (`SPAWN_MAX_FILE_MB`, default `100`); border `spawn-pointer-v1` strictly `> 100 MiB` | yes |
| Streams | transcripts, engine output, gate logs | append-only | host-local `.transcripts` archive; gate logs in `task.gated` | yes, host-local |
| Derived caches | `target/`, `node_modules/`, kache, gate binaries | rebuildable | host-local (`spawn-gate/<ver>/`, verified size + SHA-256 vs `deploy/gate/pin-manifest.json`, `0755`) | yes |
| Secrets | `spawn.env`, test URLs, keys | none | never stored centrally | yes |

## Branching and merging

Workspaces are immutable D6 Merkle snapshots in `.d6/cas` tracked by PostgreSQL `RefLedger` (`spawn_refs` + `refs.journal`, see [D6 CAS format contract](#d6-cas-v1)),
excluding build output, `.spawn/`, engine runtime files, and files over the cap. External Git borders (`.sources/` mirrors, gate bundles, `main` landings) run
through `GitBorderAdapter` in `LC_ALL=C` (`spawn_host::git_command`, unsigned `--no-gpg-sign`; `test_git_command` isolates tests from user gitconfig; Herdr RPC
is JSON so never forced to `LC_ALL=C`).

- **Checkpoints & turn ends**: `D6Workspace` scans changed files using stat metadata and advances `spawn_refs` via `spawn_ref_cas`. Bridge checkpoints and
  appends `artifact.committed` *before* `turn.stopped`/`turn.failed` in the same tick (failed checkpoint holds back the turn-end line; unchanged turn reuses
  branch head).
- **Safe agent-file reads** (`spawn_host::agent_files`): descriptor-walked without symlinks, `O_NOFOLLOW | O_NONBLOCK`, regular-file verified, bounded reads
  (used for `.spawn/report.md`, `.spawn/deliveries/`, merge-marker checks).
- **Fork & publish**: `start {from}` forks O(1) from an agent head or snapshot/commit id (`execution.started` `fork: {from, commit}`). Branches live on one host
  and publish non-force as `spawn/<agent>` to host-local directory sources via a per-source background pusher (max 1 push/branch/5 s, backoff retries, flushed
  on drop; remote sources never receive agent branches).
- **Merging `main`**:
  - *At start/resume (unmounted)*: Bridge fetches `main` (at most every 30 s) and merges cleanly via `merkle_merge::merge_snapshots` (`main` `.gitattributes`
    rules) → `artifact.committed` (`base_merged`); conflicts leave branch untouched and record `merge.conflicted {files, marked: false}`.
  - *Into idle mounted workspace* (`merge_base_when` under branch lock, verified idle on latest fact): runs on integrator `conflict` verdict, dispatcher
    delivery into a live worker, and ephemeral task fork from predecessor work ([SPAWN-MANUAL.tree.md](./SPAWN-MANUAL.tree.md)). Content conflicts write
    markers and leave `main` pending in `<root>/.merge/<agent>` (`marked: true`; checkpoint after markers clear takes `main` as 2nd parent; no stacked merges).
    Non-text/rename/delete conflicts copy `main`'s version into `.spawn/main/` tracked in `<root>/.main-copies/<agent>` (restored across remounts until branch
    contains `main`, `marked: false`).
- **Work set aside** (`set_aside` / `set_aside_when`): before a resident starts a new task after a cancelled delivery, commits a new snapshot on top of branch
  head whose tree equals the task's starting checkpoint (no rewind; recorded `artifact.committed` `set_aside`, key `set-aside:<task>`). Oversized files
  colliding with start tree move to `.spawn/set-aside/<commit>/<path>` (`make_way_for_start`).
- **Branch race / stale workspace**: if CAS loses and two-tree update conflicts with local edits, workspace is marked `<root>/.stale/<agent>`: checkpoints
  publish to `wip/stale/<agent>` (`D6RefKind::Wip`) and return `WorkspaceStale`; Bridge ends the execution so next start mounts branch head cleanly.
- **Execution end & runner liveness**: kill terminal first (`TerminalHost::terminate`: `HANGUP_WAIT` 5 s → `SIGKILL` + `KILL_WAIT` 2 s → `end_stragglers` pidfd
  sweep of workspace-cwd processes, off-loop via `terminate_waits`), then final checkpoint, unmount, and `execution.ended`. Failed checkpoints retry 20x
  (`END_ATTEMPTS`) then record `execution.end_stalled` (retried every 30 s `END_RETRY_MS`; `discard` forces unmount). Runner liveness (`TerminalHost::runner`)
  checks Herdr server identity + live terminal + leader pid/start-time (`Runner::{Running,Gone,Untracked}`); untracked/gone settles as `lost` before acting
  (`Bridge::settle`).
- **Canonical workspace identity**: `spawn_host::canonical_root` resolves symlinks once at config time so mount, cwd, `.spawn/exit-<exec>`, and Claude
  transcript path agree (`WorkspaceStore::canonical` maps legacy symlinked ids).
- **Landing & first-parent history**: integrator fetches `refs/heads/spawn/<agent>` into `refs/spawn-integrate/<agent>` (must descend from latest
  `artifact.committed` and `task.reported.commit`, else waits 12 s and records `stale`). Reports collect only after `turn.stopped`/`turn.failed` when live,
  idle, and non-draft (`task.report_unfinished`). Every landing creates one unsigned non-FF merge commit `C` (1st parent `main`, 2nd parent judged head;
  `Spawn-{Task,Objective,Head}` trailers; `## What changed` body <= 3000 chars) pushed by CAS so `git log --first-parent main`, `git bisect --first-parent`, and
  `git revert -m 1` operate per task.

## Workspace backends

Only Pure-D6 (`SPAWN_WORKSPACE_BACKEND=d6` or unset) is supported (`D6Workspace` behind `LocalWorkspaceStore` / `WorkspaceStore` contract,
`WorkspaceBackend::parse_strict`). Any retired backend (`git`, `auto`, `cow`, `overlay`, `d6-shadow`) fails closed at startup.

| `SPAWN_WORKSPACE_BACKEND` | Backend | Implementation | Status |
| --- | --- | --- | --- |
| `d6` (unset/empty) | D6 ([#d6-cas-v1](#d6-cas-v1)) | `D6Workspace` (`.d6/cas`, optional bounded `tmpfs` L1, PG `RefLedger`, `GitBorderAdapter`) | Default & only supported backend |

- **One backend per root**: `<root>/.spawn-workspace-backend` pins `d6` alongside `<cas>/.gc-fence`. Legacy markers or unmarked `.cow/`, `.overlay/`,
  `.d6-shadow/`, or per-agent `.git` dirs fail closed; migrate via fresh root or two-step bridge in [`docs/ops.md`](./ops.md); recover with `spawn
  storage {reconcile,gc,verify-bundle}`.

### Three filesystem-isolation states (bwrap / container / direct)

Selected by `SPAWN_ENGINE_VIEW` in [`crates/spawn-cli/src/runtime.rs`](../crates/spawn-cli/src/runtime.rs) (unset/empty/invalid → `required`; built in
[`crates/spawn-host/src/engine_view/`](../crates/spawn-host/src/engine_view/mod.rs)). Uses Linux namespaces/bind mounts only (**no FUSE**); CAS is never exposed
writable to engines.

| State | `SPAWN_ENGINE_VIEW` | Boundary | Writable scope |
| --- | --- | --- | --- |
| **`bwrap` (default)** | `required` (unset) | `BwrapView`: `--ro-bind / / --unshare-pid` + masks | Workspace, engine home (`0700` `TMPDIR`), validated `SPAWN_ENGINE_VIEW_WRITABLE` mounts |
| **optional container** | `container` | Outer container (`ContainerView` only when nested `bwrap` blocked; fails closed on bare host) | Engine `0700` `TMPDIR`/runtime; outer mount plan (see below) |
| **controlled direct** | `off` | None (explicit owner opt-out for engines with own deny rules) | Invoking user's permissions (1 startup warning) |

- Reference container launcher: [`deploy/docker/run-inherit.sh`](../deploy/docker/run-inherit.sh), verified by
  [`deploy/test-docker-boundary.sh`](../deploy/test-docker-boundary.sh) and
  [`crates/spawn-host/src/engine_view/container.rs`](../crates/spawn-host/src/engine_view/container.rs).

- Workspace materialization uses [`clone_or_copy`](../crates/spawn-host/src/reflink.rs) (`FICLONE` reflink on same FS, byte copy across devices; never
  hard-linked into CAS; `O_NOFOLLOW` + exclusive creation).

### Shared host build caches (`SPAWN_SHARED_BUILD_CACHES`, PR #180)

Opt-in (`0|false|no|off`/unset by default; invalid values fail closed in [`crates/spawn-cli/src/runtime.rs`](../crates/spawn-cli/src/runtime.rs)).
`SPAWN_SHARED_BUILD_CACHES=1` uses `<root>/.caches`; `SPAWN_SHARED_BUILD_CACHE_DIR=<abs-dir>` selects a validated directory (rejects relative/`..`/system
dirs/`/run/keep*`/`$HOME`/symlinks).

- **Managed env vars** (caller overrides preserved): `ZIG_GLOBAL_CACHE_DIR` (`zig`), `CCACHE_DIR` (`ccache`), `UV_CACHE_DIR` (`uv`), `SCCACHE_DIR` (`sccache`),
  `PIP_CACHE_DIR` (`pip`), `NPM_CONFIG_CACHE` (`npm`), `GOMODCACHE` (`go-mod`), `GOCACHE` (`go-build`).
- **Sandbox & accounting**: mounted as writable `ExtraMount` in `BwrapView`/`ContainerView`; measured by
  [`build_cache_roots_for`](../crates/spawn-cli/src/storage_bytes.rs) in `host.storage_bytes`; inspected read-only by `spawn doctor [--json]`.

### Warm `target/` cache & trusted gate 3p seeding

- **Workspace `target/` cache** ([`crates/spawn-host/src/reflink.rs`](../crates/spawn-host/src/reflink.rs) `target_cache`, zero env switches):
  `<root>/.d6/target-cache/<sha256(Cargo.lock\0Cargo.toml)>` uses `cow-full` (same-dev reflink) or `ext4-3p-ro` (strips workspace crates/incremental,
  freezes 3rd-party `debug/{deps,build}` to `0444`/`0555`, keeps `.fingerprint/` writable); cross-dev workspaces copy only the stripped `3p-ro` subset
  on harvest. Seeding uses private, owner-writable copies or reflinks for all three directories.
- **Gate trusted 3p seeding** ([`scripts/rsi/gate.sh`](../scripts/rsi/gate.sh)): seeds `target/` only from read-only `SPAWN_GATE_TARGET_SEED`
  (non-symlink `.mode = 3p-ro`, keyed by `spawn-node` for baseline `Cargo.lock` + `Cargo.toml` + toolchain) or the baseline's harvested 3p subset.
  Harvest freezes only private copies of `deps/`. Cargo and nested Clippy each get writable copies of `deps/`, `build/` and `.fingerprint/` even on the same device. Symlinks fail closed and `Cargo.lock`/`Cargo.toml` drift builds
  cold; `$work/candidate` is never harvested. `rsi/scenarios/check-tests.sh` records per-target `wall_ms` and accepts deterministic LPT weights
  (`--weights <file>` / `SPAWN_CHECK_TESTS_WEIGHTS`, TSV `<pkg>\t<kind>\t<name>\t<ms>`), defaulting to round-robin.
- **Dev profile split** (`Cargo.toml` `[profile.dev]`): workspace crates build at `opt-level = 0` (about 40% faster dev/test builds) while
  `[profile.dev.package."*"]` keeps third-party crates at `opt-level = "s"` for the warm `target/` cache; the named `opt-level = 3` overrides
  (`sha2`, `hmac`, `postgres-protocol`, `spawn-kdf`, `syn`, `proc-macro2`, `spawn-codegraph`) still win.
- **Gate check-tests weights & times** ([`scripts/rsi/gate.sh`](../scripts/rsi/gate.sh)): a passing sharded run writes its targets' `wall_ms` (`>= 1`)
  to `SPAWN_CHECK_TESTS_WEIGHTS_OUT`, and the gate merges the valid rows into
  `<XDG_CACHE_HOME>/spawn/gate-times/<root-commit>/check-tests-weights.tsv` (scoped runs keep the targets they did not run; a red run writes
  nothing) and binds that file read-only into the next `check-tests.sh` as `SPAWN_CHECK_TESTS_WEIGHTS`. The same directory holds the last runs'
  scenario times; `SPAWN_GATE_TIMES_READ_DIR` names another one whose `<root-commit>/` entries seed a cache that lacks them (regular files only,
  never written). Scenario runs get `CARGO_BUILD_JOBS=$SPAWN_GATE_BUILD_JOBS`, and `check-tests.sh` gets `SPAWN_CHECK_TESTS_SHARDS`: forwarded
  when `1..8`, else `clamp((jobs + 2) / 4, 2, 6)`.

## Files over the cap

- **Capture cap**: `SPAWN_MAX_FILE_MB` (default `100` MiB, `max_file_bytes`). Regular files `> max_file_bytes` are skipped before hashing
  (`filter_oversized_collecting_meta`) and stay workspace-only (lost on unmount) unless already tracked on `main`/pending merge. Independently,
  `GitBorderAdapter` switches to `spawn-pointer-v1` strictly above fixed `spawn_cas::GIT_POINTER_THRESHOLD` (`100 MiB`).
- **Special files**: FIFOs, sockets, and devices fail checkpoints closed immediately (`D6StoreError::InvalidInput`, never opened).
- **Notices & legacy refusal**: skipped files persist in `<root>/.oversized/<agent>` and prepend once to the next typed prompt (`notices`/`notices_told`).
  Legacy `Spawn-Large` trailer branches fail mount closed (`FilesOutsideGit`).

## The engine's runtime files

`ENGINE_RUNTIME_FILES` (`spawn_host::workspace_rules`, 11 Claude Code paths at any depth: `.claude/scheduled_tasks.{lock,json}`,
`.claude/{routines/.state/,worktrees/,checkpoints/,mailbox/}`, `.claude/{agent-registry.json,agent-memory-local,first-run,assistant-daemon-state.json,settings.local.json}`)
are filtered in-process by `matches_engine_runtime` before `.gitignore` and verified fail-closed (`D6StoreError::IgnoredLeak`). Files already tracked on `main`
remain tracked; branch-only legacy copies drop at next checkpoint without conflicting on `main`. Other `.claude/` project files commit normally.

## 结构化会话与增量交接

- `spawn_session_turn_items` 按 `(session_id, turn_id, seq)` 去重，以 `(session_id, id)` 分页。网关经 `spawn_node_gw_runtime` 核验节点、boot 与有效作业租约，禁止直读表。
- `spawn_notification_mailbox` 持久化父任务、调用标识和子任务，记录 `subscribed → waiting → notified`。子任务结束时在同一事务内提交幂等唤醒指令。`LISTEN spawn_runtime` 仅传会话标识，实际文本走 `spawn_commands` 租约。重连时重新绑定库存并补发待处理指令。
- `spawn_remote_jobs.runtime_phase` 区分 starting、active、blocked、waiting 和 done。签发后须由结构化 inventory 绑定相同作业与租约代次才接管指令。保留作业租约与 scratch，节点在停驻后释放推理份额。调度按 heartbeat 报告的 free 计费。
- `.spawn/context/memory.json` 仅携带最新封存的 handoff 摘要、未解 blockers、changed_files 和可直接传给 `spawn_read_thread` 的 thread_ref。采用 4096 token 预算，以编码后每个 UTF-8 字节最多一个 byte-level BPE token 保守计费，含头部与转义。优先保留指针和 blocker，按字符、整条路径裁剪，`truncated` 标示省略。契约、bundle 与其引用记录继续按摘要完整校验。

## The transcript archive

Owned copy of Claude Code JSONL transcripts (`spawn_core::transcripts` / `spawn_host::transcripts`) immune to Claude's `cleanupPeriodDays` sweep:

- **Layout**: `<root>/.transcripts/<agent>/<native>.jsonl` (append-only, `fdatasync`; last 4 KiB checked before append — shrunk/rewritten files roll over to
  `<native>.<n>.jsonl`, never overwritten).
- **Progress & settling**: `<root>/.transcripts-progress/<agent>/<native>.json` (`ArchiveProgress`: `known_ms`, `behind_ms`) drives scorecard `settling: true`
  and `tokens_short` (`"window"` / `"previous"` / `null`, `tokens_from_ms`).
- **Restore & cost**: missing transcripts restore atomically on `resume` (missing with no archive fails resume instead of starting blank); startup archive
  thread backfills `spawn_cost_messages` (Claude, `agy`, and `codex` with `turn_context` model resolution) tracked in `spawn_cost_archive_files`
  ([SPAWN-MANUAL.tree.md](./SPAWN-MANUAL.tree.md)). Fleet-wide non-engine local session usage is collected by `spawn-node` via `POST /node/v1/usage` into `spawn_node_usage_buckets` (legacy `spawn_cost_session_messages` / `spawn_cost_session_files` tables are retained non-destructively with no active writer). Host-local archives are never auto-pruned.

## Disk room

- **Gate floor**: `< SPAWN_GATE_MIN_FREE_GB` (default `10` GiB) free in `TMPDIR` → `gate.sh` exits `5` (`no_room`, uncounted; backoff + 2 h escalation; scratch
  `$TMPDIR/spawn-gate.XXXXXX`).
- **Loop watch**: `spawn loop` polls workspace root & `TMPDIR` (`statvfs`) every minute against `SPAWN_DISK_WARN_GB` (`20` GiB) and `SPAWN_DISK_FLOOR_GB` (`2`
  GiB), proportionally capped on volumes `< 100 GiB` (`warn <= total/5` min 64 MiB; `floor <= total/10` min 16 MiB; recovery hysteresis `1 GiB` or `5%`). Emits
  `host.disk` (`low`/`recovered`, `reason: "unwatched"` if path changes).
- **Under floor**: holds new `start`/`resume` commands & resident revivals (`recover` classifies `disk_full`); running executions, inputs, stops, digests, and
  supervisor liveness continue.
- **Maintenance timer**: `spawn-maintenance.timer` (hourly `spawn ops maintenance`, [install](../deploy/systemd/README.md#disk-room);
  `--dry-run` / `SPAWN_MAINTENANCE_DRY_RUN=1`) reaps dead `spawn-gate.XXXXXX` dirs, rotates `spawn-*.dump` beyond newest 5, vacuums test catalogs, cleans stale workspace archives/idle workers, and bounds CAS
  `node-artifacts/{sha256,blake3}` (`SPAWN_NODE_ARTIFACTS` or `<SPAWN_RSI_DIR|~/.local/share/spawn-rsi>/node-artifacts`): removes non-protected blobs older than `SPAWN_MAINTENANCE_ARTIFACT_TTL_DAYS` (default `7`) and then
  oldest non-protected blobs until at most `SPAWN_MAINTENANCE_ARTIFACT_MAX_BYTES` (default `2` GiB = `2147483648`) remains. Protected digests come from PostgreSQL non-terminal tasks (`mission_tasks.state not in
  ('landed', 'cancelled')`, their jobs' `spec`/`requires`/`result`, task brief/report/gate_log digests, active remote jobs, active `node_release` assets, and `registry-manifest.json`); if protection refs cannot be
  loaded the sweep fails closed (skips). Symlinks are never followed, mtime is re-checked before pure-Rust `fs::remove_file`, and `raw-sessions/` (immutable `SRW1` archive) and other subtrees are never visited. Does
  not prune kache, `.sources`, or `.transcripts`. Directory size breakdown: `GET /api/storage/tree` (`?limit=` children per root, default 32); aggregate storage summary/runway canonical endpoint: `GET /api/fleet`
  (`health.storage`).

## Resource envelopes

- **Settings**: `SPAWN_ENVELOPE` (`systemd` default, `off`), `SPAWN_SLICE` (`spawn.slice`), slice limits `SPAWN_SLICE_MEMORY_HIGH` (`16G`), `SPAWN_SLICE_MEMORY_MAX` (`20G`), `SPAWN_SLICE_CPU_WEIGHT` (`50`), and per-execution / per-gate `MemoryHigh` (`10G`), `MemoryMax` (`12G`), `MemorySwapMax` (`4G`). Invalid or inconsistent bounds fail startup on both `spawn loop` and `spawn integrate`.
- **Scopes & recovery**: each execution runs in `<stem>-<execution_id>.scope` and each local gate runs in `<stem>-gate-<task_id>-<n>.scope` under `SPAWN_SLICE` with `OOMPolicy=stop`. Cgroup `memory.events` `oom_kill` or unit `Result=oom-kill` classifies execution OOM kills as `execution.interrupted` (`cause: "memory_limit"`, `path: "resume"`) and gate OOM kills as `task.gated` (`verdict: "host_fault"`, `evidence: "memory_limit"`, exponential backoff, never counted toward halt).
- **Admission**: new execution starts/resumes and local gates check slice `anon + shmem <= slice_max - envelope_max` first, then host `MemAvailable >= envelope_max`; waiting starts record `admission.waiting` once and `admission.admitted` with DB-clock `waited_ms` upon admission. Live cgroup stats and waiting agents appear in `spawn fleet` and `GET /api/fleet`.

<a id="systemic-auto-gc"></a>

### Systemic Auto-GC (`spawn gc` & `spawn-gc.timer`)

Reconciles transient runtime/release state safely without touching immutable ledgers or active upgrades (`#263`; dry-run by default, `--apply` executes):

1. **PostgreSQL sweep (`public.spawn_gc_sweep(p_policy)`, owner-only, `L0 -> L2 -> L3`)**:
   - Never synthesizes `execution.ended` (`Bridge::end()` owns that).
   - Step A: deletes stale `spawn_bridge_shards` lacking session advisory lock `1399957338`.
   - Step C: expires `spawn_agent_queue` `delivering` leases (`spawn_agent_queue_expire_leases`) → `failed` (`delivery_lease_expired`) + `agent.queue_updated`.
   - Step D: bounded (`max_row_deletes` default `10000`, `1..=100000`) pruning of terminal rows only: `spawn_agent_queue` (`14 d`) & `spawn_remote_jobs` (`30
     d`); audit/append-only tables untouched.
   - Step E: calls `spawn_node_sweep()` before L3 locks; records `host.gc` on apply.
2. **Host release & artifact GC (`crates/spawn-cli/src/gc/`, `spawn gc`)**:
   - Holds `flock` on `self-upgrade.lock` ONLY for metadata scan + atomic rename to `.gc-trash-*`, releasing before recursive delete (crashed trash `> 1 h`
     swept outside lock).
   - Retains `current`, `previous`, `upgrade-state.json` versions, newest `--keep-releases` (default `3`, min `2`) + `web-extracted/<tag>`, `pre-upgrade-*` (`<=
     14 d`); prunes legacy `web.prev`/`web.pre-symlink` (`> 7 d`).
   - Prunes orphan `node-artifacts/` & `node-results/` (`--artifact-retention-days` `7`, fails closed without DB, preserves `registry-manifest.json` and active
     jobs/digests).
3. **Opt-in host scratch sweep (`spawn gc --host` / `--all`; never run by timer)**:
   - L0 RAM (`--ram-root` `/dev/shm` tmpfs/ramfs verified, `--ram-ttl-minutes` `60`; biggest first under `< 10%` `MemAvailable`) before L1 disk (`--tmp-root`
     `TMPDIR`/`/tmp`, `--tmp-ttl-hours` `24`; `--worktree-root` Cargo `target*` with `CACHEDIR.TAG`, `--target-ttl-days` `7`).
   - Fail-closed skips: symlinks, foreign UID, D6 stores (`spawn-d6*`, `.d6`, `SPAWN_D6_TMPFS_ROOT`), configured Spawn roots, mount points, `*.jsonl`
     transcripts, unreadable entries, live locks/PIDs/`/proc` open files/Cargo/PG postmasters/Unix sockets, or within TTL. Unlinks via
     `openat`/`fstatat`/`unlinkat` (`O_NOFOLLOW`, `st_dev`/`st_uid` verified).
4. **Timer & cross-host safety**: `Bridge::end()` immediately closes `Runner::Gone` + unmounted foreign workspaces. `spawn-gc.timer` runs `spawn gc --apply
   --json` every 15 min (`Nice=19`, `IOSchedulingClass=idle`, `MemoryMax=128M`).

### What uses the disk

- **Hourly loop sample**: `host.storage {archive_bytes, archive_files, projects_bytes, projects_files, database_bytes, session_backup_bytes?}`
  (`spawn_events_host_storage`, `crates/spawn-cli/src/storage.rs`).
- **`/api/fleet` `health.storage`** (sizes cached 10 min; `free_bytes` live; [api.md](./api.md),
  [`crates/spawn-cli/src/storage.rs`](../crates/spawn-cli/src/storage.rs), [`crates/spawn-cli/src/serve/storage.rs`](../crates/spawn-cli/src/serve/storage.rs)):
  - `archive`, `projects` (with `before` >= 1 h ago), `workspaces`, `workspace_breakdown` (top 32 of `workspace_count`, capped at `200,000` entries, splitting
    `repo_bytes`/`git_bytes`/`build_cache_bytes`), `shared_build_cache`.
  - `database {name, bytes, schemas, log_bytes, tables[top 5]}` + `test_databases` (`SPAWN_TEST_DATABASE_URL`, `SPAWN_FLEET_TEST_DATABASE_URL`).
  - Growth & runway: `growth_bytes_per_day`, `growth_parts {archive, projects, database, session_backups}` (measured over oldest 7-day sample `>= 1 d` old;
    `session_backups` read from `SPAWN_SESSION_BACKUP_STATUS`), `growth_from_parts`, `growth_excluded`, `persistent_growth_bytes_per_day`, and `days_left`.
    Rendered on Home Storage card (`web/src/resources.ts`).

## Alerts

Control-stream alert lifecycle ([SPAWN-MANUAL.tree.md](./SPAWN-MANUAL.tree.md)): `alert.fired`, `alert.cleared`, and owner `alert.judged` (`spawn alert
judge <key>... right|false|stale|duplicate`: `right` keeps alert open; others clear it). Written owner-only via `spawn_alert_record` and folded into
`spawn_alerts` (PK `key`; refuses duplicate fires/clears); read identically by `spawn alerts --once|--follow` and `/api/alerts`.

## Not built

- Keeping files over `SPAWN_MAX_FILE_MB` past workspace unmount.
- Compressing transcripts & gate logs as R2 segments indexed in PostgreSQL.
- Versioning backlog, scenarios, and gate inside mission sources.
- Remote PostgreSQL access via Cloudflare Tunnel + Access.

## Where state lives

| State | Location | Rebuildable? |
| --- | --- | --- |
| Event log | Host-local PostgreSQL (`127.0.0.1`) | Source of truth |
| Backups | Encrypted `pg_dump` + bundles in R2 `spawn-store` (`hourly`/`daily`/`weekly`/`suspect`; [deploy/backup](../deploy/backup/README.md)) | Off-host copy; key off-host |
| Transcripts | `~/.claude/projects/...`, mirrored to `<root>/.transcripts/` + 14 d daily R2 bundle | From archive / bundles |
| Mission sources & work | Bare repos (`missions/*.git`) + D6 `.d6/cas` + PG `RefLedger`, published to local sources as `spawn/<agent>` | Local dir sources: yes; remote/scratch: no |
| Oversized files | Workspace-only above `SPAWN_MAX_FILE_MB` (100 MiB) | No |
| Mission config | `mission_missions` folded from `mission.configured` ([SPAWN-MANUAL.tree.md](./SPAWN-MANUAL.tree.md)) | Yes, from log |
| Backlog / scenarios / gate | Controller checkout paths | Host-local |
| Secrets | `spawn.env`, `~/.config/spawn/*` (`0600`) | Never stored centrally |

### What leaves the host

`spawn backup` (`crates/spawn-cli/src/backup.rs`) records via owner-only `spawn_backup_record`:
- `backup.dumped`: encrypted `pg_dump -Fc` (decrypt-verified SHA-256; fewer events or `< 50%` size → `postgres/suspect/`, exit 3).
- `backup.bundled`: encrypted tar of `manifest.json`, incremental/full git bundles of mission sources, and `SPAWN_BACKUP_TRANSCRIPT_DAYS` (`14` d) transcript
  deltas.
- `backup.verified`: restore drill into `SPAWN_BACKUP_DRILL_DATABASE_URL` verifying event counts/watermark + bundle integrity (exit 0 pass / 1 fail / 2 error).
- **R2 budget**: hard cap `SPAWN_BACKUP_R2_LIMIT_MB` (`10 GB`, exit 4 if hourly skipped) and alert threshold `SPAWN_BACKUP_R2_ALERT_MB`
  (`8 GB` → `backup_budget`), counted across backup prefixes (`postgres/`, `bundles/` under `SPAWN_BACKUP_PREFIX`) under `<root>/.backup.lock` so shared-bucket node artifacts (`artifacts/`) and raw session archives (`raw-sessions/`) cannot starve database backups. Credentials (`SPAWN_BACKUP_KEY_FILE`, `SPAWN_R2_ENV_FILE`) are `0600` files never passed on argv/logs.

## Where the one store runs

Host-local PostgreSQL + Cloudflare R2 backups (built); future cross-host PG access planned via Cloudflare Tunnel + Access (`cloudflared` on clients, no open
inbound port; alternatives: Tailscale/WireGuard or managed PG + R2).

## Core lines (objective 084)

`GET /api/core-lines` returns four steering lines (`{key, name, unit, value, range, state: in|out|no_range|not_collected}`), configured dynamically from
`SPAWN_CORE_LINES_FILE` (default `<root>/core-lines.json`, read per request):

| Line | North star | Guardrails |
| --- | --- | --- |
| `storage` | `storage.days_left` | `free_bytes`, `archive_growth`, `database_ratio`, `test_database_{bytes,schemas}`, `unowned_scratch_bytes`, `leaked_test_schemas` |
| `performance` | `performance.report_to_live` (7 d + `by_mission`) | `gate_time` (median), `decided_nothing` (`undecided_ms/total_ms`), `first_pass`, `usd_per_landing` (cached 1 min) |
| `observability` | `observability.needs_you_right` (7 d `right/judged`, min 5) | Optional `queue_file` (`## lead-mac <H:MM>` posts counted as `owner_decision`/`steering`) |
| `recoverability` | `recoverability.restores_passed` (7 d `record` / `*.service` drills) | `cloud_dump_age`, `cloud_bundle_age`, `nightly_{age,red}`, `session_backup_age`, `oldest_drill_age` |

- `storage.unowned_scratch_bytes` walks `scratch_roots` minus `scratch_exclude` read-only (`1M` entries / `5 s` cap, skips live `.spawn-owner`, active leases,
  `*.jsonl`, symlinks; lists top 20 `scratch.unowned`). `storage.leaked_test_schemas` counts unheld `spawn_test_<pid>_*` schemas `>= 24 h` old tracked in
  `test-schemas-seen.json` (reads `0600` loopback `test_database_url_files`, never live DB).
- `recoverability` unit drills run `systemctl show` (validated `*.service`, 3 s cap, cached 60 s).

### Trends (objective 090)

`spawn loop` records `host.core_lines {values}` on startup and every `SPAWN_CORE_LINES_SAMPLE_SECS` (`3600` s) on a dedicated read-only thread (5 min cap,
indexed by `spawn_events_host_core_lines`). `GET /api/core-lines` attaches a 7-day UTC `trend: [{day, value}]` per figure (informational only; no gate/deploy
reads it).

<a id="fm-cas-v1"></a>

## Recoverable Storage Keys (`fm-cas/v1`, `spawn backup cas`)

Additive content-addressed snapshot store in `crates/spawn-cli/src/backup/recoverable.rs` living under `<store_root>/fm-cas/v1/` (never alters legacy `postgres/`, `bundles/`, `transcripts/`, or `sessions/`).

- **Deterministic domain-separated SHA-256 keys** (binary kinds prepend `u64_be(len)` after NUL; zero random UUIDs):
  - `fm-cas/v1/blob/sha256/<hex>` (`"spawn.cas.v1.blob\0"`), `chunk` (`4 MiB` fixed chunks, `"spawn.cas.v1.chunk\0"`), `symlink` (`"spawn.cas.v1.symlink\0"`), `logical` (`"spawn.cas.v1.logical\0"` + canonical POSIX path), `fm-graph` (`"spawn.cas.v1.fm-graph\0"` + canonical JSON), `snapshot` (`"spawn.cas.v1.snapshot\0"` + canonical manifest body; wall clock stays in `snapshots.json` only).
  - Optional remote transport blinding: `HMAC-SHA256(master_key, "spawn.cas.v1.transport\0" || canonical_key)` for `PUT If-None-Match: *` deduplication without leaking inner hashes.
- **Integrity & restore contract**: preserves canonical POSIX paths, `regular`/`directory`/`symlink`, `mode & 0o777`, nanosecond `mtime_ns`, rename detection via `--parent`, and embedded `FmGraphSnapshot` (`parent_of`/`depends_on`/`implements`/`verifies`/`related_to`); explicitly records unsupported semantics (ACLs, `xattr`, hardlink sharing, specials in `skipped_specials`, UID/GID, `ctime`). `verify` and `restore` open `--store` strictly read-only, pre-flight verify all digests/acyclicity, refuse non-empty/escaping targets, and roll back partial restores on error.
- **CLI**: `spawn backup cas snapshot|verify|restore|key-of` (`--source`, `--store`, `--snapshot`, `--into`, `--fm-graph`, `--parent`, `--restore-fm`, `--json`).

---

<a id="d6-cas-v1"></a>

## D6 CAS Format Contract (`d6-cas-v1`)

> **Status**: Phase 0 Frozen Contract (Master Issue [#113](https://github.com/thinkseek/spawn/issues/113) Decision D6, Fine Item 7, and Comment #6 Layout Erratum) + Phase 4 Runtime Wiring & Reversible Cutover (PRs #123–#153).
> **Reference Implementation & Golden Vectors**: [`crates/spawn-cas/`](../crates/spawn-cas/) and [`crates/spawn-cas/testdata/d6-cas-v1/`](../crates/spawn-cas/testdata/d6-cas-v1/). Where this section and `crates/spawn-cas/testdata/d6-cas-v1/` disagree, the golden fixtures win.

### 1. Content Addressing & Hash Algorithm

- **Single Frozen Algorithm (`sha256`)**: `sha256:<64 lowercase hex>` (`Algo::Sha256`). BLAKE3 and unprefixed digests are rejected (`CasError::BadDigest`), preserving Go `CGO_ENABLED=0` + Rust `#![forbid(unsafe_code)]` parity.
- **Logical vs. Physical Separation**: Logical objects (`blob`, `spawn-tree-v1`, `spawn-snapshot-v1`, `manifest-v1`, `tree_sha256_v1`) always hash complete unchunked bytes. Files `> CHUNK_MAX` (4 MiB) split via FastCDC v1 into `objects/sha256/` blobs indexed at `chunk-index/sha256/<2 hex>/<file hex>` (Go only reads indexes and verifies chunk SHA-256).
- **No Type Inference from Raw Bytes**: Every write/read verifies raw SHA-256; semantic types flow top-down from PG (`spawn_snapshots`, `spawn_refs`) with explicit magic headers.

### 2. On-Disk Directory Layout & Comment #6 Erratum

```text
<cas>/.spawn-cas                          # marker: "spawn-cas v1\n" (CAS_MARKER)
<cas>/objects/sha256/<2 hex>/<64 hex>     # immutable blobs/chunks/trees/snapshots/manifests (0444)
<cas>/chunk-index/sha256/<2 hex>/<64 hex> # spawn-chunks-v1 index for blobs > 4 MiB
<cas>/pins/<owner>/<name>                 # atomic pins; pins/.lock (flock) serializes pin vs GC
<cas>/access/<ns>/sha256/<64 hex>         # per-namespace LRU mtimes
<cas>/tmp/                                # staging/partials; swept past TMP_MAX_AGE (7 days)
```

- **Layout Erratum (`chunk-index/` vs `index/`, Issue #113 Comment #6)**: Legacy `cas_dedup` wrote `<cas>/index` as a regular file (`EISDIR` / `CasError::NotPlain`), so both Rust (`Store::LAYOUT`) and Go freeze **`chunk-index/sha256/<2 hex>/<file hex>`**.
- **Safety & Crash-Only Invariants**: Objects/chunk-indexes open with `O_NOFOLLOW | O_NONBLOCK` (rejecting symlinks/specials via `CasError::NotPlain`), non-empty roots without `.spawn-cas` fail (`CasError::NotCas`), and writes stage in `tmp/`, verify digest, chmod `0444`, and atomically `rename`.

### 3. Namespaces, Durability Barrier & Garbage Collection

| Namespace Constant | Wire Name | Eviction Policy | Purpose |
| --- | --- | --- | --- |
| `NS_ARTIFACTS` | `artifacts` | LRU (default 20 GiB) | Job artifacts, controller/registry packs |
| `NS_BASE_CACHE` | `base-cache` | LRU (default 50 GiB) | Layer 0 `base/<commit>` caches |
| `NS_BACKUP` | `backup` | Explicit / unquoted by default | Backup staging cache |
| `NS_DATA` | `data` | Explicit / pin-protected | Data snapshots (`manifest-v1`) |
| `NS_CONTEXT` | `context` | LRU (default 1 GiB); open tasks pin theirs (`pins/context/task-<id>`) | `spawn-context-v1` coordination records (`crates/spawn-core/src/coord/`); a copy of the control log, which keeps every record inline and is the truth |
| `NS_TREE` | `tree` | **Persistent (never LRU-evicted)** | Canonical `spawn-tree-v1` & `spawn-snapshot-v1` objects |
| `NS_BLOB` | `blob` | **Persistent (never LRU-evicted)** | File contents & FastCDC chunks referenced by trees |

- **Persistent Publish Order (`Store::sync_store` & `refs.journal`)**: (1) Write chunks (`> 4 MiB`), `chunk-index`, blobs, child-to-root trees, and snapshot; (2) call `Store::sync_store()` (`syncfs` on Linux) before PG references objects; (3) commit PG (`spawn_snapshot_record` / `spawn_ref_cas`, canonical identity `(git_oid, tree, parents)` — concurrent identical writes return existing id, differing content raises `23505`); (4) append + `fsync` `refs.journal` for backup-restore fast-forward reconciliation.
- **Single-Owner GC & Fence**: Rust `spawn-cas` holds exclusive GC authority under `pins/.lock` (Go never runs GC). Pinning a chunked blob by digest protects its index and all referenced chunks. Unpinned persistent objects are collected only after **2 consecutive unreachable sweeps** and `age >= 24h` (`DEFAULT_PERSISTENT_GC_GRACE = 24h`, inclusive; `TMP_MAX_AGE = 7d`), with the 2-round + grace deletion decision and inductive safety protocol (`CasGcFenceProtocol`, `bound: 8`) formally proved by Cairn (`spec/cairn/cas_gc_fence.ca` -> `crates/spawn-cas/src/cas_gc_fence_verified.rs`). GC fails closed on mismatched PG cluster identity or when PG trails `refs.journal`.

### 4. Canonical Binary Encodings

Unsigned big-endian integers (`u16be`, `u32be`, `u64be`):

- **`spawn-tree-v1`** (`TREE_MAGIC = "spawn-tree-v1\n"`, 14 B): `"spawn-tree-v1\n" | entry_count u32be | repeat: kind u8 ('f'|'x'|'l'|'d'|'g'), name_len u16be, name, id [32B], size u64be`. Kinds: `'f'` (`100644`), `'x'` (`100755`), `'l'` (`120000`) carry `sha256` & `len`; `'d'` (`040000`) carries child tree sha256 & `size=0`; `'g'` (`160000` gitlink) carries left-aligned OID zero-padded to 32 B & `size=20|32`. Strictly ascending raw-byte `name`, no duplicates, non-empty `<= u16::MAX`, no `'/'`/`0x00`/`.`/`..`/case-insensitive `.git`, no empty `'d'` subdirs, encoded size `<= CHUNK_MAX` (4 MiB).
- **`spawn-snapshot-v1`** (`SNAPSHOT_MAGIC = "spawn-snapshot-v1\n"`, 18 B): `"spawn-snapshot-v1\n"`, `"tree sha256:<64 hex>\n"`, `0..N` `"parent sha256:<64 hex>\n"` (first-parent order), `"commit <decimal byte length>\n"<commit_body verbatim raw bytes>`. Preserves commit headers/signatures/message verbatim; encoded size `<= CHUNK_MAX`.
- **`spawn-chunks-v1`** (`CHUNKS_MAGIC = "spawn-chunks-v1\n"`, 16 B, at `<cas>/chunk-index/sha256/<2 hex>/<file_id hex>`): `"spawn-chunks-v1\n" | file_id [32B] | file_size u64be | chunker u8 (1=FastCDC_v1) | count u32be | repeat: chunk_id [32B], len u32be`. Requires `sum(len) == file_size`, `1 <= len <= CHUNK_MAX`, and every `chunk_id` present under `objects/sha256/`.

### 5. FastCDC v1 Specification (`chunker = 1`)

- **Bounds**: `CHUNK_MIN = 262_144` (256 KiB), `CHUNK_AVG = 1_048_576` (1 MiB), `CHUNK_MAX = 4_194_304` (4 MiB).
- **Gear Table (`fastcdc_gear_table`)**: `gear[i] = u64::from_be_bytes(sha256(b"spawn-fastcdc-v1" || [i])[0..8])` for `i in 0..=255`.
- **Cut-Point**: if `buf.len() <= CHUNK_MIN` return `buf.len()`; start `fp = 0` at index `CHUNK_MIN` up to `limit = min(buf.len(), CHUNK_MAX)`: `fp = (fp << 1).wrapping_add(gear[b])`; cut at `CHUNK_MAX`, or `len < CHUNK_AVG && (fp & 0xFFFF_FC00_0000_0000) == 0`, or `len >= CHUNK_AVG && (fp & 0xFFFF_C000_0000_0000) == 0`, else `limit`.

### 6. Git OID Projection & Cross-Language Golden Vectors

`sha1` stays in `Cargo.lock` strictly for `crates/spawn-cas/src/git_oid.rs` boundary projection (`spawn_commit_map`, `Spawn-Head`, bundles), never CAS identity: blobs `<= GIT_POINTER_THRESHOLD` (`104_857_600` B / 100 MiB) hash `"blob <len>\0" || content`; blobs `> 100 MiB` hash `"spawn-pointer-v1\nsha256:<64 hex>\nsize <decimal len>\n"`.

From [`crates/spawn-cas/testdata/d6-cas-v1/manifest.json`](../crates/spawn-cas/testdata/d6-cas-v1/manifest.json):

| Artifact | Content / Parameter | Expected Digest / Git OID |
| --- | --- | --- |
| PRNG payload (`4,500,000 B`) | `seed = 0xd6ca500000000001` | `sha256:0ccaae4305982d0cd0f1cee834881529401c97b0b892d3e2df7b4630c00b9733` |
| FastCDC chunks (`len`) | `1673558`, `1124851`, `1701591` | `chunks.bin`: `sha256:259114546bd73422f09adda871d973c02e9cc486ab707eb8d94146f840dcf0eb` |
| `fastcdc_gear_table()` | `gear[0]` / `gear[255]` | `5c00726f6e53438d` / `b89aa1d6e03c08da` |
| `child_tree.bin` | `spawn-tree-v1` subtree | `sha256:c16775f31b313ba938438cb4171b938ca806bd44d515b509ef9c6599f6c9b1c8` (`git_oid`: `1796849b16126f89e019a42e46cd230a0f1af5f2`) |
| `tree.bin` | `spawn-tree-v1` root | `sha256:b71871a89314f5692d116601867087bbf9c346b06bb642ea3fcee9a43c237f04` (`git_oid`: `15d93bf21d816cb56df8cc24a88924baa258f2ea`) |
| `snapshot.bin` | `spawn-snapshot-v1` | `sha256:8af322720a065f56189fdeaf56f179f9723048fd650dee075796d10579a55930` (`git_oid`: `3cd44f5bc0e4390b9d8a4b2c73640b9ecd330628`) |
| `parent_snapshot` | Parent snapshot | `sha256:471a4bf181250d3c686b9fdcf7408606bbe106d1838dbaf204d678b8bcef5581` (`git_oid`: `bfeffdef1dcffa8384d823138a3ed8369f256044`) |
| `pointer-100mib.bin` | `size = 104857601` (`> 100 MiB`) | `sha256:00671b57af3a04d3b7e0db1cf050b443f63bea02cf444a3b866f66c6604cc990` (`git_oid`: `66718ac288c87df8bde087664ce9ccf7410dd0d5`) |

### 7. Multi-CAS Format Boundary (Issue #113 Safeguard #2)

1. **D6 Host CAS (`spawn-cas`)**: `<cas>/{objects,chunk-index,pins,access,tmp}` + `.spawn-cas`; pure-D6 skips legacy `<cas>/<2 hex>` shards ([`docs/ops.md`](./ops.md)).
2. **`fm-cas/v1` Backup CAS** ([#fm-cas-v1](#fm-cas-v1)): `<store_root>/fm-cas/v1/` with `spawn.cas.v1.*` tags and own `.cas.lock`/`snapshots.json`.
3. **`spawn store` Off-Host Segments**: upload-only encrypted `transcripts/` and `sessions/` under `.json.gpg` manifests, independent of D6 CAS.
4. **`SRW1` Source-Encrypted Raw Session Archive (`spawn_raw_session_segments` / `spawn raw-archive`)**: immutable content-addressed X25519 + HKDF-SHA256 + chunked AES-256-GCM ciphertext segments uploaded verbatim by DB-blind nodes via `POST /node/v1/raw-sessions/segments` (`raw-sessions/v1/<node>/<source_kind>/<2-hex>/<sha256>.srw1`), indexed without plaintext or GC expiry, and recoverable offline/byte-for-byte via `spawn raw-archive keygen|list|export|decrypt`.
5. **Tombstoned `Spawn-Large` Trailer** ([`docs/feature-map.md#universal-file-provenance`](./feature-map.md#universal-file-provenance)): permanently forbidden; large files use `spawn-chunks-v1` + `spawn-pointer-v1`.

### 8. D6 Environment Contract, Bounded L1 `tmpfs` & Crash-Recovery Runbook

| Environment Variable | Accepted Values / Type | Default | Semantics |
| --- | --- | --- | --- |
| `SPAWN_WORKSPACE_BACKEND` | `d6` (or unset/empty) | `d6` | Selects pure-Rust `D6Workspace` (`LocalWorkspaceStore`); retired values (`git`, `auto`, `cow`, `overlay`, `d6-shadow`) fail closed via `WorkspaceBackend::parse_strict` |
| `SPAWN_D6_CAS_DIR` | Absolute directory path | `<root>/.d6/cas` | Overrides CAS Merkle + `refs.journal` root (`CasMerkleStore::open`) |
| `SPAWN_D6_TMPFS_ROOT` | Absolute directory path | `None` (disk-only Layer 0) | Opts into bounded L1 `tmpfs` upperdir mounting (`<tmpfs_root>/<branch>`) |
| `SPAWN_D6_TMPFS_BUDGET_MB` | Positive integer (`u64 > 0`) | `2048` MiB when `SPAWN_D6_TMPFS_ROOT` is set | Hard host-wide L1 RAM ceiling across admitted active branches |

- **Root Compatibility Matrix (`claim_root` / `root_backend` / `backends_compatible` in [`crates/spawn-host/src/workspace.rs`](../crates/spawn-host/src/workspace.rs))**: Clean roots (`.sources/` and `.transcripts/` allowed) or existing `d6` roots open `D6Workspace` and check `.gc-fence` against PG; retired markers (`git`, `auto`, `cow`, `overlay`, `d6-shadow`) or unmarked `.cow/`/`.overlay/`/`.d6-shadow/`/`.git` workspace checkouts fail closed (migrate via fresh root or two-step `5fc1aeaa` bridge in [`docs/ops.md#deploying`](./ops.md#deploying)).
- **Bounded L1 `tmpfs` Policy (`crates/spawn-host/src/d6_workspace.rs`)**: Host reserve floor `max(min(64 GiB, total_ram / 2), 15% total_ram)`; falls back to `<root>/<branch>` on disk (`L1Admission::FallbackDisk`) under memory/budget/space pressure; flushes to CAS + PG `RefLedger` at `usage_pct >= 80%` or elapsed `>= 60s`.
- **Border Mirror & Recovery**: `GitBorderAdapter` exports `spawn_refs` (`> 100 MiB` via `spawn-pointer-v1`) to bare repo or `git bundle` (`git fsck --full --strict`). `spawn storage reconcile` replays trailing `refs.journal` entries (`seq > pg_latest_ref_seq`) until `gc_fence_aligned == true`; `spawn storage gc [--grace-secs >= 1]` runs 2-sweep / `>= 24h` persistent GC; `spawn storage verify-bundle --bundle <new-path>` verifies R2 round-trip. Worker head preservation (`D6Workspace::pin_worker_head`) runs pure-Rust under `<cas_root>/.refs-journal.lock`, validating `refs/spawn/...`, committing PG first then `refs.journal`.
