# Engine configuration: keeping engines off `~/.claude/settings.json`

Claude Code merges inline `--settings` over `~/.claude/settings.json`; omitted keys inherit host edits (issue #79). Spawn defends via model-slot pinning and config-dir isolation.

`SPAWN_ENGINES` defaults to `claude` (`driver.rs::DEFAULT`); registered drivers (`agy`, `codex`, `gemini`) run only when listed. See [§7](#7-gemini-cli-driver-issue-383) for `gemini`.

## 1. Every model slot is pinned when a relay is configured

With `SPAWN_MODEL_RELAY` set, inline `env` pins `ANTHROPIC_BASE_URL` and all six slots:

| Slot | Cheap profile | Default profile |
| --- | --- | --- |
| `ANTHROPIC_MODEL` | `SPAWN_CHEAP_MODEL` | `SPAWN_DEFAULT_MODEL`, else empty |
| `ANTHROPIC_DEFAULT_OPUS_MODEL` | `SPAWN_CHEAP_MODEL` | `SPAWN_OPUS_MODEL`, else `SPAWN_DEFAULT_MODEL`, else empty |
| `ANTHROPIC_DEFAULT_SONNET_MODEL` | `SPAWN_CHEAP_MODEL` | `SPAWN_SONNET_MODEL`, else `SPAWN_DEFAULT_MODEL`, else empty |
| `CLAUDE_CODE_SUBAGENT_MODEL` | `SPAWN_CHEAP_MODEL` | `SPAWN_SUBAGENT_MODEL`, else `SPAWN_DEFAULT_MODEL`, else empty |
| `ANTHROPIC_DEFAULT_HAIKU_MODEL` | `SPAWN_SMALL_MODEL` | `SPAWN_SMALL_MODEL` |
| `ANTHROPIC_SMALL_FAST_MODEL` | `SPAWN_SMALL_MODEL` | `SPAWN_SMALL_MODEL` |

Empty slots and empty `"model"` fall back to Claude Code's built-in model, never host `~/.claude/settings.json`. Spawn never sets credentials (`ANTHROPIC_AUTH_TOKEN` stays in the config dir);
without a relay, no model keys are set. `spawn doctor --json` reports `model_endpoints.pinned_slots`.

## 2. Default-isolated Claude Code directory (with `inherit` opt-out)

By default Spawn isolates engines from host `~/.claude` (relative paths fail `spawn loop`):

1. `SPAWN_CLAUDE_CONFIG_DIR=/abs/path` or `spawn.toml` `[engines.claude].config_dir = "~/.claude-spawn"`.
2. Unset/empty (and ambient `CLAUDE_CONFIG_DIR` unset or `~/.claude`): `$SPAWN_CLAUDE_DATA_DIR/config`, else `$XDG_STATE_HOME/spawn/claude-config`, else `$HOME/.local/state/spawn/claude-config`.
3. `SPAWN_CLAUDE_CONFIG_DIR=inherit` (or `host`): opts out to host `~/.claude` (`doctor` warns).

On first `spawn loop` start, the managed dir (`0700`) performs a one-time noclobber bootstrap from `~/.claude/settings.json` (`0600`), copying only auth keys (`apiKeyHelper`,
`env.ANTHROPIC_AUTH_TOKEN`, `env.ANTHROPIC_API_KEY`, plus `env.ANTHROPIC_BASE_URL` when relay unset) and `.credentials.json` — never model slots or plugins. Engines receive `CLAUDE_CONFIG_DIR`,
`BwrapView` (`SPAWN_CLAUDE_SANDBOX=1`) bind-mounts settings/creds/plugins RO, non-Claude engines mask managed dirs, deny rules guard sensitive files, transcripts default to `<dir>/projects`.

`spawn doctor` prints metadata only (`claude_config: source=..., path=..., isolated=..., settings_json=...`). `BwrapView` defaults to `Blacklist` `$HOME` isolation; set
`SPAWN_SANDBOX_HOME_ISOLATION=whitelist` with `SPAWN_SANDBOX_CANONICAL_WORKSPACE` for strict allowlist isolation.

## 3. Control-plane PostgreSQL connection pools (1C/1G safe defaults)

`spawn serve` and `spawn-node-gateway` bound PG pools at startup to **<= 22 connections** (below 1C/1G `max_connections = 30`):

| Variable | Default | Component | Role / purpose |
| --- | --- | --- | --- |
| `SPAWN_SERVE_READS_POOL` | `6` | `spawn serve` (TCP & `--ipc`) | `spawn_reader` read queries |
| `SPAWN_SERVE_WRITES_POOL` | `2` | `spawn serve` (TCP & `--ipc`) | `spawn_human` UI/API mutations |
| `SPAWN_SERVE_NODE_POOL` | `6` | `spawn serve --ipc` | `spawn_node_gateway` / CAS IPC calls |
| `SPAWN_SERVE_EVENTS_POOL` | `2` | `spawn serve` (TCP & `--ipc`) | Bounded shared event-hub `LISTEN spawn_events` pool (isolated from `READS_POOL`; releases connections when idle) |
| `SPAWN_SERVE_POOL_WAIT_MS` | `10000` | `spawn serve` (TCP & `--ipc`) | Max milliseconds a request waits for a free pooled connection before the bounded pool answers `503 busy`; whole number `1..=600000` (issue #553) |
| `SPAWN_NODE_GATEWAY_WORKERS` | `6` | `spawn-node-gateway` | Synchronous worker threads (one warm DB connection per worker) |

Pool sizes must be integers `>= 1` (`SPAWN_SERVE_POOL_WAIT_MS` in `1..=600000`); invalid values fail closed before binding sockets.

### PostgreSQL sizing for high-concurrency dashboards (issue #553)

- `max_connections`: sum of `READS + WRITES + NODE + EVENTS` per `spawn serve` replica + `GATEWAY_WORKERS` per gateway + ~20 headroom (defaults: ~16 serve conns; `reads=16` needs ~26).
- `shared_buffers`: ~25% of dedicated DB RAM (e.g. `512MB` on 2 GiB, `2–4 GB` on 16 GiB).
- Hot SQL runs `<= 3 ms`; single-flight `answers::ANSWERS` (1 s window, ETag/gzip) + `TtlCache` absorb herds (500-client N252 runs: 0 errors, p99 ≈ 0.58 s at `reads=6`). Raise `READS_POOL` only when
  `503 busy` or `pg_stat_activity` queueing appears.

### Limits a SIGHUP reload changes in place

`systemctl --user reload <unit>` re-reads `SPAWN_RELOAD_FILE` and swaps only these limits; any other edit refuses the reload (`deploy/systemd/README.md`).

| Variable | Default | Component | Role / purpose |
| --- | --- | --- | --- |
| `SPAWN_SSE_MAX_SLOTS` | `64` | `spawn serve` | Canonical startup cap on concurrent `/api/stream` SSE streams per process (whole number `1..=4096`; `0`, negative, non-integer or `>4096` fail closed at start). The effective value is logged as `sse_slots=`/`sse_per_peer=` in the startup line. The 65th concurrent stream past the cap gets the fixed `503 busy: too many streams at once` contract; admitted streams lose no frames and clients reconnect. |
| `SPAWN_SERVE_SSE_SLOTS` | `64` | `spawn serve` | SIGHUP-reload file key for the same cap (`1..=4096`); accepted at startup as a backward-compatible alias of `SPAWN_SSE_MAX_SLOTS`. When both are set, `SPAWN_SSE_MAX_SLOTS` wins. |
| `SPAWN_SERVE_STREAMS_PER_PEER` | `16` | `spawn serve` | Streams from one address that is not loopback (1 to the slots) |
| `SPAWN_NODE_GATEWAY_API_PER_WINDOW` | `20` | `spawn-node-gateway` | API requests per 10 s, per source address and per node |
| `SPAWN_NODE_GATEWAY_ARTIFACT_PER_WINDOW` | `200` | `spawn-node-gateway` | Artifact and manifest GETs per 10 s |
| `SPAWN_RELOAD_FILE` | unset | all three | The environment file a SIGHUP reads again; unset, a reload fails and changes nothing |

`SPAWN_SSE_MAX_SLOTS` is **per-process** (no cross-process counter); scale via `N` replicas or raise up to `4096`. Overflow returns `503` with zero frame loss on admitted streams.

## 4. Bridge throughput, session scanning, and horizontal sharding

Read once at startup; bad bounds/whitespace/booleans, mixed shard totals (`All` vs `N/M`), or duplicate live shard slots (PG advisory locks) fail closed (`StoreError::Rejected`):

| Variable | Default | Bounds / values | Purpose & notes |
| --- | --- | --- | --- |
| `SPAWN_MAX_COMMANDS_PER_TICK` | `64` | `1..=1024` | Max commands claimed per Bridge `work()` tick |
| `SPAWN_BACKSTOPS_PER_PASS` | `8` | `1..=256` | Max idle session screen/transcript backstops per tick |
| `SPAWN_MAX_CONCURRENT_MOUNTS` | `16` | `1..=256` | Max workspace mounts allowed in flight concurrently |
| `SPAWN_MAX_CONCURRENT_CHECKPOINTS` | `16` | `1..=256` | Max turn checkpoints allowed in flight concurrently |
| `SPAWN_LIST_DIRS_LIMIT` | `4096` | `1..=16384` | Max directory entries scanned when discovering reported-binding sessions via `TerminalHost::list_dirs_up_to`; the parse default is `spawn_core::port::DEFAULT_SESSION_SCAN_LIMIT` = `4096` (`crates/spawn-core/src/port.rs:928`; wired at `crates/spawn-cli/src/runtime.rs:320`), lifting the legacy trait constant `LIST_DIRS_LIMIT` = `64` (`port.rs:922`) cap |
| `SPAWN_BRIDGE_SHARD` | unset (`All`) | `<index>/<total>` (`0 <= index < total <= 65535`) | Horizontal partition (`64`-bit FNV-1a of `session_id`); auto-sets default `SPAWN_WORKER` to `spawn-worker-shard-<index>-of-<total>` when unset |
| `SPAWN_BRIDGE_ALLOW_INCOMPLETE_SHARDS` | `false` | `true`/`1`/`yes`/`on` or `false`/`0`/`no`/`off` | When `false` (`RequireComplete`), sharded `Bridge::work` refuses to run with `total > 1` until all `[0..total)` partition workers hold live registrations |

## 5. Watchdog stall alerts, server-error spool & gateway admin bridge

| Variable | Default | Component | Purpose & notes |
| --- | --- | --- | --- |
| `SPAWN_ALERT_TASK_REVISE_STALL_SECS` | `3600` | `spawn loop` alerts | Seconds a task may stay in `revise` without a new `task.delivered` before `task_revise_stalled` fires (`0` disables; see [architecture.md](./architecture.md) §7 and [fleet-architecture.md](./fleet-architecture.md)) |
| `SPAWN_ALERT_TASK_GATE_WAIT_STALL_SECS` | `7800` | `spawn loop` alerts | Seconds a gated-mission task may stay in `reported` with no `task.gated` before `task_gate_wait_stalled` fires (`0` disables; above default 120-min gate wall clock) |
| `SPAWN_ALERT_SERVER_ERROR_QUIET_SECS` | `1800` | `spawn loop` alerts | Quiet seconds without new HTTP `>=500` / caught-panic spool entries before an open `server_error:*` alert auto-clears |
| `SPAWN_NODE_GATEWAY_ADMIN_URL` | unset | `spawn serve` / `integrate` | Loopback admin base URL (`http://127.0.0.1:<port>` or `http://[::1]:<port>`) for the gateway's persistent terminal bridge ([node-protocol-v1.md](./node-protocol-v1.md) §3.8) |
| `SPAWN_NODE_GATEWAY_ADMIN_TOKEN_FILE` | unset | `spawn serve` / `spawn-node-gateway` | Mode `0400`/`0600` bearer-token file (>= 16 bytes) shared between `spawn serve` and `spawn-node-gateway`'s loopback admin bridge |

## 6. Self-healing dispatch, gate recovery & node compatibility

| Variable | Default | Component | Purpose & notes |
| --- | --- | --- | --- |
| `SPAWN_GATE_ABORT_BACKOFF_SECS` | `15,60,180` | `spawn integrate` | Comma-separated backoff delays (seconds, `0` allowed) between repeated infrastructure gate aborts (`exit 3`) before tripping a mission halt |
| `SPAWN_MISSION_AUTO_RESUME_MAX` | `3` | `spawn integrate` / `loop` | Maximum automatic `mission.resumed(by='auto-recovery')` recoveries permitted per human-reset episode after an abort-streak halt (values `< 1` keep default) |
| `SPAWN_MISSION_AUTO_RESUME_COOLDOWN_SECS` | `600` | `spawn integrate` / `loop` | Minimum cooldown (seconds, default 10 min) between consecutive automatic mission resumes |
| `SPAWN_NODE_DEGRADED_COOLDOWN_SECS` | `900` | `spawn loop` / `integrate` | Healthy-beat cooldown (seconds, default 15 min) before `spawn_node_auto_undegrade` clears a degraded node whose `build_sha`/`spec_sha256` is unchanged (a changed build/spec recovers immediately without waiting) |
| `SPAWN_REMOTE_GATE_NEW_ENV` | unset | `spawn integrate` | Rollout compatibility switch for newer gate env hints: unset strips `SPAWN_GATE_IMPACTED_CRATES` from remote grants so older `spawn-node` allowlists do not refuse; `1` enables forwarding |
| `SPAWN_EXTERNAL_MAIN_POLL_SECS` | `15` | `spawn loop` | Independent cadence (seconds) for polling external mission `main` updates outside the `control.recorded`-gated dispatch planner pass |
| `SPAWN_IDLE_REMINDER_SECS` | `300` | `spawn loop` dispatch | Base delay (seconds) after the supervisor has been idle with an empty pending digest while unresolved non-news items remain in `plan.told` (or a finished ephemeral worker leaves un-reclaimed worktrees/branches/temp databases/subagents): the default "finish or durably record" idle-drain reminder (`dispatch-idle-reminder-<obs_id>-<bucket>`). Each later bucket doubles the base (`base * 2^bucket`; doublings capped at 6 and the interval ceiling at 1 h, though an explicit base above 1 h is honored as the floor); the bucket is read back from the reminder commands in the queue, so restarts and readers compute the same schedule with no in-memory state. `0` disables the reminder cleanly; an invalid value keeps the 300 s default. The reminder suppresses itself while the supervisor is busy, the backlog is clean, or items reach a terminal state (`accepted`/`landed`/`cancelled`/`closed`/reclaimed) or a durable `follow_up` |

## 7. Gemini CLI driver (issue #383)

The native `gemini` driver (`crates/spawn-core/src/driver_gemini.rs`, registered as the fourth driver in `crates/spawn-core/src/driver.rs`) adapts Google's Gemini CLI to the same 3-hook `AgentDriver` seam as Claude Code, agy and Codex. It is selected by `engine: "gemini"` on a start command (the `CommandAction::Start` engine allowlist is the driver registry) and enabled on a host with `SPAWN_ENGINES` naming it.

| Variable | Default | Purpose |
| --- | --- | --- |
| `SPAWN_ENGINES` | `claude` | Comma-separated engine list; add `gemini` to enable the driver (`SPAWN_ENGINES=claude,gemini`). |
| `SPAWN_GEMINI_PROGRAM` | `gemini` | The Gemini CLI executable the Bridge launches. |
| `SPAWN_GEMINI_HOME` | `$HOME/.gemini` | The Gemini global directory (upstream `Storage::getGlobalGeminiDir`; Gemini has no `GEMINI_HOME` override). Holds `settings.json`, `oauth_creds.json` and the `tmp/<project>/chats/` session tree. |
| `SPAWN_GEMINI_MODEL` | unset | The engine's own model label passed as `gemini --model <label>` (a start's `model_label` overrides it). Without one, Gemini uses its own default model. |

Launch arguments are `gemini [--resume <session-uuid>] [--model <label>] --approval-mode yolo --skip-trust`: the fixed flags skip Gemini's own tool-approval and workspace-trust gates for the session, because Spawn's filesystem view is the security boundary — the driver declares `Guard::Sandbox` and, like agy/Codex, runs only inside the host `bwrap` view (or is refused `engine_unavailable` when `SPAWN_ENGINE_VIEW=required`, the default, and no view exists; `SPAWN_ENGINE_VIEW=off` runs it on the host as is). Only a non-secret environment allowlist (`HOME`, `PATH`, `TERM`, `LANG`, `LC_ALL`, `NO_COLOR`, `TMPDIR`) is forwarded through the driver's filter; `GEMINI_API_KEY`/`GOOGLE_API_KEY` and OAuth material are never passed by the driver and stay in the configured Gemini home behind the view.

Session binding is `Reported`: Gemini chooses the session UUID (the `init` stream event and the chat metadata record name it; plain `Session id:` / `gemini --resume <id>` lines are also read), and transcripts are the append-only JSONL chat logs under `<SPAWN_GEMINI_HOME>/tmp/<project>/chats/` (`session-<timestamp>-<first-8-of-uuid>.jsonl` for main sessions, `<uuid>.jsonl` for subagents). `gemini_line` parses both the `--output-format stream-json` event vocabulary (`init/message/tool_use/tool_result/error/result`) and the chat `MessageRecord`/`$patch` records into the canonical `Normalized` events, reusing the shared redaction, bounded-summary, marker and UTC helpers; upstream tool names are canonicalized (`run_shell_command`→`Bash`, `replace`→`Edit`, `glob`→`Glob`, `google_web_search`→`WebSearch`).

The declarative `GEMINI_DIALOG_RULES` (`folder_trust`, `tool_confirmation`, `permission_prompt`, `loop_detection`) and `GEMINI_HARD_BLOCK_RULES` (login/expiry/rate/quota/update needles including `gemini_api_key`, `api_key_invalid`, `invalid_grant`, `resource has been exhausted`) are fail-closed: every unverified dialog escalates to a person, and the screen classifier recognizes the real TUI states (placeholder ready line `Type your message or @path/to/file`, drafted `> ` line with the context footer, `Thinking... (esc to cancel, Ns)` busy tail, the `Action Required`/`Allow once` permission menu, the `Do you trust the files in this folder?` trust dialog, and error-at-prompt) while returning `Unknown` for anything it cannot read. The registration slice ships offline contract tests (`crates/spawn-core/tests/gemini_driver.rs`) with schema-grounded fixtures; a live `gemini` pane capture, a verified keyed dialog answer, a `GEMINI_TESTED` major.minor entry, and the dedicated `spawn-host` `ViewEngine::Gemini` bind/scrub rules are the follow-up verification wave for this driver.
