# Upgrading a running Spawn

The loop is meant to run without stopping. This document says which parts can
be replaced while it runs and which need the engine to stop.

## Processes

| Process | Started by | Lifetime | In-memory state |
| --- | --- | --- | --- |
| engine | `spawn run` in a Herdr terminal (`spawn-hc`, embedded `herdr-core`; `legacy herdr` retired) | one execution | native session context |
| terminal host | `spawn-hc serve` (`deploy/systemd/spawn-hc.service`, independent user unit/cgroup) | the host (survives `spawn-loop` restarts; `KillMode=process` + holder/adoption preserves PTYs across `spawn-hc` restarts) | open terminal PTYs |
| runner | Bridge `launch` | parent of the engine; writes its exit file | none |
| Bridge | `spawn tick` or `spawn loop` | one tick or the loop | session map, log cursor, transcript read offsets, last screen reading |
| Observer | same process as the Bridge | same | log cursor, per-session tracking |
| dispatcher and liveness rule | `spawn loop` | the loop | none: idempotency keys and digest markers are in the commands they submitted |
| integrator | `spawn integrate` | the process | none |
| UI server | `spawn serve` | the process | none |
| model relay | `spawn-model-relay` (systemd) | the process | none: each request is relayed and forgotten; streams in flight |

## Hot: replace and restart

These hold no state that is not rebuildable.

- **Bridge and Observer.** `recover()` replays `spawn_events` and rebuilds the
  cursor and the session map. A running execution keeps running in its
  detached Herdr (`spawn-hc` / `spawn-hc.service`) terminal while the Bridge is down; the next tick reads its transcript from the
  start (event keys make a second read a no-op) and its exit file, if the
  engine ended meanwhile.
- **Dispatcher and liveness rule.** They decide from the log on every pass;
  their idempotency keys derive from the facts, so a restarted loop does not
  submit the same command twice.
- **Integrator.** Its state is the control stream of the event log (task and
  mission rows are folds of it). It records a verdict before it moves git, so
  a killed integrator resumes from the recorded state.
- **UI server.** Holds no durable in-memory state (`spawn serve`, or split
  `spawn-core` + `spawn-node-edge`). Human writes execute directly as
  idempotent SQL calls (`spawn_human_*`), and SSE streams resume cleanly via
  `Last-Event-ID`.
- **Model relay.** `scripts/model-relay.py` keeps nothing between requests.
  Install the new script over the old one
  (`install -m 755 scripts/model-relay.py ~/.local/share/spawn-rsi/bin/`)
  and `systemctl --user restart spawn-model-relay`. The restart cuts the
  model calls in flight: a running engine sees an API error for those turns
  and Claude Code retries them; engines that start while it is down run the
  default profile on Claude Code's own settings, and cheap starts fail and
  reach the supervisor (docs/fleet-architecture.md §3.3). Restart it when
  the engines are idle if a cut turn matters. Setting or changing `SPAWN_MODEL_RELAY`,
  `SPAWN_CHEAP_MODEL` or `SPAWN_SMALL_MODEL` takes a `spawn-loop` restart and
  applies to engines started after it.

## Cold: needs the execution to end

- **The engine.** A process does not change its binary. Killing it ends the
  execution; `CommandAction::Resume` starts it again with the recorded native
  session id. The transcript survives, the turn in flight does not.
- **The runner.** It is the engine's parent process. Killing it kills the
  engine.
- **The engine's models.** An engine keeps the base URL and model slots it
  started with. A new profile, a relay that came back, or new model names
  reach it only through a stop and a resume (delivery does this when a task
  needs another profile).

## Version-coupled boundaries

These are not about process lifetime. They break when two versions meet.

