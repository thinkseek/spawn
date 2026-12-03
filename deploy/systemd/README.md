# systemd user units

The units this host runs, with `%h` for the home directory.

**An owner edit is live only after its deploy.** No unit runs or reads
anything from the owner's checkout (`~/projects/Spawn`): binaries and UI come
from `~/.local/share/spawn-rsi` (installed by `deploy/deploy.sh`), and the
gate, its scenarios, the objective backlog and the maintenance script from
the controller, the deployed commit's tree (below). Editing `gate.sh`, a
scenario or `rsi/backlog` in the checkout, or merging it to the checkout's
main, changes nothing live until that commit is gated and deployed.

| Unit | Runs | Stops on its own |
| --- | --- | --- |
| `spawn-loop` | `spawn loop`: Bridge, Observer, dispatcher, supervisor and resident liveness | never (`Restart=always`) |
| `spawn-integrate` | `spawn integrate`: lands gated missions' work through the controller's `scripts/rsi/gate.sh` (below), assigns objective tasks (RSI is an objective mission) | never; a halt is per mission, cleared by `spawn mission resume` |
| `spawn-serve` | `spawn serve`: UI and API, read as `spawn_reader`, and a person's input to a session typed as `spawn_human` (the one write, `POST /api/session/<id>/input`); the UI is the build `deploy.sh` installs in `~/.local/share/spawn-rsi/web` (`SPAWN_WEB_DIR`), on `SPAWN_SERVE_ADDRESS` (default `127.0.0.1:8787`). Off loopback (e.g. `0.0.0.0:8787` for the LAN) it refuses to start without `SPAWN_SERVE_TOKEN`; open the UI once as `http://<host>:8787/?token=<token>` | never; without the token it exits and restarts every 3 s |
| `spawn-jev-relay` (and `.path`) | `scripts/jev-relay.py` on 127.0.0.1:8790, holding the API key (Keep's `/run/keep/typesafe.api-key`, by `LoadCredential`; objective 201). Without the file (after a reboot, until Keep delivers again) it fails with 243 and stays stopped; `spawn-jev-relay.path` starts it when Keep writes the file | never; stopped while the key file is absent or empty, until Keep writes it |
| `spawn-model-relay` (and `.path` staged) | `scripts/model-relay.py` on 127.0.0.1:8791 (`GET /healthz` -> `{"ok":true}`): the engines' model calls, `deepseek-*` to DeepSeek with `DEEPSEEK_API_KEY` (dual-mode ready for Keep `$CREDENTIALS_DIRECTORY/deepseek.api-key`, exit `78` fail-closed; currently still fed by `~/.config/spawn/model-relay.env`, 0600, until operator Wave K1 cutover), everything else to the gateway of `~/.claude/settings.json` with the engine's own auth ([fleet-architecture.md §3.3](../../docs/fleet-architecture.md#33-engine-models)) | never; the unit already ships `RestartPreventExitStatus=78 243` at `spawn-model-relay.service:19` (the order of the two statuses is immaterial; the `:18` comment names the Keep LoadCredential missing/invalid case), so the fail-closed exit `78` and the env-file exit `243` already prevent a restart loop today. There is no active `LoadCredential=` directive yet (only the `:8` comment naming it); the pending Wave K1 step is the cutover from the current `EnvironmentFile=%h/.config/spawn/model-relay.env` (`:9`) to `LoadCredential=deepseek.api-key:/run/keep/deepseek.api-key`, tracked in the Keep matrix below |
| `spawn-node-gateway` | `spawn-node-gateway` on `SPAWN_NODE_GATEWAY_LISTEN` (default 127.0.0.1:18096): the signed HTTP front of the node ledger for spawn-node v1 ([node-protocol-v1.md](../../docs/node-protocol-v1.md)), logged in as the restricted `spawn_node_gateway` login from `~/.config/spawn/node-gateway.env` (0600), never `spawn.env`; installed by hand (below) | never (`Restart=always`) |
| `spawn-core` | **Phase 2 opt-in** (`SPAWN_DEPLOY_EDGE_MODE=go-uds`): `spawn serve --ipc --ipc-sock %t/spawn/core.sock`, the local UDS IPC control core with zero direct TCP edge exposure ([spawn-ipc-v1.md](../../docs/spawn-ipc-v1.md)) | never (`Restart=always`) |
| `spawn-node-edge` (and `.path` staged) | **Phase 2 opt-in** (`SPAWN_DEPLOY_EDGE_MODE=go-uds`): `spawn-node front --serve edge --core-sock %t/spawn/core.sock --listen ${SPAWN_SERVE_ADDRESS} --web ${SPAWN_WEB_DIR}` HTTP/SSE & PWA front (dual-mode ready for Keep `$CREDENTIALS_DIRECTORY/spawn-serve.token` + `--require-serve-token-credential` fail-closed exit `78` per `thinkseek/spawn-node#12`; currently retains optional `EnvironmentFile=-%h/.config/spawn/node-edge.env` until Wave K2 cutover; zero `spawn.env` / `*DATABASE_URL*`) | never (`RestartPreventExitStatus=243 78` once cut over to Keep) |
| `spawn-node-gw` | **Phase 2 opt-in** (`SPAWN_DEPLOY_EDGE_MODE=go-uds`): `spawn-node front --serve node --core-sock %t/spawn/core.sock` signed node gateway front (zero `spawn.env` / `*DATABASE_URL*`) | never (`Restart=always`) |
| `spawn-node-out` | **Phase 2 opt-in** (`SPAWN_DEPLOY_EDGE_MODE=go-uds`): `spawn-node front --serve outbound --out-sock %t/spawn/out.sock` outbound Jev relay with `LoadCredential=typesafe.api-key:/run/keep/typesafe.api-key`, `RestartPreventExitStatus=243 78`, and zero `spawn.env` / `*DATABASE_URL*` | never; stays stopped while Keep key is absent or empty |
| `spawn-fleet-test-db` | PostgreSQL 16 on a Unix socket only (`~/.local/share/spawn-rsi/fleet-pg`): the fleet's test server, which engines get as `SPAWN_TEST_DATABASE_URL` once it checks out (below) | never (`Restart=on-failure`) |
| `spawn-backup` (`.timer`) | `spawn backup dump`: the hourly encrypted `pg_dump` of the event log to R2, bucket-locked, expired by R2's lifecycle; install, keys, windows and cost in [deploy/backup](../backup/README.md) | oneshot, hourly at :00 + up to 5 min |
| `spawn-backup-bundle` (`.timer`) | `spawn backup bundle`: the daily encrypted bundle of the mission sources and the 14-day transcript window — a full bundle the ISO week's first (or when none is within 7 days), an increment against its base otherwise; with `SPAWN_BACKUP_SYNC_DIR` (the unit sets `/var/tmp/spawn/sync`) the notes folder too, read only, staged on the workspace's disk (never /tmp), its new or changed files scanned for credential values first (a hit, a place the scan could not search or a file it cannot read drops that part, never the rest); a failed run retries twice (15 min apart) | oneshot, daily at 04:00 + up to 30 min (`RandomizedDelaySec=30min`) |
| `spawn-backup-verify` (`.timer`) | `spawn backup verify`: the daily restore drill — the newest dump restored into a scratch database of its own on `SPAWN_BACKUP_DRILL_DATABASE_URL` and compared with its record (never the live database), and the newest bundle fetched, unpacked and compared with its own | oneshot, daily at 05:00 + up to 15 min (`RandomizedDelaySec=15min`) |
| `spawn-nightly@<source>` (`.timer`) | `scripts/rsi/nightly.sh <source>` from the controller: the scenarios in `rsi/scenarios/nightly/` (moved out of the gate), each judged by the gate on live `main` against itself, alone on a held host; the fact file `$SPAWN_WORKSPACE_ROOT/nightly/<source>.json` (green, red, flaky or skipped) and one `nightly_red` alert per red (below) | oneshot, daily at 02:30 + up to 10 min |
| `spawn-nightly-stale@<source>` (`.timer`) | `scripts/rsi/nightly.sh --stale <source>`: whether the nightly covers anything (two skipped runs in a row, no fact younger than 26 h, or none though its timer fired: one `nightly_stale` alert); no run, no gate | oneshot, hourly |
| `spawn-credential-health` (`.timer`) | `scripts/keep/credential-health.sh` from the controller, every 5 minutes, for each row of `scripts/keep/credentials.manifest` (today one: `typesafe.api-key`): Keep's `/run/keep/<id>` is present (after a 15-minute boot grace), loaded by its unit (`spawn-jev-relay`; not newer than its start), the unit is up, its newest relayed calls are not refused (401/403) or failing (3 non-200), and no legacy env file (`typesafe.env`), `EnvironmentFile=` naming it or `Environment=` setting its keys is back in any `spawn-*` unit or drop-in. One owner alert per row and fault class (kind `credential_health`, subject the id), cleared when it ends; it opens no credential. With `CH_DEPLOY_SYSTEMD_DIR` set (the unit sets none) it also compares the installed `spawn-*` units with that folder (`unit_drift`) | oneshot, every 5 min (first 5 min after boot) |
| `spawn-deploy-on-landing` (`.timer`) | `deploy/on-landing.sh` from the controller (#54): deploys what the fleet landed on the Spawn source, `deploy.sh --main` from its own checkout of main, once the store holds a gate-accepted landing of it, after a quiet spell (at the latest a max wait), never while the source is held, a deploy is pending or running, or the nightly is red (below) | oneshot, a minute after the last tick |
| `spawn-upgrade-watchdog` (`.timer`) | `ops/upgrade-watchdog.sh` (installed alongside `ops/self-upgrade.sh` outside `current/`): independent external rollback watchdog (`deploy/upgrade-watchdog.sh`), transitions `status` to `superseded` if an external deploy replaces managed symlinks, otherwise monitors `upgrade-state.json` during an active post-upgrade window, probes units (`ActiveState=active`, `SubState=running`, `NRestarts==0`) and control-plane HTTP endpoints without invoking `bin/spawn`, atomically flips `current -> previous` at `--failure-threshold` (`3` by default), and debounces once `status` leaves `active` | oneshot, every 30 s after completion |
| `spawn-maintenance` (`.timer`) | `scripts/maintenance.sh` from the controller: the gate's leftover scratch (`$TMPDIR/spawn-gate.XXXXXX` whose gate is gone, by the pid, start time and boot the gate recorded in it; never a running gate's, whatever its age), deploy.sh's dumps in the backups directory beyond the newest 5, and a VACUUM (ANALYZE) of the test databases' own catalogs, the fleet's and the gates' shared spawn_test (`scripts/vacuum-catalogs.sh`, P21: refused on the live database's port or name, left alone while another session is connected, drops no schema; `--url-var SPAWN_TEST_DATABASE_URL --full`, a dry run unless `--apply`, is the one-time rewrite that gives a leak's room back, run by hand at a quiet moment, never on the timer); nothing Spawn did not create ([docs/storage.md](../../docs/storage.md#disk-room)) | oneshot, hourly |
| `spawn-gc` (`.timer`) | `spawn gc --apply --json`: periodic 3-layer systemic auto-GC running under the owner role via `~/.local/share/spawn-rsi/spawn.env` (isolated from `spawn-serve`'s restricted logins, ordered `After=spawn-loop.service`), bounded-sweeping stale Bridge shards, expired `spawn_agent_queue` leases (emitting standard `agent.queue_updated` / `lease_expired` ledger events via `spawn_agent_queue_expire_leases`), terminal operational rows past retention, `spawn_node_sweep()`, immutable `releases/` & `web-extracted/` beyond `--keep-releases` (detaching doomed trees to `.gc-trash-*` under sub-millisecond `self-upgrade.lock` flock and unlinking after release), and orphan `node-artifacts/` & `node-results/` ([docs/storage.md](../../docs/storage.md#systemic-auto-gc)) | oneshot, every 15 min (`OnCalendar=*:0/15`, `Persistent=true`, +60 s jitter) |
| `spawn-session-backup` (`.timer`), `spawn-session-backup-drill` (`.timer`) | `deploy/session-backup.sh`: every account's Claude Code sessions (`~/.claude/projects`, `history.jsonl`, `file-history`) copied as a version (a reflink copy, its manifest and its file and dir counts), thinned to one version per day after 48 h but never a version that holds a file no later one holds (both units run `thin --dry-run`: print-only); daily, a restore of the newest into scratch, checked file by file. **System** units, run as root, installed by hand (below, "Session backups") | oneshot, every 15 min; the drill daily at 05:30 |

`spawn-loop` uses `KillMode=process` so a restart keeps the agents' Herdr
terminal server alive. That only works because `ExecStart` is `spawn loop` itself: with
a wrapper script as the main process, systemd would kill the wrapper and leave
the old loop running beside the new one. SIGTERM (a stop or a deploy's
restart) ends `spawn loop` after its current pass, once the branch pushes
still queued in its memory are made; `TimeoutStopSec` leaves room for that.
A loop killed outright loses none either: the next one publishes again the
branch of every agent with an open task.

One loop leads each scope: the schema the event log (`spawn_events`)
resolves in through the database URL's search path, and the loop's Bridge
shard (`SPAWN_BRIDGE_SHARD`; unsharded is `0/1`). Each pass first takes the
scope's PostgreSQL advisory lock on the loop's own store session (namespace
`1399957339`, one key per scope); a second loop of the same scope (a
restart's successor started early, a stray `spawn loop`, another host)
finds it held and stands by: it builds no Bridge, starts no collector, runs
no step and appends nothing, asks again each interval, and counts none of
it toward the loop's failure limit. Loops of different shards lead side by
side. A session where the event log resolves in no schema stops the loop at
once, naming it.

Taking the lock moves the scope's fencing epoch (`spawn_loop_fences`) in
the same statement. The loop then builds its runtime (the Bridge, the
Observer, the transcript and sessions cost counts, the capability probe),
and every connection it opens carries `<scope>@<epoch>`; every write on
such a connection is checked against the scope's epoch inside the
statement. A loop whose lock session died while its other connections
lived (a lost connection, an administrator's kill) therefore writes nothing
once a successor has led: its writes are refused (`leadership lost`), and it
gives its runtime up and stands by. A pass that fails for any other reason
keeps the lead, the lock session and the Bridge. Giving the lead up drops
the runtime first (pushes made, the worker lock released, the collectors
stopped) while the lock is still held, then the session. The leader's exit
(or a SIGKILL at `TimeoutStopSec`) closes its sessions, releasing the
leader lock and the Bridge's worker lock, and the standby leads from its
next pass. `systemctl --user status spawn-loop` shows the role in
`STATUS=`, after a reload's line too. A loop from before the leader lock
takes no lock and carries no epoch: never run one beside a current one
(docs/upgrading.md).

`systemctl --user reload spawn-loop` reads `spawn.env`
(`SPAWN_RELOAD_FILE`) again at the top of the next pass, where nothing is
under way, a standby's pass too, in the same grammar and all-or-nothing
rule as the fronts below. `ExecReload=` signals the loop only when its
`SPAWN_RELOAD_READY_FILE` (`%t/spawn-loop.reload-ready`) names the main
pid, which the loop writes once its SIGHUP handler is installed: a reload
asked while the loop starts, or of a binary from before reloads (a
rollback's), fails with `not reload-ready` and signals nothing. It changes
the stall bounds (`SPAWN_STALL_*_SECS`: the dispatcher runs at that pass),
the free-space alert (`SPAWN_ALERT_DISK_LOW_GB`, `SPAWN_ALERT_DISK_OK_GB`,
refused when the margin is under the threshold: the host is read again at
that pass) and the model relay engines launch behind from then on
(`SPAWN_MODEL_RELAY`, `SPAWN_CHEAP_MODEL`, `SPAWN_SMALL_MODEL`,
`SPAWN_DEFAULT_MODEL`, `SPAWN_SONNET_MODEL`, `SPAWN_OPUS_MODEL`,
`SPAWN_SUBAGENT_MODEL`; a running engine keeps its own, a start waiting for
its mount takes the new one). A changed relay must be an http(s) URL naming
a host, and is checked as at start (`SPAWN_MODEL_PREFLIGHT`: `strict`
refuses one that does not answer); a malformed or refused one fails the
reload and the old relay stays. A runtime built later uses and checks the
reloaded relay. Changing any other setting of the file refuses the whole
reload, naming it; a restart applies it. Set reloadable values in
`spawn.env`: its values win over the unit's `Environment=` lines.

`spawn-integrate` drains on a stop or restart: `KillMode=mixed` sends SIGTERM
to the integrator alone (the control group's other processes are not killed
with it), and `SPAWN_INTEGRATE_TERM=drain` makes it ask its drain, as
SIGUSR1 does, while its gates are its own children (no user manager answers).
It then starts no gate, lets the running ones record their verdicts, and
exits 0 within `SPAWN_INTEGRATE_DRAIN_SECS` (7200 s by default);
`TimeoutStopSec=7260` leaves that bound a minute. Raising the bound above
7200 s needs a drop-in raising `TimeoutStopSec` too.

With gates in units of their own (the usual case under a user manager,
`spawn-gate-*` units outside the integrator's cgroup), the SIGTERM from a
plain stop ends the integrator **at once**: the SIGTERM-as-drain handler is
installed only when the predicate
`term_drains = (OnTerm == Drain) && !units && (mode == Loop)`
(`crates/spawn-cli/src/integrate.rs`) is true — that is, only in `children`
mode with `SPAWN_INTEGRATE_TERM=drain`. In `units` mode `units` is true, so
that SIGTERM handler is not registered and the default SIGTERM disposition
exits the process immediately. SIGUSR1 is different: the persistent
`spawn integrate` Loop path registers the SIGUSR1 drain flag
unconditionally at startup, BEFORE it asks the user manager whether gates
run as systemd units or as this process's children, so a SIGUSR1 (or
`spawn integrate --drain` through `<root>/integrate.pid`) still requests a
drain in units mode too. What units mode omits is only the SIGTERM→drain
alias. The `spawn-gate-*` units keep running untouched when the integrator
exits and the next integrator adopts them (recording each once against the
strict marker match). The stop is still a plain
`systemctl --user stop` — never a SIGKILL in this mode — and systemd waits up
to the unit's `TimeoutStopUSec` for the main process to exit.

`deploy/deploy.sh` decides which mode the **running** integrator is in from
its PID-stamped `<SPAWN_GATE_ENV_FILE>.mode` record. The strict read
(`units_mode_pid`) happens in this order and makes exactly one
`systemctl --user show -p MainPID --value spawn-integrate` query per call:
the MainPID must be a positive decimal, the marker file's exact content must
be `"<that MainPID> units"`, and only then
`systemctl --user is-active --quiet spawn-integrate` must succeed. Only that
exact record selects `units` mode; a missing/non-numeric MainPID, a
`children` record, a stale pid, an unreadable marker or an inactive unit
fails closed to the draining path. The decision is made once while holding
landings and re-verified immediately before the stop with the same order;
if the MainPID, marker or active state changed in between, the deploy
refuses (`stopped=0`) and issues **no** `systemctl stop`/`kill` at all,
naming the recorded and the now-observed pid.

The stop action differs by mode:

- **`units` (the strict record above):** the hold's TTL need is
  `effective_units_stop_secs + 600`, where
  `effective_units_stop_secs = max(SPAWN_DEPLOY_DRAIN_SECS, SPAWN_INTEGRATE_DRAIN_SECS + 60, TimeoutStopUSec ceiling)`
  and the `TimeoutStopUSec` span is read with
  `systemctl --user show -p TimeoutStopUSec --value spawn-integrate`; a
  nonzero show exit dies before the integrator is touched, empty stdout with
  exit 0 → 7260, and a non-empty span is parsed by the strict full-string systemd.time(7) parser embedded in `deploy/deploy.sh`.
  The grammar is systemd.time(7): ns/nsec, us/usec/µs/μs, ms/msec,
  s/sec/second(s), m/min/minute(s), h/hr/hour(s), d/day(s), w/week(s),
  M/month(s), y/year(s), or a bare decimal whole string = seconds. The
  parser maps every unit to an exact `fractions.Fraction` of a second and
  sums spans exactly — no float and no precision cap — then ceilings with
  `divmod(numerator, denominator)`; a sub-nanosecond remainder still rounds
  up, so `85800s 0.` followed by 63 zero digits and `1ns` parses to
  **85801 s** (the earlier precision-capped Decimal parser could round that
  remainder away and ceiling to 85800). Any unmatched token or trailing
  junk, an interior CR (such as `2<CR>h`), `0`/`0s`, `infinity`, or a
  ceiling over 9 digits fails the deploy closed.
  `SPAWN_INTEGRATE_DRAIN_SECS` is handled in two layers. The value
  persisted in `$live/spawn.env` is validated fail-closed twice: once right
  after the file is sourced (before backup/build) and again at the top of
  `hold_landings` immediately after the CAS hold binary resolves (before the
  stop-mode decision, any MainPID read, hold mutation or stop), so a rewrite
  of `spawn.env` during the build is caught before the integrator is touched.
  After trimming ONLY leading and trailing whitespace with the pure-bash
  `trim_ends` expansion idiom — a line-end CRLF CR is removed with the line,
  but an interior CR or control byte is preserved and rejected; the deploy
  never uses `tr -d '\r'` for this — the persisted assignment must be a
  base-10 whole number in `1..=86400`, the same bound as
  `crates/spawn-cli/src/integrate.rs::drain_secs`. `0`, `0000`, an empty
  value, non-numeric bytes, an interior carriage return, `86401` and more
  than 9 digits each die naming `$live/spawn.env`,
  `SPAWN_INTEGRATE_DRAIN_SECS` and the `1..86400` rule, with no hold taken
  and the integrator untouched. Valid values have leading zeros stripped as
  decimal (`070000` → 70000, so a zero-padded value is never read as a Bash
  octal). The invocation environment value
  (`SPAWN_INTEGRATE_DRAIN_SECS=... deploy/deploy.sh`) is captured before
  `spawn.env` is sourced and restored afterwards, so caller precedence wins
  over the persisted file exactly as for `SPAWN_DEPLOY_MIRROR` and
  `SPAWN_DEPLOY_EDGE_MODE`; an invocation-only zero/empty/non-numeric value
  while the persisted file is unset or valid keeps the tolerant path: the
  deploy warns and sizes the hold with the integrator default 7200, matching
  `integrate.rs`'s `>= 1` rule, and more than 9 digits dies cleanly before
  arithmetic. With all defaults
  (`SPAWN_DEPLOY_DRAIN_SECS=3600`, integrator drain 7200,
  `TimeoutStopSec=7260`) the effective window is 7260 s and the hold need is
  **7860 s**; a manual hold of 4200 s is refused and one of 8000 s is
  accepted. If `need > 86400` (the Rust hold cap) the deploy dies BEFORE
  touching the integrator and names every input and the cap — for example
  `SPAWN_INTEGRATE_DRAIN_SECS=86000` yields eff 86060 and need 86660 and is
  refused. `stop_integrator` issues only a plain
  `systemctl --user stop spawn-integrate`; because the integrator's SIGTERM
  is an immediate exit in units mode (no SIGTERM-as-drain handler; SIGUSR1
  still arms the drain, see above), this
  sizing is the conservative bound for the synchronous stop plus the
  migration/install/restart tail the hold must outlive. The deploy never
  sends `kill --kill-whom=main --signal=SIGKILL` in this mode. The
  `spawn-gate-*` units survive and are adopted. On a successful units-mode
  landing the deploy also logs a separate `hold sizing basis:` line carrying
  the same `max(...)` inputs and the parsed `TimeoutStopUSec` span (including
  the empty→7260 default and the sub-second ceiling), so the derived need is
  auditable in the deploy log without waiting for a cap or hold refusal.

  **Round 9: the second `check_env_file` gate, mid-build refresh and
  startup-truth drain warning.** The same `check_env_file "$live/spawn.env"`
  classifier the deploy runs at startup (before the backup/build window)
  runs a second time inside `hold_landings`, immediately after the CAS hold
  binary resolves and BEFORE the persisted drain validator, the stop-mode
  decision, any MainPID read, any hold mutation and any service stop. The
  file must be LF-only shell/systemd parity syntax: a CRLF line ending, a
  backslash-continued `#` comment (a comment line whose final byte is `\` is
  continued onto the next line by systemd's `EnvironmentFile=` parser, so a
  poisoned assignment such as `SPAWN_INTEGRATE_DRAIN_SECS=0` can hide behind
  the continued comment from the shell-side classifier), an `export ` prefix,
  an unclosed quote, a metacharacter, or a deleted spawn.env file or garbled line dies
  fail-closed at this pre-hold gate with zero holds taken and zero stops
  issued — the deploy's EXIT trap only restarts a stopped integrator, and
  `stopped` is still 0 here. Deleting the whole `spawn.env` file is
  refused by the gate (the startup gate already requires the file);
  deleting only the `SPAWN_INTEGRATE_DRAIN_SECS` assignment line inside
  an otherwise valid `spawn.env` is a valid edit. At the pre-hold refresh
  the pure byte reader reports the key absent and `hold_landings` unsets
  the variable for hold sizing, so with no caller override the sizing
  falls back to the integrator's compiled `7200` bound. The
  `stop_integrator` drain-mode short-bound diagnostic is deliberately
  different: it keeps the startup-captured persisted value
  (`persisted_integrate_drain_set/val`) whenever the key existed at
  startup — even if that one line was deleted mid-build — and only falls
  back to the startup caller capture (`integrate_drain_env/val`) or to
  `7200` when the key was already absent at startup. The `trim_ends`
  helper used on
  `TimeoutStopUSec` and on persisted drain values strips only leading and
  trailing POSIX `[[:space:]]`; an interior CR or other control byte is
  preserved and the strict full-string span/numeric checks reject it instead
  of silently rewriting it. That end-trim is defense-in-depth for values
  read after the syntax gate: because `check_env_file` already rejects CRLF
  `spawn.env`, the reader's line-end CR removal must not be read as CRLF
  tolerance for `spawn.env` itself — CRLF is rejected at both gates. After
  the validator passes, a syntactically valid mid-build edit of
  `SPAWN_INTEGRATE_DRAIN_SECS` is refreshed into the hold/units sizing inside
  `hold_landings` when the invocation passed no override: the pre-hold
  reader re-reads the file through `read_env_var_from_file` with its 4th
  found-flag out-param, exports the fresh value when the key is present, and
  unsets the variable when the key was removed. Thus a mid-build valid edit
  `7200` → `86000` refreshes the units sizing to eff 86060 / need 86660 and
  hits the same `need > 86400` cap refusal above instead of sizing with the
  stale startup value. An explicit caller override
  (`SPAWN_INTEGRATE_DRAIN_SECS=... deploy/deploy.sh`) is captured before
  sourcing and restored afterwards, so caller precedence wins and the
  refresh block is skipped whenever `integrate_drain_env` is set. Finally,
  the `stop_integrator` short-bound diagnostic uses the startup-captured
  persisted value (`persisted_integrate_drain_set/val`, octal-safe
  leading-zero normalized) as the bound the running integrator actually
  started with, compared against `SPAWN_DEPLOY_DRAIN_SECS`; it is immune to
  the invocation override. A persisted `1` alongside a caller `86000` in
  drain mode therefore still warns that the integrator's own bound
  (`SPAWN_INTEGRATE_DRAIN_SECS, 1 s`) is below the deploy's, and the rc-0
  ending reports the bounded-drain outcome rather than the false
  `drained: every gate that was running recorded its verdict` claim.

  **Round 10: the startup-validated environment funnel and the
  startup-truth drain fallback.** The deploy validates
  `$live/spawn.env` with the strict `check_env_file` gate at the deploy
  lock and loads it exactly once at startup through
  `load_checked_env_file`, behind a process-wide `spawn_env_loaded`
  latch initialized to `0` before the EXIT trap is registered;
  immediately after the validated load returns it sets
  `spawn_env_loaded=1`. These hold, landing, and cleanup spawn CLI calls
  — `mission_holds_json`, `release_owned_hold`, `record_finished`, the
  three `hold_landings` hold create/renew calls (the per-call TTL rides an
  `env SPAWN_SOURCE_HOLD_SECS=...` prefix), and the `--main`
  `mission landing` read — go through the `run_with_spawn_env` helper.
  Other post-startup CLI calls — such as `spawn integrate --drain` and
  the staged `spawn.staged init-db` migration — inherit the
  already-loaded exported environment directly and do not re-read the
  file.
  With `spawn_env_loaded=1` the helper execs the command directly in the
  shell that already carries the startup-validated, exported environment,
  so the EXIT cleanup (the exact-id hold release, the hold list and the
  `deploy.finished` record) never re-sources `spawn.env` from disk. A
  mid-build rewrite that the Round 9 `check_env_file` gate rejects inside
  `hold_landings` — for example a `POISON=$(touch ...)` command
  substitution — is therefore never sourced during cleanup: its shell
  metacharacters never execute (the sentinel file is never created), the
  owned hold is still released by its exact CAS id, and
  `deploy.finished ok=false` is still written with the startup database
  URL. On an early exit before the startup load completed (latch still
  `0`), the helper takes the R12 path: `run_with_spawn_env` calls
  `checked_env_python --exec "$live/spawn.env" -- "$@"` instead of
  loading inside a subshell. The same validated helper backs the startup
  `load_checked_env_file` dump, so the startup and early-exit paths share
  one parser. The helper opens `$live/spawn.env` exactly once with
  `os.open(path, os.O_RDONLY | os.O_NONBLOCK)` and immediately verifies
  `stat.S_ISREG(os.fstat(fd).st_mode)` on that same fd before reading: a
  swapped-in FIFO (a `mkfifo` attack) returns from the nonblocking open
  at once and is rejected by the fstat without ever blocking, while
  directories, FIFOs, sockets and devices fail closed with exit 1.
  The same `checked_env_python` engine now serves all four env-file
  helpers — `--check` for `check_env_file`, `--get` for
  `read_env_var_from_file`, `--dump` for `load_checked_env_file` and
  `--exec` for `run_with_spawn_env` — and is defined immediately above
  the reader, so there is exactly one parser, one open guard and one
  grammar for every path. The bytes are read from that fd inside a
  `finally: os.close(fd)` block and rejected above 1 MiB, on a NUL byte
  or on invalid UTF-8; a non-LF split-boundary guard
  (`\v`, `\f`, `0x1c`–`0x1e`, U+0085, U+2028, U+2029) rejects bytes that
  `while IFS= read -r` would not treat as line ends. Line numbering is
  `text.split("\n")` enumerated from 1, exactly matching the shell
  reader. One `validate_line` classifier is shared by `--check`,
  `--dump` and `--exec`: a line ending in CR is rejected with the exact
  `the line ends in a carriage return (CRLF)` reason (the gate never
  silently strips a trailing CRLF CR), a backslash-continued `#`
  comment with `a # comment that ends in a backslash`, an indented or
  column-0 `export ` prefix with `a line that begins with 'export '`, a
  non-assignment with `not NAME=value`, an unclosed quote with the
  matching `opens a single quote` / `opens a double quote` reason, and
  an unquoted value whose characters pass `any(ch.isspace() for ch in
  value)` — Unicode-aware and locale-independent, so U+2003 EM SPACE is
  rejected identically to an ASCII space (R13 P2-2) — or contain one of
  the banned unquoted metacharacters `` $ ` ; & | ( ) < > " ' \ ~ ``
  with `an unquoted value with whitespace`. Messages name only
  `<file>:<number>: <why>`; no byte of any line is ever printed.
  `--check` prints `no <file>` on stdout and exits 1 for a missing
  file, and `<file> is not a regular file` (exit 1) for a FIFO,
  directory, non-regular or unreadable path; `check_env_file` captures
  that line and dies with the owner-hold sentence appended, and the
  deploy keeps exactly two `check_env_file "$live/spawn.env"` call
  sites (the early startup gate and the top of `hold_landings`).
  `--get` is the lenient single-key reader: the same regular-file
  guard (a missing path is the one guard state that still emits a
  protocol stream), then one trailing CR stripped, leading whitespace
  skipped, blank/`#` lines skipped, an optional `export[ \t]+` removed,
  the exact `<key>=` prefix matched, matching outer quotes unwrapped
  when the value is at least two characters, last match wins; the R8
  interior-CR tooth `SPAWN_INTEGRATE_DRAIN_SECS='2\r0'` still returns
  the preserved `2<CR>0`. Since Round 14 it speaks a three-NUL-token
  protocol: a found key (even to an empty value) emits
  `found\0<value>\0END\0` and exits 0; a readable file without the key
  emits `absent\0\0END\0` and exits 0; a missing path emits
  `missing\0\0END\0` and exits 3; any other guard/parse failure (FIFO,
  directory, unreadable, too large, NUL, bad UTF-8, split boundary)
  emits NO output and exits 1. The bash `read_env_var_from_file` opens
  the producer on a dynamic FD (`exec {_rev_fd}< <(checked_env_python
  --get ...)`), captures `_rev_pid=$!`, reads the three tokens with
  `IFS= read -r -d ''`, closes the FD with a redirection-only
  `exec {_rev_fd}>&- || true` (deliberately without `2>/dev/null`: on
  an `exec` with redirections and no command that redirect applies to
  the whole shell and would permanently send stderr to /dev/null,
  silencing every later `die`), and `wait`s the producer for its exit
  status. It returns 0 only for `found`/`absent` with the terminal
  `END` and producer rc 0, propagates rc 3 for `missing`, and returns 1
  for anything malformed — so a swapped FIFO returns in well under a
  second and every required caller appends
  `|| die "could not read <KEY> from <file>"`; optional callers map
  rc 3 to "absent" and still fail closed on rc 1.
  For `--dump` and `--exec` the key policy is now a POSITIVE allowlist
  (Round 14 P1-1 replaces the Round 13 design — an uppercase regex
  `^[A-Z][A-Z0-9_]*$` plus the five lowercase POSIX proxies
  `http_proxy`/`https_proxy`/`no_proxy`/`all_proxy`/`ftp_proxy` and an
  explicit reject set naming the full `BASH_*` / `GROUPS` / `DIRSTACK`
  family). Every line is still fully grammar-validated, but a pair is
  EMITTED only when its key matches `^SPAWN_[A-Z0-9_]+$` — except the
  deploy-private `SPAWN_CONTROLLER_PIN_PID`, which is named and
  refused — or is one of exactly the four libpq-default keys
  `ALLOWED_PG_KEYS = frozenset(("PGPASSFILE", "PGPORT", "PGUSER", "PGDATABASE"))`
  (the same four `config.rs` `libpq_defaults`).
  Everything else that parses — `POSIXLY_CORRECT`, `BASH_ARGV0`,
  `BASH_XTRACEFD`, the whole `BASH_*` family, `PATH`, `LD_*`,
  `verdict_file`, `_lce_*`, `SECONDS`, `UID`, `PGHOSTADDR`, `PGHOST`,
  `PGPASSWORD`, `PGOPTIONS`, `PGSERVICE`, `ANTHROPIC_API_KEY`,
  `RUST_LOG`, arbitrary `foo` — is validated but never emitted and never
  reaches the exec child environment (the inherited real `PATH` is
  still present; only file-forged entries such as a hostile
  `/tmp/evil-bin` are not added). The shared
  `resolve_deploy_pairs(pairs)` is called by exactly the two emit paths
  (`--dump` and `--exec`), so the NUL stream and the child environment
  can never drift. The Bash loader repeats the same two regexes on
  every stream key before any export (with the `_lce_*` loop-index arm
  and the `SPAWN_CONTROLLER_PIN_PID` refusal), and the caller still
  runs `readonly verdict_file` immediately after parsing the positional
  verdict path, so a `verdict_file=...` assignment cannot override the
  record the whole deploy reads even at the Bash level.
  In `--dump` mode the pairs are emitted only after every line validates
  and every key passes policy, as a NUL-delimited stream of `count`,
  then each `key`/`value`, then `END`; `load_checked_env_file` reads the
  count, reads exactly that many pairs with `IFS= read -r -d ''`, and requires the terminal `END`
  marker, so a truncated or failed Python run cannot yield a partial
  stream. The dump producer runs on a dynamic FD via process
  substitution (`exec {_lce_fd}< <(checked_env_python --dump ...)`)
  with `_lce_pid=$!`; every token read feeds a `_lce_read_ok` latch —
  a failed count read, a non-numeric count, a failed/truncated key or
  value read (which breaks the pair loop), or a missing/mismatched
  terminal `END` clears it — after which the FD is closed with a
  redirection-only `exec {_lce_fd}>&- || true` and the loader
  `wait`s the producer into `_lce_rc`. The loader returns 1 BEFORE the
  pre-flight and export whenever `_lce_read_ok` is not 1 or
  `_lce_rc` is nonzero, so a complete-looking stream from a producer
  that exited 7, or a stream cut mid-pair, still produces ZERO partial
  exports. Before any export it runs a pre-flight over every key: the
  `_lce_*` prefix case, the protected-name case (now including
  `spawn_env_failed` and `SPAWN_CONTROLLER_PIN_PID`), and an exact
  attribute-field parse of `declare -p`:
  `_lce_decl=$(declare -p "$_lce_k" 2>/dev/null) || _lce_decl=""`; when
  the declaration is non-empty the attribute field is taken with
  `_lce_attrs=${_lce_decl#declare }` and
  `_lce_attrs=${_lce_attrs%% *}`, and only the plain scalar arms
  `-- | -x) ;;` are accepted; `-i` (integer, e.g. `SECONDS`), `-r`
  (readonly, e.g. `UID`), `-a`/`-A` (arrays), `-n` (namerefs) and any
  combined attribute return 1. A key that does not yet exist has an
  empty declaration and is accepted (the export creates it); the empty
  guard is what lets the startup-scrubbed `SPAWN_DATABASE_URL` be
  created by the load. The old `'declare -'*[raAn]*' '` glob could miss
  `declare -i` variables and false-reject plain scalars whose value
  contains the letter `r` followed by a space; the field parse closes
  both. Only after the whole pre-flight passes does the export loop run
  `export -- NAME=value` per pair. Validation, pre-flight and export are
  separate phases, so a poisoned or swapped file produces ZERO partial
  exports, a file key such as `_lce_i=999` cannot hijack the loader's
  loop index, and a file cannot set `spawn_env_loaded=1` to corrupt the
  latch or override a readonly variable such as `UID`. The implementation
  works with no `.` dot-source, no `eval` and no temp file. Any open,
  fstat, read, size, encoding, boundary, grammar, key-policy, credential,
  pre-flight or export failure makes the loader return 1 before any
  variable is exported.
  The `--exec` path (the latch-0 early-exit / cleanup route) goes further:
  it copies `os.environ` and pops every inherited key whose name starts
  with `PG` — the single `if key.startswith("PG") or key in
  SCRUB_DB_KEYS:` arm removes `PGHOST`, `PGHOSTADDR`, `PGPORT`,
  `PGUSER`, `PGDATABASE`, `PGPASSWORD`, `PGPASSFILE`, `PGOPTIONS`,
  `PGSERVICE`, `PGCONNECT_TIMEOUT` and any future `PG*` libpq variable
  — plus the explicit `SCRUB_DB_KEYS = ("SPAWN_DATABASE_URL",
  "DATABASE_URL", "CREDENTIALS_DIRECTORY")` tuple via `env.pop(key,
  None)`. The startup shell performs the same scrub before the
  authoritative load with the marker-fenced loop over
  `SPAWN_INTEGRATE_DRAIN_SECS`, `SPAWN_DATABASE_URL`, `DATABASE_URL`,
  `CREDENTIALS_DIRECTORY` and the `${!PG@}` prefix expansion (every
  exported `PG*` name); if any `unset` fails — for example a
  `declare -r PGHOSTADDR` — the loop sets `spawn_env_failed=1` and dies
  with the exact `could not scrub inherited variable ... before loading
  $live/spawn.env` message. Only after that does the path apply the
  validated file pairs, resolve credentials with
  `load_credential_secret(cred_dir)`, and exec the requested command via
  `os.execvpe`. The credential helper
  mirrors `crates/spawn-cli/src/config.rs:26-85`: it does not
  `.strip()` the directory (an empty `CREDENTIALS_DIRECTORY` means
  "none"), opens `CREDENTIALS_DIRECTORY/spawn.database-url` with
  `os.O_RDONLY | os.O_NONBLOCK | getattr(os, "O_NOFOLLOW", 0)` (a
  symlink fails with ELOOP), treats `FileNotFoundError` as "none" and
  every other `OSError` as "err", requires `S_ISREG(fstat)`,
  `(cst.st_mode & 0o077) == 0` (owner-only mode), `0 < size <= 65536`,
  valid UTF-8, strips at most one trailing `\n`, and — ONLY inside that
  `if secret.endswith("\n"):` branch — strips one trailing `\r`;
  a bare trailing CR with no LF therefore survives and is rejected by
  the control-byte check (Round 14 P2-1, mirroring `config.rs:71-75`),
  which rejects an empty secret or any embedded `\n` / `\r` / NUL. In
  `--dump` an "err" credential exits 1 and an "ok" secret replaces every
  emitted `SPAWN_DATABASE_URL` pair (or is appended), matching the
  config.rs precedence so `pg_dump` and the CLI use the exact same
  database; in `--exec` an "err" exits 1, "none" requires a non-blank
  file-established `SPAWN_DATABASE_URL`, and otherwise the helper exits 1 WITHOUT exec, so
  the requested CLI never runs even under the EXIT trap's `set +e`; an
  inherited caller database URL can never be substituted for the file's
  source, and this holds even when the caller already exports a
  `DATABASE_URL` (or `SPAWN_DATABASE_URL`), because those keys are
  scrubbed before the file pairs are applied and the file must
  re-establish the source. The `spawn_env_failed` latch is initialized
  to `0` beside `spawn_env_loaded=0` before `trap on_exit EXIT`; when
  the authoritative `load_checked_env_file "$live/spawn.env"` refuses
  the startup file the load block sets `spawn_env_failed=1` and dies,
  and `run_with_spawn_env` then returns 1 immediately for every EXIT
  trap cleanup call instead of re-opening the rejected file through
  `--exec`; with `spawn_env_loaded=1` the helper takes the direct
  `"$@"` fast path. The `SPAWN_SOURCE_HOLD_SECS` TTL
  lookup in `hold_landings` uses the pure
  `read_env_var_from_file` NUL-token reader instead of a sourcing subshell.

  **Round 13 (Mac24 Codex CR R12 closure):** the five blocking P1s and
  both P2s are closed permanently by the unified engine above: P1-1 is
  the attribute-field `declare -p` pre-flight (no glob false negatives
  or false positives, zero partial exports); P1-2 is the uppercase /
  five-proxy key allowlist plus the explicit special-variable reject set
  and `readonly verdict_file`; P1-3 is the Rust-parity
  `load_credential_secret` with `O_NOFOLLOW` / mode-`0077` / size /
  UTF-8 / single-line checks and dump-time URL override; P1-4 is the
  `spawn_env_failed` latch that makes cleanup calls return 1 without a
  child after a rejected startup load; P1-5 is the `O_NONBLOCK` +
  `S_ISREG` guard shared by all four paths so a `mkfifo` fails closed
  in under a second; P2-1 is the four bad credential forms (symlink,
  `0644`, empty, multiline) rejected by both `--dump` and `--exec`;
  P2-2 is Unicode-aware `str.isspace()` rejection of U+2003 EM SPACE
  identically by `check_env_file` and `load_checked_env_file`.
  Separately, the `stop_integrator` short-bound diagnostic no longer reads
  the live `SPAWN_INTEGRATE_DRAIN_SECS` shell variable in the
  persisted-unset branch: it uses the startup caller capture
  (`integrate_drain_env=set` with `integrate_drain_env_val`, so a caller
  `SPAWN_INTEGRATE_DRAIN_SECS=60` still derives `own=60`) and otherwise
  the integrator's compiled default `own=7200`. The persisted-unset
  fallback is immune to a mid-build refresh: a refresh that exports
  `86000` after the startup capture cannot move the diagnostic, because
  with no persisted key and no caller override the running integrator is
  still credited with its `7200` default; `SPAWN_DEPLOY_DRAIN_SECS=8000`
  then still produces the truthful
  `SPAWN_INTEGRATE_DRAIN_SECS, 7200 s) is below the deploy's (8000 s)`
  warning and the false `drained: every gate that was running recorded
  its verdict` line stays absent.

  **Round 14 (Mac24 Codex CR R13 closure):** all seven P1s and both P2s
  from the R13 High CR are closed by the contracts above and exercised
  by a standalone 153-assertion behavioral suite (`deploy/test-deploy.sh`
  R14 block, teeth R14-1..R14-9) run against the extracted real function
  bodies: P1-1 is the positive `^SPAWN_[A-Z0-9_]+$` allowlist plus the
  four `PGPASSFILE`/`PGPORT`/`PGUSER`/`PGDATABASE` keys, with
  `SPAWN_CONTROLLER_PIN_PID` refused and every other valid key
  validated-but-never-emitted through the one shared
  `resolve_deploy_pairs`; P1-2 is `check_env_file` capturing both the
  validator message and exit status with the
  `could not validate <file> (validator exited <rc>)` fallback and the
  class-only `no <path>` / `<path> is not a regular file` /
  `<path> cannot be validated (<class>)` messages; P1-3 is the
  three-token `found\0<value>\0END\0` / `absent\0\0END\0` /
  `missing\0\0END\0` protocol over the dynamic-FD reader with producer
  `wait` status and the required/optional caller rc mapping (three
  phase2 edge-auth readers, `sync_node_edge_env` and
  `read_unit_env_setting` map rc 3 to absent); P1-4 is resolution from
  the LAST `CREDENTIALS_DIRECTORY` via `load_credential_secret(cred_dir)`
  setting the one startup `SPAWN_DATABASE_URL`, while the directory key
  itself never matches the allowlist and never reaches the child env, so
  a mid-build credential swap is seen by a fresh resolution but the
  long-lived startup shell and its DB children keep the original URL;
  P1-5 makes credential status "err" and missing/blank URL sources exit
  1 before `spawn_env_loaded=1` and before any `pg_dump`; P1-6 is the
  marker-fenced startup scrub loop (`${!PG@}` prefix expansion) plus the
  Python `key.startswith("PG")` / `SCRUB_DB_KEYS` layer; P1-7 is the
  new `--db-exec -- <cmd...>` dispatch and the `deploy_with_db` wrapper
  used by both DB sites (the landing cutover `psql` with
  `PGOPTIONS='-c default_transaction_read_only=on'` and
  `pg_dump -Fc -f "$dump"`), which takes the URL only from the
  startup-resolved `SPAWN_DATABASE_URL`, parses both `postgres://` URIs
  (`parse_db_uri`: percent-decode with `urllib.parse.unquote`, never
  `unquote_plus`, so `+` stays a literal plus; the percent-encoded
  `%70assword` key decodes to the exact `password` and is captured and
  omitted; case variants `Password`/`PASSWORD`/`%50assword` fail;
  double passwords are last-wins; `#` and `+` survive verbatim in
  values; query overrides userinfo) and strict libpq key=value conninfo
  (`parse_db_conninfo`: ASCII whitespace, `=` around optional spaces,
  single-quote honoring `\\` and `\'`, unquoted backslash escaping the
  next byte, mixed-case `PASSWORD` rejected, clean result rebuilt as
  `keyword='...'` with `\` and `'` escaped), hands the password to the
  child only via `PGPASSWORD` (popping an inherited one when the target
  carries no password), forces `PGCONNECT_TIMEOUT=10`, and appends
  `-w -d <clean>` to the client argv — the secret never appears in
  argv; empty/whitespace/NUL URLs, unparseable targets and a clean
  result that is empty or starts with `-` exit 1 without exec, an
  `OSError` from `os.execvpe` exits 127, and a malformed dispatch
  (`--db-exec` without `--`, `--db-exec bogus`, or no command) returns
  2. The R14 matrix records the exact child argv (NUL-delimited,
  including `$0`) and env with a recorder wrapper for seven parser cases
  and four fail-closed cases, plus the three rc-2 dispatch cases.
  P2-1 is the nested CR strip (a bare trailing CR is rejected as a
  control byte; CRLF strips to the exact secret); P2-2 is the loader
  `_lce_read_ok` latch plus the producer `wait`/rc gate and the
  corrected redirection-only FD close that keeps the shell stderr alive
  for every later `die`.
  The engine and the Rust CLI share the SAME credential grammar and
  owner-only mode contract in `crates/spawn-cli/src/config.rs:26-85`
  (non-empty valid UTF-8, nested LF plus the optional one-trailing-CR
  strip with a bare CR rejected, embedded `\n`/`\r`/`\0` control bytes
  rejected, the `CREDENTIALS_DIRECTORY` lookup and the
  `(cst.st_mode & 0o077) == 0` owner-only mode check), but the deploy
  Python engine adds boundary guards the Rust loader does not impose:
  the env-file reader opens one FD with
  `os.O_RDONLY | os.O_NONBLOCK` and requires
  `stat.S_ISREG(os.fstat(fd).st_mode)` (so a `mkfifo`, directory,
  socket or device fails closed before a line is parsed), caps an env
  file at 1 MiB and a credential at 64 KiB, opens credentials with
  `os.O_NOFOLLOW` (a symlink fails with ELOOP), and applies the
  `.strip()` non-blank gate to the resolved DB source. The Rust
  `crates/spawn-cli/src/config.rs:26-85` loader is NOT looser about file
  type: its `fs::symlink_metadata` check already rejects a symlink or a
  non-regular file (including a FIFO, directory, socket or device) when
  present at the credential path (`meta.file_type().is_symlink() ||
  !meta.is_file()` -> "must be a regular file"), and its mode rule is the
  same owner-only check. The two concrete boundary differences are
  narrower than the old wording implied. (1) Rust uses the two-step
  `symlink_metadata` followed by `fs::read`, so a replacement window
  opens between the metadata check and the read: an actor who can swap the
  path or its inode in that gap can make the later `fs::read` open a
  different file than the one metadata validated. The deploy engine instead
  opens ONE descriptor with `os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW`
  and requires `stat.S_ISREG(os.fstat(fd).st_mode)` on that exact
  descriptor before reading, so the inode checked by `os.fstat(fd)` is the
  one the read consumes and `O_NOFOLLOW` refuses a symlink at open time;
  there is no metadata-then-read replacement window. (2) Rust imposes no
  byte-size cap of its own on the credential file (it rejects only a
  zero-length file), whereas the deploy Python engine enforces a 64 KiB cap
  on `spawn.database-url` and a 1 MiB cap on `spawn.env`, on top of the
  deploy-side `.strip()` non-blank gate. The two layers therefore accept
  the same credential grammar and BOTH reject a symlink/FIFO/non-regular
  file at the boundary; the deploy layer is strictly stricter in
  descriptor binding (the single-FD `os.fstat`/`S_ISREG` check closes the
  replacement window) and in the explicit size and blank-content caps.
  This is a deliberate deploy-side hardening, not a claim that the two
  implementations share one opening/capping mechanism.

  **Round 15 (Mac24 Codex High CR R14 closure):** all three P1s and both
  P2s from the R14 High CR on `a3b3aab` are closed and exercised by a
  standalone 110-assertion behavioral suite (`deploy/test-deploy.sh` R15
  block, teeth R15-1..R15-5) run against the extracted real function
  bodies plus children that source the whole `deploy/deploy.sh`:
  P1-1 removes the old `[ ! -f ... ] || [ ! -r ... ]` pre-skip from
  `read_unit_env_setting`; the unified `read_env_var_from_file` engine
  now classifies every `EnvironmentFile` path directly — reader rc 3
  (missing/ENOENT, including a dangling symlink) continues to the next
  file and keeps the unit/default address, rc 0 adopts a non-empty value,
  and ANY other nonzero (rc 1: `chmod 000` EACCES, FIFO/directory/socket
  via `S_ISREG`, corrupt/NUL/non-UTF-8/oversized content or a producer
  failure) emits the exact
  `deploy: precheck failed: cannot read <key> from <file> (reader exit <rc>)`
  diagnostic on stderr and returns 1. All five restart read sites now
  propagate with `|| return` — the three in
  `restart_legacy_rollback_units` (`spawn-serve.service`,
  `spawn-node-gateway.service`, `spawn-jev-relay.service`) and the two in
  `restart_go_uds` (`spawn-node-edge.service`, `spawn-node-gw.service`),
  with the address out-vars initialized to empty — so under `set +e -u`
  (nounset still on) the step fails, the caller chain returns, and the
  EXIT trap still runs `release_hold` and `record_finished` with the
  propagated status; the R15-2 teeth prove every site, the all-good
  happy paths (rc 0, trap status 0), the exact diagnostics and zero
  `unbound variable` aborts. P1-2 makes `resolve_deploy_pairs` resolve
  the winning DB source once (`db_source = secret if cred_status == "ok"
  else db_url`) and apply ONE non-blank gate,
  `if db_source is None or not db_source.strip(): return None`, to BOTH
  branches: a whitespace-only credential secret such as `"   \n"` or
  `"\t \n"` — which `load_credential_secret` accepts as a non-empty
  valid UTF-8 string exactly like the Rust loader in
  `crates/spawn-cli/src/config.rs:26-85` (unstripped
  `CREDENTIALS_DIRECTORY`, absent-as-none, non-symlink regular file,
  mode `&0o077 == 0`, non-empty valid UTF-8, nested LF plus optional
  one trailing CR strip with a bare CR rejected, embedded `\n`/`\r`/`\0`
  rejected) — now fails `--dump` rc 1 with an empty stream (the startup
  loader latches `spawn_env_failed=1` and never sets
  `spawn_env_loaded=1`, exporting nothing) and `--exec` rc 1 with the
  child never launched; this `.strip()` rejection is a deliberate
  deploy-side STRICTER gate than the Rust parity contract, not a parity
  change. P1-3 replaces the str round-trip `_pg_unquote` with
  `_pg_unquote_bytes` built on `urllib.parse.unquote_to_bytes`, so a
  password such as `%ff%80+a%26b` decodes to the exact bytes
  `ff 80 2b 61 26 62` (`%ff`/`%80` stay raw, `+` stays a literal plus,
  `%26` is `&`) with no UTF-8 decode/re-encode and therefore no U+FFFD
  `ef bf bd` replacement; a decoded NUL rejects the component.
  `parse_db_uri` decodes the userinfo password and every query KEY to
  bytes (`k_bytes = urllib.parse.unquote_to_bytes(k_raw)`), rejects NUL
  keys, captures only the exact `k_bytes == b"password"` value (bytes),
  and fails closed on any case variant via `k_bytes.lower() ==
  b"password"` (so `%50assword`, whose `%50` is uppercase `P`, exits 1);
  `parse_db_conninfo` returns `os.fsencode(pg_pass)` for the strict
  key=value branch so a raw non-UTF-8 conninfo password round-trips via
  surrogateescape; `mode_db_exec` builds `envb = dict(os.environb)`,
  forces `envb[b"PGCONNECT_TIMEOUT"] = b"10"`, sets or pops
  `envb[b"PGPASSWORD"]` with the raw bytes and calls
  `os.execvpe(cmd[0], cmd + ["-w", "-d", clean_url], envb)`. The R15-4
  recorder teeth assert the child's `os.environb[b"PGPASSWORD"]` is
  exactly `b"\xff\x80+a&b"` for both the userinfo and `?password=`
  forms under the ambient UTF-8 locale AND under
  `LC_ALL=C PYTHONCOERCECLOCALE=0`, with no `ef bf bd` anywhere and the
  raw secret bytes and percent text absent from the NUL-delimited argv;
  `%c3%a9` stays `c3 a9` and the conninfo raw-byte case matches too.
  P2-1 hardens BOTH dynamic-FD opens against allocation/pipe failure:
  `read_env_var_from_file` declares `_rev_fd`/`_rev_pid` and wraps the
  open as `if ! exec {_rev_fd}< <(checked_env_python --get "$file"
  "$key" 2>/dev/null); then` (reset out/found and `return 1` on
  failure, then `_rev_pid=$!`), and `load_checked_env_file` declares
  `_lce_fd`/`_lce_pid`/`_lce_rc`/`_lce_read_ok` and wraps its dump open
  as `if ! exec {_lce_fd}< <(checked_env_python --dump "$_lce_file"
  2>/dev/null); then return 1; fi` followed by `_lce_pid=$!`; the outer
  redirection-only `exec` never carries `2>/dev/null` (only the producer
  inside the process substitution does), so a failed FD allocation under
  `set -euo pipefail` cannot trip errexit and permanently silence the
  shell stderr. The R15-5 probe runs the real extracted functions in a
  child with `ulimit -n 10` (the threshold where dynamic-FD duplication
  fails with `redirection error: cannot duplicate fd`): the reader
  returns 1 with `OUT=[] FOUND=[0]` and a caller latch, the loader
  returns 1 with `spawn_env_failed=1` and no export, and a subsequent
  `echo >&2` still reaches stderr. P2-2 is this honest parity
  documentation: the Rust loader in `crates/spawn-cli/src/config.rs:26-85`
  opens the credential with two steps (`symlink_metadata` then
  `fs::read`) and imposes no `64 KiB`/`1 MiB` caps of its own, whereas
  the deploy Python engine uses a single FD opened
  `O_RDONLY|O_NONBLOCK|O_NOFOLLOW` plus `os.fstat`/`S_ISREG` (blocking
  FIFO/swap/device and symlink redirects before any read), a `64 KiB`
  credential cap and a `1 MiB` env-file cap; the deploy guards are
  strictly stricter at the boundary while preserving the same accepted
  secret grammar, and the R15 `db_source.strip()` whitespace gate is the
  one intentional behavioral tightening on top.
  **Round 16 (Mac24 Codex High CR R15 closure):** the two P1 ordering
  defects and the one P2 documentation contradiction from the R15 High CR
  on `56c70dfd` are closed by one surgical commit touching only
  `deploy/deploy.sh`, this README and `deploy/test-deploy.sh`, with a
  dedicated R16 behavioral block (R16-1..R16-3) in the offline suite.
  P1-1 resolves every readiness address BEFORE stopping the serving
  fronts in BOTH switch paths. The legacy path is built on one
  `phase2_rollback_needed()` predicate (the rollback marker is present
  OR any of the seven Phase 2 units
  `spawn-node-edge.path/.socket/.service`, `spawn-node-gw.service`,
  `spawn-node-out.service`, `spawn-core.socket/.service` is running).
  R16 gated the three legacy address reads on that predicate and shared
  the single decision with `stop_phase2_units_if_active`; Round 18
  (see the Round 18 note below) superseded that gating: the reads are
  now UNCONDITIONAL and the predicate is sampled exactly once inside
  the stop function itself, which is the final contract. In the final
  code `restart_legacy` always pre-resolves
  `spawn-serve.service` (`SPAWN_SERVE_ADDRESS`, default
  `127.0.0.1:8787`, from `$live/spawn.env`), then samples
  `unit_state` for `spawn-node-gateway.service` and
  `spawn-jev-relay.service` and skips the address read only for the
  exact `not-found inactive` / `not-found failed` states (an
  uninstalled optional front whose rollback restart is rc 5); every
  read appends `|| return`, so an unreadable/FIFO/corrupt
  `EnvironmentFile=-...` aborts BEFORE any Phase 2 `stop`, before the
  marker is written and before `systemctl --user restart spawn-loop
  spawn-integrate spawn-serve`. The three addresses are passed positionally to `restart_legacy_rollback_units "$serve_addr" "$gw_addr" "$jev_addr"`; a positional (pre-resolved) call uses the
  values directly with no TOCTOU re-read and fails closed on an empty
  serve address, while the zero-argument form keeps the old in-function
  reads (gw/jev still inside the rc-0 branch) so direct 0-arg callers
  and the R15-2 teeth stay valid. In `restart_go_uds`
  the `spawn-node-edge.service` read (`"$(node_edge_env_path)"`,
  `SPAWN_SERVE_ADDRESS`, `127.0.0.1:8787`) and the
  `spawn-node-gw.service` read (`$HOME/.config/spawn/node-gw.env`,
  `SPAWN_NODE_GATEWAY_LISTEN`, `127.0.0.1:18096`) now run immediately
  after `sync_node_edge_env` and BEFORE `restart spawn-core.service`,
  `write_phase2_rollback_marker` and the `stop_together` legacy-front
  stops; the duplicate late reads after the Go-front restart are
  deleted, and the readiness waits use the pre-cutover addresses. The
  R16-1 children use a state-aware mock `systemctl` and assert zero
  stop/restart side effects and no marker on every bad-file arm, plus
  the uninstalled-gateway arm that stays unblocked and the all-good
  happy paths. P1-2 preserves literal URI password bytes under
  non-UTF-8 locales: `_pg_unquote_bytes` now evaluates
  `urllib.parse.unquote_to_bytes(os.fsencode(raw))` and the query-key
  decode uses `urllib.parse.unquote_to_bytes(os.fsencode(k_raw))`. The
  locale mechanism is stated precisely rather than conflating `LC_ALL=C`
  with Latin-1: under a Latin-1 / ISO-8859-1 / ISO-8859-15 filesystem
  encoding the raw UTF-8 bytes of `café` (`63 61 66 c3 a9`) are decoded
  one byte-at-a-time into two Latin-1 code points (`U+00C3 U+00A9`), and
  feeding that `str` straight to `unquote_to_bytes` would double-encode it
  to `c3 83 c2 a9`; under `LC_ALL=C` Python may instead use UTF-8 mode
  (even with `PYTHONCOERCECLOCALE=0`), or with UTF-8 mode disabled use
  the ASCII codec with `surrogateescape`, preserving each non-ASCII byte
  as a lone surrogate. Calling `os.fsencode(...)` BEFORE
  `urllib.parse.unquote_to_bytes(...)` recovers the exact original POSIX
  bytes uniformly across the UTF-8, ASCII/`surrogateescape` and
  Latin-1/ISO-8859-1 cases, so the password reaches
  `os.environb[b"PGPASSWORD"]` as the exact
  `636166c3a9ff802b31` (literal `c3 a9`, then `%ff%80` → `ff 80`,
  literal `+` → `2b`, trailing `1`) — never the double-encoded
  `636166c383c2a9...`; the R16-2 matrix records the child env under
  ambient UTF-8 and under `LC_ALL=C PYTHONCOERCECLOCALE=0`, and runs
  an explicit `LC_ALL=en_US.iso885915` extracted-engine tooth on the
  real `_pg_unquote_bytes`/`parse_db_uri`. P2-1 is the reconciled
  guard-parity paragraph immediately above: the shared credential
  grammar and owner-only mode rules with
  `crates/spawn-cli/src/config.rs:26-85` are stated consistently, and
  the R15 paragraph's two contradictory overclaims (a strictness-parity
  assertion about the Rust loader, and a blanket redirect claim for
  FIFO/symlink/oversized files) are removed rather than repeated. The
  deploy-only single-FD
  `O_RDONLY | O_NONBLOCK` + `O_NOFOLLOW` + `os.fstat(fd).st_mode`/
  `S_ISREG` guards, the `1 MiB` env / `64 KiB` credential caps and the
  `.strip()` non-blank gate are contrasted with the Rust two-step
  `symlink_metadata` + `fs::read` loader that imposes no
  `1 MiB`/`64 KiB` size cap of its own.
  **Round 17 (Mac24 Codex High CR R16 closure):** the SOLE remaining P1
  and both P2s from the R16 High CR on `e39194d51` are closed by one
  surgical commit touching only `deploy/deploy.sh`, this README and
  `deploy/test-deploy.sh`, with a dedicated R17 behavioral block
  (R17-1..R17-2) in the offline suite. Its P1 closed the single-decision
  race as the code stood at R17: `restart_legacy` sampled
  `phase2_rollback_needed` EXACTLY ONCE into `rollback_needed=0/1` (the
  same preflight that gated the three readiness-address reads) and passed
  that decision positionally to
  `stop_phase2_units_if_active "$rollback_needed"`; the stop function
  accepted an optional `[preflight_needed]` argument, derived
  `phase2_stopped` solely from `$1` (`[ "$1" != 1 ] ||
  phase2_stopped=1`) and never re-sampled the predicate, and on the
  carried `0` returned immediately writing ZERO rollback marker and
  stopping ZERO Phase 2 units; the zero-argument form kept the R16
  self-sampling behavior for direct/external callers and the R15-2 teeth.
  Mac24 Codex High CR R17 on `e6cfeea2` found the residual hole in that
  contract: a FALSE preflight skipped address pre-resolution entirely and
  the carried-`0` early return skipped the grouped edge/core stops, so a
  Phase 2 activation racing the legacy restart (the Go edge socket/path
  claiming `127.0.0.1:8787`) was neither address-checked nor torn down.
  Round 18 replaces the carry/early-return contract with unconditional
  pre-resolution plus always-issued grouped stops (see the Round 18 note
  below); the old R17-1 carry tooth was rewritten into the R18-a/R18-b
  race teeth, while the R17-2 tooth and the `pre_resolved` latch it
  guards survive byte-for-byte. Inside
  `restart_legacy_rollback_units` the late `read_unit_env_setting` calls
  are confined STRICTLY to the zero-argument caller via a `pre_resolved`
  latch: a positional (pre-resolved) call never reads a file after the
  stop and fails closed with `return 1` if any expected address is empty
  (the gateway/jev empty checks stay inside the rc=0 branch, so an rc=5
  uninstalled unit is unaffected); the 0-arg path keeps the in-function
  reads and the R15-2 propagation teeth. The surviving R17-2 tooth proves
  `restart_legacy_rollback_units "" "" ""` and
  `restart_legacy_rollback_units "127.0.0.1:8787" "" ""` (gateway
  restart rc 0) return 1 without calling `read_unit_env_setting`, while
  the 0-arg call still performs the three in-function reads; the
  original R17-1 tooth asserted the now-superseded carry contract and is
  replaced by the R18 teeth. P2-1 corrects
  the Rust parity paragraph: `crates/spawn-cli/src/config.rs:26-85` ALSO
  rejects a symlink or non-regular file (including a FIFO) at its
  `fs::symlink_metadata` check; the only two real differences are the
  metadata-then-`fs::read` replacement window (closed by the deploy
  single-FD `os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW` plus
  `os.fstat(fd)` descriptor binding on the exact descriptor) and the
  absence of a Rust byte-size cap versus the deploy `64 KiB` credential /
  `1 MiB` env caps plus the `.strip()` non-blank gate. P2-2 corrects the
  locale explanation in both `_pg_unquote_bytes` and this README: under
  Latin-1 / ISO-8859-1 / ISO-8859-15 the raw UTF-8 bytes `c3 a9` decode
  into the two code points `U+00C3 U+00A9` and `unquote_to_bytes(str)`
  double-encodes them to `c3 83 c2 a9`; under `LC_ALL=C` Python either
  uses UTF-8 mode (even with `PYTHONCOERCECLOCALE=0`) or the ASCII codec
  with `surrogateescape`; calling `os.fsencode(...)` before
  `urllib.parse.unquote_to_bytes(...)` recovers the exact original POSIX
  bytes uniformly across the UTF-8, ASCII/`surrogateescape` and
  Latin-1/ISO-8859-1 cases.
  **Round 18 (Mac24 Codex High CR R17 closure):** the SOLE remaining P1
  from the R17 High CR on `e6cfeea2` is closed by one surgical commit
  touching only `deploy/deploy.sh`, this README and
  `deploy/test-deploy.sh`, with a dedicated R18 behavioral block
  (R18-a..R18-d) in the offline suite; the R17-2 latch teeth and all
  R7-R16 tests stay green. The exact final legacy ordering is: (1)
  `restart_legacy` UNCONDITIONALLY pre-resolves the three readiness
  addresses before any stop — `spawn-serve.service`
  (`SPAWN_SERVE_ADDRESS`, default `127.0.0.1:8787`, from
  `$live/spawn.env`), and, unless `unit_state` reports the exact
  `not-found inactive` / `not-found failed` state,
  `spawn-node-gateway.service` (`SPAWN_NODE_GATEWAY_LISTEN`, default
  `127.0.0.1:18096`, from `$HOME/.config/spawn/node-gateway.env`) and
  `spawn-jev-relay.service` (`JEV_RELAY_ADDRESS`, default
  `127.0.0.1:8790`); every read appends `|| return`, so an
  unreadable/FIFO/directory EnvironmentFile or a failing `unit_state`
  aborts `restart_legacy` with rc 1 BEFORE any stop, marker write or
  legacy restart (R18-c proves this with real `chmod 000` and `mkfifo`
  EnvironmentFiles against the real sourced `deploy.sh`). (2)
  `stop_phase2_units_if_active` takes NO preflight argument and samples
  `phase2_rollback_needed` EXACTLY ONCE; when the sample is true it
  writes `phase2-rollback.pending` before any stop. (3) The grouped
  `stop_together spawn-node-edge.path spawn-node-edge.socket
  spawn-node-edge.service` trio and the grouped `stop_together
  spawn-core.socket spawn-core.service` pair are ALWAYS issued, even
  when the single sample was false and `phase2_stopped` stays 0;
  `stop_together` filters `not-found`/`masked` units before invoking
  systemctl, so a host with no Phase 2 installed emits no `systemctl
  stop` call — this guarantees a racing Go edge socket/path is torn down
  before the legacy serve binds `127.0.0.1:8787`. (4) The
  `spawn-node-gw.service` / `spawn-node-out.service` loop stops each
  running unit and, when one is running while the sample was false,
  latches `phase2_stopped=1` and writes the marker mid-stop; the
  R18-b false-then-true/mid-stop activation tooth proves the addresses
  were already resolved, the stops are clean, the marker is written,
  `restart_legacy_rollback_units` receives the three resolved
  addresses and ZERO late file reads occur. (5) After
  `systemctl --user restart spawn-loop spawn-integrate spawn-serve`,
  `phase2_stopped=1` drives the unchanged R17 `pre_resolved` call
  `restart_legacy_rollback_units "$serve_addr" "$gw_addr" "$jev_addr"`
  and the marker removal; with `phase2_stopped=0` no rollback-unit
  restart and no marker handling occurs. The R18-a predicate-FALSE tooth
  asserts all three addresses are still resolved, both grouped stops
  still run with the exact grouped argument vectors, the marker is
  never written, the legacy trio restarts and RBU is not called;
  R18-d keeps the R17-2 cases (`rbu "" "" ""` and
  `rbu "127.0.0.1:8787" "" ""` → rc 1/0 with zero reads; the 0-arg
  call → rc 0 with exactly three in-function reads) and the R16
  ordering children green.
- **`drain` (children mode / fail-closed) and `now` (completing a pending
  deploy):** the deploy first runs `spawn integrate --drain` and waits up
  to `SPAWN_DEPLOY_DRAIN_SECS` (a whole number from 1 to 85800: drain plus
  the 600 s hold margin must fit the 86400 s hold cap), then sends SIGKILL
  to the integrator's main process before `systemctl --user stop`
  (`stop_unit_now`), so the drain's bound is its whole wait. The pending
  path stops immediately without a drain: a gate landing on the pending
  deploy's head would move main past it.

In every mode the deploy holds landings first (`spawn mission hold` under
the integrator's landing lock: `--if-unheld` for a fresh hold and
`--expect-hold <id>` for renewals; the hold this deploy owns is released by
its exact id on every exit, and a newer replacement hold is left intact).
On a first rollout whose live binary still lacks the hold-CAS flags, the
freshly built `spawn.staged` provides them; a pending completion whose pending
record names an older pre-CAS head (for example a deploy started before the
CAS flags landed) still archives the **checked-out HEAD** (`git archive
"$(git rev-parse HEAD)"`, built with `SPAWN_BUILD_SHA` set to its 12-char
short SHA) into `spawn.staged` and completes the pending deploy with that
CAS-capable binary; the pending record's own 40-hex name is only used in
validation and diagnostics, and a dirty tracked tree or a non-40-hex pending
name fails closed.

A plain `systemctl --user restart spawn-integrate` (self-upgrade.sh's,
after its own `--drain`) still drains whatever the integrator runs then,
for up to `TimeoutStopSec`.

Install: copy to `~/.config/systemd/user/`, then
`systemctl --user daemon-reload && systemctl --user enable --now spawn-loop spawn-integrate spawn-serve spawn-jev-relay spawn-jev-relay.path spawn-model-relay`.

### Installed units follow the deployed commit

Installing and enabling a unit is the owner's step, once (above, and each
unit's section). After that every deploy keeps it current:
`deploy/deploy.sh` runs `deploy/sync-units.sh --apply` with the deployed
controller's `deploy/systemd` once main moved, before the services restart.
Each unit installed in `~/.config/systemd/user` that differs from the
commit's file gets it (mode kept), then one `daemon-reload`; a changed
`.timer` or `.path` is try-restarted, `spawn-loop`, `spawn-integrate` and
`spawn-serve` restart with the deploy, a relay whose unit changed is
try-restarted, and any other changed service is named with the restart that
applies it (a oneshot takes it at its next run). A unit the commit has and
the host has not installed is named, never installed. Before this, nothing
installed a unit after the first time, so `spawn-maintenance.service` kept
`SPAWN_MAINTENANCE_SCRATCH_AGE_MIN=180` for two weeks after main removed it
(issue #98). To look without changing anything:

```sh
bash ~/.local/share/spawn-rsi/controllers/spawn/deploy/sync-units.sh --check \
  ~/.local/share/spawn-rsi/controllers/spawn/deploy/systemd   # exit 1: something to install or to list
```

It prints names only, never a unit's text; `diff -u <installed> <commit's>`
by hand shows a difference. Not installed on purpose today:
`spawn-agent-presence-upload` (off by default, the owner's decision to send)
and `spawn-backup-restore-drill` (the combined drill, after 149b:
[deploy/backup](../backup/README.md)).

**Host-local units and drop-ins** are the host's own and never synced: an
installed `spawn-*` unit with no file here, and every drop-in
(`spawn-*.service.d/*.conf`). Each is listed with its reason in
[`host-local`](host-local); the sync names any that is not (a `--check`
exits 1 for it). Keep the list short: a unit or setting every host needs
belongs in this directory (as `SPAWN_FEATURE_ROOT`, once a drop-in, is now in
`spawn-serve.service`).

The relays' scripts run from `~/.local/share/spawn-rsi/bin/`, installed by
hand the first time; after that `deploy.sh` installs a changed relay script and try-restarts its unit (a unit that is not installed is skipped). The model relay:

```sh
install -m 755 scripts/model-relay.py ~/.local/share/spawn-rsi/bin/
python3 -I scripts/model-relay-test.py        # self-test, loopback only
cp deploy/systemd/spawn-model-relay.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now spawn-model-relay
curl -s http://127.0.0.1:8791/healthz         # {"ok":true}
journalctl --user -u spawn-model-relay -n 5   # the upstream hosts it routes to
```

Then point the loop at it: `SPAWN_MODEL_RELAY=http://127.0.0.1:8791` in
`spawn.env`, and restart `spawn-loop` (agents keep running,
`KillMode=process`). Unset or `off`, engines run on Claude Code's own
settings and cheap tasks fail. The loop checks the relay before every Claude
start: while it is down, default engines start without it (a tick warning)
and cheap starts fail; engines already running keep the settings they
started with. `SPAWN_CHEAP_MODEL` (default `deepseek-flash`) and
`SPAWN_SMALL_MODEL` (default `deepseek-flash`) go in `spawn.env` too. The relay's gateway is `MODEL_RELAY_UPSTREAM`, else the
`env.ANTHROPIC_BASE_URL` of `~/.claude/settings.json` read at start.
Configuration lives in `~/.local/share/spawn-rsi/spawn.env` (KEY=VALUE),
including `SPAWN_SUPERVISOR=1`, `SPAWN_MISSION_FILE`, and `SPAWN_SERVE_ADDRESS`
with `SPAWN_SERVE_TOKEN` when the UI serves the LAN (a URL-safe secret, e.g.
`openssl rand -hex 32`). `SPAWN_SERVE_OPEN_NETWORKS` (e.g. `192.168.31.0/24`)
lets the owner's intranet read without the token, by the server's address
(`http://192.168.31.112:8787/`); a client elsewhere (Tailscale, a container)
still needs it.

The node gateway (`spawn-node-gateway.service`) runs the binary `deploy.sh`
builds with `spawn` and installs as `~/.local/share/spawn-rsi/bin/spawn-node-gateway`
(rollback copy `spawn-node-gateway.prev`); a deploy try-restarts it when the
binary or its unit changed, and skips it while the unit is not installed. Its
one secret is `SPAWN_NODE_GATEWAY_DATABASE_URL`, the restricted
`spawn_node_gateway` login `spawn init-db` creates (it may only call the
`spawn_node_gw_*` functions), in `~/.config/spawn/node-gateway.env` (0600,
written without echoing it); never `spawn.env`, so the gateway never holds the
owner's database URL. Per-host overrides (`SPAWN_NODE_GATEWAY_LISTEN`,
`SPAWN_NODE_GATEWAY_CELLS`, `SPAWN_NODE_GATEWAY_PUBLIC_PREFIX`) go in the same
file, read after the unit's defaults. The primary key
(`~/.config/spawn/node-gateway.pk8`, 0600) is created on first start.

```sh
mkdir -p -m 755 ~/.local/share/spawn-rsi/node-artifacts ~/.local/share/spawn-rsi/node-results
# write ~/.config/spawn/node-gateway.env (0600): SPAWN_NODE_GATEWAY_DATABASE_URL=...
cp deploy/systemd/spawn-node-gateway.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now spawn-node-gateway
journalctl --user -u spawn-node-gateway -n 5   # listen address, cells, public primary key
```

### Socket activation, drain and reload (opt-in per host)

`spawn-serve`, `spawn-node-gateway` and `spawn-core` stop gracefully and
reload in place:

- **SIGTERM drains** (a stop, a restart, a deploy). Streams are told
  `retry: 250` then `event: restart`, so the page reconnects within a
  quarter second with its `Last-Event-ID` (nothing is lost up to 500
  events). The answers under way get up to 10 s, then the process exits 0
  (`KillMode=mixed`, `TimeoutStopSec=20`). Each connection already taken,
  one still waiting for a worker included, gets one answer, saying
  `Connection: close`; no later request on it is read. A connection not
  yet taken stays in the socket's queue for the next process.
- **SIGHUP reloads** (`systemctl --user reload <unit>`). It reads the
  unit's environment file again (`SPAWN_RELOAD_FILE`) and changes these
  limits in place:
  - serve: `SPAWN_SERVE_SSE_SLOTS` and `SPAWN_SERVE_STREAMS_PER_PEER`;
  - gateway: `SPAWN_NODE_GATEWAY_API_PER_WINDOW` and
    `SPAWN_NODE_GATEWAY_ARTIFACT_PER_WINDOW`.

  Changing anything only a restart can apply (a database URL, the
  address, a socket path, the token, a pool size, the workers) refuses
  the whole reload, and the settings in force stay. The file is read as
  one `NAME=value` per line, a value bare or in one pair of quotes on its
  line, spaces and tabs around the name and the value dropped as systemd
  drops them: a quoted value over several lines, a line (a comment's too)
  ending in `\`, a backslash, a carriage return inside a line, or an
  `export NAME=value` line fails the whole reload (systemd could read
  those lines otherwise; it drops `export NAME` as no name, so a reload
  taking it would set what a restart ignores). The journal says `config.reloaded`, `config.reload_refused`
  or `config.reload_failed`, with the keys' names and the rule broken,
  never their values or the file's path. A reload runs on a thread of its
  own: one that stalls reading its file never holds a stop.
- **The `.socket` units hold the port across restarts.** With one
  installed, systemd keeps the port (`spawn-serve.socket`: 8787,
  `spawn-node-gateway.socket`: 18096, `spawn-core.socket`: `core.sock`) and
  passes it to each new process. A connection made during a restart waits
  in the socket's queue instead of being refused, so a node keeps beating
  through a gateway restart and its leases are not fenced. Without a
  `.socket` unit each service binds its port itself, as before (the
  services only `Wants=` their socket).
- **`READY=1` without `Type=notify`.** Each of the three services tells
  systemd `READY=1` once it serves (its socket bound or taken, its signal
  and reload threads up), and `RELOADING=1`, `STOPPING=1` and `STATUS=`.
  The units stay `Type=simple` with `NotifyAccess=main`, so systemd
  takes those notices but never waits for `READY=1`: an automated
  rollback (`deploy/self-upgrade.sh`, `deploy/upgrade-watchdog.sh`, which
  restart the installed units) or a manual one to a binary older than
  this, which never says it, does not hang its restart. Whether a front
  serves is checked by its caller instead (`deploy/deploy.sh` below,
  `self-upgrade.sh`'s health probes). `Type=notify` can follow once every
  rollback target says `READY=1`.

`deploy/sync-units.sh` never installs a new unit, so enable each socket
once by hand. Check first that its listen address matches the service:

- `spawn-serve.socket` must listen on `SPAWN_SERVE_ADDRESS`;
- `spawn-node-gateway.socket` must listen on `SPAWN_NODE_GATEWAY_LISTEN`.

If they differ, the service refuses the socket and exits 78, and its unit
does not restart. A LAN host overrides `ListenStream=` in the drop-in
named in `host-local`:

```sh
# Only where SPAWN_SERVE_ADDRESS is not 127.0.0.1:8787 (e.g. 0.0.0.0:8787):
mkdir -p ~/.config/systemd/user/spawn-serve.socket.d
printf '[Socket]\nListenStream=\nListenStream=0.0.0.0:8787\n' \
  >~/.config/systemd/user/spawn-serve.socket.d/50-listen.conf
# The same for the gateway: spawn-node-gateway.socket.d/50-listen.conf.

cp deploy/systemd/spawn-serve.socket deploy/systemd/spawn-node-gateway.socket ~/.config/systemd/user/
systemctl --user daemon-reload
# A running service holds its port: stop it, let the socket take the port,
# then start the service on the socket.
systemctl --user stop spawn-serve.service
systemctl --user enable --now spawn-serve.socket
systemctl --user start spawn-serve.service
journalctl --user -u spawn-serve -n 3     # "on the socket systemd passed"
# The same three steps for spawn-node-gateway, and on a go-uds host for
# spawn-core (spawn-core.socket).
```

Stop a socket with its service, in one call (`systemctl --user stop
spawn-serve.socket spawn-serve.service`), never the service first: a
connection queued on the socket in between starts the service again.

A `spawn serve --ipc` started without `spawn-core.socket` never removes
what is at its `core.sock` path: it refuses to start over a path that is
not a socket, one a socket listens on, or a socket file left behind
(removing that could race `spawn-core.socket` replacing it). It sets up
everything that can fail (its pools, its signal handlers, its reload
thread) before it publishes its socket, so a start that fails leaves no
socket behind. A core removes the socket it bound when it exits, but one
killed first (past `TimeoutStopSec=`) leaves it: stop the socket unit, or
remove the file left behind (`rm "$XDG_RUNTIME_DIR/spawn/core.sock"`),
then start it again.

`spawn-core.socket` and a core that binds the socket itself never publish
at one path. The socket unit's `ExecStartPre=` takes `core.sock.lock` with
`flock -n` (the lock a core holds while it serves) and leaves
`core.sock.systemd` before systemd binds the socket; its `ExecStopPost=`
removes that marker. A core refuses to bind while the marker is there,
and at its exit removes its own socket only while it holds the lock and
the marker is absent. So start the socket unit with no core running (stop
the service first, as above): while a core holds the lock, the socket
unit fails to start. A marker left by a socket unit that never stopped
(its user manager killed) is removed by hand: `rm
"$XDG_RUNTIME_DIR/spawn/core.sock.systemd"`.

An automated rollback (`deploy/self-upgrade.sh --rollback`,
`deploy/upgrade-watchdog.sh`) brings its units back one at a time. Where
a unit's socket unit is installed (neither not found nor masked) and it,
or the gateway's credential watcher `spawn-node-gateway.path`, is not
inactive, the watcher, the socket and the unit stop in one call
(`systemctl --user stop spawn-node-gateway.path spawn-node-gateway.socket
spawn-node-gateway.service`), so a release older than the handover can
bind its port itself, and the rollback says so; then the unit restarts
(`--job-mode=ignore-requirements`, which does not start the socket
again). A failed stop or restart fails the rollback there, every unit
before it already back; so does a socket or watcher whose `LoadState`
cannot be read (`systemctl show` fails, or answers nothing usable), before
the unit restarts. A unit stopped this way and not yet back verified
healthy is named in `rollback-stopped-units` in the RSI dir, one
`<role> <state> <unit>` line each (by its full name: `--units
spawn-node-gateway` means `spawn-node-gateway.service`). `stopped` (its
restart not done, or failed) means still down from the rollback's own
stop: a retried rollback (or the next upgrade) of that role brings it
back instead of taking it for one its owner stopped. A stop call that
fails records `stopped` only when the unit ran before the call and no
longer runs after it (its stop took effect though another unit named in
the call did not stop); a unit that did not run before (crashed, say), or
still runs, gets back the line it had before (none, `restarted` or
`stopped`). `stopping` (written just before the stop; left by a run
killed during it, or by a failed stop call when the unit's `ActiveState`
could not be read) counts as down while the unit does not run, and is
dropped once it runs. A `stopped` unit found running (its owner started
it) is recorded `restarted`. `restarted` (restarted by a rollback or an
upgrade, or started by its owner, not yet verified) means an ordinary
unit again: brought back if it crashed, left stopped, and its line
dropped, if its owner stopped it cleanly since. A start and a clean stop
both made between two runs, of a `stopped` unit or of a `stopping` one a
killed run left, are not seen: the unit is brought back. A run reads and changes only its own role's lines, and
removes only the units it restarted and verified; a run with `--units`
that leaves a recorded unit out keeps it there, and a later run of its
role without `--units` brings it back. A unit stopped cleanly by its
owner is not restarted, and its socket and watcher are left as they
are. The socket and the watcher
stay stopped, but a plain restart of the service (its `Wants=`), a
credential written once the watcher runs again, or a reboot starts the
socket again: put the socket away as below until a release with the
handover is back, then start the watcher again. Where the release rolled
back to takes the socket, hand the port back as above (stop the service,
start the socket, start the service).

Before a rollback to a binary older than the socket handover, take the
sockets away for good. `disable --now` alone is not enough: the services
installed now say `Wants=<name>.socket`, so starting one starts its
socket again, and an old binary, which binds the port itself, finds it
taken. A mask stops that, but `systemctl --user mask` makes its link to
`/dev/null` at the unit's own name in `~/.config/systemd/user/`, and fails
("File exists") while the regular file copied there above is in its place.
So move that file out of systemd's search path first. For each socket
installed:

```sh
systemctl --user stop spawn-serve.socket spawn-serve.service
systemctl --user disable spawn-serve.socket
mkdir -p ~/.config/spawn/sockets-off      # not a directory systemd reads
mv ~/.config/systemd/user/spawn-serve.socket ~/.config/spawn/sockets-off/
systemctl --user daemon-reload
systemctl --user mask spawn-serve.socket  # Wants= can no longer start it
# The same for spawn-node-gateway and spawn-core. Then install the old
# binary and its own service files (deploy/sync-units.sh from that commit,
# which have no Wants= line), daemon-reload, and start the services.
```

Coming back to a binary with the handover, for each socket put away:

```sh
systemctl --user unmask spawn-serve.socket  # removes the /dev/null link
mv ~/.config/spawn/sockets-off/spawn-serve.socket ~/.config/systemd/user/
systemctl --user daemon-reload
# Then hand it the port as above: stop the service, enable --now the
# socket, start the service.
```

On a go-uds host (Phase 2 below) the Go fronts bind 8787 and 18096
themselves. A switch stops each outgoing front with every way systemd
has to start it, in one call: its `.path` credential watcher (it starts
the service when Keep writes the credential), its `.socket` and its
`.service`, each one installed. The cutover stops `spawn-serve.socket`
with `spawn-serve.service`, `spawn-node-gateway.path` and
`spawn-node-gateway.socket` with `spawn-node-gateway.service`, and
`spawn-jev-relay.path` with `spawn-jev-relay.service`, then starts an
installed `spawn-node-edge.path` again. A rollback stops
`spawn-node-edge.path` with `spawn-node-edge.service`, and
`spawn-core.socket` with `spawn-core.service`, then restarts
`spawn-node-gateway.path` and the jev relay. The cutover stops the
legacy fronts only once spawn-core answers a request on `core.sock`
(`GET /ipc/v1/hello`, with `curl`): the socket file alone is no sign the
core is up, since `spawn-core.socket` makes it first.

A switch then waits, within the same `SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS`
(default 15 s), for each front it starts to serve, not only to be
active: the cutover for spawn-core (`GET /ipc/v1/hello` on `core.sock`),
`spawn-node-edge` and `spawn-node-gw` (any HTTP answer, on
`SPAWN_SERVE_ADDRESS` and `SPAWN_NODE_GATEWAY_LISTEN`, a wildcard address
asked on loopback) and `spawn-node-out` (`GET /out/v1/health` on
`out.sock`); the rollback for `spawn-serve`, `spawn-node-gateway` (any
HTTP answer) and `spawn-jev-relay` (`GET /healthz`, 200). The answer
counts only from the unit itself: systemd must say it is active and
running, and its main process must hold the socket listening there
(`/proc`), before the probe and again after it, with the same main
process. For a Unix socket that is the very file at the path, by inode,
whatever name it was bound at (the kernel's socket table, unix_diag, read
with `python3`; a core binds at a temporary name and hard-links it into
place); where unix_diag cannot be asked, only the listener's
`SO_PEERCRED` naming the main process counts (so a socket systemd bound
and passed fails there), never the socket's bound name, which outlives an
unlink and a replacement; without `python3` it fails. Another process answering on the port or
the path, or a front still retrying its bind, does not count. Each
address is the one the unit runs with, read from its installed files,
never from the deploy's shell: its `EnvironmentFile=` files over its
drop-ins' `Environment=` over its own `Environment=` over the default,
words quoted and C-escaped as systemd (v257) reads them, an
`EnvironmentFile=` path never unquoted and ignored unless absolute. An IPv6 address is written in
brackets (`[fd00::1]:18096`); an unspecified one (`[::]`) is asked on
`[::1]`. A front that fails, stops, or does not
serve in time fails the deploy there. From the first front a switch
stops until every front it starts serves, `phase2-rollback.pending` in
the live directory says a rollback is pending: a legacy deploy run then,
after a cutover or a rollback that failed midway, brings every legacy
front back even with every Phase 2 unit already stopped.

A deploy stops units; it does not change what starts at boot. Every
front's service and watcher says `WantedBy=default.target`, so after a
switch take the outgoing mode out of boot too, or a reboot starts the
old fronts beside the new ones and one of them takes the shared port:

- **go-uds host:** disable the legacy fronts, those installed:

  ```sh
  systemctl --user disable spawn-serve.service spawn-node-gateway.service \
    spawn-node-gateway.path spawn-jev-relay.service spawn-jev-relay.path
  ```

  and put away `spawn-serve.socket` and `spawn-node-gateway.socket`;
- **legacy host:** disable the Phase 2 units, those installed:

  ```sh
  systemctl --user disable spawn-node-edge.service spawn-node-edge.path \
    spawn-node-gw.service spawn-node-out.service spawn-core.service
  ```

  and put away `spawn-core.socket`.

Put a socket away the same way as for a rollback above (stop with the
service, disable, move the file out, daemon-reload, mask), so neither a
reboot nor a service's `Wants=` starts it. Switching back: `enable` the
incoming mode's services and `.path` units again (the same lists), and
bring each of its sockets back as above (unmask, move the file back,
daemon-reload, enable). `systemctl --user disable` fails on a unit that
is not installed: name only those that are.

### Smooth self-upgrade and external watchdog

Because `deploy/sync-units.sh` only updates units already present in
`~/.config/systemd/user/`, install the standalone `ops/` scripts and enable the
watchdog timer explicitly on each host (`docs/upgrading.md`):

```sh
install -d -m 755 ~/.local/share/spawn-rsi/ops
install -m 755 deploy/self-upgrade.sh deploy/upgrade-watchdog.sh ~/.local/share/spawn-rsi/ops/
install -m 644 deploy/systemd/spawn-upgrade-watchdog.service deploy/systemd/spawn-upgrade-watchdog.timer ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now spawn-upgrade-watchdog.timer
```

## Session backups

`deploy/session-backup.sh` copies the Claude Code sessions as versions into
`/var/backups/spawn-sessions`. Its header has the rules: what a version is,
thinning (never a version holding a file that no later version holds; the
first thinning of a root only prints), restore (into scratch only) and the
drill. Its test runs under a scratch root and HOME only:
`bash deploy/test-session-backup.sh`.

The units are **system** units, in `deploy/systemd/system/`. The versions
are owned by `spawn-backup`, a system user with no login, no home and no
supplementary group. The root directory is 0711, each account's directory
0700, and `status.json` 0644. Root only starts each account, which reads its
own sessions, and `spawn-backup`, which writes its own tree, and joins their
pipes. Both units run `thin --dry-run` until the owner allows removal.

Since objective 147, every new version is also written as blocks beside its
directory (`deploy/session-blocks.py`, stage 1 of
sync/design-143-session-block-store.md), and copy, thin, restore and the drill
take a lock on the root (the script's header says how). The directory stays
the version; nothing is converted or removed.

**Nothing here is live until it is installed by hand, with sudo (the lead's
only).** The units run `/usr/local/lib/spawn/session-backup.sh`, a root-owned
copy, which runs `session-blocks.py` from beside itself, and `deploy.sh`
installs neither the scripts nor the units. These are the reviewed files of
this tree. Until the lead installs 147, the host runs 146's
`session-backup.sh` (a2437d463f2769bfff4f2da9065dde20ed6570b3218bee40f87e74774555ca85,
installed 2026-11-12 from 4f247ef1) and has no `session-blocks.py`:

```text
02fc1258370b90dac07aaf70183deb70a224ac057fbc5edbefc5ffd8597bf10e  deploy/session-backup.sh
c534ff6dbecfdb32afce70a337b39266f6b92b534db070a19c6bcae37364f57b  deploy/session-blocks.py
57287b69ae1f14342cb74fcca9d9f56d158cb07da1df4c6765d1800521aac7c2  deploy/test-session-backup.sh
e653439c64c7bc9cdea7c5e1fe4e2c3f15fa9fd73e97b3ee572c4224c2ef4881  deploy/systemd/system/spawn-session-backup-drill.service
51be45c296935f0356322d298d65084138f644826fcea78ddaf6d4eadebb310c  deploy/systemd/system/spawn-session-backup-drill.timer
c7bccae226da53c5a7ec8c3597bdb71a35b7d8eb3f70fb3ebc1bf10ef1b02148  deploy/systemd/system/spawn-session-backup.service
229ab22eb5e4604125e4a677cf1d5a52f67912de63a8578414e6d0d3d4c0dccb  deploy/systemd/system/spawn-session-backup.timer
```

> **Hash reverification (2026-12-02, audit pin `66cfaab5b7eb09c96c531abf0afe45700d36fd01`):**
> all seven `sha256sum` values in the fence above were recomputed from the
> pinned tree and match the seven reviewed files byte-for-byte. The five unit
> and `session-blocks.py` entries were already current; the two script entries
> are updated here to their HEAD hashes — `deploy/session-backup.sh` is
> `02fc1258370b90dac07aaf70183deb70a224ac057fbc5edbefc5ffd8597bf10e` and
> `deploy/test-session-backup.sh` is
> `57287b69ae1f14342cb74fcca9d9f56d158cb07da1df4c6765d1800521aac7c2` —
> replacing the earlier #147-era manifest strings
> `e9e5f2431e1e8289972fe969eee7a386d8e5fb5fd4c82827a7eebdca0c898589` and
> `d9befa41fdb9743f6eebfc257bf3b26ea54a24dc95b0af90fe40d319f8695a14`.
> Re-run `sha256sum` on these seven paths at every reviewed commit before the
> root install described below.

A later change installs the same way. Root never runs or installs a file an
account can change, and runs no git in a checkout. Root copies the files
into a new root-owned directory, checks each sha256 against the reviewed
commit's, and only then installs: `session-backup.sh` with `install -o root
-g root -m 755` and `session-blocks.py` with `-m 644`, both to
`/usr/local/lib/spawn/`; the units (when they change) with `-m 644` to
`/etc/systemd/system/`, then `systemctl daemon-reload`. Before the install,
the test runs as root from that copy, in the pilot's form
(`SPAWN_TEST_ACCOUNT`, `SPAWN_TEST_BACKUP_USER`).

`spawn serve` reads the status file the units write: `SPAWN_SESSION_BACKUP_STATUS`
for the storage figure, and `recoverability.session_backup_status` for the
core lines' backup age.

Restore is never onto the live sessions. It goes into scratch, then is
copied by hand. `spawn-backup` archives the version, and the account
extracts it into a directory it made and hashes what it wrote.

```sh
sudo SPAWN_SESSION_BACKUP_ROOT=/var/backups/spawn-sessions SPAWN_SESSION_HOMES=/home/ckl \
  SPAWN_SESSION_BACKUP_USER=spawn-backup bash /usr/local/lib/spawn/session-backup.sh list ckl
sudo SPAWN_SESSION_BACKUP_ROOT=/var/backups/spawn-sessions SPAWN_SESSION_HOMES=/home/ckl \
  SPAWN_SESSION_BACKUP_USER=spawn-backup bash /usr/local/lib/spawn/session-backup.sh restore ckl <version> /data/tmp/restore-<date>
```

## Fleet test database and credentials

Workers run tests that need PostgreSQL. They get a server of their own,
never the gates' shared one (the system cluster `16-test` that the loop's
and the integrator's `SPAWN_TEST_DATABASE_URL` names) and never the live
one: a worker's test load there failed fleet gates, and a worker without a
test database went looking for one in `spawn.env` (2026-11-08).

`spawn-test` is a system cluster (`postgresql@16-test`, run by `postgres`,
created with root). The fleet's is a user cluster instead, like the relays:
no root, created by a script in the checkout, kept running by a user unit
(the user lingers, so it starts at boot), and `spawn-loop` wants it and
starts after it. Its data is test data, `fsync` off; lost, it is made again.
Engines log in as `spawn_fleet`, not a superuser: a superuser login would
turn `COPY ... PROGRAM` and `pg_read_file` into a way around every deny
rule an engine has. Spawn's spawn-postgres tests pass on it, 144 of 144
(the script's header; the two checks that need a superuser skip with a
reason).

What protects the credentials ships in the binary: the deploy, then the
units, in this order.

1. Deploy the commit (`deploy/deploy.sh`, above). The new binary gives
   engines the deny rules (`CREDENTIAL_DENY` defined at
   `crates/spawn-core/src/bridge/deny.rs:86` and re-exported via
   `crates/spawn-core/src/bridge/mod.rs`: Claude Code rules in bypass mode,
   not a sandbox, [design.md](../../docs/design.md)), makes `spawn loop`,
   `spawn integrate` and `spawn serve` not dumpable (their
   `/proc/<pid>/environ` is no longer readable by the engines, which run as
   the same user), and passes the fleet test URL only once it checks out.
   This deploy's own base-cache warm-up finds no gate environment file yet
   (step 2) and says "not warmed"; the next deploy warms it.
2. Install the units: `spawn-integrate` now writes its gate environment to
   `~/.config/spawn/gate-env` (0600; `SPAWN_GATE_ENV_FILE` in its unit),
   which `deploy.sh` reads instead of the integrator's environ.

```sh
sh deploy/fleet-test-db.sh       # once: initdb, logins spawn_fleet_admin and spawn_fleet, database spawn_fleet_test
printf 'SPAWN_FLEET_TEST_DATABASE_URL=%s\n' "$(cat ~/.config/spawn/fleet-test-database.url)" \
    >> ~/.local/share/spawn-rsi/spawn.env
cp deploy/systemd/spawn-fleet-test-db.service deploy/systemd/spawn-loop.service \
    deploy/systemd/spawn-integrate.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now spawn-fleet-test-db
systemctl --user restart spawn-loop spawn-integrate   # agents keep running (KillMode=process)
```

3. **Running engines keep the settings and environment they started with.**
   The deny rules and the test URL reach an engine only at its next start
   or resume: an engine that was running before the deploy has neither
   until then. Stop and resume the idle workers after the restart to close
   that window; a busy one gets them at its next resume.

The loop gives an engine that URL as `SPAWN_TEST_DATABASE_URL` (the pane's
private environment file, never a command line), and the task prompt says
so. It fails closed: the URL is given only once the fleet's server and
every other one configured (the gates' `SPAWN_TEST_DATABASE_URL`, the live
`SPAWN_DATABASE_URL`) answer with their `system_identifier`, and the
fleet's differs from each. Until then each launch goes without it, the
loop's log says why once, and the next launch checks again (a fleet server
that comes up late is given from then on). Without
`SPAWN_FLEET_TEST_DATABASE_URL`, engines get no test database at all.

## Disk room

Three guards keep a full disk from corrupting state or wedging the fleet
([docs/storage.md](../../docs/storage.md#disk-room)); the first two ship in
the binary and the checkout, the third is a timer to install.

- The gate exits 5 with a `{"v":1,"no_room":true,...}` fact when less than
  `SPAWN_GATE_MIN_FREE_GB` (default 10) GiB is free in `TMPDIR`
  (`scripts/disk.sh`; `scripts/rsi/gate.sh` maps the low-room result to
  `exit 5` before any scratch is made). This is distinct from exit 3, the
  gate's preflight/infrastructure refusal class (a `TMPDIR` outside the
  allowed tree, a bad root or bind setup, a missing required tool, or any
  other disk-check error): the integrator records the exit-5 fact as
  `no_room`, retries with backoff, and never counts it as a candidate
  verdict or toward a halt. See [storage.md](../../docs/storage.md#disk-room).
- `spawn loop` records a `host.disk` warning when the workspace root or
  `TMPDIR` falls under `SPAWN_DISK_WARN_GB` (default 20) GiB free, and starts
  no new executions under `SPAWN_DISK_FLOOR_GB` (default 2). The fleet view's
  health strip shows free space now.
- `spawn-maintenance.timer`, installed by hand. Look first at what it would
  remove (it deletes nothing in a dry run):

```sh
set -a; . ~/.local/share/spawn-rsi/spawn.env; set +a
SPAWN_MAINTENANCE_DRY_RUN=1 sh ~/.local/share/spawn-rsi/controllers/spawn/scripts/maintenance.sh
sh scripts/test-maintenance.sh                    # in a checkout; throwaway directories only
bash scripts/test-vacuum-catalogs.sh              # in a checkout; a throwaway cluster of its own, a fake HOME
cp deploy/systemd/spawn-maintenance.service deploy/systemd/spawn-maintenance.timer ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now spawn-maintenance.timer
systemctl --user start spawn-maintenance.service  # one run now, optional
journalctl --user -u spawn-maintenance -n 20
```

Settings, in `spawn.env`: `SPAWN_MAINTENANCE_KEEP_DUMPS` (5),
`SPAWN_MAINTENANCE_SCRATCH_AGE_MIN` (1440: only for a scratch that holds no
record of its gate, and never under `SPAWN_GATE_WALL_CLOCK_MINUTES`).

- `spawn-gc.timer` (installed alongside `spawn-gc.service`): the timer fires
  every 15 minutes on the calendar (`OnCalendar=*:0/15`) with
  `RandomizedDelaySec=60s` jitter and `Persistent=true` (a run missed while
  the host was off happens at boot); the timer has no `OnBootSec` directive.
  The paired `spawn-gc.service` runs
  `ExecStart=%h/.local/share/spawn-rsi/bin/spawn gc --apply --json`
  (`spawn-gc.service:14`) under the owner role via
  `~/.local/share/spawn-rsi/spawn.env` (isolated from `spawn-serve`'s
  restricted `spawn_reader`/`spawn_human` logins), and carries the resource
  controls `Nice=19` (`:16`), `IOSchedulingClass=idle` (`:17`) and
  `MemoryMax=128M` (`:18`). The boot-relative `OnBootSec=5min` plus
  `OnUnitActiveSec=5min` cadence belongs to `spawn-credential-health.timer`
  (the every-5-minute credential check in the table above), not to the GC
  timer. Preview with `spawn gc --json` before enabling:

```sh
cp deploy/systemd/spawn-gc.service deploy/systemd/spawn-gc.timer ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now spawn-gc.timer
```

- `spawn-nightly@spawn.timer` (gate v2 step 5a, sync/design-nightly-min.md),
  installed by hand. It takes every host scenario slot as the run holding
  it ends (up to 2 h, else the fact file says `skipped`), so the host
  drains instead of having to fall quiet by itself, then lets slot 1 go to
  its own gate and holds 2..N for its whole run (a gate that needs one
  meanwhile waits, and past its `SPAWN_GATE_SLOT_WAIT_SECS` has no room:
  judged again after the backoff),
  and judges each `rsi/scenarios/nightly/*.sh` with the gate: main against
  itself, the scenario as a check (run again on a failure; a pass the second
  time is `flaky`), with the integrator's gate environment
  (`SPAWN_GATE_ENV_FILE`). A red run fires one `nightly_red` alert (`spawn
  alerts`, the home page), keyed by the red's first main, naming the failed
  scenarios and the landings since the last green; the first green or flaky
  run clears it. The gate's log of each scenario's last run is kept at
  `$SPAWN_WORKSPACE_ROOT/nightly/<source>.<scenario>.log`. While a red
  lasts (the fact's `red_since`, kept through a skipped run), the
  integrator judges no task of that source, so none lands ("held: main of
  <source> is red since <sha> on the nightly"); the owner's pushes still
  land, and the first green or flaky run, the timer's or
  `nightly.sh <source>` by hand after the fix, releases the tasks (step
  5b). A run stopped by its unit's timeout (6 h)
  writes `skipped`, saying so. Two skipped runs in a row, or no fact younger
  than 26 h, fire one `nightly_stale` alert (from the run itself, and hourly
  from `spawn-nightly-stale@spawn.timer`, so a nightly that never runs is
  told too); the first run that judges clears it.

```sh
SPAWN_TEST_DATABASE_URL=… SPAWN_BIN=target/debug/spawn bash scripts/rsi/test-nightly.sh   # in a checkout
cp deploy/systemd/spawn-nightly@.service deploy/systemd/spawn-nightly@.timer \
  deploy/systemd/spawn-nightly-stale@.service deploy/systemd/spawn-nightly-stale@.timer ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now spawn-nightly@spawn.timer spawn-nightly-stale@spawn.timer
systemctl --user start spawn-nightly@spawn.service   # one run now, optional (after a fix: clears a red)
jq . ~/.local/share/spawn-rsi/ws/nightly/spawn.json
journalctl --user -u spawn-nightly@spawn -n 20
```

- `spawn-deploy-on-landing.timer` (#54), installed by hand. A landing the
  integrator makes on the Spawn source (`<live>/missions/spawn.git`, whose
  main is the live system) is deployed without a hand step. Only that
  source: a landing on any other (Supply PA's) deploys nothing. Each tick
  (deploy/on-landing.sh, which says why it waits, once per change) deploys
  the missions main when the store holds a gate-accepted landing of exactly
  that commit (`spawn mission landing`: a task.landed of a task of a
  mission on the source, or an owner's gated source.moved; never a file)
  and no landing came for `SPAWN_DEPLOY_QUIET_SECS` (60; objective 235), or
  `SPAWN_DEPLOY_MAX_WAIT_SECS` (1800) after the first landing not live yet.
  It waits while the source is held (an owner gate, or another deploy),
  while `deploy.pending` exists, while another deploy holds the lock, and
  while the nightly is red (`red_since` in the fact: a red main is a known
  regression; deployed at the first tick after a green night, or by
  hand). It holds the source while it deploys, so no landing moves main
  under the build (reason `deploy-on-landing <main>`, at most
  `SPAWN_DEPLOY_HOLD_SECS`, 3600); a tick or deploy killed outright leaves
  that hold, and the next tick releases it. It deploys with main's own
  `deploy/deploy.sh --main` from `<live>/deploy-checkout` (a clone it makes;
  the UI's dependencies installed with pnpm when the lockfile changed), as
  the owner deploys: the drain, the integrator's restart and the gates that
  outlive it are deploy.sh's. Every deploy, the owner's too, records how it
  ended (`deploy.finished`); a failure raises one `deploy_failed` alert,
  which the next successful deploy clears, and a failed main is tried again
  after `SPAWN_DEPLOY_RETRY_SECS` (1800) or at the next landing.
  `SPAWN_DEPLOY_ON_LANDING=0` in `spawn.env` pauses it. The base cache's
  warm-up that a deploy starts runs in a unit of its own
  (`spawn-warm-base-<commit>-<pid>`, deploy/detach.sh): the tick's unit is
  a oneshot, and a child left in its cgroup would be stopped with it.

  `<live>/deploy-checkout` is a build input, like the owner's checkout:
  deploy.sh exports its HEAD and links its `web/node_modules` into the
  build. Agents run as the owner's uid, so they can write it, as they can
  write the owner's checkout (the same-uid limit, docs/fleet-architecture.md
  §10.2); the build runs in the sandbox (no network, `$HOME` hidden), and
  the tick checks the tree out with `--force` at main before each deploy.

  Its unit's environment is `spawn.env` and the unit's PATH, not the
  owner's shell: start it once by hand, with `SPAWN_DEPLOY_ON_LANDING=0`
  set in `spawn.env` (it then reads the store and says it is paused), and
  read its journal before enabling the timer.

```sh
SPAWN_BIN=target/debug/spawn bash deploy/test-on-landing.sh   # in a checkout; a throwaway database
cp deploy/systemd/spawn-deploy-on-landing.service deploy/systemd/spawn-deploy-on-landing.timer ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user start spawn-deploy-on-landing.service   # once by hand, paused (above); then:
journalctl --user -u spawn-deploy-on-landing -n 20
systemctl --user enable --now spawn-deploy-on-landing.timer
```

To retire a source's nightly, stop its timers and remove its fact file
with them: a red fact left behind holds that source's tasks for good (step
5b reads it whether or not a nightly still runs).

```sh
systemctl --user disable --now spawn-nightly@spawn.timer spawn-nightly-stale@spawn.timer
systemctl --user stop spawn-nightly@spawn.service   # a run in progress would write the fact again
rm -f ~/.local/share/spawn-rsi/ws/nightly/spawn.json
```

Settings, in `spawn.env`: `SPAWN_NIGHTLY_WAIT_SECS` (7200),
`SPAWN_NIGHTLY_POLL_SECS` (60, only without a slot budget),
`SPAWN_NIGHTLY_SAMPLE_SECS` (15), `SPAWN_NIGHTLY_STALE_SECS` (93600),
`SPAWN_NIGHTLY_STALE_RUNS` (2), `SPAWN_NIGHTLY_LOCK_WAIT_SECS` (120: how long a run waits for an hourly check to let go of the lock).

## Deploying

**Hold, then gate, then deploy.** Before the owner gate, run
`deploy/hold.sh [<candidate>]` (default: the checkout's HEAD) instead of
stopping `spawn-integrate`. It records the owner's hold on the missions repo
(`spawn mission hold --source ~/.local/share/spawn-rsi/missions/spawn.git
--reason "owner gate <candidate>"`): no task lands on Spawn's `main` while the
gate judges against it, so the verdict's base stays the live `main` and the
deploy accepts it (on 2026-11-06 at 21:45 a landing during the owner's gate
made the verdict stale). `spawn-integrate` keeps running: every mission's
gates go on (a Spawn task the gate accepts waits to land), objective
assignment goes on (stopping the integrator held Supply PA's new objectives
for the whole deploy), and so do the other sources. The script prints the
hold, the `main` it was taken at and the gate command over that `main`. Then
run the gate and `deploy/deploy.sh <verdict-file>`, which releases the hold on
every exit path once it holds the deploy lock: after a success, once `main`
moved forward and `spawn mission moved` recorded it (the tasks that waited
land at the next pass, judged again on the new `main`), and after any failure.
A hold nobody releases (a deploy given up, a crash) expires by itself after
`SPAWN_SOURCE_HOLD_SECS` (3 h by default) and the supervisor is told;
`spawn mission release --source <that repo>` ends it at once, and
`spawn mission list` shows it (`holds`). The deploy itself still stops the
integrator for its few seconds of install. The first deploy of the hold
itself has no hold to take (the live binary predates it): stop
`spawn-integrate` for that gate as before.

`deploy/deploy.sh <verdict-file>` deploys the checked-out commit, and only one the gate accepted: the verdict file must be the gate's, accepted, with `"candidate"` = HEAD and `"base"` = the missions repo's current `main` (the script's header shows the gate command). Then: backup, release build (no kache) and UI build from a `git archive` export of HEAD (nothing untracked in the checkout is built) inside the bubblewrap sandbox of `scripts/sandbox.sh` (no network, `$HOME` hidden; the target directory `~/.cache/spawn/deploy-target` persists, so builds stay incremental), then with the integrator stopped it migrates the schema with the staged binary and only then swaps binary and UI (`spawn.prev` and `web.prev` kept; a deploy run again with the same build leaves them alone), switches the controller to HEAD's tree (below), moves the missions repo's `main` forward (never forced) and records `spawn mission moved`, so gated missions take the new main as their baseline instead of halting as if someone had pushed outside the gate. Between the push and that record it keeps `deploy.pending` in the live directory; a deploy that dies there is completed on its exit or by the next deploy. It takes `deploy.lock` in the live directory, so two deploys never run at once. It refuses a dirty tree, a HEAD that tracks files under a `node_modules/`, a HEAD that does not contain the current `main`, or less than `SPAWN_DEPLOY_MIN_FREE_GB` (default 10) free in `$TMPDIR` or the target directory, and restarts the services if anything fails after it stopped the integrator. `deploy/test-deploy.sh` runs it end to end against a fake live directory. It releases the owner's hold on the missions repo on every exit path (above). With `SPAWN_DEPLOY_MIRROR` set (a URL or a remote of the missions repo, in the environment or in `spawn.env`; unset, nothing is published), a deploy that succeeded then publishes the `main` it deployed there, last of all, after the restart and the hold's release: a plain `git push <mirror> <head>:refs/heads/main` from the missions repo, never forced, so a mirror whose `main` HEAD does not contain refuses it and the deploy names both commits. That, a mirror out of reach or without a credential, and a push not done within `SPAWN_DEPLOY_MIRROR_SECS` (default and at most 60) are one line on stderr and never the deploy's failure; the script holds no credential, the push authenticates as this user's `git push` does and never prompts, and pushes `main` alone (`--no-follow-tags`). The credential goes in a credential helper (`gh auth setup-git`) or a deploy key over ssh, never in the URL: git passes a URL to its helpers as an argument, readable in `/proc` by every process on the host, so a mirror that carries one (an http(s) URL with any user part, any URL with `user:password`, a remote or a `url.*.insteadOf` rewrite that resolves to one) is refused before anything is done, without the URL being printed or run; an empty `SPAWN_DEPLOY_MIRROR` in the environment deploys without the mirror. Rolling back to `spawn.prev` goes with `deploy/controller.sh switch spawn <the previous commit>` (`controllers/spawn.prev` names it), and is unsafe once the new binary has written an event kind the old one lacks ([docs/upgrading.md](../../docs/upgrading.md#deploying)).

### Phase 2 opt-in cutover and rollback

`deploy/deploy.sh` and `deploy/sync-units.sh` default to `SPAWN_DEPLOY_EDGE_MODE=legacy` so automated landings (`deploy/on-landing.sh`) keep existing legacy units running without disruption. Any value other than `legacy` or `go-uds` is refused fail-closed before taking the deploy lock or touching systemd.

1. **Read-only preflight check** (modifies nothing on the host):
   ```sh
   bash deploy/deploy.sh --check-phase2-cutover
   ```
   Verifies:
   - executable `spawn-node` binary at `$SPAWN_NODE_BIN` or `~/.local/share/spawn-rsi/bin/spawn-node`;
   - all 4 Phase 2 unit files exist in `deploy/systemd/` (`spawn-core.service`, `spawn-node-edge.service`, `spawn-node-gw.service`, `spawn-node-out.service`);
   - all 3 Go front units (`spawn-node-{edge,gw,out}.service`) and their systemd drop-ins contain zero `spawn.env` or `*DATABASE_URL*` references (D3 isolation);
   - `spawn-node-out.service` declares `LoadCredential=typesafe.api-key:/run/keep/typesafe.api-key` and `RestartPreventExitStatus=243 78`.

2. **Opt-in cutover (`SPAWN_DEPLOY_EDGE_MODE=go-uds`)**:
   Ensure `~/.local/share/spawn-rsi/bin/spawn-node` is installed (and optional per-host non-secret overrides live in `~/.config/spawn/node-{edge,gw,out}.env` without Postgres URLs), then deploy with:
   ```sh
   SPAWN_DEPLOY_EDGE_MODE=go-uds bash deploy/deploy.sh <verdict-file>   # or --main / --landed
   ```
   The deploy runs in strict sequence: preflight check (before backup/stop) -> `sync-units.sh --apply` (installs/updates the 4 Phase 2 units) -> restarts `spawn-core.service` and waits up to `SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS` (default 15 s) for the core to answer `GET /ipc/v1/hello` on `$XDG_RUNTIME_DIR/spawn/core.sock` (`curl --unix-socket`; the socket file alone is not enough, `spawn-core.socket` makes it before the core is up) -> if the core does not answer in time, **aborts fail-closed without stopping any legacy unit** -> once it answers, stops the legacy fronts, each with its installed `.path` and `.socket` in one call whatever state the units are in, an activating service too (`spawn-serve.socket spawn-serve.service`, `spawn-node-gateway.path spawn-node-gateway.socket spawn-node-gateway.service`, `spawn-jev-relay.path spawn-jev-relay.service`; a unit never installed is left out and said) -> starts `spawn-node-edge`, `spawn-node-gw`, `spawn-node-out`, restarts `spawn-loop` / `spawn-integrate`, and waits until each of the 4 Phase 2 fronts serves, not only is `active` ("Socket activation" above; a failure keeps `phase2-rollback.pending`, so the next legacy deploy rolls back).

3. **Post-cutover verification**:
   ```sh
   systemctl --user status spawn-core spawn-node-edge spawn-node-gw spawn-node-out
   curl -fsS --unix-socket "${XDG_RUNTIME_DIR}/spawn/core.sock" http://localhost/ipc/v1/hello
   CH_DEPLOY_SYSTEMD_DIR=~/.local/share/spawn-rsi/controllers/spawn/deploy/systemd \
     bash ~/.local/share/spawn-rsi/controllers/spawn/scripts/keep/credential-health.sh
   ```

4. **Reversible rollback (`go-uds` -> `legacy`)**:
   Running a normal deploy (or omitting `SPAWN_DEPLOY_EDGE_MODE`) with `SPAWN_DEPLOY_EDGE_MODE=legacy` automatically detects running Phase 2 units (activating ones too), stops `spawn-node-{edge,gw,out}.service` (the edge with `spawn-node-edge.path`, in one call) and `spawn-core.service` (with `spawn-core.socket`, in one call) **before** restarting `spawn-loop`, `spawn-integrate`, `spawn-serve`, `spawn-node-gateway` (and its `.path`), and `spawn-jev-relay` (preventing `:8787` / `:18096` port conflicts), each waited for until it serves, and clears `phase2-rollback.pending` only then (a rollback that fails keeps it, and the next legacy deploy finishes it). Since Round 18 the three readiness addresses are pre-resolved UNCONDITIONALLY before any stop (an unreadable/FIFO EnvironmentFile or a failing unit-state query aborts rc 1 with zero stops and no marker), and the edge `path/socket/service` trio plus the core `socket/service` pair grouped stops are ALWAYS issued even when the single predicate sample is false — absent/masked units are filtered inside `stop_together`, so an all-legacy host issues no stop call — closing the race where a Phase 2 unit activates after the sample and keeps `:8787`; then disable the Phase 2 units for boot ("Socket activation" above):
   ```sh
   SPAWN_DEPLOY_EDGE_MODE=legacy bash deploy/deploy.sh <verdict-file>   # or --main
   ```
   For immediate manual unit rollback without rebuilding:
   ```sh
   systemctl --user stop spawn-node-edge spawn-node-gw spawn-node-out spawn-core
   # With spawn-node-edge.path or spawn-core.socket installed, name each in
   # that same call (... spawn-node-edge.path spawn-core.socket ...), or a
   # Keep token write or a connection starts its service again.
   systemctl --user restart spawn-loop spawn-integrate spawn-serve spawn-node-gateway spawn-jev-relay.path spawn-jev-relay
   ```

## Keep Credential Migration Matrix (`#98` Item 3)

Keep (`~/.keep` on the owner host, delivered to `/run/keep/<id>` mode `0600`) keeps plaintext credentials out of process environments and `EnvironmentFile=` units. Remaining `EnvironmentFile=` references are being migrated unit-by-unit (`#98` Item 3):

> **Production safety rule:** NEVER append a new credential ID to `scripts/keep/credentials.manifest` until `/run/keep/<id>` is actively delivered on the VM, or the 5-minute `spawn-credential-health.timer` will immediately raise `delivery_missing` alerts. Keep `scripts/keep/credential-health.sh` read-only with respect to secret bytes (inspect unit directives, filenames, HTTP codes, and mode bits only).

| Service / Group | Current Status | Current Source | Target Keep ID(s) | Target Integration |
| --- | --- | --- | --- | --- |
| `spawn-jev-relay.service` | `keep_managed` | `LoadCredential=typesafe.api-key:/run/keep/typesafe.api-key` | `typesafe.api-key` | Delivered (`RestartPreventExitStatus=243 78`, `http://127.0.0.1:8790/healthz`) |
| `spawn-node-out.service` | `keep_managed` | `LoadCredential=typesafe.api-key:/run/keep/typesafe.api-key` (`EnvironmentFile=-%h/.config/spawn/node-out.env` optional non-secret override only) | `typesafe.api-key` | Delivered (`RestartPreventExitStatus=243 78`, probe `unix://%t/spawn/out.sock\|/out/v1/health`: HTTP `200` healthy, `503` -> `service_down`) |
| `spawn-agent-presence.service`, `spawn-agent-presence-upload.service`, `spawn-fleet-test-db.service` | `no_secrets` | None (`spawn-agent-presence-upload` reads its own optional token file when enabled) | None | No `EnvironmentFile=` / `LoadCredential=` needed |
| `spawn-node-gw.service` | `no_secrets` | Optional `EnvironmentFile=-%h/.config/spawn/node-gw.env` non-secret host overrides only (zero `spawn.env` / `*DATABASE_URL*`) | None | `go_unit_pg_isolation` enforced continuously |
| `spawn-node-edge.service` | `pending_migration` (Wave K2 prepared) | Optional `EnvironmentFile=-%h/.config/spawn/node-edge.env` (`SPAWN_SERVE_TOKEN` off loopback; zero `spawn.env` / `*DATABASE_URL*`); `spawn-node` (`thinkseek/spawn-node#12`) supports `$CREDENTIALS_DIRECTORY/spawn-serve.token` + `--require-serve-token-credential` (exit `78` fail-closed), and `spawn-node-edge.path` is staged | `spawn-serve.token` | `LoadCredential=spawn-serve.token:/run/keep/spawn-serve.token` + `RestartPreventExitStatus=243 78` + `--require-serve-token-credential` (`go_units_pg_isolation` enforced continuously) |
| `spawn-model-relay.service` | `pending_migration` (Wave K1 prepared) | `EnvironmentFile=%h/.config/spawn/model-relay.env` (`DEEPSEEK_API_KEY`); `model-relay.py` supports `$CREDENTIALS_DIRECTORY/deepseek.api-key` + `GET /healthz`, and `spawn-model-relay.path` is staged | `deepseek.api-key` | `LoadCredential=deepseek.api-key:/run/keep/deepseek.api-key` + `RestartPreventExitStatus=243 78` (once Keep delivers `/run/keep/deepseek.api-key`) |
| `spawn-node-gateway.service` (and `.path` staged) | `pending_migration` (Wave K3 prepared) | `EnvironmentFile=%h/.config/spawn/node-gateway.env` (`SPAWN_NODE_GATEWAY_DATABASE_URL`); binary supports `$CREDENTIALS_DIRECTORY/spawn-node-gateway.database-url` (exit `78` fail-closed), and `spawn-node-gateway.path` is staged | `spawn-node-gateway.database-url` | `LoadCredential=spawn-node-gateway.database-url:/run/keep/spawn-node-gateway.database-url` + `RestartPreventExitStatus=243 78` |
| `spawn-serve.service`, `spawn-core.service` | `pending_migration` | `EnvironmentFile=%h/.local/share/spawn-rsi/spawn.env` (`spawn serve` also reads `$CREDENTIALS_DIRECTORY/spawn.database-url` & `spawn-serve.token`) | `spawn.database-url`, `spawn-serve.token` | `LoadCredential=` or restricted config + `SPAWN_SERVE_TOKEN` delivery |
| `spawn-backup.service`, `spawn-backup-bundle.service`, `spawn-backup-verify.service`, `spawn-backup-restore-drill*.service` | `pending_migration` (Wave K3 prepared) | `EnvironmentFile=%h/.local/share/spawn-rsi/spawn.env` retained on live hosts (units add `RestartPreventExitStatus=78 243`; `spawn backup`/`store`/`lib.sh` support `$CREDENTIALS_DIRECTORY/{r2.credentials,r2-store.credentials,backup.key.k1,backup.encryption-key,spawn.database-url,spawn.backup-drill-database-url}`) | `spawn.database-url`, `backup.encryption-key`, `r2.credentials` | `LoadCredential=` delivery per backup/R2 secret |
| `spawn-loop.service`, `spawn-integrate.service`, `spawn-credential-health.service`, `spawn-deploy-on-landing.service`, `spawn-maintenance.service`, `spawn-nightly*.service` | `pending_migration` | `EnvironmentFile=%h/.local/share/spawn-rsi/spawn.env` | `spawn.database-url` | Role-scoped `LoadCredential=` delivery replacing `spawn.env` |

### Read-Only Audit & Pre-Cutover Validation

Inspect the live migration status without opening any `.env` file, touching Postgres, or emitting alerts:

```sh
bash scripts/keep/credential-health.sh --audit-keep-migration
bash scripts/keep/credential-health.sh --audit-keep-migration --json | jq .
```

The classification below is the **2026-11-27 snapshot at commit `372f31a5`** (feat(keep) Wave K1, PR #202), when the non-recursive glob `deploy/systemd/spawn-*.service` held 27 units: `total=27`, `keep_managed=2`, `no_secrets=5`, `pending_migration=20`, `go_units_pg_isolation=ok`. The five `no_secrets` units at that snapshot were `spawn-agent-presence`, `spawn-agent-presence-upload`, `spawn-fleet-test-db`, `spawn-node-gw` and `spawn-shadow-observe`.

Recomputed at the audit pin `66cfaab5b7eb09c96c531abf0afe45700d36fd01` (2026-12-02) with `CH_UNIT_DIR=deploy/systemd bash scripts/keep/credential-health.sh --audit-keep-migration` (exit 0), the same non-recursive glob holds **28** units and the summary line is `total=28 keep_managed=2 no_secrets=4 pending_migration=22 go_units_pg_isolation=ok`. The delta is fully accounted for: `spawn-shadow-observe.service` was deleted by the Purge-2A change `5fc1aeaa` (PR #303), moving `no_secrets` 5 -> 4; `spawn-gc.service` (added in `91099b99`, PR #298) and `spawn-upgrade-watchdog.service` (added in `53cdb006`, PR #247) are both classified `pending_migration`, moving that count 20 -> 22. The two `keep_managed` units are unchanged: `spawn-jev-relay.service` and `spawn-node-out.service`.

Validate a staged multi-row manifest (including `unix://%t/spawn/out.sock|/out/v1/health` or `http://127.0.0.1:8791/healthz`) offline before cutting over `scripts/keep/credentials.manifest`:

```sh
bash scripts/keep/credential-health.sh --validate-manifest /path/to/staged.manifest
```

### Wave K1 Cutover Procedure (Model Relay -> Keep)

Wave K1 ships dual-mode support safely before Keep delivers `deepseek.api-key`:

- **Pre-cutover safety (safe on live VMs now)**: `scripts/model-relay.py` reads `$CREDENTIALS_DIRECTORY/deepseek.api-key` (stripping at most one trailing `\n`, exiting `78` fail-closed on missing/unreadable/non-UTF-8/empty) when `CREDENTIALS_DIRECTORY` is set and falls back to `DEEPSEEK_API_KEY` otherwise; `GET /healthz` answers `200 {"ok":true}` without touching upstreams; `deploy/systemd/spawn-model-relay.path` (`PathChanged=/run/keep/deepseek.api-key`) is committed and skipped by `deploy/sync-units.sh` while uninstalled. `deploy/systemd/spawn-model-relay.service` intentionally retains `EnvironmentFile=%h/.config/spawn/model-relay.env` and `scripts/keep/credentials.manifest` omits `deepseek.api-key` until Keep actively delivers `/run/keep/deepseek.api-key`.
- **Operator cutover steps** (only after Wave K1 is deployed to `~/.local/share/spawn-rsi/bin/model-relay.py` and Keep delivers `/run/keep/deepseek.api-key` mode `0600`):
  1. Confirm delivery and dry-run validate a 2-row manifest (`typesafe.api-key` + `deepseek.api-key` -> `spawn-model-relay.service` at `http://127.0.0.1:8791/healthz`):
     ```sh
     test -s /run/keep/deepseek.api-key && [ "$(stat -c %a /run/keep/deepseek.api-key)" = 600 ]
     bash scripts/keep/credential-health.sh --validate-manifest /path/to/wave-k1-staged.manifest
     ```
  2. Cut over unit, redaction map, and health manifest in the follow-up cutover commit:
     - Replace `EnvironmentFile=%h/.config/spawn/model-relay.env` in `deploy/systemd/spawn-model-relay.service` with `LoadCredential=deepseek.api-key:/run/keep/deepseek.api-key` and `RestartPreventExitStatus=243 78`.
     - Add `"deepseek.api-key": ".config/spawn/model-relay.env"` to `KEEP` in `scripts/redact/secret-values.py` before retiring `~/.config/spawn/model-relay.env`.
     - Append the `deepseek.api-key` row (`spawn-model-relay.service | http://127.0.0.1:8791/healthz | model-relay | ~/.config/spawn/model-relay.env | DEEPSEEK_API_KEY | -`) to `scripts/keep/credentials.manifest`.
  3. Install/enable the `.path` unit, restart `spawn-model-relay.service`, retire `model-relay.env` (recording any retired value if rotating), and verify:
     ```sh
     cp deploy/systemd/spawn-model-relay.path deploy/systemd/spawn-model-relay.service ~/.config/systemd/user/
     systemctl --user daemon-reload
     systemctl --user enable --now spawn-model-relay.path
     systemctl --user restart spawn-model-relay.service
     curl -fsS http://127.0.0.1:8791/healthz   # {"ok":true}
     bash scripts/keep/credential-health.sh --audit-keep-migration
     bash scripts/keep/credential-health.sh
     ```
  4. **Rollback**: restore `~/.config/spawn/model-relay.env` (`0600`) and `EnvironmentFile=%h/.config/spawn/model-relay.env`, disable `spawn-model-relay.path`, `systemctl --user daemon-reload`, and `systemctl --user restart spawn-model-relay.service`.

### Wave K2 Cutover Procedure (Node Edge -> Keep)

Wave K2 prepares `spawn-node-edge.service` for Keep delivery of `spawn-serve.token` safely before `/run/keep/spawn-serve.token` exists on live hosts:

- **Pre-cutover safety (safe on live VMs now)**:
  - Merged `thinkseek/spawn-node#12` (`spawn-node front --serve edge`) resolves `$CREDENTIALS_DIRECTORY/spawn-serve.token` (stripping at most one trailing `\n` and validating `1..=256` visible ASCII bytes), fails closed with exit `78` (`EX_CONFIG`) without echoing secret bytes or falling back to `SPAWN_SERVE_TOKEN` whenever the credential file is unreadable/empty/invalid or `--require-serve-token-credential` is passed, preserves transitional fallback to `SPAWN_SERVE_TOKEN` when `CREDENTIALS_DIRECTORY` is unset (and `--require-serve-token-credential` is omitted), and enforces `CheckZeroDatabaseEnv` before credential loading.
  - `deploy/systemd/spawn-node-edge.path` (`PathChanged=/run/keep/spawn-serve.token` -> `Unit=spawn-node-edge.service`) is committed and ignored by `deploy/sync-units.sh` while uninstalled.
  - `deploy/systemd/spawn-node-edge.service` intentionally retains `EnvironmentFile=-%h/.config/spawn/node-edge.env` (and omits `LoadCredential=` / `--require-serve-token-credential`), and `scripts/keep/credentials.manifest` omits `spawn-serve.token` until Keep actively delivers `/run/keep/spawn-serve.token`.
- **Operator cutover steps** (only after `thinkseek/spawn-node#12` is deployed to `~/.local/share/spawn-rsi/bin/spawn-node` and Keep delivers `/run/keep/spawn-serve.token` mode `0600`):
  1. Confirm delivery, verify `go_units_pg_isolation=ok`, and dry-run validate a 3-row staged manifest (`typesafe.api-key`, `deepseek.api-key`, and `spawn-serve.token` -> `spawn-node-edge.service`):
     ```sh
     test -s /run/keep/spawn-serve.token && [ "$(stat -c %a /run/keep/spawn-serve.token)" = 600 ]
     bash scripts/keep/credential-health.sh --audit-keep-migration
     bash scripts/keep/credential-health.sh --validate-manifest /path/to/wave-k2-staged.manifest
     ```
  2. Cut over unit, redaction map, and health manifest in the follow-up cutover commit (preserving `go_units_pg_isolation` across unit and `~/.config/systemd/user/spawn-node-edge.service.d/*.conf` with zero `spawn.env` / `*DATABASE_URL*`):
     - In `deploy/systemd/spawn-node-edge.service`, remove `EnvironmentFile=-%h/.config/spawn/node-edge.env` (keep any non-secret host overrides such as `SPAWN_SERVE_ADDRESS` in a host-local drop-in listed in `deploy/systemd/host-local`, since `credential-health.sh` flags any `EnvironmentFile=` on a Keep-managed unit), add `LoadCredential=spawn-serve.token:/run/keep/spawn-serve.token` and `RestartPreventExitStatus=243 78`, and append `--require-serve-token-credential` to `ExecStart` so missing or malformed credentials fail closed with exit `78` (`EX_CONFIG`).
     - Add `"spawn-serve.token": ".config/spawn/node-edge.env"` to `KEEP` in `scripts/redact/secret-values.py` before retiring `~/.config/spawn/node-edge.env`.
     - Append the `spawn-serve.token` row (`spawn-serve.token | spawn-node-edge.service | - | - | ~/.config/spawn/node-edge.env | SPAWN_SERVE_TOKEN | -`) to `scripts/keep/credentials.manifest`.
  3. Install and enable the `.path` unit, restart `spawn-node-edge.service`, retire `~/.config/spawn/node-edge.env` (recording any retired value if rotating), and verify:
     ```sh
     cp deploy/systemd/spawn-node-edge.path deploy/systemd/spawn-node-edge.service ~/.config/systemd/user/
     systemctl --user daemon-reload
     systemctl --user enable --now spawn-node-edge.path
     systemctl --user restart spawn-node-edge.service
     systemctl --user is-active spawn-node-edge.service
     bash scripts/keep/credential-health.sh --audit-keep-migration
     bash scripts/keep/credential-health.sh
     ```
  4. **Rollback**: restore `~/.config/spawn/node-edge.env` (`0600`, zero Postgres credentials), revert `deploy/systemd/spawn-node-edge.service` to `EnvironmentFile=-%h/.config/spawn/node-edge.env` without `LoadCredential=`, `RestartPreventExitStatus=243 78`, or `--require-serve-token-credential`, disable `spawn-node-edge.path`, run `systemctl --user daemon-reload`, and restart `spawn-node-edge.service`.

### Wave K3 Cutover Procedure (Backup Suite & Node Gateway -> Keep)

Wave K3 prepares `spawn backup` / `spawn store` / `deploy/backup/lib.sh`, `spawn serve` (`spawn-serve.token`), and `spawn-node-gateway` for Keep delivery safely while active timers (including Vultr SG `spawn-backup.timer`) continue reading `~/.config/spawn/*` and `spawn.env`:

- **Pre-cutover safety (safe on live VMs now)**:
  - `crates/spawn-cli/src/{config.rs,backup.rs,backup/store.rs,serve.rs}` and `deploy/backup/lib.sh` prefer `$CREDENTIALS_DIRECTORY/{spawn.database-url,spawn.backup-drill-database-url,r2.credentials,r2-store.credentials,backup.key.k1,backup.encryption-key,spawn-serve.token}` when present (failing closed with exit `78` / `EX_CONFIG` on symlinks, empty files, bad permissions, or missing required keys without falling back to `.env`), and fall back smoothly when Keep files are absent.
  - All 8 `spawn-backup*.service` units retain `EnvironmentFile=%h/.local/share/spawn-rsi/spawn.env` while adding `78 243` to `RestartPreventExitStatus=`.
  - `crates/spawn-node-gateway` prefers `$CREDENTIALS_DIRECTORY/spawn-node-gateway.database-url` (exit `78` fail-closed) and `deploy/systemd/spawn-node-gateway.path` (`PathChanged=/run/keep/spawn-node-gateway.database-url`) is staged and ignored by `deploy/sync-units.sh` while uninstalled.
- **Operator cutover steps** (only after Keep delivers the corresponding `/run/keep/*` files mode `0600`):
  1. Confirm delivery and run the dry-run manifest validator across Wave K1 + K2 + K3 rows:
     ```sh
     bash scripts/keep/credential-health.sh --audit-keep-migration
     bash scripts/keep/credential-health.sh --validate-manifest /path/to/wave-k3-staged.manifest
     ```
  2. In the follow-up cutover commit, move non-secret host overrides (e.g. `SPAWN_WORKSPACE_ROOT`, `SPAWN_R2_ENDPOINT`, `SPAWN_R2_BUCKET`, `SPAWN_NODE_GATEWAY_LISTEN`, `SPAWN_NODE_GATEWAY_CELLS`) out of secret `.env` files, replace `EnvironmentFile=` on each cut-over unit with explicit `LoadCredential=` lines (`spawn.database-url`, `r2.credentials`, `backup.encryption-key` / `backup.key.k1`, `spawn.backup-drill-database-url`, `spawn-node-gateway.database-url`), update `KEEP` in `scripts/redact/secret-values.py`, and append the cut-over rows to `scripts/keep/credentials.manifest`.
  3. Reload units (`systemctl --user daemon-reload`), enable `spawn-node-gateway.path`, verify oneshot runs (`systemctl --user start spawn-backup.service`), and run `bash scripts/keep/credential-health.sh`.
  4. **Rollback**: restore private `0600` `.env` / key files, restore `EnvironmentFile=` (dropping `LoadCredential=`), disable `spawn-node-gateway.path`, `systemctl --user daemon-reload`, and restart services.

## The controller

`~/.local/share/spawn-rsi/controllers/<name>` is a symlink to
`<name>-<commit>`, that commit's `git archive`, read-only, with what the gate
needs from a controller that git does not hold (for Spawn, `web/node_modules`,
which `check-web.sh` builds the UI with: a reflink copy of the deploying
checkout's, a few MB of metadata on btrfs; refused unless it was installed from
the commit's lockfile). `deploy/controller.sh` builds one and switches the
symlink atomically (rename over it); the one it replaces stays as
`<name>.prev`, and older ones are removed once no process uses them. The
integrator resolves the symlink once per step (gate and scenarios), so a gate
runs on one commit's files even across a switch. `deploy/test-controller.sh`
tests the switch (scratch directories only).

Between a deploy's pre-stop build and its cutover activate, the built
generation is pinned by a marker in
`controllers/.pins/<generation-basename>.<deploy-pid>`: while that PID is
alive, `gc` and activate's cleanup keep the pinned generation even when it
is neither current nor previous; activate removes the marker only after the
atomic symlink swap, and `gc` prunes markers whose owner PID is dead. The
restore drill classifies `.pins/` as internal metadata. `switch <name>
<commit>` resolves a commit to the exact `<name>-<commit>` primary, then a
`<name>.prev` whose `.controller` names the commit (so a rollback to a
commit whose primary was pruned still lands on the surviving gate
generation), then the matching current link, then the newest surviving
`<name>-<commit>-<gate8>` generation; it fails when nothing of the commit
survives.

| Controller | Commit | Read by | Moved by |
| --- | --- | --- | --- |
| `spawn` | the deployed commit (the missions repo's `main` after a deploy) | `spawn-integrate` (`SPAWN_GATE`), `spawn-maintenance`, mission 4's `--gate .../rsi/scenarios` and `--backlog .../rsi/backlog` | `deploy/deploy.sh`, with the install |
| `supply-pa` | the live `main` of `missions/supply-pa.git` | mission 6's `--gate .../gate/scenarios` and `--backlog .../gate/backlog` (the gate script is Spawn's) | the owner's push to that repo, below |

Supply PA's tree runs on dependencies git does not hold: `pnpm install`
output from its lockfile (its manifests and lockfile are protected, so only
an owner install changes them). They live in a deps store, one tree per
lockfile hash, never in the owner's checkout, whose `.pnpm` every agent may
write:

    ~/.local/share/spawn-rsi/deps/supply-pa/<sha256 of pnpm-lock.yaml>/
    ~/.local/share/spawn-rsi/deps/supply-pa/current -> <that hash>

`deploy/controller.sh deps supply-pa <git-dir> <commit>` installs a tree
(`pnpm install --frozen-lockfile --ignore-scripts
--config.package-import-method=clone-or-copy` from the commit's lockfile,
then read-only; a hardlink into pnpm's store is refused, since making it
read-only would change the store). `--ignore-scripts` is deliberate: the
install runs as the owner with network, and a lifecycle script in the root
or a workspace package would run there. Nothing in the tree needs one
(`pnpm-workspace.yaml` sets `allowBuilds: esbuild: false`, and esbuild's
binary comes from its platform package); a dependency that does need a
build step is an owner decision and a reason to revisit the line. `update`
installs the tree when the lockfile's has none, and `build` refuses a commit
whose tree is missing. A switch points `current` at that commit's tree and
removes the trees nothing uses: not the current or the previous controller's
(`.deps` in each), not one an agent's workspace links into
(`ws/<agent>/node_modules/.pnpm`), not one a process holds. An agent's
workspace therefore keeps the dependencies it built with until the
workspace is gone.

"Read-only" is a boundary against accidents, not against agents. Engines run
as the same uid as everything else here: one that means to can hardlink a
store file (the inode is then writable by its workspace and the store
together) and write it, or chmod a file it copies. What the modes give is
the accident: a build, a test or an engine's Write tool cannot change the
store by mistake, the gate's sandbox shows it read-only, and a deliberate
change has to be a deliberate act (a hardlink, a chmod) instead of a slip.
Confining a deliberate agent takes per-agent uids or a mount per engine,
which is the owner's decision.

Engines and gates read the store through `SUPPLY_PA_DEPS`: a line
`SUPPLY_PA_DEPS=/home/ckl/.local/share/spawn-rsi/deps/supply-pa/current`
in `spawn.env` (a literal path, as systemd's EnvironmentFile does not expand
`$HOME`); Spawn hands it to every engine's pane, and the gate carries it into
its sandbox. Unset, `gate/scenarios/build`, the drivers and the default in
`gate/scenarios/bind` use that pointer anyway, and the owner's checkout is
never a source.

An owner push to a gated source other than Spawn (Supply PA): stop
`spawn-integrate`, push to `~/.local/share/spawn-rsi/missions/<repo>.git`, run
`spawn mission moved --source <that repo> --from <old> --to <new>`, then

```sh
deploy/controller.sh update supply-pa ~/.local/share/spawn-rsi/missions/supply-pa.git main
```

and start `spawn-integrate` again. Until that update, the mission keeps
judging with the scenarios and backlog of the commit before. The update
installs the new lockfile's deps tree first when it has none (it needs
network and `pnpm`), so a push that changes the lockfile is complete only
once that has run.

The move to controllers was made once per host by a cutover script, retired
(ADR-008 Purge-3) once every host ran on the controllers: a new host starts on
them through `deploy/controller.sh` and `deploy/deploy.sh`.

## Which objectives the gate cannot judge

The gate's sandbox is not the host: it has no systemd user manager and no
delegated cgroup (the owner's ruling, 2026-11-06), so an objective whose
scenario judges the host's resource envelopes cannot run in it. Such a
scenario exits 6, the gate's host-fault exit, with its own `cannot_judge`
fact (`rsi/scenarios/nightly/029.sh`'s `cannot_judge()`). On the base the gate
caches the result `cannot_judge`, so the scenario stops no other landing;
on the candidate it is skipped as a regression, and an objective-29 task is
never rejected or aborted for it: the integrator records a `host_fault`
with the evidence `cannot_judge`, retried after the backoff and counted
toward no halt. The owner judges that objective outside the gate (mission
7), and marks its scenario `# rsi: task-only`, so the gate runs it only as
its own task's scenario, never on the base for another gate nor as a
regression (scripts/rsi/gate.sh).

| Objective | Scenario | Why the gate cannot judge it |
| --- | --- | --- |
| 029 | `rsi/scenarios/nightly/029.sh` | every execution and gate runs in a systemd user scope with memory and CPU limits; the sandbox has no user manager to make one |
| 238 | `rsi/scenarios/nightly/238.sh` | spawn-backup.service's start limit is the user manager's: the scenario runs the unit's settings in a transient user timer and service, and the sandbox has no user manager to make them |

A new objective of this kind says so in its scenario's header and adds a row
here.

One fact of the same kind comes from the gate itself, not from a scenario:
`dependencies`. When a candidate's dependency graph does not resolve
offline and its base's does not either, the host's cargo registry lacks a
crate main needs (a runner never sent it, a pruned cache): the gate writes
`{"cannot_judge":true,"scenario":"dependencies","runs":"1",...}` and exits
6, and the integrator records it as above. It is any objective's, and it
ends when the host gets the crate; a candidate whose base resolves is
still rejected for its graph.
