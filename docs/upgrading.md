# Upgrading a running Spawn

Which Spawn components replace hot without interrupting live engines, which require stopping executions, and how releases roll out and roll back safely.

## Processes

| Process | Started by | Lifetime | In-memory state |
| --- | --- | --- | --- |
| Engine | `spawn run` in `spawn-hc` terminal | 1 execution | Native session context |
| Terminal host | `spawn-hc serve` (`spawn-hc.service`) | Host (survives `spawn-loop` restarts; `KillMode=process` + holder adoption) | Open PTYs |
| Runner | Bridge `launch` | Engine parent; writes exit file | None |
| Bridge / Observer | `spawn tick` / `spawn loop` | Tick / loop | Rebuilt from `spawn_events` |
| Dispatcher / Liveness / Integrator | `spawn loop` / `spawn integrate` | Process | None (idempotent log state) |
| UI server / Model relay | `spawn serve` (or `spawn-core` + `spawn-node-edge`) / `spawn-model-relay` | Process | None (SSE resumes via `Last-Event-ID`; relay restart drops in-flight streams) |

## Hot: replace and restart

- **Bridge, Observer, Dispatcher, Liveness**: `recover()` replays `spawn_events` and reattaches live `spawn-hc` executions; idempotency keys prevent duplicate
  commands.
- **Integrator**: stateless over control stream; verdicts record before git push.
- **UI server**: stateless (`spawn_human_*` idempotent; SSE reconnects via `Last-Event-ID`).
- **Model relay**: install `scripts/model-relay.py` and `systemctl --user restart spawn-model-relay` (cuts in-flight streams, retried by Claude; `default` falls
  back while down, `cheap` retries). Changing `SPAWN_{MODEL_RELAY,CHEAP_MODEL,SMALL_MODEL}` needs a `spawn-loop` restart for subsequent starts.

## Cold: needs the execution to end

- **Engine, runner, and engine models**: binary/parent/model slots are fixed per execution; new engine binary or model profile requires stop +
  `CommandAction::Resume` (preserves transcript, drops in-flight turn).

## Version-coupled boundaries