1. **`EventKind` is a closed enum for writing; the PostgreSQL reader is
   forward-tolerant of unknown dotted names.** The core `EventKind` enum is
   strongly typed and closed, so every event this build writes names one of
   its variants. On the pinned PG read path (`crates/spawn-postgres/src/row.rs`,
   `decode_event_kind`), a stored `kind` that is a syntactically valid dotted
   ASCII name — at least two non-empty segments of lowercase letters, digits
   or `_`, such as a future expand-contract name (the tolerance test uses
   `future.v99_event`) or one of the retired names in `RETIRED_EVENTS`
   (`session.native_ended`, `notice.typed`, `notice.received`,
   `notification.received`) — but is not a known variant is skipped once with
   one warning per name and decoded as `Ok(None)`; the row is omitted from
   the folded log and the timeline, so a reader built before the writer keeps
   recovering. A genuinely malformed row still fails closed with
   `StoreError::Corrupt` and the next tick exits 1: an invalid dotted name, a
   malformed `kind` JSON value, or an undecodable payload for a known event.
   The tolerance is forward-only: a binary rolled back to a pre-tolerance
   build after newer event kinds exist still treats the unknown name as
   corrupt and takes the strict failure path in the `session.compacted`
   rollback note later in this item.
   A writer is different: a record whose `source` a
   reader does not know (a source since removed, such as `layerfs` or
   `codex`) is skipped with one warning per name, and the timeline shows it
   as stored, so removing a writer stops no reader. An `engine` field is
   text, read whatever it names. A field added to a variant is optional
   (`serde(default)`, left out when unset), so a record from before it
   reads, and a reader from before it ignores it: `session.native_started`
   gained `engine_version` this way. The newest variant is `session.compacted`
   (`EventKind::SessionCompacted`, written when a Claude session compacts its
   context): see the rollback paragraph under [Deploying](#deploying).
2. **The schema.** `migrate()` runs `create or replace` on every connect. An
   additive column or view is safe for a reader built before it. A removed or renamed
   column is not. `spawn loop` holds one connection, so a migrated schema takes
   effect on its next connection, not on the running one.
3. **The SQL functions.** `spawn_append`, `spawn_submit`, `spawn_claim` and
   `spawn_finish` keep the ordering guarantees. A running transaction sees one
   version of a function, so replacing them mid-transaction is safe; a change
   to their meaning is not. `spawn_append` refuses an `execution.started`
   while the session's latest execution has no Bridge-written end
   (`StoreError::Rejected`): a Bridge that handles the refusal fails that
   start; one built before it would fail the whole tick, but it never
   starts a second execution of a session it knows runs one, so it meets
   the refusal only when two Bridges race.
4. **The runner's files.** A running runner is the binary it was started
   with. It writes the exit code to `SPAWN_EXIT_FILE` (`.spawn/exit-<execution>`
   in the workspace); the Bridge reads it, so its path and format must stay
   the same across versions. An execution with no exit file is
   ended as `Lost` once no runner the Bridge launched runs it: its terminal
   is gone, dead, or does not hold the launch (issue #15). `HerdrCoreHost` verifies
   its own launch via the daemon's terminal list, private host owner records, and
   the launch environment file name (`spawn-launch-<terminal>-...`). A runner launched before
   launch-file attribution carries no such name and is ended as lost (its
   terminal killed, its final checkpoint taken) at the first tick: stop such
   executions before the deploy, or let the normal paths resume them (the
   liveness rule for the supervisor and residents, the dispatcher's one resume
   of a lost worker).
5. **The Claude transcript.** Its format is the engine's. `claude_line` skips
   lines it does not know, so an engine release that adds line types causes
   no failure, but a renamed field silently drops the events it carried.
6. **Commands with a model profile.** `CommandAction` refuses unknown
   fields, so a binary from before `model` fails a `start` or `resume` that
   names one (delivery always does). `execution.started` carries `model` only
   for the cheap profile, and readers ignore fields they do not know.
7. **Hooks.** Spawn configures none (the Bridge's inline `--settings` has no
   `hooks`) and has no `spawn hook` command. An engine whose own settings
   still name `spawn hook` gets exit status 1 from it, which Claude Code
   reports as a non-blocking hook error; its events still come from the
   transcript.
8. **The prompt contract.** Delivery writes the task prompt and the
   `.spawn/report.md` convention. The engine reads them as plain text. A
   change here is hot for the dispatcher and cold for the engine only in that
   the running turn keeps the old instruction.
9. **Herdr (`spawn-hc` / `herdr-core`) and agy** (issue #91 P2 PR 2, single-Herdr PR #150, legacy retirement AR-4B2).
   Embedded `herdr-core` via sibling `spawn-hc` (`SPAWN_HERDR_MODE=core` or unset; `legacy` is retired and refused) speaks OpenRPC generation
   `EXPECTED_GENERATION = 1` (`crates/spawn-host/src/herdr_core.rs`) and
   performs agent detection out of sandbox on the host (`herdr_witness`). Because
   `spawn-hc serve` / `spawn-hc hold` run in their own session independently
   of `spawn-loop`, restarting `spawn-loop` keeps running Agent PTYs alive;
   upgrading `spawn-hc` across incompatible generations requires stopping
   active executions first. Legacy external `herdr 0.9.5` (`crates/spawn-host/src/herdr.rs`)
   has been retired and `SPAWN_HERDR_MODE=legacy` fails closed. The rules
   reading agy's screen stay at `2026.10.05.1` alongside `spawn-host`'s
   `herdr_core` / `herdr_witness` tests. agy's transcript format is agy's, as
   Claude Code's is Claude Code's (boundary 5). `agy_line` skips what it does not
   know, and reads `transcript_full.jsonl`; a renamed field drops the events it
   carried. Nothing of this runs until `SPAWN_ENGINES` names `agy`, which is
   unset (`claude`) by default.

   `GET /api/capabilities` shows the active Herdr engine (`herdr-core`),
   binary version, the running daemon's build id (distinguishing two builds
   of one version; `unknown` when it has none), expected generation,
   `witness: "host"`, and shard count (`SPAWN_HERDR_SHARDS`).
10. **`model_label` on `start`** (Herdr PR 4). `CommandAction::Start` has an
    optional `model_label`, left out of the JSON when absent, so a Claude
    Code start is byte for byte what it was. A Bridge built before it
    refuses a command that carries it (`deny_unknown_fields`). Delivery
    writes one only for a task on an agy preset, and the dispatcher and the
    Bridge are one binary, so the exposure is a rollback with such a start
    queued. **Before rolling back** to a Spawn without `model_label`, drain
    the queued starts that carry it: let them finish, or cancel their tasks
    (`select id from spawn_commands where state <> 'finished' and action ?
    'model_label'` lists them). The Master Control wake
    (`spawn_human_master_message`) copies `model_label` from the session's
    newest start too, so the same rule holds for it.
11. **agy updates itself.** agy's version is shown in `GET
    /api/capabilities`. A `major.minor` Spawn was not checked against
    (`AGY_TESTED`, `crates/spawn-core/src/driver.rs`) raises the notice
    `agy_version_untested`, once per version, and refuses nothing: a screen
    Spawn cannot read reads `Unknown`, which types nothing. After checking
    its screens and transcript, add its `major.minor` to `AGY_TESTED`.

12. **The filesystem view of engines (`BwrapView` / `ContainerView`)** (H5,
    decision C2 N6, PR #126; docs/fleet-architecture.md §3.9). Engines without
    deny rules of their own (agy) start inside a `bwrap` view
    (`SPAWN_ENGINE_VIEW=required`, the default; Claude Code can also opt in
    with `SPAWN_CLAUDE_SANDBOX=1`). A bare host that enables agy needs a working
    `bwrap` (bubblewrap 0.9.0 was checked) on the loop's `PATH`; without one,
    every agy start is refused (`engine_unavailable:` in the start's outcome)
    while Claude Code runs on. Inside container runtimes, `SPAWN_ENGINE_VIEW=container`
    uses `ContainerView` (failing closed on bare hosts and never falling back
    to `ContainerView` when the `bwrap` binary is missing). Safe read-only
    host toolchain inheritance defaults to `auto` (`SPAWN_SANDBOX_INHERIT_HOST=auto`,
    or `[sandbox].inherit_host = "auto"` in `spawn.toml`, binding standard
    toolchains read-only while refusing secret paths; `off` disables).
    `SPAWN_ENGINE_VIEW=off` disables the view only on the owner's explicit
    choice. Inside `BwrapView`, `~/.gemini` holds only agy's home
    (`SPAWN_AGY_HOME`), agy's `TMPDIR` is `<agy home>/.spawn-tmp`, and masked
    paths (`~/.gemini` outside `SPAWN_AGY_HOME`, `~/.claude`, `/run/keep`, …)
    are refused if configured as writable or engine home. The view is resolved
    at each launch, so a running execution keeps its view until its next
    launch. A rollback to a Spawn without the view simply starts agy without
    one.

## What the loop may improve by itself

- Integrator and dispatcher logic.
- The Observer, its judge and its thresholds.
- The UI and the documentation.

## What a candidate must not change

A candidate that changes any of these cannot be judged while the loop runs,
because the change breaks the reader that judges it:

- `EventKind` variants (adding one is safe only once every reader carries
  it).
- Destructive changes to `crates/spawn-postgres/sql/schema.sql`.
- The screen-reader markers the installed engine prints. Extending the
  marker list is safe; replacing it is not.

`scripts/rsi/gate.sh` builds the base and the candidate in separate trees and
runs every check on the candidate, so a candidate that fails to build or
breaks a scenario is rejected before `main` moves. The gate has no check
aimed at the boundaries above: the e2e and black-box scenarios catch a break
only where they exercise it.

## Deploying

### Single-Herdr migration (`tmux` removal)

`tmux` support has been removed (PR #150); `herdr` is now the sole terminal
backend:

- Setting `SPAWN_TERMINAL_BACKEND` to `"tmux"` (env) or `[terminal].backend = "tmux"`
  in `spawn.toml` is **explicitly refused fail-closed** at startup (unset/empty
  or `"herdr"` is required).
- **Pre-upgrade steps**:
  1. Remove any legacy `tmux` configuration (`SPAWN_TERMINAL_BACKEND`,
     `SPAWN_TMUX_PROGRAM`, `SPAWN_TMUX_SOCKET`, `[terminal].backend = "tmux"`),
     and stop any pre-upgrade tmux-hosted executions cleanly before restarting
     `spawn-loop`.
  2. Ensure sibling `spawn-hc` is installed next to `spawn` (`cargo install --path crates/spawn-hc`;
     `deploy/deploy.sh` and `rsi/scenarios/build` build/install both `spawn` and `spawn-hc`).
  3. Runtime uses embedded `herdr-core` via sibling `spawn-hc` (`SPAWN_HERDR_SHARDS=1..=64`);
     remove any legacy `SPAWN_HERDR_MODE=legacy` or `SPAWN_HERDR_PROGRAM` overrides
     before restarting (`SPAWN_HERDR_MODE=legacy` is explicitly refused).

### Phase 2 opt-in UDS + Go front cutover (`SPAWN_DEPLOY_EDGE_MODE=go-uds`) & rollback

`deploy/deploy.sh` defaults to `SPAWN_DEPLOY_EDGE_MODE=legacy` and keeps single-process
`spawn serve` / `spawn-node-gateway` / `spawn-jev-relay` unless opt-in `go-uds`
is requested (PR #159; see [deploy/systemd/README.md](../deploy/systemd/README.md#deploying)):

1. **Read-only preflight check (zero host mutation, zero secret echo)**:
   ```sh
   bash deploy/deploy.sh --check-phase2-cutover [<units-dir>]
   ```
   Verifies executable `spawn-node` (`~/.local/share/spawn-rsi/bin/spawn-node`),
   all four regular unit files (`spawn-core.service`, `spawn-node-edge.service`,
   `spawn-node-gw.service`, `spawn-node-out.service`), zero `spawn.env` /
   `*DATABASE_URL*` references in the 3 Go units and their drop-ins, and
   `LoadCredential=typesafe.api-key:/run/keep/typesafe.api-key` +
   `RestartPreventExitStatus=243 78` on `spawn-node-out.service`.
2. **Opt-in cutover**:
   ```sh
   SPAWN_DEPLOY_EDGE_MODE=go-uds bash deploy/deploy.sh <verdict-file>   # or --main / --landed
   ```
   Runs preflight first, applies units, starts `spawn-core.service`, and waits up to
   `SPAWN_PHASE2_CORE_SOCK_TIMEOUT_SECS` (default `15`, valid `1..=300`) for
   the core to answer `GET /ipc/v1/hello` on `${XDG_RUNTIME_DIR}/spawn/core.sock`
   (`curl --unix-socket`; the socket file alone is no sign the core is up, as
   `spawn-core.socket` makes it first). If the core does not answer in time, it
   **aborts fail-closed without stopping any legacy unit**. Once it answers, it
   stops legacy `spawn-serve` (with its `.socket`), `spawn-node-gateway`
   (with its `.path` credential watcher and `.socket`) and `spawn-jev-relay`
   (with its `.path`), each front in one call whatever state its units are
   in (a unit never installed is left out), starts
   `spawn-node-{edge,gw,out}` (and an installed `spawn-node-edge.path`),
   restarts `spawn-loop` / `spawn-integrate`, and waits until each of the 4
   Phase 2 fronts serves, not only is active (a front that does not keeps
   `phase2-rollback.pending`, so the next legacy deploy rolls back;
   `deploy/systemd/README.md`, "Socket activation"). A deploy does not change what starts at boot: disable
   the outgoing legacy units that are installed (`spawn-serve.service`,
   `spawn-node-gateway.service`, `spawn-node-gateway.path`,
   `spawn-jev-relay.service`, `spawn-jev-relay.path`) and put away their
   sockets (`deploy/systemd/README.md`, "Socket activation").
3. **Post-cutover verification**:
   `systemctl --user status spawn-core spawn-node-edge spawn-node-gw spawn-node-out`,
   `curl -fsS --unix-socket "${XDG_RUNTIME_DIR}/spawn/core.sock" http://localhost/ipc/v1/hello`,
   and `scripts/keep/credential-health.sh`.
4. **One-step reversible rollback (`go-uds` -> `legacy`)**:
   ```sh
   SPAWN_DEPLOY_EDGE_MODE=legacy bash deploy/deploy.sh <verdict-file>   # or --main
   ```
   When `legacy` runs (or `SPAWN_DEPLOY_EDGE_MODE` is omitted), `deploy.sh`
   stops running Phase 2 units (`spawn-node-edge.service` with
   `spawn-node-edge.path`, and `spawn-core.service` with `spawn-core.socket`,
   each in one call) **before** restarting legacy `spawn-loop`,
   `spawn-integrate`, `spawn-serve`, `spawn-node-gateway` (and its `.path`),
   and `spawn-jev-relay` (preventing `:8787` / `:18096` port conflicts),
   each waited for until it serves; a rollback that fails keeps
   `phase2-rollback.pending`, and the next legacy deploy finishes it. Then
   disable the Phase 2 units that are installed (`spawn-node-edge.service`,
   `spawn-node-edge.path`, `spawn-node-gw.service`, `spawn-node-out.service`,
   `spawn-core.service`) and put away `spawn-core.socket`, so a reboot does
   not start them (`deploy/systemd/README.md`, "Socket activation"). For an
   immediate manual unit rollback without rebuilding:
   ```sh
   systemctl --user stop spawn-node-edge spawn-node-gw spawn-node-out spawn-core
   # With spawn-node-edge.path or spawn-core.socket installed, name each in
   # that same call (... spawn-node-edge.path spawn-core.socket ...), or a
   # Keep token write or a connection starts its service again.
   systemctl --user restart spawn-loop spawn-integrate spawn-serve spawn-node-gateway spawn-jev-relay.path spawn-jev-relay
   ```

### Pure-D6 workspace backend (`SPAWN_WORKSPACE_BACKEND=d6`)

- **Default (only active backend)**: `SPAWN_WORKSPACE_BACKEND` defaults to `d6` when unset or
  empty, and `"d6"` (trimmed, exact lowercase `"d6"`) is the only accepted value. On startup
  against a clean root, `spawn` writes `.spawn-workspace-backend` (`d6`), initializes `.d6/cas`,
  and binds/checks `.d6/cas/.gc-fence` against PostgreSQL. Optional CAS/L1 overrides remain
  `SPAWN_D6_CAS_DIR`, `SPAWN_D6_TMPFS_ROOT`, and `SPAWN_D6_TMPFS_BUDGET_MB=2048`.
- **Retired options, legacy roots & `spawn.toml` upgrade notes**:
  - **Rejected fail-closed**: retired `SPAWN_WORKSPACE_BACKEND` values and
    `.spawn-workspace-backend` markers (`git`, `auto`, `cow`, `overlay`, `d6-shadow`),
    unmarked legacy `.cow/`, `.overlay/`, and `.d6-shadow/` directories, and unmarked
    per-agent `.git` workspace checkouts under `SPAWN_WORKSPACE_ROOT` are rejected fail-closed
    at startup (`WorkspaceBackend::parse_strict` / `root_backend`).
  - **Removed `spawn.toml` keys**: `[storage].cas_dedup` (including `cas_dedup = true`
    generated by older `spawn init` templates) and `[storage.d6].strict_fail_closed` are
    rejected because config loading uses `deny_unknown_fields`; delete `cas_dedup` and
    `strict_fail_closed` from existing `spawn.toml` files before restarting.
  - **Removed env vars (ignored if present)**: `SPAWN_D6_STRICT_FAIL_CLOSED` and
    `SPAWN_CAS_DEDUP` are no longer read by `spawn` (ignored, not rejected).
- **Migrating from pre-Purge-1 `git` workspace roots**: In-place `GitWorkspace`, runtime
  `cutover`, and `rollback_to_git` are retired (see [d6-cas-v1.md](./d6-cas-v1.md)). Choose
  one of two supported upgrade paths:
  1. **Clean-slate fresh root (ADR-008/009, recommended)**:
     - Stop `spawn` on the legacy root and point `SPAWN_WORKSPACE_ROOT` to a fresh empty root
       (you may preserve bare upstream mirrors in `.sources/` and `.transcripts/`, but do not
       copy a `git` `.spawn-workspace-backend` marker or legacy per-agent `.git` working trees).
     - Start `spawn`: `claim_root` claims the root as `d6` and binds `.d6/cas/.gc-fence` to PG.
     - Verify CAS and ledger state via `spawn storage reconcile --json`, `spawn storage gc --json`,
       and `spawn storage verify-bundle --bundle <bundle-path> --project <project-id> --json`.
  2. **Two-step historical bridge (to preserve unlanded local `git` branches)**:
     - Run the pre-Purge-1 intermediate build (`5fc1aeaa`) against the legacy root and execute
       two sequential commands for each active project (`--to` and `--verify` are mutually
       exclusive on `5fc1aeaa`):
       1. `spawn storage cutover --to d6 --project <project-id> --repo <bare-repo> [--root <dir>]`
       2. `spawn storage cutover --verify --project <project-id> --repo <bare-repo> [--root <dir>]`
       The first `--to d6` run writes `<root>/.spawn-workspace-backend` (`d6`), populates `.d6/cas`
       and `RefLedger`, and binds `.gc-fence`.
     - Before starting the Pure-D6 build (`Purge-1+`), manually remove any leftover legacy
       directories on that marked root (such as `.d6-shadow/`, `.cow/`, `.overlay/`, or old
       per-agent `.git` worktree directories — do not delete `.sources/` or `.transcripts/`):
       on Pure-D6 builds, reading `<root>/.spawn-workspace-backend` (`d6`) returns early before
       scanning subdirectories, so leftover legacy directories on an already-marked `d6` root are
       not automatically refused and must be removed by hand (whereas unmarked roots without the
       marker still fail closed).
     - Upgrade to the Pure-D6 build (`Purge-1+`) and verify with
       `spawn storage reconcile --json`, `spawn storage gc --json`, and
       `spawn storage verify-bundle --bundle <bundle-path> --project <project-id> --json`.

A deploy that enables agy (`SPAWN_ENGINES=claude,agy`) also needs, in the
loop's environment, `SPAWN_AGY_MODEL` (Herdr uses embedded sibling `spawn-hc`;
optionally set `SPAWN_TERMINAL_BACKEND=herdr`, `SPAWN_AGY_PROGRAM`, `SPAWN_AGY_HOME`),
and a working `bwrap` (or `SPAWN_ENGINE_VIEW=container` inside a container runtime;
item 12 above), a logged-in agy, and Host/Herdr detection (`herdr_witness`). Without them,
an agy start is refused before launch, saying what is missing. Claude Code
is unaffected. The loop probes the engines at its start and hourly
(`<program> --version`, `agy models`; bounded, no shell, login files only
`stat`ed; an engine `SPAWN_ENGINES` does not name is never run): an agy
whose probe fails, or a preset's or `SPAWN_AGY_MODEL`'s
label that `agy models` does not list, makes no start and raises
`engine_unavailable`, while Claude Code keeps running. `GET
/api/capabilities` shows what the probe found.

`deploy/deploy.sh <verdict-file>` replaces the binary of the live fleet on
this host. It refuses unless the verdict file is the gate's, accepted, for
exactly the checked-out HEAD (`"candidate"`) over the missions repository's
current `main` (`"base"`); the gate records both commits in every verdict.
Then: a backup (the password reaches `pg_dump` through `PGPASSWORD`), a
release build, the binary swapped by rename (`spawn.prev` kept), then, with
`spawn-integrate` stopped and `main` checked again, the schema migrated and
`main` moved forward, and finally `spawn-loop`, `spawn-integrate` and
`spawn-serve` restarted. A failure after the integrator stopped restarts the
services before the script exits. With `SPAWN_DEPLOY_MIRROR` set, a deploy
that succeeded then publishes that `main` to the mirror (a plain push, never
forced; a push that fails is said and is not the deploy's failure; a mirror
whose URL carries a credential is refused before anything is done: the
credential goes in a credential helper or a deploy key). Details in
[deploy/systemd/README.md](../deploy/systemd/README.md#deploying).

Rolling back to `spawn.prev` is safe only until the deployed binary writes an
event kind the previous one lacks (boundary 1 above): from then on the
previous binary cannot decode the log. For example, a binary whose
`EventKind` lacks `execution.end_stalled`, `notice.typed` or
`notice.received` halts on the first one in the log, as one that lacks
`message.typed` or `message.taken` (objective 045) does (and one whose
`CommandAction` lacks `discard` fails that command); roll forward instead.

`session.compacted` (`EventKind::SessionCompacted`, super-agent context
PR-3) makes a deploy roll-forward-only. The Observer writes it for Claude
Code's `compact_boundary` line, which any Claude session prints at its first
automatic compaction, so the first one usually lands within hours of the
deploy. From then on a binary without the variant halts: `spawn.prev` from
before PR-3, and any `N-1` node of a mixed-version fleet, hits
`StoreError::Corrupt` on its next tick and exits 1. Upgrade every process
and node that reads the log before, or together with, the release that
ingests it, and roll forward rather than back once a compaction is in the
log.

Rolling back from a binary whose gates run in units (gate v2 step 2) to one
that runs them as children: stop the gates first (`systemctl --user stop
'spawn-gate-*'`) and remove `$SPAWN_WORKSPACE_ROOT/judgings/`, with
`spawn-integrate` stopped. The older integrator adopts no unit: it judges
the same tasks again beside them, and their judgings keep their controllers
from ever being removed.

## AI-era smooth self-upgrade (`deploy/self-upgrade.sh` & external watchdog)

When promoting prebuilt immutable releases (`$SPAWN_RSI_DIR/releases/<tag>/`,
holding `spawn`, optional `spawn-node-gateway` / `spawn-hc` / `spawn-node`,
`web/dist/` or `web.tar.gz`, and `SHA256SUMS`), upgrades follow a four-layer
zero-downtime protocol:

1. **Immutable release & fail-closed verification (canary-ready)**:
   `deploy/self-upgrade.sh --role <control-plane|worker-node> --version <tag>`
   acquires `$SPAWN_RSI_DIR/self-upgrade.lock` (closing the lock FD before
   spawning hooks or units), validates strict multi-path `SHA256SUMS` coverage
   (rejecting path traversal, symlinks outside the release, unlisted entries in
   the release root — only `SHA256SUMS`-verified executables are linked into
   `bin/` — missing executable bits, setuid/setgid modes, non-regular/link
   `web.tar.gz` members, and pre-existing unlisted `web/` alongside `web.tar.gz`),
   and extracts `web.tar.gz` using `--no-same-owner --no-same-permissions` +
   `chmod u-s,g-s,u+rwX,go+rX,go-w` into `$SPAWN_RSI_DIR/web-extracted/<tag>`
   **before** touching `current`, `previous`, `bin/`, or `web`. Only currently
   active systemd units are targeted, owner-stopped units
   (`ActiveState=inactive`, `SubState=dead`, `Result=success`) are never started
   on either upgrade or rollback, and `systemctl restart --job-mode=ignore-requirements`
   is used so `Wants=` relationships (such as `spawn-integrate.service`
   declaring `Wants=spawn-loop.service`) never pull up an owner-stopped peer
   unit; zero active units on upgrade fail closed unless
   `--allow-no-active-units` is passed (which records `staged (0 active units;
   no units restarted or verified)` instead of `verified healthy`). On a first
   upgrade from a legacy non-symlink live layout (`bin/*` regular executables
   and `web/` directory without `current`/`previous`), the live binaries and
   `web/` are atomically snapshotted into `releases/pre-upgrade-<utc-ts>/`
   (with generated `SHA256SUMS`) before switching so rollback preserves every
   legacy binary and UI asset. URLs (`scheme://...`), `Authorization:` /
   `Cookie:` / `Set-Cookie:` headers, `Bearer`/`Basic` credentials,
   JSON/key-value/CLI-flag secrets (`password`, `passwd`, `passphrase`, `token`,
   `secret`, `api[_-]?key`, `access[_-]?token`, `refresh[_-]?token`,
   `private[_-]?key`, `client[_-]?secret`, `session`, `key`), and bare `sk-...`
   tokens are redacted across `upgrade-state.json`, `upgrade-audit.jsonl`,
   script stdout/stderr, and captured backup-hook, drain, and `init-db` output.
2. **DB-blind stateless Canary / remote node (`--role worker-node --db-blind`)**:
   Remote/edge node units that never run schema migrations (such as
   `spawn-node.service`) should upgrade first with `--db-blind`. Before touching
   any symlink, `--db-blind` inspects each target unit's `ExecStartPre` (via
   `systemctl show`, fragment unit files, and drop-ins) and fails closed if any
   unit invokes `init-db`.
3. **Control-plane (`--role control-plane`, 1C/1G)**:
   Runs any configured pre-upgrade backup hook first, writes sanitized metadata
   to `upgrade-state.json` (`upgrading` -> `active`), atomically flips symlinks
   with same-filesystem temporary links (`mv -Tf`), executes `spawn init-db`,
   restarts `spawn-node-gateway` then `spawn-serve`, and probes `ActiveState=active`,
   `SubState=running`, `NRestarts == 0`, plus HTTP readiness (`/` on serve; non-5xx
   / signed protocol codes on the gateway). Any failure triggers immediate atomic
   rollback (`current -> previous`) and unit recovery (exit `3`).
4. **Fleet-loop worker host (`--role worker-node`, Epoch Drain + `spawn init-db` via `spawn-loop.service`)**:
   Because `deploy/systemd/spawn-loop.service` configures
   `ExecStartPre=%h/.local/share/spawn-rsi/bin/spawn init-db`, restarting
   `spawn-loop` executes `spawn init-db` with the new binary. Fleet-loop worker
   hosts are **not** DB-blind and therefore roll out *after* control-plane R2
   backup and schema migration (or run their own `--pre-backup-cmd` /
   `--backup-unit`). Before switching symlinks, if `spawn-integrate.service` is
   active, `self-upgrade.sh` runs `spawn integrate --drain` so in-flight gates
   land cleanly; it **never** signals or kills `spawn-hc` process trees
   (`KillMode=process`; `Bridge::recover()` adopts live Agent turns across loop
   restarts), and enforces a post-restart stability window
   (`--worker-settle-secs`, default `5`) to catch crash-looping binaries before
   recording `status = "active"`.
5. **Independent external watchdog (`deploy/upgrade-watchdog.sh`)**:
   Installed standalone outside `current/` into `~/.local/share/spawn-rsi/ops/`
   alongside `spawn-upgrade-watchdog.{service,timer}` (`deploy/sync-units.sh`
   only updates already-installed units) and never executing `bin/spawn`:
   ```sh
   install -d -m 755 ~/.local/share/spawn-rsi/ops
   install -m 755 deploy/self-upgrade.sh deploy/upgrade-watchdog.sh ~/.local/share/spawn-rsi/ops/
   install -m 644 deploy/systemd/spawn-upgrade-watchdog.service deploy/systemd/spawn-upgrade-watchdog.timer ~/.config/systemd/user/
   systemctl --user daemon-reload
   systemctl --user enable --now spawn-upgrade-watchdog.timer
   ```
   While `status == "active"` within `watch_window_until`, each 30 s tick
   verifies `bin/` and `web` symlinks still point to the `self-upgrade`-managed
   release; if `deploy/deploy.sh install_build` or another deploy replaced them,
   the watchdog transitions state to `superseded` and exits `0` without
   overwriting `bin/` or `web/`. Owner-stopped units (`ActiveState=inactive`,
   `SubState=dead`, `Result=success`) are excluded from probe failures and are
   never started during rollback (if an owner `systemctl stop` exceeds
   `TimeoutStopSec` and terminates with `Result=timeout`, the watchdog treats
   it fail-safe as non-clean rather than a clean stop). Once consecutive probe
   failures for the remaining active/failed units reach `--failure-threshold`
   (default `3`), it executes `current -> previous`, restarts only
   non-cleanly-stopped units using `--job-mode=ignore-requirements`, appends a
   redacted entry to `upgrade-audit.jsonl`, and sets `status = "rolled_back"`
   to debounce against rollback loops. A rollback (the watchdog's, or
   `self-upgrade.sh --rollback`) brings its units back one at a time: where a
   unit's socket unit (`spawn-serve.socket`, `spawn-node-gateway.socket`,
   `spawn-core.socket`) is installed and unmasked and it, or
   `spawn-node-gateway.path`, is not inactive, the watcher, the socket and the
   unit stop in one call before the restart, so a release older than socket
   activation can bind its port itself; both stay stopped. A failed stop or
   restart fails the rollback there, every unit before it already back, and
   so does a socket or watcher whose `LoadState` cannot be read, before the
   unit restarts. Each unit stopped this way is named in
   `$SPAWN_RSI_DIR/rollback-stopped-units` with the run's role and its full
   `.service` name: `stopping` just before its stop, `stopped` once it is
   stopped, and `restarted` once a rollback or an upgrade restarts it, until
   it is verified healthy:
   - a `stopped` unit is still down from the rollback's own stop: a retry
     or the next upgrade of that role restarts it, though it is inactive,
     dead and successful as an owner's stop leaves it. A stop call that
     fails records `stopped` only when the unit ran before the call and,
     read again after it, no longer runs: its stop took effect though the
     call failed (another unit named in it did not stop). A unit that did
     not run before the call (crashed, say), or still runs after it, gets
     back the line it had before (none, `restarted` or `stopped`), so an
     owner's clean stop afterwards is respected. A `stopped` unit a later
     run finds running (its owner started it) is recorded `restarted`;
   - a `stopping` unit's stop has an unknown outcome: the run was killed
     during it, or the stop call failed and the unit's `ActiveState` could
     not be read before or after it. Down from that stop while it does not
     run (systemd finishes a stop job its client abandoned), and brought
     back; running, that stop never took effect, and its line is dropped;
   - a `restarted` unit is an ordinary unit again: active, it is selected
     as any other; crashed (failed, or any result but success), it is
     brought back; stopped cleanly since (inactive, dead, success), that is
     its owner's stop: no run restarts it, and its line is dropped.

   Two cases cannot be told apart, and the unit is brought back: a run
   killed after writing `stopping` but before systemd took the stop job,
   and an owner who starts a `stopped` unit and stops it cleanly again,
   both between two runs. Once a run sees the unit running, its line is
   dropped (`stopping`) or becomes `restarted` (`stopped`), and no later
   clean stop of it is overridden.

   A run reads and changes only its own role's lines: a `worker-node` run
   never restarts nor removes a unit a `control-plane` rollback recorded,
   and the other way round. A rollback or upgrade removes only the units
   it restarted and verified; one a `--units` run leaves out stays recorded
   until a run of its role without `--units` brings it back. A cleanly
   stopped unit's socket and watcher are left as they are. A plain restart of the
   unit (`Wants=`), a credential written once the watcher runs again, or a
   reboot starts the socket again: put it away as `deploy/systemd/README.md`
   ("Socket activation") says, until a release that takes it is back.

