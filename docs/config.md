# Engine configuration: keeping engines off `~/.claude/settings.json`

Claude Code merges the inline `--settings` Spawn passes each engine over the
user's own settings files. Any key Spawn leaves out comes from
`~/.claude/settings.json`, and that file can change while the fleet runs
(issue #79: a rewrite to a raw provider model and an expired token stopped
every worker). Spawn has two defences against this.

## 1. Every model slot is pinned when a relay is configured

With `SPAWN_MODEL_RELAY` set, the inline `env` of every engine names
`ANTHROPIC_BASE_URL` and all six model slots, whatever the profile:

| Slot | Cheap profile | Default profile |
| --- | --- | --- |
| `ANTHROPIC_MODEL` | `SPAWN_CHEAP_MODEL` | `SPAWN_DEFAULT_MODEL`, else empty |
| `ANTHROPIC_DEFAULT_OPUS_MODEL` | `SPAWN_CHEAP_MODEL` | `SPAWN_OPUS_MODEL`, else `SPAWN_DEFAULT_MODEL`, else empty |
| `ANTHROPIC_DEFAULT_SONNET_MODEL` | `SPAWN_CHEAP_MODEL` | `SPAWN_SONNET_MODEL`, else `SPAWN_DEFAULT_MODEL`, else empty |
| `CLAUDE_CODE_SUBAGENT_MODEL` | `SPAWN_CHEAP_MODEL` | `SPAWN_SUBAGENT_MODEL`, else `SPAWN_DEFAULT_MODEL`, else empty |
| `ANTHROPIC_DEFAULT_HAIKU_MODEL` | `SPAWN_SMALL_MODEL` | `SPAWN_SMALL_MODEL` |
| `ANTHROPIC_SMALL_FAST_MODEL` | `SPAWN_SMALL_MODEL` | `SPAWN_SMALL_MODEL` |

Claude Code reads an empty slot (and empty top-level `"model"`) as unset, so
default slots fall back on Claude Code's built-in model. Neither `env` slots
nor top-level `"model"` ever fall back on a value from host
`~/.claude/settings.json`.

Spawn never sets credentials. `ANTHROPIC_AUTH_TOKEN` still comes from the
engine's Claude Code directory. Without a relay, Spawn sets no model keys.

`spawn doctor --json` lists the pinned slots under
`model_endpoints.pinned_slots`.

## 2. Default-isolated Claude Code directory (with `inherit` opt-out)

By default, Spawn isolates engines away from host `~/.claude` into a
fleet-owned directory outside workspaces so host `settings.json` edits,
plugins, or memory cannot drift the fleet:

1. `SPAWN_CLAUDE_CONFIG_DIR=/abs/path` (or `[engines.claude].config_dir` in
   `spawn.toml`) uses that explicit directory.
2. When `SPAWN_CLAUDE_CONFIG_DIR` is unset or empty (and ambient
   `CLAUDE_CONFIG_DIR` is unset or points at `~/.claude`), Spawn resolves a
   deterministic managed directory outside `workspaces/`:
   - `$SPAWN_CLAUDE_DATA_DIR/config` when `SPAWN_CLAUDE_DATA_DIR` is set;
   - else `$XDG_STATE_HOME/spawn/claude-config`;
   - else `$HOME/.local/state/spawn/claude-config`.
3. `SPAWN_CLAUDE_CONFIG_DIR=inherit` (or `host`, case-insensitive) explicitly
   opts out and runs engines on host `~/.claude` (`doctor` emits a drift
   warning).

```sh
SPAWN_CLAUDE_CONFIG_DIR=/srv/spawn/claude    # explicit directory (absolute path only)
SPAWN_CLAUDE_CONFIG_DIR=inherit              # opt out to host ~/.claude
```

```toml
# spawn.toml (absolute or ~/ path; resolves to SPAWN_CLAUDE_CONFIG_DIR)
[engines.claude]
config_dir = "~/.claude-spawn"
```

When the default managed directory is active, `spawn loop` startup creates it
with mode `0700` and performs a one-time, noclobber, sanitized bootstrap when
`<managed>/settings.json` is absent and `~/.claude/settings.json` exists:

- copies only authentication keys (`apiKeyHelper`, `env.ANTHROPIC_AUTH_TOKEN`,
  `env.ANTHROPIC_API_KEY`, plus `env.ANTHROPIC_BASE_URL` only when
  `SPAWN_MODEL_RELAY` is unset), never copying model slots or plugins;
- writes `settings.json` and noclobber-copies `.credentials.json` atomically
  with mode `0600`, never logging file contents.

