# systemd user units

User units run with `%h` for home. **An owner edit is live only after its deploy**: binaries and UI live under
`~/.local/share/spawn-rsi` (`deploy/deploy.sh`), while the gate, scenarios, backlog, and maintenance scripts come from
the deployed controller tree.

| Unit | Runs | Stop / Restart |
| --- | --- | --- |
| `spawn-loop` | `spawn loop`: Bridge, Observer, dispatcher, supervisor, resident liveness (`KillMode=process` keeps Herdr PTYs alive across restarts) | `Restart=always`; SIGTERM drains current pass and pending branch pushes |
| `spawn-hc` | `spawn-hc serve`: independent Herdr terminal host owning `%t/herdr-core/default.sock` and live PTYs (`KillMode=process`) | `Restart=always`; isolated cgroup survives `spawn-loop`/`spawn-node` restarts |
| `spawn-integrate` | `spawn integrate`: lands gated missions via controller `scripts/rsi/gate.sh` and assigns objective tasks | `Restart=always`; per-mission halts clear via `spawn mission resume` |
| `spawn-serve` | `spawn serve`: UI/API (`spawn_reader` reads; `spawn_human` canonical POSTs; [docs/api.md](../../docs/api.md)); off-loopback requires `SPAWN_SERVE_TOKEN` | `Restart=always` |
| `spawn-jev-relay` (`.path`, `-reload.service`) | `spawn ops relay jev` (embeds `scripts/jev-relay.py`) on `127.0.0.1:8790` with Keep `LoadCredential=typesafe.api-key:/run/keep/typesafe.api-key` | Stopped on exit `243` until Keep writes key; `.path` triggers reload oneshot |
| `spawn-model-relay` (`.path`, `-reload.service`) | `spawn ops relay model` (embeds `scripts/model-relay.py`) on `127.0.0.1:8791` (`GET /healthz`), Keep `LoadCredential=deepseek.api-key:/run/keep/deepseek.api-key` ([ops.md](../../docs/ops.md)) | `RestartPreventExitStatus=243 78`; `.path` triggers reload oneshot |
| `spawn-node-gateway` | Signed node ledger front on `SPAWN_NODE_GATEWAY_LISTEN` (`127.0.0.1:18096`; [node-protocol-v1.md](../../docs/node-protocol-v1.md)) using restricted `spawn_node_gateway` login in `~/.config/spawn/node-gateway.env` (`0600`) | `Restart=always` |
| `spawn-core` | Phase 2 (`go-uds`): `spawn serve --ipc --ipc-sock %t/spawn/core.sock` ([api.md#local-ipc-v1](../../docs/api.md#local-ipc-v1)), zero TCP exposure | `Restart=always` |
| `spawn-node-edge` (`.path`) | Phase 2 (`go-uds`): `spawn-node front --serve edge` HTTP/SSE/PWA front (zero `spawn.env`/`*DATABASE_URL*`; Keep `spawn-serve.token` ready) | `RestartPreventExitStatus=243 78` once cut over |
| `spawn-node-gw` | Phase 2 (`go-uds`): `spawn-node front --serve node` signed gateway front (zero PG env) | `Restart=always` |
| `spawn-node-out` | Phase 2 (`go-uds`): `spawn-node front --serve outbound` Jev relay with Keep `typesafe.api-key` (zero PG env) | `RestartPreventExitStatus=243 78` |
| `spawn-fleet-test-db` | User PostgreSQL 16 on Unix socket (`~/.local/share/spawn-rsi/fleet-pg`) for worker `SPAWN_TEST_DATABASE_URL` | `Restart=on-failure` |
| `spawn-backup` (`.timer`) | Hourly `spawn backup dump` encrypted `pg_dump` to bucket-locked R2 ([deploy/backup](../backup/README.md)) | Oneshot, hourly `:00` + 5m jitter |
| `spawn-backup-bundle` (`.timer`) | Daily `spawn backup bundle` encrypted git/transcript/sync archive (retries twice, 15m apart) | Oneshot, daily `04:00` + 30m jitter |
| `spawn-backup-verify` (`.timer`) | Daily `spawn backup verify` scratch restore of newest dump & bundle | Oneshot, daily `05:00` + 15m jitter |
| `spawn-backup-restore-drill*` (`.timer`) | Daily combined & scoped (`missions`, `controllers`, `transcripts`, `sync`) R2 bundle chain restore drills ([deploy/backup](../backup/README.md)) | Oneshot (`05:30`–`06:30`) |
| `spawn-nightly@<source>` (`.timer`) | Daily `scripts/rsi/nightly.sh <source>` across `rsi/scenarios/nightly/*.sh`; writes `$SPAWN_WORKSPACE_ROOT/nightly/<source>.json` and `nightly_red` alert | Oneshot, daily `02:30` + 10m jitter |
| `spawn-nightly-stale@<source>` (`.timer`) | Hourly `scripts/rsi/nightly.sh --stale <source>` firing `nightly_stale` after 2 skips or >26h stale | Oneshot, hourly |
| `spawn-credential-health` (`.timer`) | Every 5m `spawn ops credential-health` (embeds `scripts/keep/credentials.manifest`) verifying `/run/keep/*`, loaded SHA-256, unit health, 401/403/5xx logs, and zero legacy env leaks | Oneshot, every 5m |
| `spawn-upgrade-watchdog` (`.timer`) | `spawn ops watchdog`: post-upgrade rollback watchdog flipping `current -> previous` after `--failure-threshold` (default `3`) failed probes | Oneshot, every 30s |
| `spawn-maintenance` (`.timer`) | Hourly `spawn ops maintenance`: dead gate scratch, dump pruning (>5), test catalog `VACUUM (ANALYZE)`, stale workspace/worker cleanup ([docs/storage.md](../../docs/storage.md#disk-room)) | Oneshot, hourly |
| `spawn-ops-patrol` (`.timer`) | Every 5m `spawn ops patrol`: host snapshot (`~/.local/state/spawn/ops-health-snapshot.txt`) and debounced wake of `agent_resident_ops` (takeover to `agent_supervisor` past 900s) | Oneshot, every 5m |
| `spawn-evolve-patrol` (`.timer`) | Every 6h `spawn evolve patrol`: parallel Cairn fleet SMT/proof check, `eval-router` holdout/vault gates, coupling scan, and 12h cross-family white-box red-team probe into `~/.local/state/spawn/evolve-patrol/` | Oneshot, every 6h (+15m jitter) |
| `spawn-gc` (`.timer`) | Every 15m `spawn gc --apply --json`: 3-layer DB/artifact/release GC (`Nice=19`, `IOSchedulingClass=idle`, `MemoryMax=128M`; [docs/storage.md](../../docs/storage.md#systemic-auto-gc)) | Oneshot, `*:0/15` + 60s jitter |
| `spawn-session-backup*` (`.timer`) | Root **system** units (`deploy/systemd/system/`) running `deploy/session-backup.sh` (`thin --dry-run`) and daily drill | Oneshot, every 15m / drill `05:30` |

### `spawn-hc`: the independent terminal host

`spawn-hc.service` runs `%h/.local/share/spawn-rsi/bin/spawn-hc serve` in its own user cgroup (`Restart=always`,
`KillMode=process`, `WantedBy=default.target`) so `/run/user/<uid>/herdr-core/default.sock` stays up across boots (with
`loginctl enable-linger`) and `spawn-loop`/`spawn-node` restarts. Lean compute nodes override `ExecStart` via
`~/.config/systemd/user/spawn-hc.service.d/10-exec-path.conf`. Contract pinned in `deploy/test-sync-units.sh`.

```sh
cp deploy/systemd/spawn-hc.service ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now spawn-hc
ls -l "/run/user/$(id -u)/herdr-core/default.sock"
```

### Resource envelopes (`spawn.slice`)

When `SPAWN_ENVELOPE=systemd` (default) and the user manager delegates cgroup v2 `memory`, `spawn loop` and
`spawn integrate` configure `SPAWN_SLICE` (default `spawn.slice`: `MemoryHigh=16G`, `MemoryMax=20G`, `CPUWeight=50`)
and place every execution (`<stem>-<exec_id>.scope`) and local gate (`<stem>-gate-<task_id>-<n>.scope`) in its own
transient scope (`MemoryHigh=10G`, `MemoryMax=12G`, `MemorySwapMax=4G`, `OOMPolicy=stop`). Inspect live usage with:

```sh
systemctl --user status spawn.slice
systemd-cgtop
```

Install core user units once: copy to `~/.config/systemd/user/`, then `systemctl --user daemon-reload && systemctl
--user enable --now spawn-loop spawn-hc spawn-integrate spawn-serve spawn-jev-relay spawn-jev-relay.path
spawn-model-relay`.

### Keep rotation: the relay reload chains (#347)

`spawn-jev-relay.path` (`PathChanged=/run/keep/typesafe.api-key`) triggers `spawn-jev-relay-reload.service`
(`Type=oneshot`, no `[Install]`), which runs `systemctl --user restart spawn-jev-relay.service` so `LoadCredential`
reloads rotated keys (direct path->service start is a no-op when active). `spawn-model-relay.path` mirrors the same
chain: `PathChanged=/run/keep/deepseek.api-key` triggers `spawn-model-relay-reload.service`, which runs
`systemctl --user restart spawn-model-relay.service` (also covering first delivery after a boot when the relay is
stopped/failed with 243/78). `deploy/sync-units.sh --apply` installs/enables each chain on hosts that already run its
relay/path and skips hosts without it; `scripts/keep/credential-health.sh` compares delivered SHA-256 against
`/run/user/<uid>/credentials/<unit>/<id>`.

### Backup verify/drill runtime contract (#348)

All six `spawn-backup-verify` / `spawn-backup-restore-drill*` units run `deploy/backup/pg-client-check.sh` as
`ExecStartPre` (requiring PG client major `>= 17`, override `SPAWN_BACKUP_PG_MIN_MAJOR` / `SPAWN_BACKUP_PG_BIN` drop-in
in `host-local`), set `Environment=TMPDIR=/data/tmp`, and set `MemoryMax=2G`. Details in
[deploy/backup/README.md](../backup/README.md#unit-runtime-contract-pg17-client-gate-disk-scratch-and-memory-issue-348).

### Installed units follow the deployed commit

After initial install, `deploy/deploy.sh` runs `deploy/sync-units.sh --apply` to update already-installed user units
from the deployed commit (never installing absent units; host-local units and `spawn-*.service.d/*.conf` drop-ins are
tracked in [`host-local`](host-local)). Dry-run check:

```sh
bash ~/.local/share/spawn-rsi/controllers/spawn/deploy/sync-units.sh --check \
  ~/.local/share/spawn-rsi/controllers/spawn/deploy/systemd
```

Relay scripts (`scripts/model-relay.py`, `scripts/jev-relay.py`) install to `~/.local/share/spawn-rsi/bin/` and
auto-update on deploy:

```sh
install -m 755 scripts/model-relay.py ~/.local/share/spawn-rsi/bin/
python3 -I scripts/model-relay-test.py
cp deploy/systemd/spawn-model-relay.service ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now spawn-model-relay
curl -fsS http://127.0.0.1:8791/healthz
```

Configuration lives in `~/.local/share/spawn-rsi/spawn.env` (`SPAWN_MODEL_RELAY`, `SPAWN_CHEAP_MODEL`,
`SPAWN_SMALL_MODEL`, `SPAWN_SUPERVISOR=1`, `SPAWN_SERVE_ADDRESS`, `SPAWN_SERVE_TOKEN`, `SPAWN_SERVE_OPEN_NETWORKS`).
`spawn-node-gateway` reads only `~/.config/spawn/node-gateway.env` (`0600`, `SPAWN_NODE_GATEWAY_DATABASE_URL`, never
`spawn.env`) and generates `~/.config/spawn/node-gateway.pk8` (`0600`) on first start:

```sh
mkdir -p -m 755 ~/.local/share/spawn-rsi/node-artifacts ~/.local/share/spawn-rsi/node-results
# write ~/.config/spawn/node-gateway.env (0600): SPAWN_NODE_GATEWAY_DATABASE_URL=...
cp deploy/systemd/spawn-node-gateway.service ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now spawn-node-gateway
```

### S3/R2/COS artifact offload (opt-in on `spawn-node-gateway`)

Optional offload variables in `node-gateway.env` (immutable on SIGHUP; restart to apply):
- Required pair: `SPAWN_NODE_ARTIFACTS_S3_ENDPOINT` (`https://host[:port]`, no userinfo/query/fragment),
  `SPAWN_NODE_ARTIFACTS_S3_BUCKET`.
- Tuning: `SPAWN_NODE_ARTIFACTS_S3_REGION` (`auto`), `SPAWN_NODE_ARTIFACTS_S3_PREFIX` (`artifacts/`),
  `SPAWN_NODE_ARTIFACTS_S3_PRESIGN_TTL_SECS` (`900`, `60..=3600`), `SPAWN_NODE_ARTIFACTS_S3_MIN_BYTES` (`262144`).
- Credentials: `$CREDENTIALS_DIRECTORY/artifacts-s3.credentials` (or `SPAWN_NODE_ARTIFACTS_S3_CREDENTIALS_FILE`),
  regular `0600`/`0400` file with `ACCESS_KEY_ID=...` and `SECRET_ACCESS_KEY=...`. Bad config fails closed at startup;
  transient upload errors fall back to local serving.

### Socket activation, drain and reload (opt-in per host)

- **SIGTERM drain**: streams emit `retry: 250` + `event: restart` (client reconnects with `Last-Event-ID`, up to 500
  events buffered); in-flight requests get up to 10s (`KillMode=mixed`, `TimeoutStopSec=20`).
- **SIGHUP reload** (`SPAWN_RELOAD_FILE`): updates live limits (`SPAWN_SERVE_SSE_SLOTS`, `SPAWN_SERVE_STREAMS_PER_PEER`,
  `SPAWN_NODE_GATEWAY_API_PER_WINDOW`, `SPAWN_NODE_GATEWAY_ARTIFACT_PER_WINDOW`). Refuses restart-only changes or
  malformed lines (`export`, multiline quotes, `\`), logging
  `config.reloaded`/`config.reload_refused`/`config.reload_failed` without values.
- **Socket units** (`spawn-serve.socket`, `spawn-node-gateway.socket`, `spawn-core.socket`): hold ports across restarts
  (`NotifyAccess=main`, `Type=simple` for safe rollback to pre-notify releases). Mismatched listen addresses exit `78`.
  Always stop socket and service together (`systemctl --user stop <name>.socket <name>.service`). `spawn-core.socket`
  uses `core.sock.lock` + `core.sock.systemd` marker to avoid bind races.

```sh
# Optional non-loopback drop-in: ~/.config/systemd/user/spawn-serve.socket.d/50-listen.conf
cp deploy/systemd/spawn-serve.socket deploy/systemd/spawn-node-gateway.socket ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user stop spawn-serve.service
systemctl --user enable --now spawn-serve.socket
systemctl --user start spawn-serve.service
```

Automated rollback (`spawn ops upgrade --rollback`, `spawn ops watchdog`) stops `.path` + `.socket` +
`.service` together before restarting with `--job-mode=ignore-requirements`, tracking state in `rollback-stopped-units`
(`stopping`/`stopped`/`restarted`) so cleanly owner-stopped units stay down. To retire a socket permanently for a
pre-handover binary, move `~/.config/systemd/user/<name>.socket` to `~/.config/spawn/sockets-off/`, `daemon-reload`, and
`mask` it (reverse with `unmask` + move back).

On `go-uds` hosts, mode switches stop outgoing `.path`/`.socket`/`.service` units together, verify each incoming front
listens on its expected socket/port (inode/`SO_PEERCRED` check via `/proc` + `python3`) within
`SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS` (15s), track unfinished rollbacks via `phase2-rollback.pending`, and require
disabling the outgoing mode's units so reboots do not collide on `:8787`/`:18096`.

### Smooth self-upgrade and post-upgrade watchdog

Enable the native `spawn ops watchdog` timer ([docs/ops.md](../../docs/ops.md)):

```sh
install -m 644 deploy/systemd/spawn-upgrade-watchdog.service deploy/systemd/spawn-upgrade-watchdog.timer ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now spawn-upgrade-watchdog.timer
```

Pass `--role unified` on single-host control-plane+worker machines to drain/stop `spawn-integrate`, run `spawn init-db`,
restart active units in order, verify probes + `--worker-settle-secs`, and record `deploy.finished` (with symmetric
rollback on failure).

## Session backups

System units in `deploy/systemd/system/` run root-owned `/usr/local/lib/spawn/session-backup.sh` + `session-blocks.py`
(`spawn-backup` user, `/var/backups/spawn-sessions` `0711`, per-account `0700`, `thin --dry-run`; test: `bash
deploy/test-session-backup.sh`). Never auto-deployed; verify all seven SHA-256 digests before manual root install:

```text
f88c93623ed8997c90dbcbd6165fe081392dcc78b5cfde5b501d04dd7fb1c324  deploy/session-backup.sh
c534ff6dbecfdb32afce70a337b39266f6b92b534db070a19c6bcae37364f57b  deploy/session-blocks.py
89fec696a6437d2980cba6e5e68d349ca46431e8dc886678eb5b577f9ee39e3e  deploy/test-session-backup.sh
e653439c64c7bc9cdea7c5e1fe4e2c3f15fa9fd73e97b3ee572c4224c2ef4881  deploy/systemd/system/spawn-session-backup-drill.service
51be45c296935f0356322d298d65084138f644826fcea78ddaf6d4eadebb310c  deploy/systemd/system/spawn-session-backup-drill.timer
c7bccae226da53c5a7ec8c3597bdb71a35b7d8eb3f70fb3ebc1bf10ef1b02148  deploy/systemd/system/spawn-session-backup.service
229ab22eb5e4604125e4a677cf1d5a52f67912de63a8578414e6d0d3d4c0dccb  deploy/systemd/system/spawn-session-backup.timer
```

Install verified copies as root to `/usr/local/lib/spawn/` (`755`/`644`) and `/etc/systemd/system/` (`644`), run
`systemctl daemon-reload`, and restore only into scratch:

```sh
sudo SPAWN_SESSION_BACKUP_ROOT=/var/backups/spawn-sessions SPAWN_SESSION_HOMES=/home/ckl \
  SPAWN_SESSION_BACKUP_USER=spawn-backup bash /usr/local/lib/spawn/session-backup.sh list ckl
sudo SPAWN_SESSION_BACKUP_ROOT=/var/backups/spawn-sessions SPAWN_SESSION_HOMES=/home/ckl \
  SPAWN_SESSION_BACKUP_USER=spawn-backup bash /usr/local/lib/spawn/session-backup.sh restore ckl <version> /data/tmp/restore-<date>
```

## Fleet test database and credentials

Workers use an isolated user-level PostgreSQL 16 cluster (`spawn-fleet-test-db`, non-superuser `spawn_fleet` login,
`fsync=off`), never the live DB or gate cluster. `spawn-loop` validates `system_identifier` separation fail-closed
before passing `SPAWN_FLEET_TEST_DATABASE_URL` as `SPAWN_TEST_DATABASE_URL` via private pane env files; binaries install
`CREDENTIAL_DENY` (`crates/spawn-core/src/bridge/deny.rs`; [SPAWN-MANUAL.tree.md](../../docs/SPAWN-MANUAL.tree.md)) and mark daemons
undumpable.

```sh
sh deploy/fleet-test-db.sh
printf 'SPAWN_FLEET_TEST_DATABASE_URL=%s\n' "$(cat ~/.config/spawn/fleet-test-database.url)" >> ~/.local/share/spawn-rsi/spawn.env
cp deploy/systemd/spawn-fleet-test-db.service deploy/systemd/spawn-loop.service deploy/systemd/spawn-integrate.service ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now spawn-fleet-test-db
systemctl --user restart spawn-loop spawn-integrate
```

## Disk room

Three layered guards ([docs/storage.md](../../docs/storage.md#disk-room)):
- **Gate low-room exit `5`** (`SPAWN_GATE_MIN_FREE_GB=10`, distinct from preflight exit `3`): integrator records
  `no_room` and retries without counting toward halt.
- **Loop disk thresholds**: warns under `SPAWN_DISK_WARN_GB=20`, pauses new executions under `SPAWN_DISK_FLOOR_GB=2`.
- **Timers**: `spawn-maintenance.timer` (hourly `spawn ops maintenance`; `SPAWN_MAINTENANCE_KEEP_DUMPS=5`,
  `SPAWN_MAINTENANCE_SCRATCH_AGE_MIN=1440`, native test catalog `VACUUM (ANALYZE)`),
  `spawn-gc.timer` (`OnCalendar=*:0/15`, `Persistent=true`, `MemoryMax=128M`), and `spawn-nightly@spawn.timer` +
  `spawn-nightly-stale@spawn.timer` (holds non-owner landings while red; retire by disabling timers and removing
  `ws/nightly/spawn.json`).

```sh
~/.local/share/spawn-rsi/bin/spawn ops maintenance --dry-run
cp deploy/systemd/spawn-maintenance.{service,timer} deploy/systemd/spawn-gc.{service,timer} ~/.config/systemd/user/
cp deploy/systemd/spawn-nightly@.{service,timer} deploy/systemd/spawn-nightly-stale@.{service,timer} ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now spawn-maintenance.timer spawn-gc.timer
```

## Deploying

**Hold -> gate -> deploy.** Run `deploy/hold.sh [<candidate>]` to pause Spawn `main` landings during owner gating
without stopping `spawn-integrate`, run the gate, then run `deploy/deploy.sh <verdict-file>`. Under `deploy.lock`,
`deploy.sh` validates the verdict, backs up, builds Rust+Web from `git archive` inside `scripts/sandbox.sh`, runs `spawn
init-db`, swaps `spawn`/`web` (keeping `.prev`), switches the controller, advances `missions/spawn.git` `main` + `spawn
mission moved` (tracking via `deploy.pending`), releases the hold, and optionally pushes to `SPAWN_DEPLOY_MIRROR`
(credential-free URLs only). Rollback requires matching controller switch
([docs/ops.md](../../docs/ops.md#deploying)).

### Phase 2 opt-in cutover and rollback

`SPAWN_DEPLOY_EDGE_MODE` defaults to `legacy` (`legacy` or `go-uds` only, fail-closed):
1. Preflight (read-only): `bash deploy/deploy.sh --check-phase2-cutover` (verifies `spawn-node`, 4 Phase 2 units, zero
   PG env in Go units, and Keep `LoadCredential` on `spawn-node-out`).
2. Cutover: `SPAWN_DEPLOY_EDGE_MODE=go-uds bash deploy/deploy.sh <verdict-file>` — starts `spawn-core`, waits for `GET
   /ipc/v1/hello` on `core.sock` (aborting fail-closed before stopping legacy fronts on timeout), stops legacy units,
   starts `spawn-node-{edge,gw,out}`, and verifies all 4 listeners.
3. Verify: `curl -fsS --unix-socket "${XDG_RUNTIME_DIR}/spawn/core.sock" http://localhost/ipc/v1/hello` and `bash
   scripts/keep/credential-health.sh`.
4. Rollback: `SPAWN_DEPLOY_EDGE_MODE=legacy bash deploy/deploy.sh <verdict-file>` (or manually stop
   `spawn-node-{edge,gw,out}` + `spawn-core` + `.path`/`.socket` and restart legacy units, then disable the outgoing
   mode's units).

## Keep Credential Migration Matrix (`#98` Item 3)

> **Safety rule:** Never add a credential ID to `scripts/keep/credentials.manifest` until `/run/keep/<id>` (`0600`) is
> actively delivered on the host. `credential-health.sh` never prints secret bytes.

| Service / Group | Status | Source | Target Keep ID(s) | Notes |
| --- | --- | --- | --- | --- |
| `spawn-jev-relay.service` | `keep_managed` | `LoadCredential=typesafe.api-key:/run/keep/typesafe.api-key` | `typesafe.api-key` | `RestartPreventExitStatus=243 78`, `:8790/healthz` |
| `spawn-node-out.service` | `keep_managed` | `LoadCredential=typesafe.api-key:/run/keep/typesafe.api-key` | `typesafe.api-key` | Zero PG env; `unix://%t/spawn/out.sock\|/out/v1/health` |
| `spawn-model-relay.service` | `keep_managed` | `LoadCredential=deepseek.api-key:/run/keep/deepseek.api-key` | `deepseek.api-key` | Wave K1 cut over (`RestartPreventExitStatus=243 78`, `:8791/healthz`); `.path` -> `-reload.service` retries/restarts |
| `spawn-fleet-test-db`, `spawn-node-gw` | `no_secrets` | None / optional non-secret override | None | `go_units_pg_isolation=ok` |
| `spawn-node-edge.service` | `pending_migration` | Optional `node-edge.env` (zero PG env) | `spawn-serve.token` | Wave K2 prepared (`--require-serve-token-credential` + `.path` staged) |
| `spawn-node-gateway.service` | `pending_migration` | `node-gateway.env` | `spawn-node-gateway.database-url` | Wave K3 prepared (binary reads `$CREDENTIALS_DIRECTORY`, `.path` staged) |
| `spawn-serve`, `spawn-core`, `spawn-backup*`, control daemons | `pending_migration` | `spawn.env` | `spawn.database-url`, backup/R2/serve Keep IDs | Wave K3 dual-mode binary support active (`RestartPreventExitStatus=78 243`) |

### Read-Only Audit & Pre-Cutover Validation

```sh
bash scripts/keep/credential-health.sh --audit-keep-migration --json | jq .
bash scripts/keep/credential-health.sh --validate-manifest /path/to/staged.manifest
```

Current tree baseline (pinned in `scripts/keep/test-credential-health.sh`): `total=31 keep_managed=3 no_secrets=5
pending_migration=23 go_units_pg_isolation=ok` and `core_daemon_units=2/6(restart_guard_ready=6)`.

### Wave K1 Cutover Procedure (Model Relay -> Keep)

In-tree cutover is complete (`spawn-model-relay.service` uses
`LoadCredential=deepseek.api-key:/run/keep/deepseek.api-key`, `KEEP` map in `scripts/redact/secret-values.py`, manifest
row in `scripts/keep/credentials.manifest`). Operator rollout once `/run/keep/deepseek.api-key` (`0600`) is delivered:

```sh
test -s /run/keep/deepseek.api-key && [ "$(stat -c %a /run/keep/deepseek.api-key)" = 600 ]
bash scripts/keep/credential-health.sh --validate-manifest scripts/keep/credentials.manifest
cp deploy/systemd/spawn-model-relay.{path,service} deploy/systemd/spawn-model-relay-reload.service ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now spawn-model-relay.path
systemctl --user restart spawn-model-relay.service && curl -fsS http://127.0.0.1:8791/healthz
```

Retire `~/.config/spawn/model-relay.env` once healthy (record rotated keys in `retired-values.env`). Rollback: restore
`model-relay.env` (`0600`), restore `EnvironmentFile=` unit, disable `.path`, reload & restart.

### Wave K2 Cutover Procedure (Node Edge -> Keep)

`spawn-node-edge.path` is staged and `spawn-node` supports `$CREDENTIALS_DIRECTORY/spawn-serve.token` +
`--require-serve-token-credential` (exit `78` fail-closed, `CheckZeroDatabaseEnv`). Once `/run/keep/spawn-serve.token`
(`0600`) is delivered: validate a 3-row staged manifest, switch unit from `EnvironmentFile=` to `LoadCredential=` +
`RestartPreventExitStatus=243 78` + `--require-serve-token-credential`, add `KEEP` + manifest entries, install/enable
`.path`, restart, and retire `node-edge.env`. Rollback restores `node-edge.env` and pre-K2 unit.

### Wave K3 Cutover Procedure (Backup Suite & Node Gateway -> Keep)

Binaries prefer `$CREDENTIALS_DIRECTORY/` files (`spawn.database-url`,
`spawn.backup-drill-database-url`, `r2.credentials`, `r2-store.credentials`, `backup.key.k1`, `backup.encryption-key`,
`spawn-serve.token`, `spawn-node-gateway.database-url`) with fail-closed exit `78` on bad files and fallback when absent.
Once Keep delivers `/run/keep/*` (`0600`): separate
non-secret env overrides, switch units to `LoadCredential=`, update `KEEP` + manifest, enable `spawn-node-gateway.path`,
verify oneshot runs + `credential-health.sh`. Rollback restores `0600` `.env` files and `EnvironmentFile=` units.

## The controller

`~/.local/share/spawn-rsi/controllers/<name>` symlinks to read-only `<name>-<commit>` (`git archive` + reflinked
`web/node_modules` for Spawn; atomic swap via `deploy/controller.sh`, keeping `<name>.prev`, pinned during deploy by
`controllers/.pins/<gen>.<pid>`).

| Controller | Commit | Read by | Moved by |
| --- | --- | --- | --- |
| `spawn` | Deployed `main` | `spawn-integrate` (`SPAWN_GATE`), `spawn-maintenance`, mission 4 | `deploy/deploy.sh` |
| `supply-pa` | Live `missions/supply-pa.git` `main` | Mission 6 gate & backlog | `deploy/controller.sh update supply-pa ...` |

Supply PA lockfile dependencies live read-only under `~/.local/share/spawn-rsi/deps/supply-pa/<lockfile-sha256>/`
(`current` symlink, `SUPPLY_PA_DEPS`), installed with `pnpm install --frozen-lockfile --ignore-scripts
--config.package-import-method=clone-or-copy` (`deploy/controller.sh deps`). Owner push to non-Spawn source: stop
`spawn-integrate`, push, run `spawn mission moved`, run `deploy/controller.sh update <name> <repo> main`, restart
`spawn-integrate`.

## Which objectives the gate cannot judge

The gate sandbox lacks a systemd user manager and delegated cgroups. Host-envelope scenarios emit `cannot_judge` and
exit `6` (`# rsi: task-only`); the integrator records `host_fault` without rejecting or halting. Missing offline cargo
crates emit `{"cannot_judge":true,"scenario":"dependencies",...}` (exit `6`) similarly.

| Objective | Scenario | Why the gate cannot judge it |
| --- | --- | --- |
| 029 | `rsi/scenarios/nightly/029.sh` | Requires systemd user scope memory/CPU limits unavailable in sandbox |
| 238 | `rsi/scenarios/nightly/238.sh` | Requires transient user timer/service for `spawn-backup.service` start limits |