### Activation gate, `update_id` and self-hosted runs (#623)

- **One `update_id` per run.** Every non-dry-run (`--update-id <id>`, else
  `upd-<utc>-<random>`) is written into `upgrade-state.json` and every
  `upgrade-audit.jsonl` line of its transitions: `upgrading` (Pending, before
  the switch), `trial_prepared` (the new release linked, its units about to
  restart), then `active` (Committed) only after every probe and the settle
  window pass, else `rolled_back` / `rollback_failed` with the reason. The
  watchdog's rollback keeps the update_id it undoes. `GET /api/home`
  `upgrade.last` reads it back, so after reconnecting Home says "upgraded to
  `<version>`" or "upgrade to `<failed>` failed and was rolled back to
  `<restored>`: `<reason>`" for that update, once (each notice is closed by
  its own event; [api](api.md) "Home").
- **Impact summary.** Before the switch the run prints one `impact:` line:
  the update_id, `from -> to`, the units it restarts, that HTTP/UI pause
  briefly while spawn-hc sessions survive and drained work resumes, and the
  release a failed probe rolls back to. Home shows the same for an upgrade
  under way, with the running agents, in-flight tasks and nodes.
- **Self-hosted runs hand off to a transient unit.** Started from inside a
  unit it would restart (a terminal or agent under `spawn-serve.service`:
  its `/proc/self/cgroup` at or under that unit's `ControlGroup`), a run
  would be killed by its own restart. It re-runs itself instead, before it
  takes the lock, as `systemd-run --user --collect --wait --unit
  spawn-self-upgrade-<update_id>` (`--systemd-run` overrides the command)
  with its `SPAWN_*`, `HOME` and `PATH` passed by name and its update_id,
  writing to `<rsi>/upgrade-logs/<update_id>.log`; the invoker dying does
  not stop it.
- **Version skew.** Home compares its own bundle's build against the
  control plane's `SPAWN_BUILD_SHA` (`thinkseek/spawn`), and evaluates worker
  nodes (`thinkseek/spawn-node`) from each node's `rollout` verdict (against
  the active `spawn_node_release`) or fleet build divergence
  (`web/src/versionSkew.ts`), naming a stale browser bundle (with reload) or
  behind/rolled-back/diverged nodes without cross-repository SHA mismatches.