1. **`EventKind` forward tolerance (`row.rs` `decode_event_kind`)**: closed enum on write; PG reader skips unknown syntactically valid dotted ASCII names
   (`[a-z0-9_]+(\.[a-z0-9_]+)+`, incl. `RETIRED_EVENTS`) once with warning (`Ok(None)`), while failing closed (`StoreError::Corrupt`) on malformed rows or
   undecodable known variants. Unknown `source` skips with warning; additive fields use `serde(default)`. Forward-only: rolling back to pre-tolerance binaries
   or pre-`session.compacted` builds fails on newer events (see [Deploying](#deploying)).
2. **Schema**: `migrate()` is additive (`create or replace`); `spawn loop` picks up changes on next connection. Never drop/rename live columns in-place.
3. **SQL functions**: preserve ordering/guard contracts (`spawn_append` rejects concurrent `execution.started` → `StoreError::Rejected`).
4. **Runner files**: `.spawn/exit-<execution>` path/format and `HerdrCoreHost` launch-file attribution (`spawn-launch-<terminal>-...`) must stay compatible.
5. **Engine transcripts**: `claude_line` and `agy_line` (`transcript_full.jsonl`) skip unknown line types; renamed fields silently drop events.
6. **Commands (`deny_unknown_fields`)**: `CommandAction` rejects unknown fields (`model`, `model_label`, `discard`); drain queued commands carrying new fields
   before rolling back to older Bridges (`select id from spawn_commands where state <> 'finished' and action ? 'model_label'`).
7. **Hooks, prompt contract & native Claude TUI**: Spawn configures no Claude hooks; `.spawn/report.md` is plain text (hot for dispatcher, cold for in-flight turn). Claude launches use native TUI over `spawn-hc` (`--ax-screen-reader` dropped), while `screen.rs` preserves backward-compatible screen-reader markers for already-running panes.
8. **Herdr (`spawn-hc`)**: `SPAWN_HERDR_MODE=core` (default; `legacy` retired/refused), `EXPECTED_GENERATION = 1`, host-side `herdr_witness`, surfaced on `GET
   /api/capabilities`. Incompatible generation upgrades require stopping executions. `NodeTerminalSummary.screen_preview` (`v0.1.31+`) is additive (`#[serde(default)]`) so pre-`v0.1.31` nodes continue connecting without screen previews.
9. **`agy` versions**: `major.minor` outside `AGY_TESTED` (`driver.rs`) emits `agy_version_untested` without refusing starts.
10. **Engine filesystem views (`BwrapView`/`ContainerView`)**: `SPAWN_ENGINE_VIEW=required` (default for `agy`; opt-in Claude via `SPAWN_CLAUDE_SANDBOX=1`),
    `container` (container-only fallback, never on bare host or missing `bwrap`), `off` (explicit opt-out). Host toolchain inheritance defaults to
    `SPAWN_SANDBOX_INHERIT_HOST=auto`. Resolved per launch.

## What the loop may improve by itself

- Integrator, dispatcher, Observer/judge thresholds, UI, and documentation.

## What a candidate must not change

- `EventKind` variants (until every reader decodes them).
- Destructive changes to `crates/spawn-postgres/sql/schema.sql`.
- Replacing installed engine screen-reader markers (extending is safe).

## Deploying

### Single-Herdr migration (`tmux` removal)

`tmux` is removed (PR #150); `SPAWN_TERMINAL_BACKEND=tmux` / `[terminal].backend = "tmux"` and `SPAWN_HERDR_MODE=legacy` fail closed. Before upgrading: strip
legacy tmux/herdr-legacy settings, stop tmux executions, and install sibling `spawn-hc` (`SPAWN_HERDR_SHARDS=1..=64`).

### Phase 2 opt-in UDS + Go front cutover (`SPAWN_DEPLOY_EDGE_MODE=go-uds`) & rollback

`deploy/deploy.sh` defaults to `legacy` (see [deploy/systemd/README.md](../deploy/systemd/README.md#deploying)):

1. **Preflight (read-only)**: `bash deploy/deploy.sh --check-phase2-cutover [<units-dir>]` verifies `spawn-node`, all 4 units (`spawn-core`,
   `spawn-node-{edge,gw,out}`), zero `spawn.env`/`*DATABASE_URL*` in Go units/drop-ins, and `LoadCredential` + `RestartPreventExitStatus=243 78` on
   `spawn-node-out`.
2. **Cutover**: `SPAWN_DEPLOY_EDGE_MODE=go-uds bash deploy/deploy.sh <verdict|--main|--landed>` waits up to `SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS` (`15`,
   `1..=300`) for `GET /ipc/v1/hello` on `${XDG_RUNTIME_DIR}/spawn/core.sock` before stopping legacy units (`spawn-serve`, `spawn-node-gateway`,
   `spawn-jev-relay` + sockets/paths); aborts fail-closed without stopping legacy if core fails. Verify with `systemctl --user status` and
   `scripts/keep/credential-health.sh`; disable legacy units for boot persistence.
3. **Rollback**: `SPAWN_DEPLOY_EDGE_MODE=legacy bash deploy/deploy.sh <verdict|--main>` stops Phase 2 units (incl. `.path`/`.socket`) before restarting legacy
   units (avoids `:8787`/`:18096` collisions; `phase2-rollback.pending` tracks retries). Manual fast rollback:
   ```sh
   systemctl --user stop spawn-node-edge spawn-node-edge.path spawn-node-gw spawn-node-out spawn-core spawn-core.socket
   systemctl --user restart spawn-loop spawn-integrate spawn-serve spawn-node-gateway spawn-jev-relay.path spawn-jev-relay
   ```

### Pure-D6 workspace backend (`SPAWN_WORKSPACE_BACKEND=d6`)

- **Default & only backend**: `d6` (unset/empty). Claims `.spawn-workspace-backend` (`d6`), initializes `.d6/cas`, binds `.gc-fence`. Optional overrides:
  `SPAWN_D6_CAS_DIR`, `SPAWN_D6_TMPFS_ROOT`, `SPAWN_D6_TMPFS_BUDGET_MB=2048`.
- **Fail-closed rejections**: retired backend names/markers (`git`, `auto`, `cow`, `overlay`, `d6-shadow`), unmarked legacy `.cow/`/`.overlay/`/`.d6-shadow/` or
  per-agent `.git` dirs, and removed `spawn.toml` keys (`[storage].cas_dedup`, `[storage.d6].strict_fail_closed`). Legacy env vars `SPAWN_D6_STRICT_FAIL_CLOSED`
  and `SPAWN_CAS_DEDUP` are ignored.
- **Migration paths** (see [d6-cas-v1.md](./d6-cas-v1.md)):
  1. *Fresh root (recommended)*: point `SPAWN_WORKSPACE_ROOT` at a clean dir (preserving `.sources/` and `.transcripts/` only), start `spawn`, verify with
     `spawn storage {reconcile,gc,verify-bundle} --json`.
  2. *Two-step historical bridge (`5fc1aeaa`)*: run `spawn storage cutover --to d6` then `--verify` on `5fc1aeaa`, manually remove leftover legacy dirs
     (`.d6-shadow/`, `.cow/`, `.overlay/`, per-agent `.git`), then upgrade to Pure-D6 and verify.
- **Standard deploy (`deploy/deploy.sh <verdict>`)**: verifies accepted gate verdict for `HEAD` over `main`, runs `pg_dump`, builds release, swaps `spawn`
  (`spawn.prev` kept), stops `spawn-integrate`, migrates schema, advances `main` (optional non-forced `SPAWN_DEPLOY_MIRROR` push, credential-free URL), and
  restarts services.
- **Roll-forward-only notes**: `session.compacted` (`EventKind::SessionCompacted`) breaks pre-PR-3 / pre-tolerance binaries on first compaction — upgrade all
  log readers first and roll forward. Rolling back from unit-isolated gates requires stopping `spawn-gate-*` and clearing `$SPAWN_WORKSPACE_ROOT/judgings/` with
  `spawn-integrate` stopped.

## AI-era smooth self-upgrade (`deploy/self-upgrade.sh` & external watchdog)

Promotes immutable releases (`$SPAWN_RSI_DIR/releases/<tag>/` with `SHA256SUMS` + binaries + `web/dist/` or `web.tar.gz`):

1. **Fail-closed verification**: `self-upgrade.sh --role <control-plane|worker-node> --version <tag>` takes `self-upgrade.lock` (FD closed before spawning),
   verifies complete `SHA256SUMS` coverage (rejects traversal, escaping symlinks, unlisted files, setuid/setgid, bad `web.tar.gz` members), extracts web safely
   to `web-extracted/<tag>`, snapshots legacy non-symlink layouts to `releases/pre-upgrade-<ts>/`, targets only currently active units
   (`--job-mode=ignore-requirements` so owner-stopped units stay down; zero active fails unless `--allow-no-active-units`), and redacts all URLs/tokens/secrets
   from logs and state files.
2. **DB-blind canary (`--role worker-node --db-blind`)**: fails closed if any target unit's `ExecStartPre` invokes `init-db`; upgrade stateless edge/worker
   nodes first.
3. **Control-plane (`--role control-plane`)**: runs pre-backup hook, flips `current`/`previous`/`bin`/`web` symlinks atomically (`mv -Tf`), runs `spawn
   init-db`, restarts `spawn-node-gateway` + `spawn-serve`, probes unit health (`NRestarts == 0`) & HTTP readiness, and rolls back automatically on failure
   (exit `3`).
4. **Fleet-loop worker (`--role worker-node`)**: drains `spawn-integrate --drain` before switching (never kills `spawn-hc` PTYs; `spawn-loop` runs `init-db`),
   enforces `--worker-settle-secs` (`5` s) stability window.
5. **External watchdog (`deploy/upgrade-watchdog.sh`)**: installed outside `current/` in `~/.local/share/spawn-rsi/ops/` with
   `spawn-upgrade-watchdog.{service,timer}` (never invokes `bin/spawn`). Within `watch_window_until`, polls every 30 s: transitions to `superseded` if another
   deploy replaced symlinks; ignores cleanly owner-stopped units (`inactive`/`dead`/`success`); after `--failure-threshold` (`3`) failures rolls back `current
   -> previous` and sets `status = "rolled_back"`. Rollback stops `.socket`/`.path` units atomically alongside services and tracks role-scoped states
   (`stopping`/`stopped`/`restarted`) in `$SPAWN_RSI_DIR/rollback-stopped-units` so retries recover rollback-stopped units while respecting clean owner stops.

### Activation gate, `update_id` and self-hosted runs (#623)

- **`update_id`**: each run writes `update_id` (`--update-id` or `upd-<utc>-<rand>`) across `upgrade-state.json` and `upgrade-audit.jsonl` (`upgrading` →
  `trial_prepared` → `active` / `rolled_back` / `rollback_failed`); surfaced once on Home via `GET /api/home` `upgrade.last` ([api](api.md)).
- **Impact summary & self-hosted handoff**: prints `impact:` before switching; if invoked inside a unit it would restart (checked via `/proc/self/cgroup`),
  re-execs via `systemd-run --user --collect --wait --unit spawn-self-upgrade-<update_id>` logging to `<rsi>/upgrade-logs/<update_id>.log`.
- **Version skew & slow-link guard (`#606`)**: Home evaluates UI vs control-plane `SPAWN_BUILD_SHA` and worker-node `rollout` verdicts separately
  (`web/src/versionSkew.ts`). Rollout downloads stream to disk (`curl -o`) with `--speed-limit 32768 --speed-time 60` matching gateway `body_min_rate`.

### Expand-Contract forward and backward compatibility (`N-1 <-> N`)

Adjacent releases (`N-1 <-> N`) must follow Expand-Contract (see [Version-coupled boundaries](#version-coupled-boundaries)):
- **Expand (`N` understands `N-1`)**: additive nullable/defaulted SQL columns, `#[serde(default)]` JSON fields, ignored/capability-gated HTTP/IPC fields,
  mutually tolerated `EventKind` variants during the watch window.
- **Contract (`N+1+`)**: drop columns, tighten constraints, or remove legacy paths only after `N` is established fleet-wide past the rollback window.
