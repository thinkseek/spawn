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

Workspaces are immutable D6 Merkle snapshots in `.d6/cas` tracked by PostgreSQL `RefLedger` (`spawn_refs` + `refs.journal`, see [d6-cas-v1.md](d6-cas-v1.md)),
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
| `d6` (unset/empty) | D6 ([d6-cas-v1.md](d6-cas-v1.md)) | `D6Workspace` (`.d6/cas`, optional bounded `tmpfs` L1, PG `RefLedger`, `GitBorderAdapter`) | Default & only supported backend |

- **One backend per root**: `<root>/.spawn-workspace-backend` pins `d6` alongside `<cas>/.gc-fence`. Legacy markers or unmarked `.cow/`, `.overlay/`,
  `.d6-shadow/`, or per-agent `.git` dirs fail closed; migrate via fresh root or two-step bridge in [`docs/upgrading.md`](./upgrading.md); recover with `spawn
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
  `<root>/.d6/target-cache/<sha256(Cargo.lock\0Cargo.toml)>` uses `cow-full` (same-dev reflink) or `ext4-3p-ro` (strips workspace crates/incremental;
  freezes 3rd-party `debug/{deps,build}` to `0444`/`0555`, keeps `.fingerprint/` writable). Same-dev harvest is an O(1) rename and seeding uses
  reflinks/hardlinks; cross-dev workspaces (e.g. bounded L1 `tmpfs` mounts) copy only the stripped `3p-ro` subset on harvest and copy the frozen
  `0444`/`0555` tree plus writable `.fingerprint/` on seed instead of failing `dev_mismatch`.
- **Gate trusted 3p seeding** ([`scripts/rsi/gate.sh`](../scripts/rsi/gate.sh)): before each baseline/candidate build and base test listing, the gate seeds
  `target/` only from read-only `SPAWN_GATE_TARGET_SEED` (non-symlink `.mode = 3p-ro`, keyed by `spawn-node` for the baseline `Cargo.lock` + `Cargo.toml`
  + toolchain) or from the trusted baseline's harvested 3p subset. Same-tmpfs seed files are 0-byte `0444`/`0555` hardlinks, `.fingerprint/` is copied
  writable, symlinks are refused fail-closed, and a candidate whose `Cargo.lock`/`Cargo.toml` differs from baseline builds cold; `$work/candidate` is
  never harvested. `rsi/scenarios/check-tests.sh` records per-target `wall_ms` and accepts optional deterministic LPT weights
  (`--weights <file>` / `SPAWN_CHECK_TESTS_WEIGHTS`, TSV `<pkg>\t<kind>\t<name>\t<ms>`) while defaulting to unchanged round-robin.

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

## The transcript archive

Owned copy of Claude Code JSONL transcripts (`spawn_core::transcripts` / `spawn_host::transcripts`) immune to Claude's `cleanupPeriodDays` sweep:

- **Layout**: `<root>/.transcripts/<agent>/<native>.jsonl` (append-only, `fdatasync`; last 4 KiB checked before append — shrunk/rewritten files roll over to
  `<native>.<n>.jsonl`, never overwritten).
- **Progress & settling**: `<root>/.transcripts-progress/<agent>/<native>.json` (`ArchiveProgress`: `known_ms`, `behind_ms`) drives scorecard `settling: true`
  and `tokens_short` (`"window"` / `"previous"` / `null`, `tokens_from_ms`).
- **Restore & cost**: missing transcripts restore atomically on `resume` (missing with no archive fails resume instead of starting blank); startup archive
  thread backfills `spawn_cost_messages` tracked in `spawn_cost_archive_files` ([SPAWN-MANUAL.tree.md](./SPAWN-MANUAL.tree.md)). Host-local, never
  auto-pruned.

## Disk room

- **Gate floor**: `< SPAWN_GATE_MIN_FREE_GB` (default `10` GiB) free in `TMPDIR` → `gate.sh` exits `5` (`no_room`, uncounted; backoff + 2 h escalation; scratch
  `$TMPDIR/spawn-gate.XXXXXX`).
- **Loop watch**: `spawn loop` polls workspace root & `TMPDIR` (`statvfs`) every minute against `SPAWN_DISK_WARN_GB` (`20` GiB) and `SPAWN_DISK_FLOOR_GB` (`2`
  GiB), proportionally capped on volumes `< 100 GiB` (`warn <= total/5` min 64 MiB; `floor <= total/10` min 16 MiB; recovery hysteresis `1 GiB` or `5%`). Emits
  `host.disk` (`low`/`recovered`, `reason: "unwatched"` if path changes).
- **Under floor**: holds new `start`/`resume` commands & resident revivals (`recover` classifies `disk_full`); running executions, inputs, stops, digests, and
  supervisor liveness continue.
- **Maintenance timer**: `spawn-maintenance.timer` (hourly `scripts/maintenance.sh`, [install](../deploy/systemd/README.md#disk-room);
  `SPAWN_MAINTENANCE_DRY_RUN=1`) reaps dead `spawn-gate.XXXXXX` dirs and rotates `spawn-*.dump` beyond newest 5. Does not prune kache, `.sources`, or
  `.transcripts`.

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
- **R2 budget**: hard cap `SPAWN_BACKUP_R2_LIMIT_MB` (`10 GB`, exit 4 if hourly skipped) under `<root>/.backup.lock`; alert threshold `SPAWN_BACKUP_R2_ALERT_MB`
  (`8 GB` → `backup_budget`). Credentials (`SPAWN_BACKUP_KEY_FILE`, `SPAWN_R2_ENV_FILE`) are `0600` files never passed on argv/logs.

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