- **Slow links fail, never hang (#606 guard).** Artifact downloads on the
  upgrade chain (`scripts/fleet-sync-node.sh`, `scripts/fleet-rollout.sh`)
  stream to disk (`curl -o`, never buffered whole in memory) and abort
  under 32 KiB/s for 60 s (`--speed-limit 32768 --speed-time 60`, the admin
  bridge's `body_min_rate`); the gateway cuts an upload slower than its
  `body_min_rate` at its body deadline
  (`a_body_slower_than_body_min_rate_is_cut_off_at_its_deadline`). Prefer an
  in-network or presigned mirror for `artifacts=`.

### Expand-Contract forward and backward compatibility (`N-1 <-> N`)

Safe automated rollback between releases `N-1` and `N` requires every schema,
event-log, and node-protocol change to obey Expand-Contract across adjacent
versions (see also [Version-coupled boundaries](#version-coupled-boundaries)):

- **Expand first (`N` understands `N-1`)**: new SQL columns/tables are additive
  with defaults or nullable types; new JSON/serde fields use `#[serde(default)]`;
  new HTTP/IPC fields are ignored by `N-1` or gated behind explicit capability
  negotiation; both `N` and `N-1` tolerate all `EventKind` variants emitted
  during the watch window before irreversible cleanup.
- **Contract later (`N+1` or later)**: column drops, constraint tightening, or
  removing legacy wire paths happen only after release `N` is established fleet-wide
  beyond the rollback window.