For the resolved isolated directory:

- engines get it as `CLAUDE_CONFIG_DIR`. Under `BwrapView` with
  `SPAWN_CLAUDE_SANDBOX=1`, it is the host directory whose `settings.json`,
  `.credentials.json`, and `plugins/` are bind-mounted read-only into each
  worker, and whose `projects/` receives transcripts;
- non-Claude sandboxed engines (e.g. `agy`) also have
  `~/.local/state/spawn/claude-config` and `$XDG_STATE_HOME/spawn/claude-config`
  masked alongside `~/.claude`;
- its sensitive files are denied to Claude Code via `--settings` deny rules;
- transcripts default to `<resolved-dir>/projects`.

A relative path (other than `inherit` / `host`) stops `spawn loop`.

`spawn doctor` shows which directory engines use (reading metadata only, never
file contents):

```
claude_config: source=default-isolated, path=/home/owner/.local/state/spawn/claude-config, isolated=true, settings_json=present
```

`source` is `SPAWN_CLAUDE_CONFIG_DIR`, `[engines.claude].config_dir`,
`default-isolated`, or `inherit`. Doctor warns when `inherit` is active, when a
path is invalid, and when an isolated directory has no `settings.json`.

Note on sandbox `$HOME` isolation (`BwrapView`): `ViewConfig::from_env`
defaults to `Blacklist` (masking known credential and sibling-engine paths,
including managed `claude-config`), because `Whitelist` rejects workspaces inside
`$HOME` unless `SPAWN_SANDBOX_CANONICAL_WORKSPACE` is configured (as generated
`spawn.toml` profiles do). Set `SPAWN_SANDBOX_HOME_ISOLATION=whitelist` with a
canonical workspace mount for strict allowlist isolation.

## 3. Control-plane PostgreSQL connection pools (1C/1G safe defaults)

Both `spawn serve` (TCP & UDS `--ipc`) and `spawn-node-gateway` bound their
PostgreSQL connection pools at startup. Default pool sizes are tuned so the
combined control plane stays at **<= 22 connections**, safely below a 1C/1G
PostgreSQL instance configured with `max_connections = 30`:

| Variable | Default | Component | Role / purpose |
| --- | --- | --- | --- |
| `SPAWN_SERVE_READS_POOL` | `6` | `spawn serve` (TCP & `--ipc`) | `spawn_reader` read queries |
| `SPAWN_SERVE_WRITES_POOL` | `2` | `spawn serve` (TCP & `--ipc`) | `spawn_human` UI/API mutations |
| `SPAWN_SERVE_NODE_POOL` | `6` | `spawn serve --ipc` | `spawn_node_gateway` / CAS IPC calls |
| `SPAWN_SERVE_EVENTS_POOL` | `2` | `spawn serve` (TCP & `--ipc`) | Bounded shared event-hub `LISTEN spawn_events` pool (isolated from `READS_POOL`; releases connections when idle) |
| `SPAWN_NODE_GATEWAY_WORKERS` | `6` | `spawn-node-gateway` | Synchronous worker threads (one warm DB connection per worker) |

On larger database servers, any of these variables can be raised explicitly.
Values must parse as integers `>= 1`; empty strings, `0`, negative numbers,
or non-integer values fail closed at process startup before binding sockets.

### Settings a SIGHUP reload changes in place

`systemctl --user reload <unit>` reads the unit's environment file again
(`SPAWN_RELOAD_FILE`, set by each unit). It swaps these settings and nothing
else. Changing any other setting refuses the whole reload, and the
settings in force stay. Details: deploy/systemd/README.md, "Socket
activation, drain and reload".

| Variable | Default | Component | Role / purpose |
| --- | --- | --- | --- |
| `SPAWN_SERVE_SSE_SLOTS` | `64` | `spawn serve` | `/api/stream` streams at once (1 to 4096) |
| `SPAWN_SERVE_STREAMS_PER_PEER` | `16` | `spawn serve` | Streams from one address that is not loopback (1 to the slots) |
| `SPAWN_NODE_GATEWAY_API_PER_WINDOW` | `20` | `spawn-node-gateway` | API requests per 10 s, per source address and per node |
| `SPAWN_NODE_GATEWAY_ARTIFACT_PER_WINDOW` | `200` | `spawn-node-gateway` | Artifact and manifest GETs per 10 s |
| `SPAWN_STALL_*_SECS` | see docs/architecture.md | `spawn loop` | The dispatcher's stall bounds, at the next pass |
| `SPAWN_ALERT_DISK_LOW_GB`, `SPAWN_ALERT_DISK_OK_GB` | `0`, `45` | `spawn loop` | The free-space alert and the margin it clears at (the margin never under the threshold) |
| `SPAWN_MODEL_RELAY`, `SPAWN_CHEAP_MODEL`, `SPAWN_SMALL_MODEL`, `SPAWN_DEFAULT_MODEL`, `SPAWN_SONNET_MODEL`, `SPAWN_OPUS_MODEL`, `SPAWN_SUBAGENT_MODEL` | unset | `spawn loop` | The model relay engines launched after the reload go through |
| `SPAWN_RELOAD_FILE` | unset | all four | The environment file a SIGHUP reads again; unset, a reload fails and changes nothing |

`spawn loop` reloads at the top of its next pass (a standby's too) and
refuses a reload that changes any other variable of its file, whatever it
is (`SPAWN_DATABASE_URL`, `SPAWN_WORKER`, `SPAWN_BRIDGE_SHARD`,
`SPAWN_LOOP_INTERVAL_MS`, `SPAWN_MODEL_PREFLIGHT` and the rest), naming
each. A changed relay must be an `http://` or `https://` URL naming a host
with no user part, and is checked under `SPAWN_MODEL_PREFLIGHT` as at
start; a malformed or refused relay fails the reload. `SPAWN_RELOAD_READY_FILE`
(set by `spawn-loop.service`) is where the loop writes its pid once SIGHUP
is handled; the unit's `ExecReload=` signals only that pid.

`SPAWN_INTEGRATE_TERM` (`spawn integrate`, read at start): `exit` (unset)
keeps SIGTERM an end at once; `drain` (set by `spawn-integrate.service`)
makes SIGTERM ask the drain SIGUSR1 asks while the gates are the
integrator's own children. Any other value refuses to start.

## 4. Bridge throughput, session scanning, and horizontal sharding

The Bridge event loop and `spawn-host` directory scanner expose bounded scaling
knobs plus fail-closed horizontal sharding configuration read once at startup:

| Variable | Default | Bounds / values | Purpose & notes |
| --- | --- | --- | --- |
| `SPAWN_MAX_COMMANDS_PER_TICK` | `64` | `1..=1024` | Max commands claimed per Bridge `work()` tick |
| `SPAWN_BACKSTOPS_PER_PASS` | `8` | `1..=256` | Max idle session screen/transcript backstops per tick |
| `SPAWN_MAX_CONCURRENT_MOUNTS` | `16` | `1..=256` | Max workspace mounts allowed in flight concurrently |
| `SPAWN_MAX_CONCURRENT_CHECKPOINTS` | `16` | `1..=256` | Max turn checkpoints allowed in flight concurrently |
| `SPAWN_LIST_DIRS_LIMIT` | `4096` | `1..=16384` | Max directory entries scanned when discovering reported-binding sessions via `TerminalHost::list_dirs_up_to`; the parse default is `spawn_core::port::DEFAULT_SESSION_SCAN_LIMIT` = `4096` (`crates/spawn-core/src/port.rs:928`; wired at `crates/spawn-cli/src/runtime.rs:320`), lifting the legacy trait constant `LIST_DIRS_LIMIT` = `64` (`port.rs:922`) cap |
| `SPAWN_BRIDGE_SHARD` | unset (`All`) | `<index>/<total>` (`0 <= index < total <= 65535`) | Horizontal partition (`64`-bit FNV-1a of `session_id`); auto-sets default `SPAWN_WORKER` to `spawn-worker-shard-<index>-of-<total>` when unset |
| `SPAWN_BRIDGE_ALLOW_INCOMPLETE_SHARDS` | `false` | `true`/`1`/`yes`/`on` or `false`/`0`/`no`/`off` | When `false` (`RequireComplete`), sharded `Bridge::work` refuses to run with `total > 1` until all `[0..total)` partition workers hold live registrations |

Fail-closed rules enforced at Bridge startup and Postgres claim boundaries:
- Non-empty invalid integer bounds, out-of-range values, whitespace around `SPAWN_BRIDGE_SHARD`, or unrecognized booleans in `SPAWN_BRIDGE_ALLOW_INCOMPLETE_SHARDS` fail closed before connecting or claiming work.
- Mixed shard totals across workers on the same schema (`All` vs `N/M`, or `M != M'`) and duplicate live workers claiming the same `index/total` slot fail closed (`StoreError::Rejected`). Clean resharding to a new `total` is permitted once all previous shard workers have exited (verified live via PostgreSQL session advisory locks).
