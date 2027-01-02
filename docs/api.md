# The HTTP API of `spawn serve`

Every route `spawn serve` answers under `/api/`, on one page. The router is
`handle()` and `reader()` in
[`crates/spawn-cli/src/serve.rs`](../crates/spawn-cli/src/serve.rs), which
dispatch on one table, `ROUTES`; what each answer holds is documented on its
handler there. Words are as in the [design manual](./SPAWN-MANUAL.tree.md) (§1 Canonical Domain ADT).

`main` serves 39 GET route patterns and 21 POST routes. (Before issue 98's
canonical names it was 28 GET patterns: a session's commands and
judgements were one pattern, `/api/fleet/<session>/<view>`, and are two
routes now.) A `<name>` in a path is one non-empty segment: `<id>` a
session id (under `/api/sessions/`) or a mission id (under
`/api/missions/`), `<n>` a task number, `<m>/<n>` a mission id and an
objective number. Any other path, under `/api/` or not, is looked up as a
file of the built UI (`--web`, `SPAWN_WEB_DIR`, default `web/dist`), so an
unknown API path is a 404. The PWA shell (issue 91 P1b) is answered before
any file: `/manifest.webmanifest` (`application/manifest+json`), `/sw.js`
(`application/javascript; charset=utf-8`) and `/icon.svg`
(`image/svg+xml`), each `no-cache`, embedded in the binary
([`serve/pwa.rs`](../crates/spawn-cli/src/serve/pwa.rs)); no path is ever
answered with `index.html`, so a missing file (`/missing.webmanifest`,
`/assets/sw.js`) is a 404. The service worker never answers or caches
`/api/*`, a request with an `Authorization` header or a URL with a
token. A service worker (so installing the PWA) and Web Locks need a
secure context, `https://` or `http://localhost` (`127.0.0.1`): on a
plain-http address such as `http://192.168.1.5:8787` the page registers
no worker, and each tab reads its own `/api/stream`, closed while the tab
is hidden, instead of one stream shared among tabs. The route tables below and the alias table are
checked against `ROUTES` and `ALIASES` by the unit test
`serve::tests::routes_match_docs_api_md`: a route added, renamed or removed
in one and not the other fails `cargo test`.

## Reads

GET or HEAD only (`/api/stream`: GET only): any other method on a read
answers 405. Every read runs as the read-only `spawn_reader` login. Each answer carries a weak `ETag`, and
`If-None-Match` gets 304 while nothing it shows changed; a shared board read with
`Cache-Control: max-age=1` may share the answer computed for another page up
to a second ago. `/api/grading` and `/api/missions` with an absent `Cache-Control`
header revalidate the kept answer against their serve watermark stamp inside
`valid_for` instead of recomputing. Explicit `Cache-Control: no-cache` or `no-store` bypasses
the kept answer, and non-200 answers are never kept as warm answers
([`serve/answers.rs`](../crates/spawn-cli/src/serve/answers.rs)).

| Method | Path | Answers | CLI twin | Read by |
| --- | --- | --- | --- | --- |
| GET | `/api/overview` | Every session's state and judgement, without the judgement's evidence | – | web (`api.ts`) |
| GET | `/api/home` | Home's one read model, every figure worked out on the server: `system_status` (a tone and every reason behind it), `cluster` (control plane and enrolled workers), `supervisor` (always present, one closed state, its notes), `always_on`, `agents` (one bucket each), `missions`, `action_required` (one folded queue, `act_count` is the sidebar badge), `upgrade` (builds for the version-skew notice and the last self-upgrade by `update_id`) and `freshness`; kept 2 s for every reader ("Home" below, [`serve/home.rs`](../crates/spawn-cli/src/serve/home.rs)) | – | web (Home, sidebar badge: `homeApi.ts`) |
| GET | `/api/fleet` | The fleet board: every session with its judgement, activity and label, plus the host's health, the decision ladder, gate-room waits and `nodes` (`/api/nodes`' list) | `spawn fleet`: the sessions alone, without the health | web (Agents, Show, agent detail) |
| GET | `/api/attention` | The Escalations queue, computed by the dispatcher's own code; the supervisor's question and "For the owner:" lines | – | web (Agents: who is escalated); `/api/home` reads it |
| GET | `/api/missions` | The mission board: missions, each task with its stages (`{stage, verdict, at_ms, took_ms}`) and last gate (`{verdict, reason, metric, candidate, at_ms}` with `reason` capped at 300 bytes, retired reasons likewise), native grading/preset fields (`difficulty`, `routed_difficulty`, `preset_id`, `first_preset_id`, `tier_role`, `quality_rejections`, `engine_label`, `model_label`, `execution_profile`, `rework_step_up`), what each task ran on (`served_model`, its latest call in `spawn_cost_messages`, a node's calls included; `launch_engine` and `launch_model`, its session's latest `execution.started`; `spawn_task_models`, which the supervisor's login may run, read through `spawn_cost_messages_task`) — the Missions view shows `served_model` (else the launch) as the model and a preset's `model_label` only as a demoted "preset label", with a drift badge only for a non-Claude launch whose recorded model is not the served one — its current remote job (`remote`: the delivery's canonical agent job and the latest gate job, each `{job, state, attempts, max_attempts, node, enqueued_at_ms, leased_at_ms, lease_expires_ms, grace_until_ms, queue_deadline_ms, finished_at_ms, timeout_ms}`; #729) and the owner's holds; texts as first lines | `spawn mission list [--limit N] [--json \| --table]` (same board; route adds labels); `spawn mission episodes [--mission N] [--strict] [--verify-parity] [--json]` (episode replay & parity) | web (Missions) |
| GET | `/api/missions/<id>` | One mission by id with its tasks and `loop_health` (task state counts, recent + total `gate_aborts`/`host_faults`/`rejections`, `oldest_waiting_task`, `active_gate_job`, `last_landed`, `main_red`) | `spawn mission status --id N [--json]` / `spawn mission show --id N [--json]` | web / operator |
| GET | `/api/events` | The whole log in log order, a page at a time: `?after=<position>` or `?since_ms=<ms>` (alias `?since=<ms>`), `?limit=` (200, at most 1000), and `next` | – | web (Show) |
| GET | `/api/sessions/<id>` | One session: state, executions (with `restart_of`), its events after `?after=`, `reassigned_to` and `reassigned_from`; for `session_supervisor`, redacted latest `supervisor_reply` text (or null) | `spawn tail --session <id>` (overlapping) | web (agent detail, Master drawer reply) |
| GET | `/api/sessions/<id>/commands` | One session's commands, each with `waiting` while the Bridge holds it for the turn; `?limit=` (50, at most 500) | `spawn tail --session <id>` (overlapping, not compared field by field) | web (agent detail) |
| GET | `/api/sessions/<id>/judgements` | One session's judgements, newest first; `?limit=` (50, at most 500) | `spawn tail --session <id>` (overlapping, not compared field by field) | web (agent detail) |
| GET | `/api/sessions/<id>/pane` | The tail of the session's live terminal, read from its terminal host; as it is only when the session's newest start is positively Claude Code's, else without its account lines (a failed lookup masks too) | – | web (agent detail) |
| GET | `/api/tasks/<n>` | One task's brief, report and review note in full | `spawn task commits <id>`, `spawn task diff <id>`, `spawn task land <id>` (bare-repo review and merge counterparts) | web (Missions) |
| GET | `/api/tasks/<n>/gate` | One objective task in full: brief, report, latest gate log, every gate verdict with its log | `spawn task stages --id N` (its stages alone) | web (RSI) |
| GET | `/api/tasks/<n>/checkpoints` | Confirmed workspace checkpoints, last confirmed sync timestamp, honest unsynced risk, and recoverable scope for task `<n>` (#736); only confirmed checkpoints are guaranteed | `spawn remote-agent recover` / `spawn storage verify-bundle` | web (Missions) |
| GET | `/api/objectives` | Every open objective mission: its backlog's objectives, tasks, gate verdicts, metrics and resident | `spawn mission objectives` (the backlog alone) | web (RSI) |
| GET | `/api/objectives/<m>/<n>` | One objective's whole prompt | – | web (RSI) |
| GET | `/api/objectives/pane` | The live pane of an objective mission's resident; `?mission=` (the first open objective mission by default) | – | web (RSI) |
| GET | `/api/scorecard` | Every dimension of the fleet at once, and beside it each scope's `system_friction` (objective 680: `tax`, `incidents`, `affected_tasks`, `judged_affected_tasks`, `wasted_secs`, `judged_tasks`, `top`); `?mission=&since=&until=` | `spawn scorecard --json` with the same flags: the same JSON | web (Scorecard) |
| GET | `/api/scorecard/fleet` | How the fleet decides over a window; `?window=24h\|7d\|30d\|90d&until=<RFC 3339>` | – | web (Scorecard) |
| GET | `/api/scorecard/delivery` | Six-axis delivery outcome ledger with wall-clock and responsibility conservation checks (see Delivery Outcome below); `?mission=&since=&until=` | `spawn scorecard delivery --json` with the same flags | web (Scorecard) |
| GET | `/api/interventions` | The north star (human interventions per agent-hour) and the interventions behind it; `?window=24h\|7d&until=` | – | web (Home, Fleet) |
| GET | `/api/alerts` | The alerts raised, notices folded (including `source_main_advanced` and `source_main_synced` repo-main tracking notices); `?since=<span>` (alias `?window=<span>`) (the configured window when empty) | `spawn alerts --once --json` with the same flag: the same array | `/api/home` reads it |
| GET | `/api/cost` | What the model calls cost per model, mission, task, agent and execution, and per landing; `coverage` (GitHub #728): every remote `agent` job that finished in the window, joined by execution id (`exec_<job_id>`) to the same cost record, as `{total, collected, collected_unpriced, not_provided, collection_failed, with_usage, missing, unpriced, model_mismatch, retried, reasons, outcomes, listed, truncated, executions}` (capped at 500, summary counts every job); `trend` combines remote `spawn_cost_messages` with fleet `spawn_node_usage_buckets` (excluding `astergate_ext` and deducting fleet/remote overlap from `astergate`) when unscoped (mission-only when `?mission=<id>` is set); `node_usage` (hourly fleet buckets from `spawn_node_usage_buckets`, plus owner-ingested reverse-proxy nodes via `spawn cost usage-ingest --node <slug> --stdin`, with per-node server-clock ingest status `reported`/`stale`/`no_collector`/`unreachable`; floors `since_ms` down to its containing UTC hour so the opening hour is counted in full, canonicalizes redundant vendor/router prefixes including `cursor/` and `xai/` and casing before grouping `by_model`, deduplicates `source='astergate'` per `(bucket_ms, canonical_model)` against direct fleet sources and `spawn_cost_messages` reporting `deduped_tokens`, excludes `source='astergate_ext'` from Owner `total` and `TREND`, and stamps each `by_model` row with backend `tier` from `classify_billing_tier`), `billing_tiers` (4-tier split separating `payg_api.estimated_usd`, non-cash `fixed_subscription.retail_equiv_usd`, `internal_free`, and isolated `external_key` populated by `astergate_ext`; `messages` counts node-ingest messages only while remote `models` contribute tokens/USD with `messages: 0`; mission-scoped when `?mission=<id>` is set, excluding fleet-wide `node_usage`), and derived `reconciliation` (GitHub #733: `requested_model`/`reported_model`/`attested_model` with vendor-prefix normalization, bill reconciliation with estimated vs actual vs delta, reversible allocation, and attempt-chain potential duplicate charge flags), plus additive `roi_analysis` (closed `CostRoiSnapshot` ADT with 7d/24h direction/archetype/marathon/`GPT-6.2`/tool-bloat/model-bench ROI breakdowns; `null` when no valid report exists; see `POST /api/cost/roi`); `?window=24h\|7d&mission=<id>&task=<id>&allocation=estimated_usd\|tokens\|none&watermark_event_id=<id>&watermark_ms=<ms>` | `spawn cost bill import\|rollback`, `spawn cost fx set`, `spawn cost attest`, `spawn cost usage-ingest` | web (Cost) |
| GET | `/api/core-lines` | The core lines the owner steers by, each figure with its value, range and state | – | web (Home) |
| GET | `/api/subscriptions` | Read-only live subscription and runtime capacity status (`read_only: true`): `keep` (the local Keep agent's node, mode, last contact, clock skew, stale flag and live leases merged from local `GET /v1/state` plus optional zero-plaintext `SPAWN_KEEP_FLEET_DIGEST`, never reading a credential value), `accounts` (real PostgreSQL `spawn_budget_accounts` accounting summaries with email-shaped ids masked), `pools` (shared quota pools derived from fleet Keep entries/leases, active node-local model configs, and PostgreSQL budget accounts, each `counted_once`, with `active_nodes` separated from `authorized_nodes` plus `kind`, `cooldown_until_ms`, `max_concurrency`, and `max_nodes`), `local_quotas` (per-node zero-secret local CLI quota summaries reported via heartbeat `local_quotas`, carrying optional `account_fp`, pre-masked `account_label`, and split `five_hour_reset_at_ms`/`weekly_reset_at_ms`), `presets` (real graded presets from `grading_presets` with routing readiness), `channels` (deduplicated unified channels merging node-local quotas, validated `SPAWN_QUOTA_EXTRA_DIR` snapshots, and non-percentage routable presets with `group`, `billing_tier`, `state`, `shared_nodes`, `counted_once`, and split reset timestamps), `quota_summary` (`active_weekly_pct`, `all_weekly_pct`, `frontier_active_weekly_pct`, `frontier_all_weekly_pct`, `other_standby_weekly_pct`, `other_active_non_pct_count`, `bottleneck`, and `stale_sources`), and `counts` (incl. `channels`) ([`serve/subscriptions.rs`](../crates/spawn-cli/src/serve/subscriptions.rs)) | – | web (`subscriptions.ts`: Subscriptions) |
| GET | `/api/verifications` | What is landed and verified or not | `spawn verify list` (the same, ages aside) | no web page; nightly scenario 133 |
| GET | `/api/nodes` | Every node joined and not removed, without `ssh`, `endpoint`, `note` or `pubkey`; each with `always_on` (`false` for an intermittent node, issue #622: see Home below) | `spawn node list --json` (which also prints those four) | web (Fleet, with each node's power and soft drain) |
| GET | `/api/grading` | The grading catalog: every preset with every `spawn grade list --json` field (incl. `async_only`, default `false`, updated via `spawn grade set-urgency <preset_id> --urgency any|async-only` / `preset.urgency_changed`) plus `routing_grade`, `profile` (its execution profile, else its model profile), `driver` and `label_only` (the engine its worker runs: its `engine_label` when that names a registered driver, else `claude` with `label_only: true`), `tier_role` and `reprobe_due`; `profiles`, every profile name, sorted; `calibration_window` (PV5 28-day readiness: `samples_collected`, `window_days_elapsed`, `min_window_days`, `min_samples`, `ready_to_calibrate`, `window_start_ms`, `tier_samples`, `per_preset`); `system_friction` (objective 680: the system's own book — `tax`, `incidents`, `affected_tasks`, `judged_affected_tasks`, `wasted_secs`, `judged_tasks`, optional `since_ms` for the routable window floor, `top`); `resource_routing` (issue #737: deterministic selection + rationale/alternatives/rejections across `l1`/`l2`/`l3` and all four policies `auto`, `subscription-first`, `quality-first`, `speed-first`; `auto` ranks via `EffectFirstRouter` — lowest expected `effect_loss`, then highest `clean_pass_bps`, then expected time; plus sanitized historical replay comparison with counterfactual estimates strictly isolated); and `evaluation` (semantic `Model x Harness` leaderboard with `clean_pass_bps` / `timeout_samples` / `p80_exec_secs` / `recommended_fit`, 2D `model_harness_matrix` comparing the same model across harnesses, disjoint 7d vs 30d `drift_alerts`, 4-bucket `loss_attribution` separating `router_misclassification` / `model_capability_or_speed` / `harness_compat` / `system_friction`, 6-cell `L1/L2/L3 x Interactive/Async` `scenario_matrix`, 0-100 `system_score`, machine-readable `rsi_diagnostics`, and additive three-pillar `pillars` (`performance`/`stability`/`resource`, `rsi_mode`, `weakest_pillar`; any pillar with observed signal scoring `< 40` emits `high`-severity `pillar:<name>:floor-breach`), plus additive evaluator v2.1 telemetry: `funnel` (P50/P95/P99 seconds over `queue_wait_s`/`agent_exec_s`/`gate_wait_s`/`gate_exec_s`/`land_lag_s`/`total_cycle_s` from task stage facts and gate/agent job timestamps; `gate_wait_s` uses matched gate job `leased_at_ms - enqueued_at_ms`, falling back to `reported_at_ms` when `enqueued_at_ms` is absent; nearest-rank, `null` percentiles when empty), `attribution` (`gate_aborts` by scenario+exit_code, `gate_host_faults` by evidence/wrapper reason with registry-gap folded to `registry_gap`, `quality_rejections` by `fmt`/`clippy`/`tsc`/`test`/`merge_conflict`/`other`, `rework_ratio` = revision loops over landed tasks / landed tasks, `first_pass_land_rate_bps` = landed with 0 revisions / landed tasks), `counterfactual` (per preset x difficulty clean first-pass, post-revise land, P80 duration, cash/token cost per landed task, canary `n/5` progress, and cost/latency regret versus the best eligible empirical preset per dimension), and `proof_chain` (`cairn_kernels_verified`/`cairn_kernels_total`, `feature_truth_counts`, `main_green_ratio_bps`, `baseline_ttl_state`)), and `ui_eval` (additive cross-project Web & UI craft snapshot: closed zero-based anti-inflation ADT — `l1_verdict` `Pass {}`/`Warn {count}`/`Veto {redline,view}`, `l1_counts`, zero-based six-axis `axes`, `score`/`ceiling_cap`/`grade`, `top_bottleneck`; `null` when no valid report exists; see `POST /api/grading/ui-eval` below), strictly additive beside it | `spawn grade status --json`, `spawn grade list --json`, `spawn grade set-urgency <preset_id> --urgency any\|async-only`, `spawn grade route --json`, `spawn grade replay --json`, `spawn grade diagnose --json` | web (Evaluator, `#/grading`) |
| GET | `/api/capabilities` | What this host can run: `probed_at_ms`; `engines`, each registered engine with `program`, `enabled` (`SPAWN_ENGINES`), `installed` and `version` (`<program> --version`; both null for an engine `SPAWN_ENGINES` does not name, whose program is never run), `version_tested` (agy: its `major.minor` is one Spawn was checked against), `login` (its login files, each `{path, present}` from `stat`, never opened), `known_models` (agy, enabled: the labels `agy models` lists), `model` (`SPAWN_AGY_MODEL`) and `unavailable` (why it cannot start here; never set for Claude Code); `terminal`, single embedded Herdr backend (`backend: "herdr"`, embedded `herdr-core` via sibling `spawn-hc` with `engine: "herdr-core"`, `program`, `session`, `version` (the binary on disk), `expected_generation`, `witness: "host"`, optional `shards`, `server` (the running daemon: `version`, `build` — its linker build-id, `unknown` when it has none — `pid`, `uptime_ms`, `live`, `finished`, `holders`)/`server_error`; or `{backend: null, error}` when refused; `tmux` and `SPAWN_HERDR_MODE=legacy` have been removed). The probe is bounded (its output too), runs no shell and is cached for an hour ([`serve/capabilities.rs`](../crates/spawn-cli/src/serve/capabilities.rs)) | – | no web page yet |
| GET | `/api/features` | The feature map of every open objective mission (a mission's `--features` file, or from its source's `main` mirror for mirror-backed missions), or of `?mission=`, including server-derived `iteration` (`iterating` \| `stable` \| `pending`); `?limit=` (10, at most 50); and a unified offline `cairn_proof` summary covering all 11 Cairn proof kernels (4 sealed `spec/intent/cairn.proof.json` kernels + 7 per-kernel `spec/cairn/*.proof.json` proofs) — `{verified_ok, units, ops_count, ir_sha256, unit_names, verified_cases, sources_verified, kernels_ok, kernels_total, kernels, reason?}`, where each `kernels[]` entry carries `{kernel, proof, verified_ok, reason, sources_ok, sources_total, artifacts_ok, artifacts_total, verified_cases, canonical_ir_sha256, release_llvm_ir_sha256, rust_sha256, go_sha256}` — re-hashing every repo-resident pinned `.ca` source, the sealed intent artifacts (`cairn.h`, `cairn.release.ll`, `cairn_verified.rs`), and each per-kernel emitted Rust file (fail-closed `verified_ok: false` with a short `reason` when a manifest or artifact is missing/unparseable/mismatched; resolved via `SPAWN_FEATURE_ROOT`, an ancestor of cwd, or the compile-time workspace root, with `include_bytes!` fallback for thin control-plane hosts; [`serve/feature_map/cairn_proof.rs`](../crates/spawn-cli/src/serve/feature_map/cairn_proof.rs)). The `#/features` header renders a clickable `Cairn N/11` badge (success/warning/danger) opening the `CairnProofCard` in Map details | – | web (Features) |
| GET | `/api/features/coverage` | The feature registry's file coverage (`docs/feature-map/registry.json`): wild files, stale references, features; `?mission=<id>` for that mission's project | `spawn features scan --json` | web (Coverage) |
| GET | `/api/features/coverage/projects` | Every project the Coverage page can read, over all open objective missions | – | web (Coverage) |
| GET | `/api/stream` | The log as Server-Sent Events, live: `event: ready`, then one frame per event (its `/api/events` row), a comment probe `:` every 500 ms of quiet (a page gone, a reset included, frees its slot within a few probes) and `: keepalive` in its place every 15 s; catch-up of at most 500 events after `Last-Event-ID` or `?after=<id>`, else `event: resync`; established `ReadOnlyViewer` streams close automatically at token expiry, and a device's (`sd1.`) 5 minutes after it opens, measured on the monotonic clock, so setting the system's time does not lengthen it (the page reconnects from its cursor and is verified again, against the store itself and never the verification cache, so a revoked device receives nothing past that); the deadline is the connection's, held by the listener itself: a stream with nothing still on its way to its page at the deadline ends in order (the chunked end, then the close), and one whose page had not been handed everything by then (it had stopped reading: a frame still waits for it at the listener, or a write still waits to send one) is reset there and then, with no end in order, so no such frame reaches the page afterwards, whenever it reads again ([`serve/transport.rs`](../crates/spawn-cli/src/serve/transport.rs)); on 64 slots of its own, at most 16 per client address that is not loopback (503 when all are taken, or that address's are), no `ETag` ([`serve/stream.rs`](../crates/spawn-cli/src/serve/stream.rs)) | – | web (`stream.ts`: live invalidation of Home's boards, one stream shared among tabs) |
| GET | `/api/approvals` | The prompts a person must answer, read from the live panes (numbered choices, permission buttons, yes/no, confirm), sessions whose judgement asks for a person, and unpaused open/active halted missions with a halt event; each item's `id` is its `approval_id` ([`serve/approvals.rs`](../crates/spawn-cli/src/serve/approvals.rs)); a session's item also carries `auto: {state, answered, breaker}`, what the run-time resolver did and may do there ("Automatic answers" below) | – | `/api/home` folds it into `action_required` |
| GET | `/api/automations` | Configured schedules, event triggers and long-running goals with chronological run timeline and overnight summary (cost, deliverable links, decision-needed items); `?mission=&id=&limit=` ([`serve/automations.rs`](../crates/spawn-cli/src/serve/automations.rs)) | `spawn automation timeline --json` | web (Automations, `#/automations`) |
| GET | `/api/deliverables` | Visual deliverables & screenshots stored in `spawn_deliverable_media`; `?mission=&task=&limit=` ([`serve/deliverables.rs`](../crates/spawn-cli/src/serve/deliverables.rs)) | `spawn task media` | web (Projects & Tasks, `#/missions`) |
| GET | `/api/deliverables/media/<sha256>` | Content-addressed binary image stream (`png`/`jpeg`/`webp`/`gif`/`svg+xml`) with `nosniff`, sandbox CSP and immutable `ETag` ([`serve/deliverables.rs`](../crates/spawn-cli/src/serve/deliverables.rs)) | — | web (`DeliverableShowcase` & `Markdown`) |
| GET | `/api/auth/sso-bounce` | Cross-subdomain SSO bounce: `302` to validated `?next=` (strict dot-boundary subdomain of `SPAWN_COOKIE_DOMAIN`, HTTPS only) or `/`; silently upgrades a legacy host-only device cookie to the domain scope; unauthenticated/invalid-cookie browsers also get a clean `302 /` (never JSON `401`); `Cache-Control: no-store` ([`serve/device_auth.rs`](../crates/spawn-cli/src/serve/device_auth.rs)) | — | sibling sites (`pa.`, `graft.`) |
| GET | `/api/push/config` | Owner-scoped Web Push status: `{enabled, vapid_public_key, subscriptions}`; `enabled` is the opt-in setting (default `false`), the VAPID public key is generated and persisted server-side in PostgreSQL on first use, and no private key material is returned | – | web (`push.ts`) |
| GET | `/api/storage/tree` | Bounded per-directory byte/file tree (`{canonical: "/api/storage/tree", summary_endpoint: "/api/fleet", summary_field: "health.storage", generated_at_ms, roots[]}`) of `node-artifacts` (`SPAWN_NODE_ARTIFACTS` or `<SPAWN_RSI_DIR>/node-artifacts`, with immediate children such as `sha256`, `blake3`, `raw-sessions`), `spawn-rsi` (`SPAWN_RSI_DIR`) and `workspace` (`SPAWN_WORKSPACE_ROOT` when set); `?limit=` caps children per root (default 32, max 128), walk budget 200,000 entries, symlinks skipped; aggregate storage growth/runway canonical endpoint remains `GET /api/fleet` `health.storage` ([`serve/storage.rs`](../crates/spawn-cli/src/serve/storage.rs)) | – | operators / storage triage |

### Out-of-table read-only endpoints

These contract-locked read-only endpoints are dispatched directly before `ROUTES` (so `ROUTES` stays 39 GET + 20 POST patterns; they execute on the `reads` pool as `spawn_reader`, return `405` with `Allow: GET` on non-`GET`/`HEAD`, and keep weak `ETag` / `304` validation):

- **`GET|HEAD /api/episodes[?mission=<id>]`**: Replays `session_control` into typed `TaskEpisode`s and reports parity against SQL projections: `{mission, episodes, summary, parity_ok, warnings, drift_count}` (weak `ETag` / `304`, no wall clock in body). CLI twin: `spawn mission episodes [--mission N] [--strict] [--verify-parity] [--json]` (`--verify-parity` exits `0` on match, `1` on drift). Read by web (`#/grading` episode replay panel).
- **`GET|HEAD /api/scorecard/delivery[?mission=<id>&since=<time>&until=<time>]`**: Read-only **Delivery Outcome Report** over `mission_tasks`, `mission_missions`, `mission_task_stage_facts`, `spawn_events`, `spawn_commands`, `spawn_remote_jobs`, and `spawn_cost_messages` inside a `SET TRANSACTION READ ONLY` transaction on `spawn_reader` (`since` defaults to `7d`, accepts RFC 3339 or relative spans `24h`/`7d`/`30d`/`90d`; `400` on invalid query, `405 Allow: GET` on mutations, weak `ETag` / `304` excluding `since_ms`/`until_ms`). Returns `{since_ms, until_ms, mission_id, window_mode, coverage, overall, by_task_type, by_mission, activity_window, signal_limitations}` with `window_mode = "cohort_created"` (full lifecycle of tasks created in the window) and `activity_window.window_mode = "activity_events"` (independent window-wide activity view; plus `intent_drift` evaluated server-side against the built-in delivery-conservation intent witnesses). Read by the default `交付与守恒` tab of web `#/scorecard` (`web/src/scorecard.ts` + `DeliveryConservation.tsx`):
  - **Cohort**: Every `mission_tasks` row created in `[since_ms, until_ms)` (optionally filtered by `mission`). Zero silent filtering.
  - **Accepted (`outcome = "accepted"`)**: Terminal `state = 'landed'` with a valid `task.landed` timestamp `>= created_at_ms`, OR `state = 'accepted'` on an ungated mission (`m.gate IS NULL`) with a valid `task.reviewed(accepted=true)` timestamp `>= created_at_ms`. Delivery latency (`delivery_p50_ms`, `delivery_p95_ms`, nearest-rank) is measured from `created_at_ms` to that acceptance event. A task in `state = 'accepted'` on a gated mission (`m.gate IS NOT NULL`) is still awaiting landing and classified as `in_flight`.
  - **Failed (`outcome = "failed"`)**: Terminal `state = 'cancelled'` classified into closed `DeliveryFailureReason` buckets (`over_budget`, `gate_aborted`, `delivery_reissued`, `reassigned`, `migration_cleanup`, `already_solved_on_base`, `quality_rejected`, `infra_friction`, `mission_dropped`, `manual_cancel`, `supervisor_cancel`, `system_cancel`, or `unknown` when no event/actor/verdict/lineage signal exists). A `task.gated(verdict='rejected')` whose `refusal_kind = 'landing_infra'` or whose `reason` starts with `verify_chain refused` / `graft quarantine rejected` is classified as `infra_friction`, never `quality_rejected`; such `landing_infra` rejections also never increment `quality_rejections`.
  - **Axis 1 — wall clock (`wall_clock_ms`, conservation law #1)**: Every cohort task's lifecycle `[created_at_ms, end_ms]` (`end_ms = closed_at_ms` for closed tasks, `least(until_ms, now_ms)` for in-flight) is partitioned without overlap from `mission_task_stage_facts` ordered by `(recorded_at_ms, session_seq)`: `dispatch_setup_ms`, `agent_active_and_queue_ms`, `reported_to_gated_ms`, `gate_fault_backoff_ms`, `post_accept_regate_ms`, `drift_and_recovery_ms`, `post_reject_rework_ms`, `reported_to_cancel_ms`, `accept_to_land_ms`, `other_stage_ms`, plus `unaccounted_ms = greatest(0, total_ms - sum(10 buckets))`; edges clamp to `[created_at_ms, end_ms]` so `sum(10 buckets) + unaccounted_ms == total_ms` for every task and every scope (`overall.wall_gap_ms == 0`).
  - **Axis 2 — compute & queue (`compute_ms`, `queue_ms`, `job_counts`)**: Per-task aggregation over `spawn_remote_jobs`: `agent_completed_exec_ms`, `agent_dead_letter_exec_ms`, `agent_cancelled_lease_dangle_ms` (a cancelled agent lease is a dangle, never active compute), `gate_completed_exec_ms`, `gate_fallback_local_exec_ms`, `agent_queue_ms`, `gate_queue_ms`, and job counts `agent_jobs`, `agent_dead_letter_jobs`, `agent_cancelled_jobs`, `gate_jobs`, `gate_fallback_local_jobs`.
  - **Axis 3 — cost (`cost`)**: Left join `spawn_cost_messages` on `task_id`: `covered`, `input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_write_tokens`, `total_tokens`, and `total_usd` (4-decimal `f64`, `null` when uncovered/unpriced — missing bills are never shown as `$0`). Scope aggregation adds `covered_tasks`, `total_usd`, and explicit splits `landed_usd`, `cancelled_sunk_usd`, `in_flight_usd`, `rework_tasks_usd` (`quality_rejections > 0` tasks).
  - **Axis 4 — events (`events`, conservation law #2)**: Every abnormal event is classified into 4 mutually exclusive responsibility domains — `agent_quality` (`gate_rejected_quality`, `review_rejected_quality`), `landing_and_verify_infra` (`gate_rejected_landing_infra`, `gate_conflict`, `gate_incompatible`, `gate_stale`), `controller_and_node_infra` (`gate_host_fault`, `gate_aborted`, `gate_no_room`, `gate_fallback_local`, `agent_dead_letter`, `mission_halted`, `execution_interrupted`, `self_heal_triggered`, `turn_failed`), `drift_and_stall` (`task_drifted`, `task_restarted`, `review_schema_reject`, `review_safety_trip`) — plus an explicit `unclassified` map (unknown `task.gated` verdicts, `task.aborted`, `task.over_budget`, and unmatched future abnormal types; never silently dropped). `sum(4 domains) + sum(unclassified) == events.total` for every task, scope, and `activity_window`; `overall.unclassified_events` sums the fallback map.
  - **Axis 5 — actors (`actors`)**: Strict three-state attribution instead of coercing missing `by` to `human`: `human` counts explicit `by IN ('human','owner')` restart/steal/resume/reassign/cancel plus `spawn_commands.principal = 'human'`; `system` counts explicit non-human actors (`auto-recovery`, `spawn-dispatch`, `spawn-integrate`, `spawn_supervisor`, `spawn-migrate`, …); `ambiguous` counts `by IS NULL` mission resumes/task cancels and default `principal = 'spawn'` commands. `mission.resumed` writes carry an explicit `by` and only `human`/`owner` count as human interventions (never `auto-recovery` or missing `by`). `human_intervention_rate` uses only closed tasks with `actors.human > 0`; `overall.ambiguous_intervention_rate` and `ambiguous_intervened_tasks` report the ambiguous share separately; `autonomous_accepted_tasks` requires `actors.human == 0`.
  - **Axis 6 — activity window (`activity_window`)**: One lightweight window-wide query over `[since_ms, until_ms)` (independent of the `mission` cohort filter) reporting every abnormal `control.recorded` event in the same 4 domains + `unclassified` (including `mission.halted`, `execution.interrupted`, `self_heal.triggered`, `turn.failed`), finished `spawn_remote_jobs` compute/queue/dangle (`compute_ms`, `queue_ms`, `job_counts`), and `spawn_cost_messages` actually burned in the window (`messages`, `covered_tasks`, tokens, `total_usd`).
  - **Grading friction parity (retained)**: `grading_frictions` keeps its 5 live `FrictionBucket`s (`handoff_schema_reject`, `lease_or_patch_cap`, `prompt_safety_trip`, `controller_host_fault`, `drift_and_stall`) and its 1:1 resolution for `task.gated` (`conflict`/`incompatible`/`stale`/`aborted`/`no_room`/`host_fault`, plus `rejected` with `refusal_kind = 'landing_infra'` or legacy `verify_chain refused` / `graft quarantine rejected` prefixes), `task.reviewed(quality = false)`, and `task.drifted` (`drift_and_stall` with `wasted_ms = 0`); `landing_infra` rejections never increment `quality_rejections`. Prior events match the exact task ID text, precede the incident in control-session sequence, and have a recorded timestamp no later than the incident. An incident can use history older than the report window.
  - **Coverage (`coverage_rate = classified_tasks / window_tasks`, target `>= 95%`)**: `classified_tasks = accepted_with_valid_duration + failed_with_known_reason`. Tasks that are `in_flight`, `missing_mission`, `unknown_task_state`, `missing_accepted_timestamp`, or `unknown_failure_reason` are itemized in `coverage.gaps` (`unknown_failure_reason` still counts in `failed_tasks` / `closed_tasks` so `success_rate` is never inflated).
  - **Compatibility & CLI twin**: The old mixed compute/wall-clock fields `system_wasted_ms` and `system_wasted_by_bucket_secs` are removed; `system_wasted_secs` remains only as `gate_completed_exec_ms / 1000` for legacy consumers. `spawn scorecard delivery [--mission N] [--since <time>] [--until <time>] [--json] [--tasks]` is the pure PG read-only CLI twin (no `--root` required) and its text summary prints the 6 axis summaries plus the `wall_gap` and `unclassified` conservation checks.
- **`GET|HEAD /api/features/truth[?project=<name>|?mission=<id>]`**: Evaluates real code-graph dependency and purity truth against `docs/feature-map/registry.json` (bounded LRU cache, weak `ETag`): `{root, registry_path, git_head, today, projection, counts, enforced_violations, findings, purity}`. `?mission=<id>` resolves read-only: a mission whose project this host serves from a precomputed snapshot reads the deployment's own project, never the association write's `409 registry_read_only`. CLI twin: `spawn features check --deps report|enforce --purity report|enforce`. Read by web (`#/features`).
- **`GET|HEAD /api/raw-sessions[?node=<n>&source=<k>&engine=<e>&q=<text>&limit=<N>]`** and **`GET|HEAD /api/raw-sessions?session_key=<k>[&node=<n>&generation=<g>]`**: Read-only index over `spawn_raw_session_segments` on the `spawn_reader` pool (`405 Allow: GET` on mutations, weak `ETag` / `304`, empty totals when `SPAWN_DATABASE_URL` is unset). Without `session_key`, returns `{totals, sessions, ciphertext_available, server_decrypt_key_ids}`. With `session_key`, returns `{segments, ciphertext_available, server_decrypt_key_ids}` ordered by `(byte_offset, id)` with per-segment `ciphertext_url` and `plaintext_url`. CLI twin: `spawn raw-archive list [--json]`.
- **`GET|HEAD /api/raw-sessions/segments/<id>/ciphertext`** and **`GET|HEAD /api/raw-sessions/segments/<id>/plaintext`**: `/ciphertext` streams the verified `SRW1` ciphertext blob from object storage (`SPAWN_NODE_ARTIFACTS_S3_*`) or local archive directory (`SPAWN_NODE_ARTIFACTS`) with immutable `ETag` / `304`. `/plaintext` decrypts segments encrypted for keys mounted via `$CREDENTIALS_DIRECTORY/backup.key.{k2,k1}` or `SPAWN_RAW_ARCHIVE_KEY_FILES` after verifying both ciphertext and plaintext SHA-256 (`Cache-Control: private, no-store`, `403` for offline keys not held by `spawn serve`).
- **`GET|HEAD /api/hardware[?window=1h|6h|24h|7d&node=<all|name>]`**: Aggregates node hardware specifications and live CPU %, load, memory, disk, tmpfs, and power telemetry across P1 nodes, enrolled `spawn-node` v1 hosts (`spec.resources_total` + beat telemetry), and the local control-plane host, aligned on a shared time axis alongside fleet token usage (`spawn_cost_messages`) and a persistent rolling 7-day 1-minute sample ring: `{generated_at_ms, window, since_ms, until_ms, step_ms, selected_node, tokens_scope, summary, nodes, series}`, each node with `always_on` (`false` for an intermittent node, issue #622; the control plane is always on) and `pressure` (issue #621: a node seen live within two minutes lists each kind its live reading puts under severe pressure, `[{kind, severe_since_ms}]`, closed `kind`: `memory` at `mem_used_pct >= 90` | `cpu` at `cpu_pct >= 95` | `disk` at a writable non-`memory` disk's `used_pct >= 95`; `severe_since_ms` is when the `hardware-sampler` thread first saw this episode, kept while it stays severe, cleared the tick it recovers so a relapse carries a new start, and `null` while no tick has seen it yet; a read never opens an episode; the page mutes per device and stops a named agent only through `POST /api/agents/<addr>/action` `interrupt`) (`400` on invalid `window` or malformed `node`, weak `ETag` / `304` excluding `generated_at_ms`). Read by web (`#/hardware`).
- **`GET|HEAD|POST /api/graft/monitor[?window=1h|24h|7d]`**: Long-term Graft watchdog telemetry & live Primary health endpoint. `POST` accepts 5-minute watchdog samples (scoped write-only Bearer token from `SPAWN_GRAFT_MONITOR_TOKEN_FILE` [`O_NOFOLLOW`, `0400`/`0600`] or `SPAWN_GRAFT_MONITOR_TOKEN`, or authenticated write session) into rolling 7-day per-host JSONL (`SPAWN_GRAFT_MONITOR_DIR`, capped at 2,016 rows and 2 MiB, atomic `0600` write). `GET|HEAD` merges per-host watchdog history, live `SPAWN_GRAFT_CONFIG` primary probe (redacted `last_error`), PG `nodes_v1` Node Guardians (redacted `activity`/`error`), and `graft_*` alerts (`400` on invalid `window`, 5s TTL cache, weak `ETag` / `304` excluding `generated_at_ms`).

- **`POST /api/cost/roi`**: Standing automated Token ROI & micro-bloat snapshot ingest (`405 Allow: POST` on non-`POST`; operator cookie writes enforce same-origin CSRF checks and `Content-Type: application/json`). `GET /api/cost` serves the current valid report additively as `roi_analysis` (or `null`), stamped with the report file mtime and immediately invalidated via `ANSWERS.forget("/api/cost")` on ingest; read `O_NOFOLLOW` and re-validated on every read. Accepts one closed-ADT `CostRoiSnapshot` JSON document (`daily_trend`, per-window `window_7d`/`window_24h` with independent `health`/`summary`, `models`, `directions` with PR output/ROI tier/real `top_cases`, L3 `archetypes`, L4 `marathons`/`tool_bloat`/`model_bench`, and `gpt62` split + cases), at most 256 KiB, string-redacted via `spawn_core::redact`, stored atomically `0600` to `SPAWN_COST_ROI_REPORT_PATH` or `<state_dir>/cost-roi/latest.json` alongside a 30-day rolling `history.json` merge. Auth matches `POST /api/grading/ui-eval` (`SPAWN_COST_ROI_TOKEN_FILE` or shared `SPAWN_GRAFT_MONITOR_TOKEN_FILE`, inline `SPAWN_GRAFT_MONITOR_TOKEN`, or authenticated write session). Implemented in [`serve/cost_roi.rs`](../crates/spawn-cli/src/serve/cost_roi.rs).
- **`POST /api/grading/ui-eval`**: Cross-project Web & UI evaluation snapshot ingest (`405 Allow: POST` on non-`POST`; operator cookie writes also enforce same-origin CSRF checks and `Content-Type: application/json`). `GET /api/grading` serves the current valid report additively as `ui_eval` (or `null`), stamped with the report file mtime and immediately invalidated via `ANSWERS.forget("/api/grading")` on ingest; the file is read `O_NOFOLLOW` and re-validated on every read. `POST` accepts one closed-ADT JSON document (`#[serde(tag="kind", deny_unknown_fields)]` verdicts/grades; empty variants serialize as `Pass {}` / `L2_Clear {}`), at most 256 KiB total. The anti-inflation ratchet is enforced on ingest and read: `score <= ceiling_cap <= 100` and `score <= 94` (`95..=100` reserved); `l1_verdict` matches `l1_counts` (`Pass` ⇒ 0/0, `Warn { count }` ⇒ veto 0 & `count == warn > 0`, `Veto` ⇒ veto > 0); `grade` matches score band (`L0 0..=39`, `L1 40..=59`, `L2 60..=74`, `L3 75..=84`, `L4 85..=94`); `l1_counts.veto > 0` forces `ceiling_cap <= 49`; `l1_counts.warn > 0` forces `ceiling_cap <= 69`; each axis is `0..=5`; non-empty `target_url` must be `http://` or `https://`. String values are credential-redacted. Storage is `SPAWN_UI_EVAL_REPORT_PATH` (absolute path) or `<SPAWN_STATE_DIR|XDG_STATE_HOME/spawn|$HOME/.local/state/spawn|/tmp/spawn-state>/ui-eval/latest.json` via atomic `0600` rename (`write_atomic_0600`). Auth matches `POST /api/graft/monitor`: Bearer token from `SPAWN_UI_EVAL_TOKEN_FILE` (or shared `SPAWN_GRAFT_MONITOR_TOKEN_FILE`, `0400`/`0600`), inline `SPAWN_GRAFT_MONITOR_TOKEN`, or an authenticated operator write session. Implemented in [`serve/ui_eval.rs`](../crates/spawn-cli/src/serve/ui_eval.rs).

### Out-of-table global Agent Runtime endpoints (Wave-AR AR-2 / AR-4A / #452 / #487 / #549 / #558)

These out-of-table endpoints expose zero-invasion global Herdr terminal discovery (including remote `<node>/<local>` terminals over the persistent gateway terminal bridge, with controllable external terminals kept interactive), screen-only snapshots, fused PTY + native-session event feeds and on-demand sync, guard-checked TUI control, a persistent per-agent queue bus, and RFC 6455 WebSocket terminal attach (`observe` default or `interactive`, `ROUTES` remains 39 GET + 20 POST patterns):

- **`GET|HEAD /api/agents[?all=true|false|1|0]`**: Discovers visible Herdr terminals and returns `{agents, count}` with weak `ETag` / `304` validation (`400` on invalid `all` query flag, `405` with `Allow: GET` on non-`GET`/`HEAD`). `LocalOwner` and `AdminToken` receive both `spawn_managed` and `external` terminals across local/federated sockets and enrolled gateway-bridge nodes (including auto-discovered native `session` attachments and `/proc` + discovery `telemetry`: `process_count`, `child_count`, `total_rss_kib`, `active_command`, `discovery_status`, `session_bytes`, `session_mtime_ms`); `ReadOnlyViewer` sees `spawn_managed` terminals only (even with `?all=true`; `external` non-Spawn terminals are filtered out before reading screens or scanning `/proc` FDs/session logs). Anonymous/invalid/expired tokens return `401`. CLI twin: `spawn agent ls [--all] [--socket <path>] [--json]`.
- **`GET|HEAD /api/agents/<addr>/snapshot`**: Captures a non-invasive visible-screen `TuiSnapshot` JSON payload (including `guard`, `snapshot_hash`, `fidelity`, `live_state`, `choices`, and `plain_lines`) for `<addr>` (where `<addr>` may be `<terminal>` or `<machine>/<terminal>` / `%2F`-encoded, `400` on malformed address, `404` when not found, weak `ETag` / `304`, `405` with `Allow: GET` on non-`GET`/`HEAD`). `LocalOwner` and `AdminToken` may snapshot both `spawn_managed` and `external` terminals; `ReadOnlyViewer` may snapshot `spawn_managed` terminals only and fails closed with `403 Forbidden` on `external` non-Spawn terminals before any screen capture (anonymous/invalid/expired tokens return `401`). CLI twin: `spawn agent snapshot <addr> [--socket <path>] [--json]`.
- **`GET|HEAD /api/agents/<addr>/events[?limit=<N>&after_key=<key>]`**: Returns a deduplicated, correlated `FusedEventsReport` JSON payload combining live `HerdrPty` screen/witness observations with zero-hardcoded auto-discovered `NativeSession` JSONL events (`session`, `fidelity`: `session_enriched` | `screen_only`, `summary` with closed `health`, `discovery_status`, `in_flight_tools`, `usage_totals`, `turn_count`, `error_count`, and `sources_observed`, optional `/proc` `process_tree`, `latest_key` cursor, `cursor_reset` flag, `count`, `truncated`, `events`; `limit` default `100`, range `1..=1000`, optional `after_key` non-empty `<= 256` bytes without control chars; `400` on malformed address, `limit`, or `after_key`; `404` when missing; weak `ETag` / `304`; `405` with `Allow: GET` on non-`GET`/`HEAD`). `LocalOwner` and `AdminToken` may inspect both `spawn_managed` and `external` terminals; `ReadOnlyViewer` may inspect `spawn_managed` terminals only and fails closed with `403 Forbidden` on `external` non-Spawn terminals before any screen capture or native session read (anonymous/invalid/expired tokens return `401`). CLI twin: `spawn agent events <addr> [--limit <n>] [--after-key <key>] [--follow] [--interval <dur>] [--socket <path>] [--json]`.
- **`POST /api/agents/<addr>/events/sync`**: Synchronizes fused terminal/session observations for `<addr>` into the persistent observation ledger (`serve/agent_queue.rs::sync_events_bytes`), protected by mutation auth (`can_mutate()`), `405` on non-`POST`.
- **`POST /api/agents/<addr>/action`**: Executes a strictly validated `TuiAction` JSON body (`send_text`, `send_keys`, `interrupt`, or `wait_settled`) via `HerdrGlobalClient::execute` (or the persistent gateway bridge for `<node>/<local>`), returning `TuiActionOutcome` JSON (`200`). Protected by `AuthPrincipal::can_mutate()`: `ReadOnlyViewer` is strictly rejected with `403 Forbidden` (`{"error":"read-only viewer token cannot mutate state"}`), anonymous/expired/invalid credentials receive `401 Unauthorized`, and only `LocalOwner` (same-origin + owner-uid checks) or `AdminToken` are permitted (`400` on invalid body/action/duration or contradictory policy, `404` when missing, `405` on non-`POST`, `409` on `guard_mismatch` / `unobservable_selection` / `blocked` / `finished` / `observe_only` / `ambiguous_address`, `413`/`415` on body size/content-type). CLI twins: `spawn agent send|keys|interrupt|wait`.
- **`GET|HEAD|POST /api/agents/<addr>/queue`**, **`POST /api/agents/<addr>/queue/drain`**, **`GET|HEAD|PATCH|DELETE /api/agents/<addr>/queue/<id>`**, and **`POST /api/agents/<addr>/queue/<id>/{reorder|promote|requeue}`**: Shared persistent per-agent queue bus (`serve/agent_queue.rs`). `GET`/`HEAD` read on the `reads` pool (respecting `ReadOnlyViewer` visibility); mutations (`POST`/`PATCH`/`DELETE`, including `DELETE` to cancel a queued item) run on the `writes` pool as `spawn_human` with `can_mutate()` and optional `Idempotency-Key` enforcement. CLI twin: `spawn agent queue <list|get|add|edit|reorder|promote|requeue|cancel|drain> <addr> [...]`.
- **`POST /api/agents/<addr>/attach-ticket`** and **`GET /api/agents/<addr>/attach`**: RFC 6455 WebSocket terminal attach (`serve/attach.rs`, `AttachMode`: `observe` default or `interactive`, `#452` / `#558`). `POST .../attach-ticket` mints a single-use 30 s `ring`-random ticket for an authenticated same-origin caller and accepts an optional JSON body `{"mode":"observe"}` (default when empty/omitted) or `{"mode":"interactive"}` (`interactive` requires `principal.can_mutate()` — `ReadOnlyViewer` gets `403` — and a controllable target — `spawn.control == "observe_only"` bare `proc-*` gets `409`). `GET .../attach` upgrades with `Sec-WebSocket-Protocol: spawn-terminal.v1` and redeems `spawn-attach-ticket-<token>` (or bearer/cookie auth, re-checking device revocation against the store), enforcing strict single `Origin == Host`, `SpawnManagedOnly` visibility for read-only viewers, `WS_SLOTS = 16` / `WS_PER_PEER = 4` admission limits, stream expiry deadlines, and `1012` graceful drain on SIGTERM. When attached in `interactive` mode (with `cols`/`rows` query), callers may send `{"type":"input","data"}` (non-empty, `<= 65536` UTF-8 bytes) and `{"type":"resize","cols":2..=500,"rows":2..=200}` across both local Herdr and the remote gateway relay; in `observe` mode, `input`/`resize` frames close the WebSocket with `1008` (`{"type":"ack"}` flow control is valid in both). The web viewport sizes its interactive client to the panel and the terminal with it. A terminal whose window stays smaller than that client (a polled pane smaller than the grid, with only the multiplexer's border and fill around it in the live buffer) is fitted instead: the client takes the window's columns and rows plus its status lines, and the font scales up to fill the panel. A window with no status line under it, or with another pane beside the polled one, is left as it is.

### Out-of-table persistent device authentication endpoints

These persistent device-authentication endpoints implement persistent per-device authentication (`sd1.<device_id>.<secret>`) stored as SHA-256 hashes in PostgreSQL (`spawn_device_tokens`, which no restricted login selects: the reader verifies a hash through `spawn_verify_device_token(text)` and the human login manages devices through `spawn_human_device_tokens(text, jsonb)`), 10-year `HttpOnly` cookie binding (`spawn_device_token`), CSRF origin enforcement for cookie-backed mutations (including `POST /api/master/message`: the `Origin` must name the request's `Host`, and over HTTPS, as `X-Forwarded-Proto` or `Forwarded` says, it must be an `https://` origin), and single-device revocation. The six session/bind/logout/devices endpoints stay out of `ROUTES`; the cross-subdomain `GET /api/auth/sso-bounce` is registered in `ROUTES` (hence 41 GET + 21 POST patterns) but dispatched before the normal access refusal so unauthenticated browsers still get a redirect. A revoked device is refused on its next request (a verification is cached for at most 5 s, and every device change this server makes empties the cache). Opening or reconnecting `/api/stream` always asks the store itself, so a device revoked by another process (the CLI, a second server) is refused there at once, and its open stream ends within 5 minutes of opening. A device cookie the store has refused is cleared; one the store could not be asked about (the database is down) is answered `401` and kept. Which requests are HTTPS, and what a TLS proxy in front of `serve` must do with these two headers, is [Behind a TLS proxy](#behind-a-tls-proxy). A verification that asked the store before a device was refused or changed, and got its answer afterwards, is used for its own request and never cached, so it cannot put a revoked device back for the requests after it. A pairing link carries the token in its fragment (`/#token=sd1.…`), which no request sends to the server; the page takes it out of the address at once (`/?token=…` is still read). The page, its files and every JSON answer carry `Referrer-Policy: no-referrer`.

- **`GET|HEAD /api/auth/session`**: Returns `{authenticated, principal, role, can_mutate, persistent, expires_at_ms, cookie_bound, device}` (`Cache-Control: no-store`). For a cookie-authenticated direct browser hit on an HTTPS host inside `SPAWN_COOKIE_DOMAIN` (no `X-Forwarded-Uri`, which marks Caddy `forward_auth` subrequests), the response also performs the zero-click cookie upgrade: one `Set-Cookie` clearing the legacy host-only cookie (`Max-Age=0`, no `Domain`) followed by one `Set-Cookie` re-issuing the same token with `Domain=<domain>; Secure; HttpOnly; SameSite=Lax; Max-Age=315360000`.
- **`GET|HEAD /api/auth/sso-bounce[?next=<https://sibling/...>]`**: Safe cross-subdomain SSO entry point for sibling sites (`pa.chenllm.com`, `graft.chenllm.com`). Always answers `302 Found` with `Cache-Control: no-store` and empty body: an authenticated cookie is redirected to a URL in `next` only when it is an absolute `https://` URL whose authority is exactly `SPAWN_COOKIE_DOMAIN` or a strict dot-boundary subdomain (control chars, whitespace, `@`, `\`, non-`https` schemes and look-alike hosts such as `evilchenllm.com`/`evil.example` are rejected, falling back to `/`), and the same host-only→domain cookie-upgrade `Set-Cookie` pair as `/api/auth/session` is attached; an unauthenticated request redirects to `/` (no JSON `401`), and an invalid cookie additionally clears both cookie scopes. Other methods answer `405` with `Allow: GET`. Registered in `ROUTES` so the IPC contract and route parity cover it, but dispatched before the normal access refusal.
- **`POST /api/auth/device/bind`**: Binds an existing `sd1.` credential (`reused: true`) or mints a new persistent `sd1.` device credential (`role` defaults to `operator`, permitting `POST /api/master/message` and all operator writes; `201`), setting `Set-Cookie: spawn_device_token=...; Path=/; HttpOnly; SameSite=Lax; Max-Age=315360000` (with `; Secure` over HTTPS) when `set_cookie` is omitted/`true`. The answer is `{device, reused, cookie_bound}`, `cookie_bound` saying whether `Set-Cookie` was sent; the raw token of a new device is in the cookie alone when it is bound, and in the answer (`token`, once) only when it is not (`set_cookie: false, mint_new: true` mints portable onboarding credentials). The page clears a saved bearer token only after `GET /api/auth/session` with no `Authorization` header answers as that device by its cookie; when the browser kept no cookie it revokes the device it had just minted and stays on its token. Protected against cross-origin CSRF when called with a device cookie; blocked for `sv1.` `ReadOnlyViewer` (`403`). CLI twin: `spawn serve device-token [--label <name>] [--role operator|viewer] [--json]`.
- **`POST /api/auth/logout`**: Clears `spawn_device_token` via `Max-Age=0` even if stale/revoked; when `{revoke_current: true}` is sent with an active device credential (same-origin checked when cookie-backed), also revokes that device token immediately.
- **`GET|HEAD /api/auth/devices[?all=true]`**: Lists active (or with `?all=true`, active + revoked) device records `{devices: [...]}` with `is_current` flagged for operator principals (`DeviceViewer`/`ReadOnlyViewer` get `403`).
- **`PATCH /api/auth/devices/<id>`**: Renames a bound active device's label (`{"label": "..."}`) with mutation guards enforced.
- **`POST /api/auth/devices/<id>/revoke`**: Immediately revokes one bound device and flushes server-side cache entries without invalidating any other bound devices; clears the cookie when revoking the caller's own cookie session.

## Writes

POST only (405 otherwise). The session and mission writes run as the
`spawn_human` login, whose only rights are the `spawn_human_*` functions:
each records as principal `human` and nothing else. Their guards, in order:
the read guard below; POST; without the token, an `Origin` naming this
server as the `Host` does, and with no token set at all, a client socket the
owner's uid holds; `Content-Type: application/json` (415); a body of at most
16 KiB (413); then the route's own fields (400). On the input, the resume,
the master message and the act, `{"probe": true}` passes every guard and
writes nothing, so the page knows before it offers the box.

| Method | Path | Does | CLI twin | Read by |
| --- | --- | --- | --- | --- |
| POST | `/api/sessions/<id>/input` | A person's input to a session, `{"text", "key"}`, typed when the agent's turn ends; 202 with the command | `spawn say <agent> <message> [...]` or `spawn submit --principal human --action '{"type":"input",...}'`: the same command | web (agent detail, the supervisor's box) |
| POST | `/api/sessions/<id>/key` | A named key (escape, up, down, left, right, enter, y, n, digit1 to digit9; a bare `1` to `9` is its digit), `{"name", "key"}`, sent at once | `spawn submit --principal human --action '{"type":"key",...}'` | web (terminal panel) |
| POST | `/api/sessions/<id>/restart` | Restarts the session's delivered task on a fresh execution, `{"reason", "key"}` (with `Idempotency-Key` header; 202 replay for same key/reason; a refusal is 409 with `refused`, below) | `spawn task restart --id <task>` (by task, not by session) | web (agent detail) |
| POST | `/api/sessions/<id>/reassign` | Moves the session's delivered task to a fresh worker, `{"reason", "key"}` (with `Idempotency-Key` header; 202 replay for same key/reason; a refusal is 409 with `refused`, below) | `spawn task reassign --id <task>` (by task) | web (agent detail) |
| POST | `/api/sessions/<id>/side-chat` | Read-only side question about a session, `{"question", "context", "turns"}` (the page's condensed, credential-redacted snapshot; at most 4 earlier turns). Answered `{"answer"}` by the small-model endpoint of feature translation; never writes `spawn_events` or reaches the session. 503 when no model is configured, 429 past 2 concurrent asks | — | web (session timeline Side Chat) |
| POST | `/api/missions/<id>/resume` | Resumes the mission from the named halt, `{"halt", "key"}` | `spawn mission resume --id N` (which also ends a pause) | web (Home, Needs you) |
| POST | `/api/missions/<id>/pause` | Holds the mission open, `{"reason"}` (empty body: no reason), through `spawn_human_pause`; same mission and `Idempotency-Key` replay the original event (changed reason returns 409); 202 with the `mission.paused` record, 409 when closed or already paused | `spawn mission pause --id N --reason ...` | web (Missions) |
| POST | `/api/master/message` | A person's message to the supervisor, `{"text", "mode", "key", "context"}` (`mode` auto, steer, queue or restart; auto by default; `context` an optional page anchor — a feature, mission, friction bucket or alert — prepended as one `[context: ...]` line), through `spawn_human_master_message`: a stopped or stopping supervisor is woken first, the message typed when its turn ends; 202 with the command ids; the same request again answers the first call's ids, another under the key is 409 | `spawn submit --principal human --session session_supervisor --action '{"type":"input",...}'` (no wake, no mode) | web (Home, `master.ts`: Master Control, with the offline outbox `outbox.ts`) |
| POST | `/api/approvals/<session_id>/act` | Answers one prompt of `/api/approvals`, `{"action", "approval_id", "choice_id", "keys", "text", "key"}`: `allow`, `allow_always` and `deny` need the item's `approval_id` (400 without) and press its keys only while the pane still shows that prompt (409 otherwise); `choice_id`, the option's `id`, presses that option, which must be of the action (409 otherwise), and without it an action several options share is 409 (ambiguous); `keys` presses named keys, with an `approval_id` only while that prompt shows (409 otherwise) and with a `choice_id` that option's keys; `text` types a text; 202 with the command ids | `spawn submit --principal human --action '{"type":"key",...}'`, one per key | web (Home, `approvals.ts`: the approvals queue's buttons) |
| POST | `/api/attention/triage` | The owner's triage of Home's attention items (#620), `{"set": [{"target", "to"}]}`: `target` an `action_required` item's `key`, `to` one of `{"kind": "active"}` (wake), `{"kind": "settled"}` or `{"kind": "snoozed", "for_ms"}` (1 ms to 30 days on the server's clock); 1 to 200 distinct targets applied in one transaction (`spawn_human_attention_triage`), unknown kinds or fields 400. 200 `{"now_ms", "undo"}`, `undo` the batch that puts every target back, posted as is to undo. `/api/home` then says each item's bucket (`attention`); a newer event of an item wakes it | — | web (Inbox, snooze / wake, acknowledge notices, 5 s Undo) |
| POST | `/api/alerts/resolve` | Resolves 1 to 50 open operational alerts (`{"keys": [...], "note"?: "..."}`) through `spawn_alert_resolve` (`spawn_human`, `spawn_supervisor`, or owner), recording canonical `alert.cleared` control events for each open key and any older open duplicates sharing the same `(kind, subject)` collapsed on Home; 200 `{"cleared", "already_cleared", "not_found"}` | `spawn alert resolve <key> [<key>...] [--note <reason>]` | web (Inbox Ops Alert Center) & ops agents |
| POST | `/api/tasks/<n>/checkpoints/action` | Idempotent non-destructive `fork`, `rollback`, or authorized `handoff` from a confirmed checkpoint of task `<n>` (#736), `{"action", "job_id", "turn_seq", "lease_epoch", "branch", "handoff"}` with `Idempotency-Key`, through `spawn_human_task_checkpoint_action`; never overwrites existing branches or newer commits. Cross-model recovery at the same job and snapshot carries the latest approved handoff's completed items, pending items and evidence; destination authorization is checked anew | `spawn remote-agent recover --job-id <id>` | web (Missions) |
| POST | `/api/features/scan` | A fresh read-only scan of the feature registry's coverage; changes no file | `spawn features scan` | web (Coverage) |
| POST | `/api/features/associate` | Associates one file with features and saves the registry | `spawn features associate --path <file> --feature <id>` | web (Coverage) |
| POST | `/api/automations/act` | Manages automations (`create`, `pause`, `resume`, `cancel`, `revoke_auth`, `update_auth`, `approve_publish`) through `spawn_human_automation`, enforcing project boundaries, separate paid/outbound authorizations and zero ghost tasks | `spawn automation create\|pause\|resume\|cancel\|revoke-auth` | web (Automations, `#/automation`) |
| POST | `/api/nodes/<name>/guardian/ensure` | Summons or ensures the per-node guardian terminal on `<name>` by relaying `BridgeRpcCommand::EnsureGuardian {}` through `spawn-node-gateway`'s loopback admin RPC (`_guardian`) to the node's `spawn-node-bridge.v1` session (operator/owner only; `403` for read-only viewer, `400` on invalid node name, `503` when node is offline or bridge unconfigured); returns `{node, address, status, agent_id, session_id, engine, model, fallback, fallback_reason}` | — | web (Agents Swarm Console, `#/agents`) |
| POST | `/api/push/settings` | Set the owner opt-in `{enabled:boolean}` (default OFF); same operator/cookie/Origin authorization and idempotency-key rule as other writes; returns `{enabled}` | – | web (`PushSection`) |
| POST | `/api/push/subscriptions` | Register/rotate `{endpoint, keys:{p256dh,auth}}` for the authenticated owner; upsert by endpoint, owner-scoped; returns `{id}` | – | web (`push.ts`) |
| POST | `/api/push/subscriptions/unregister` | Remove the caller's `{endpoint}`; owner-scoped; returns `{deleted}` | – | web (`push.ts`) |
| POST | `/api/cost/roi` | Ingest standing automated fleet Token ROI & micro-bloat snapshot (`CostRoiSnapshot` closed ADT with `window_7d`/`window_24h` directions, L3 archetypes, L4 marathon/tool-bloat alerts, `GPT-6.2` split and same-repo model efficiency). Invalid bodies answer `400`, bodies over 256 KiB `413`; persisted atomically `0600` to `SPAWN_COST_ROI_REPORT_PATH` or `<state_dir>/cost-roi/latest.json` (`O_NOFOLLOW` read), free text redacted via `spawn_core::redact`. Auth via `SPAWN_COST_ROI_TOKEN_FILE`, shared `SPAWN_GRAFT_MONITOR_TOKEN_FILE`/`SPAWN_GRAFT_MONITOR_TOKEN`, or authenticated write session; `200 {ok, generated_at_ms, threads_7d, threads_24h}` | – | web (`CostRoiPanel`, `#/cost?tab=roi`) |
| POST | `/api/grading/ui-eval` | Ingest the cross-project Web & UI evaluation snapshot (`01-taste/ui-craft.tree.md::12`): closed `UiEvalSnapshot` ADT (`generated_at_ms`, `evaluator_version`, `projects[]` with `l1_verdict`, `l1_counts`, zero-based six `axes`, `score <= ceiling_cap`, `grade`, bottleneck/upgrade). Enforces the anti-inflation ratchet (`veto>0` ⇒ cap ≤49; `warn>0` ⇒ cap ≤69) on ingest and read; invalid bodies answer `400`, bodies over 256 KiB `413`. Persisted atomically `0600` to `SPAWN_UI_EVAL_REPORT_PATH` or `<state_dir>/ui-eval/latest.json` (`O_NOFOLLOW` read); free text redacted via `spawn_core::redact`. Write-only Bearer token from `SPAWN_UI_EVAL_TOKEN_FILE` or shared `SPAWN_GRAFT_MONITOR_TOKEN_FILE` (or inline `SPAWN_GRAFT_MONITOR_TOKEN`), or an authenticated write session; `200 {ok, projects, generated_at_ms}` | – | web (`UiEvalPanel`, `#/grading`) |

A refused restart or reassign is 409 with `{"error", "refused"}`:
`refused` is `not_movable` (the session holds no delivered task, or its
task stopped being delivered or its mission or worker closed, perhaps while
the page looked) or `key_used` (the request's key was
used for another move), and `error` says so in plain words. A page shows
its own words for the kind, never `error`; `/api/fleet`'s
`delivered_task` and `status` say beforehand whether a move can be made
(the next section).

The two feature writes do not touch the database and do not use the
`spawn_human` login: `associate` changes the feature registry file
(`docs/feature-map/registry.json` of the project read), and both need the
token or this page's own `Origin`; `?mission=<id>` names the project.

## 结构化会话的 MCP 工具

仅已鉴权节点的当前 Agent 租约可经 [终端桥](node-protocol-v1.md) 调用。会话身份来自签名 grant。终端 inventory 可返回 `structured_driver` 与 `driver_kind`。原有远程发送、打断和会话输入队列共用结构化回执。活跃回合使用 steer，空闲或带 `followup` 标签的输入排队，Stop 和 Escape 打断当前回合。结构化终端的队列 auto 与 steer 不读取屏幕、不预先打断，显式 queue 继续保留到 drain 或 promote。要求屏幕 guard 的队列请求返回 409。

| 工具 | arguments | 结果 |
| --- | --- | --- |
| `spawn_report` | `status` 取 `progress`、`blocked`、`done`。阻塞必填 `question`，其余可带 `summary` | `status, released`。阻塞时立即暂停推理，保留工作区。done 通知父任务，原有报告和验收流程继续执行 |
| `spawn_delegate_task` | `task` 为子任务说明 | 同一开放 Mission 下的远程临时任务，返回 `task_id, session_id`。每个无人值守父任务最多 8 个直接子任务，禁止递归派发 |
| `spawn_wait` | `task_id` 为直接子任务句柄 | `status=waiting, released=true` 时停驻，已完成则返回 `notified`。由控制面主动下发 followup |
| `spawn_read_thread` | 可选 `session_id`（默认自身，或直接父子）、`cursor`（默认 0，开区间）、`through`（闭区间）、`limit`（默认 32，最多 100） | `session_id, items, next_cursor`，按持久化 id 正序，空页表示已读到末尾。单页事件总计最多 240000 字节，超长单项保留 kind 并标注 truncated |

## Aliases

Every route above has one canonical path. Issue 98 renamed 11 of them
to the nouns the UI and the CLI use (sessions, tasks, objectives); each old
spelling still answers, as an alias: 14 alias patterns (the table below;
the session writes are four rows of one rename). `handle()` rewrites a legacy path to
its canonical path before anything else (the read guard, the method, the
shared answer's key), so a legacy request gets exactly the canonical
answer, status and body, from the same cached answer, plus the header
`Link: <canonical path>; rel="successor-version"`. The header is left
out, the answer otherwise the same, when the path holds a byte that is not
graphic ASCII (a space, CR, LF or other control byte) or one of `<`, `>`
and `"`: a request line cannot write a header of its own. The server logs
the first request of each legacy spelling, once per process, as its two
patterns (legacy and canonical), never the request's own bytes. A legacy path
that fits no row below (an empty or extra segment) is an unknown path: 404.
The web UI reads only canonical paths.

| Legacy path | Canonical path |
| --- | --- |
| `/api/session/<id>` | `/api/sessions/<id>` |
| `/api/fleet/<id>/commands` | `/api/sessions/<id>/commands` |
| `/api/fleet/<id>/judgements` | `/api/sessions/<id>/judgements` |
| `/api/pane/<id>` | `/api/sessions/<id>/pane` |
| `/api/session/<id>/input` | `/api/sessions/<id>/input` |
| `/api/session/<id>/key` | `/api/sessions/<id>/key` |
| `/api/session/<id>/restart` | `/api/sessions/<id>/restart` |
| `/api/session/<id>/reassign` | `/api/sessions/<id>/reassign` |
| `/api/mission/<id>/resume` | `/api/missions/<id>/resume` |
| `/api/mission/<id>/pause` | `/api/missions/<id>/pause` |
| `/api/missions/task/<n>` | `/api/tasks/<n>` |
| `/api/rsi/task/<n>` | `/api/tasks/<n>/gate` |
| `/api/rsi` | `/api/objectives` |
| `/api/rsi/objective/<m>/<n>` | `/api/objectives/<m>/<n>` |
| `/api/rsi/pane` | `/api/objectives/pane` |

`/api/missions/task/resume` is the legacy task path, answered as
`/api/tasks/resume` (a malformed task number), as it always was, not a
resume of mission `task` (a mission id is a number).

Three query parameters have a second spelling. Giving both spellings at
once is 400.

| Parameter | Alias | On |
| --- | --- | --- |
| `since=<span>` | `window=<span>` | `/api/alerts` |
| `since_ms=<ms>` | `since=<ms>` | `/api/events` |
| `after=<id>` | `after_event_id=<id>` | `/api/stream` (the cursor `/api/events` and `/api/sessions/<id>` take) |

## Access

`serve` binds `127.0.0.1:8787` (`--address`, `SPAWN_SERVE_ADDRESS`); on any
other address it refuses to start without `SPAWN_SERVE_TOKEN`.

- **Credential precedence & fail-closed rejection:** Every API request carries a
  token via `Authorization: Bearer <token>` or `?token=<token>`.
  `Authorization: Bearer` takes strict precedence over `?token=` (no OR
  fallback: an invalid or expired `Authorization: Bearer` header paired with a
  valid `?token=` still returns `401`). Any explicitly presented invalid,
  expired, or unverifiable credential — including explicit credentials sent when
  `SPAWN_SERVE_TOKEN` is unset — always fails closed with `401 Unauthorized`
  (`WWW-Authenticate: Bearer`) and never falls back to `LocalOwner`, even from
  loopback (`SPAWN_SERVE_LOCAL_OPEN=1`) or `SPAWN_SERVE_OPEN_NETWORKS`.
- **Unauthenticated local/intranet reads:** Without an explicit credential,
  access without a token is allowed only when `SPAWN_SERVE_TOKEN` is unset,
  from a loopback client running as the owner's uid when
  `SPAWN_SERVE_LOCAL_OPEN=1`, or from a client inside
  `SPAWN_SERVE_OPEN_NETWORKS` that names the server by an IP address inside it.
  Unauthenticated reads also require a `Host` naming this server and no
  cross-origin `Origin`. Credential-less refusals answer `401` with a bearer
  challenge when `SPAWN_SERVE_TOKEN` is set, and `403` (Host/Origin check)
  otherwise. The built UI's static files are served without authentication.
- **Read-only viewer tokens (`spawn serve viewer-token [--ttl <duration>]`):**
  Mints a stateless HMAC-SHA256 token (`sv1.<exp_epoch_secs>.<b64url_hmac>`)
  derived from `SPAWN_SERVE_TOKEN`:
  - Lifetime defaults to `2h` and is capped at `24h` (`1s..=24h`) at minting
    (tokens carry expiration only, not issued-at). There is no per-token
    revocation list; rotating `SPAWN_SERVE_TOKEN` invalidates all viewer tokens.
  - Authorized for `GET`/`HEAD` across **all** read endpoints — including live
    terminal text endpoints such as `/api/sessions/<id>/pane` and
    `/api/objectives/pane` (read-only does not mean low-sensitivity). All
    mutating methods (`POST`, `PUT`, `PATCH`, `DELETE`) fail with `403
    Forbidden` (`{"error":"read-only viewer token cannot mutate state"}`).
  - Established `/api/stream` SSE connections automatically close at
    `expires_at_ms` with zero post-expiry events delivered (subsequent requests or
    reconnects with the expired token answer `401`).

The full rules, and the reasons for each, are in the opening comment of
[`crates/spawn-cli/src/serve.rs`](../crates/spawn-cli/src/serve.rs).

### The listener

`serve` accepts its clients itself and relays each to its HTTP engine
(tiny_http, on a loopback port of its own) through one thread
([`serve/transport.rs`](../crates/spawn-cli/src/serve/transport.rs)), so it
can end a client's connection, which the engine alone cannot: a stream at
its deadline, above. Every rule here that reads a client's address
(`SPAWN_SERVE_OPEN_NETWORKS`, the owner's loopback client, the 16 streams
per address) reads the address of the socket the client itself holds. A
request that reaches the engine's loopback port without going through the
listener is answered `403` and served nothing: before any admission, so it
takes no worker and no stream slot, and is `403`, never `503`, when every
one of those is taken. In the server each client
connection holds four file descriptors (two before this), so a unit that
expects many clients at once raises `LimitNOFILE` accordingly.

### Behind a TLS proxy

`serve` speaks plain HTTP. When a TLS proxy (an ingress, a tunnel) stands in
front of it, two things depend on the request having come over HTTPS: the
device cookie is set and cleared with `; Secure`, and a cookie-backed write
is its own page's only from an `https://` origin. Only the proxy knows the
scheme, and it says so in `X-Forwarded-Proto` or `Forwarded` (RFC 7239).

A client can send both headers itself. **The proxy must therefore own
them**: it replaces `X-Forwarded-Proto` and `Forwarded` with its own values,
or strips what the client sent before it adds its own (nginx:
`proxy_set_header X-Forwarded-Proto $scheme;` and
`proxy_set_header Forwarded "";`). A proxy that passes the client's values
through, or only appends to them, lets the client write in front of the
proxy's own words. `serve` does not rely on the proxy getting this right: it
reads the headers to fail closed, so what a client adds can make a request
HTTPS (the stricter handling) and never plain HTTP.

- With neither header, the request is plain HTTP.
- `X-Forwarded-Proto`: every header line and every comma-separated value
  must be exactly `http` (in any case). One value that is empty or anything
  else (`https`, `wss`, a typo) makes the request HTTPS.
- `Forwarded`: every header line must be well formed as RFC 7239 writes
  it, in every comma-separated element and every `;`-separated parameter,
  whatever the parameter's name: `name=value`, the name a token, the value a
  token or a quoted-string, neither empty, blanks only around a whole
  parameter. No element may name a parameter twice, in any case (RFC 7239
  §4). The standardized parameters must hold what RFC 7239 §§5–6 allows:
  `for` and `by` a node (an IPv4 address, an IPv6 address in brackets,
  `unknown`, or an obfuscated `_identifier`, with an optional `:port` of at
  most five digits up to 65535 or an obfuscated `:_port`), and `host` a
  host (an IPv6 address in brackets or a registered name, with an optional
  `:port`). And every `proto` in it, at any hop, must be exactly `http` (in
  any case). Anything else makes the request HTTPS: a parameter with no `=`
  (`badparam`, `for;proto=http`), an empty name or value (`for=;proto=http`,
  `=x`, `for=""`), an empty line, element or `;` segment (`proto=http;`,
  `a=b;;c=d`, `proto=http,`), text after a closing quote (`for="a"b`), a
  quoted-string left open or a backslash at the very end, a character a
  token cannot hold in a bare value (a blank, `:`, `[`, `/`, `@`), a
  parameter named twice in one element (`proto=http;Proto=http`), a `for`
  or `by` that is no node (`for="a b"`, `for=example.com`,
  `for="1.2.3.4:65536"`, `for=_`), a `host` that is no host
  (`host="exa mple.com"`, `host="example.com:"`), or a `proto` of any other
  scheme. Parameters RFC 7239 does not standardize are checked for form
  alone. So a client's `Forwarded: for="x` in front of
  the proxy's `, proto=https` does not hide it, and a line that is not what
  RFC 7239 writes is never one to take plain HTTP from. A well-formed line
  that names no `proto` says nothing about the scheme.
- The two headers are read together: either one saying HTTPS is enough.

What follows for a deployment: a proxy that terminates TLS and forwards
`X-Forwarded-Proto: https` (or `Forwarded: proto=https`) gets `Secure`
cookies and the `https://`-only origin rule; a plain-HTTP deployment
(loopback, an intranet address) must forward `http` or nothing, or its
cookie is `Secure` and a browser on `http://` will not keep it. The same
holds for a `Forwarded` it sends that is not well formed: an address with a
port, or an IPv6 address, is a quoted-string (`for="[2001:db8::17]:4711"`,
`for="192.0.2.43:47011"`), never a bare value.

## Automatic answers (`spawn-resolve`)

A dialog an engine shows can be answered without a person by
[`crates/spawn-cli/src/resolve.rs`](../crates/spawn-cli/src/resolve.rs), a
step of `spawn loop` (Herdr PR 3, design section 6.3). Every answer is an
ordinary `key` command of the principal `spawn-resolve`, pressed by the
Bridge as a person's is. For each answer the record shows `command.accepted`
(principal `spawn-resolve`, idempotency key
`resolve:<execution>:<dialog id>:1:1`, the dialog's approvals id), then
`command.step pressing`, `pressed`, `command.finished`, then the next
`screen.observed`.

The Bridge records `screen.observed permission` on its own pass, normally
before the answer. The resolver does not wait for that record: it reads the
pane twice itself.

The Bridge's own answer to an engine's startup trust dialog takes the same
path, keyed `resolve:<execution>:trust:1:<k>`. Its keys are recorded
`pressing` and `pressed` while the start waits, finished once the start is
done, and never pressed twice.

- **Switch:** `SPAWN_AUTO_APPROVE = off | startup | all`, default `startup`.
  - `all`: the resolver reads panes and submits.
  - `startup`: only the Bridge's startup trust answer, as before.
  - `off`: no automatic answer at all, the startup trust dialog included. A
    start that shows it waits, until its readiness limit, for someone to
    answer it in the engine's terminal itself (a key sent through Spawn
    queues behind the start); if nobody does, the start fails naming the
    dialog and the switch.

  An unknown value is warned about and read as `startup`.
- **Table** (`spawn_core::driver::table_answer`): only answers someone has
  seen work, each one key. Today that is one row: agy's `trust_prompt` for
  the execution's own workspace, cursor on trust → Enter (probed).
  Everything else escalates, and nothing is pressed for it until a later
  change adds the captured screen as a test:
  - Claude Code's numbered permission, whose only screens are hand-written
    approvals fixtures;
  - Claude Code's trust dialog, which the Bridge answers at startup;
  - agy's permission and question prompts, Claude Code's question forms,
    Codex, OpenCode, and any dialog no row covers.
- **Hard blocks** (`spawn_core::driver::hard_block`): a login required or
  expired, a quota or rate limit, an update the engine needs, or exit-only
  choices. Each is escalated at once and never pressed. Their texts come from
  the engines' strings and docs; none is captured yet.
- **Guards:** every one must hold before a key is submitted.
  - Two pane reads in a row show the same dialog id.
  - On Herdr, for an engine other than Claude Code, the agent reads
    `blocked` by a named rule, with the blocker visible.
  - The driver's own reading of both panes shows the dialog: `Permission`,
    or, for `trust_prompt`, its startup trust dialog.
  - The row's own guard holds.
  - No command of the session is unfinished: a person's answer in flight
    holds the resolver off.
  - The breaker is closed.
- **The Bridge checks again before it presses** a key of `spawn-resolve`:
  - the driver still reads the dialog on the pane;
  - no other command of the session was recorded `pressed` or `typed` since
    this key was accepted.

  Otherwise the command ends `Failed` ("the dialog this answer was for is
  gone: nothing pressed"), with no `pressing` step.
- **Breaker:** folded from the log, so a restart keeps it. The counts come
  from the commands of `spawn-resolve`; the per-dialog count comes from
  `submit`'s idempotency.
  - A dialog gets at most one automatic answer per execution. If it still
    shows 5 s after its answer, it is escalated once and never pressed
    again.
  - An execution with 5 answers within 10 minutes gets no more.
  - The host gets no more after 20 answers across the fleet within a minute.

  Open means no more keys there and one line in the loop's log. The item
  stays in `/api/approvals` for a person.
- **`auto` on an approvals item:** `state` is the switch (`off`, `startup`,
  `all`). `answered` is the resolver's answers in the session within 10
  minutes. `breaker` is `open` or `closed`, or `off` unless the switch is
  `all`.

## Operator task review and merge CLI (PR #172)

Three operator-facing subcommands under `spawn task` in
[`crates/spawn-cli/src/missions.rs`](../crates/spawn-cli/src/missions.rs) inspect
and land worker-authored commits preserved in the mission's bare repository,
while keeping all existing `spawn task` verbs (`assign`, `accept`, `reject`,
`cancel`, `release`, `restart`, `reassign`, `steal`, `stages`) backwards
compatible and never printing credentials:

- **`spawn task commits <id> [--json]`:** resolves the task's preserved ref in
  precedence order — `refs/spawn/tasks/<id>/head` (`spawn_host::git::task_head_ref`),
  `refs/spawn/workers/<agent>/head` (`spawn_host::git::worker_head_ref`), then
  `refs/heads/spawn/<agent>` — and lists `refs/heads/main..<resolved_ref>`,
  tagging each entry as either `author` or synthetic `checkpoint` (`spawn
  checkpoint`). Prints a compact table by default; with `--json` outputs a
  `schema_version: 1` payload containing `task_id`, `mission_id`, `agent_id`,
  `resolved_ref`, `base_ref`, `base_sha`, `head_sha`, `commit_count`,
  `author_commit_count`, `checkpoint_commit_count`, and `commits`. Returns an
  actionable error when the task, mission repository, `refs/heads/main`, or
  preserved ref is missing.
- **`spawn task diff <id> [--stat]`:** resolves the task's preserved ref via the
  same lookup order and runs `git diff main...<resolved_ref>` (or `--stat`)
  inside the mission bare repository through `controller_git()`
  (`spawn_host::git_command`).
- **`spawn task land <id> [--ff-only | --squash] [--dry-run] [--json]`:**
  safely lands clean task work onto `refs/heads/main` in the mission's local
  bare repository:
  - Defaults to `--ff-only`; passing `--ff-only` and `--squash` together is
    refused.
  - `--dry-run` validates ref existence, fast-forward ancestry (`--ff-only`) or
    conflict-free mergeability (`--squash`), and prints the `schema_version: 1`
    report (`task_id`, `mission_id`, `resolved_ref`, `base_ref`, `base_sha`,
    `head_sha`, `new_main_sha`, `mode`, `dry_run`, `landed`, `can_land`, and
    commit counts) without mutating `refs/heads/main`.
  - Non-dry-run `--ff-only` verifies `refs/heads/main` is an ancestor of
    `<resolved_ref>` and atomically advances `refs/heads/main` via
    `git update-ref refs/heads/main <head_sha> <base_sha>`.
  - Non-dry-run `--squash` stages the merge against `refs/heads/main` in an
    isolated temporary worktree backed by `objects/info/alternates`, refuses
    conflicts without mutating the bare repo, builds a single-parent squash commit
    whose message omits synthetic `spawn checkpoint` subjects (carrying
    `Spawn-Task` and `Spawn-Head` trailers), fetches it, and atomically updates
    `refs/heads/main`.
  - A D6-ledger target (a D6 mission, or a source whose task refs live in the
    ledger) stays gate-only: before either mode lands anything, one check asks
    `spawn_task_landing_bound`, and without an accepted gate verdict bound to
    the project the land is refused once, for both modes, naming the two ways
    forward as copy-pasteable commands: `spawn mission configure --id <mission>
    --gate <scenarios dir>` (the integrator then judges and lands the task) and,
    when the mission has a source, `spawn mission push --source <source>
    --commit <head_sha> --wait 60` (the owner lands the reviewed head; the commit
    must be in the source or the checkout it runs from). A task's `head_sha` is
    not always on the source's `spawn/<agent>`: a D6 task's
    `refs/spawn/tasks/<id>/head` may exist only in the ledger.

## External `refs/heads/main` advancement detection (PR #171)

Local directory mission sources are polled for out-of-band pushes to
`refs/heads/main` by `digest::sync_external_main` (invoked in
[`dispatch::step`](../crates/spawn-cli/src/dispatch.rs) and
[`Integrator::pass_on`](../crates/spawn-cli/src/integrate.rs)), and surfaced via
supervisor digests and `/api/alerts` notices (`notice: true`):

- **Poll cadence (`SPAWN_EXTERNAL_MAIN_POLL_SECS`):** positive whole seconds
  `1..=3600`, default `15` (unset, `0`, invalid, or out-of-range values fall
  back to `15` s), or `off` (`disabled` / `none`, case-insensitive) to disable
  the `spawn loop` `loop-main-poll` pass on mirrored `ControlPlaneOnly` hosts
  where an authoritative integrator host already tracks `refs/heads/main`.
  Bounds `digest::external_main_poll_ms()` wakeups in `spawn loop` when enabled.
- **Notice kinds recorded in `spawn_alerts`:**
  - `source_main_synced`: durable non-escalating baseline / checkpoint recorded
    on initial observation and after `spawn integrate` landings or Step 0 owner
    pushes.
  - `source_main_advanced`: durable notice recorded when `refs/heads/main` moves
    outside Spawn's own landing path (with idempotency key
    `source_main_advanced:{source_hash:016x}:{anchor_event}:{range_hash:016x}`),
    carrying `from`, `to`, `update_kind` (`fast_forward`, `non_fast_forward`, or
    `rewound`), `old_reachable`, `ahead`, `behind`, up to 5 commit `subjects` (120
    chars each), and affected `missions`.
- **Own-landing exclusions & digest delivery:** ignores `task.landed`,
  accepted gated `source.moved`, Step 0 `source.moved` requests, pending
  `owner_requests`, and in-flight `accepted`/`landing` candidate heads. Active
  `source_main_advanced` notices feed `Why::MainAdvanced` in supervisor digests,
  deduplicated per notice via `missions main-advanced-<id>` tags.

## Home (`GET /api/home`)

Home's one read model ([`serve/home.rs`](../crates/spawn-cli/src/serve/home.rs)):
every count Home shows is worked out here, once, from the reads
`/api/fleet`, `/api/nodes`, `/api/attention`, `/api/missions?summary=1`,
`/api/alerts?active=1` and `/api/approvals` make, so the page only draws
it. States are closed sums (`kind` tags), facts are products; one answer is
kept 2 s and shared by every reader. A read that fails leaves its part
empty and is named in `freshness.incomplete`; it never fails the answer.

```text
{
  "generated_at_ms": 1793957840898,
  "freshness": {"generated_at_ms", "stale_after_ms": 180000, "frozen_after_ms": 600000,
                "incomplete": [{"source": "nodes"|"attention"|"missions"|"alerts"|"approvals", "error"}]},
  "system_status": {
    "tone": "healthy" | "recovering" | "attention" | "degraded", // worst reason's; recovering when only ops_handling is non-empty; healthy with none
    "reasons": [                                        // worst first
        {"kind": "outage_alert", "alerts": [{"key", "kind", "subject"}]}        // degraded
      | {"kind": "node_offline", "nodes": ["n252"]}                             // degraded
      | {"kind": "mission_halted", "missions": [{"id", "name"}]}                // degraded
      | {"kind": "supervisor_down", "cause": "unreachable"|"no_session"|"ended"} // degraded
      | {"kind": "disk_full", "label", "free_bytes", "floor_bytes"}             // degraded
      | {"kind": "ops_alert", "alerts": [{"key", "kind", "subject"}]}           // attention
      | {"kind": "resident_missing", "residents": ["Supply PA"]}                // attention
      | {"kind": "node_degraded", "nodes": [...]}                               // attention
      | {"kind": "agents_unreachable", "count"}                                 // attention
      | {"kind": "human_action_needed", "count"}                                // attention
      | {"kind": "low_memory", "available_bytes", "warn_bytes"}                 // attention
      | {"kind": "low_disk", "label", "free_bytes", "warn_bytes"}               // attention
      | {"kind": "freshness_stale", "sources": ["approvals"]}                   // attention
    ],
    "ops_handling": [{"key", "kind", "subject", "text", "handler": "supervisor" | "ops_resident", "fired_at_ms"}],
    "host_resources": {"memory": null | {"available_bytes", "total_bytes", "low"},
                       "disk": null | {"label", "available_bytes", "total_bytes", "low"}}
  },
  "cluster": {
    "topology": {"kind": "single_host"}                 // no worker node enrolled
              | {"kind": "cluster", "control_plane_online", "workers_online",
                 "workers_degraded", "workers_offline", "total_nodes"}
              | {"kind": "unknown"},                    // the node list could not be read
    "nodes": [{"name": "control-plane", "kind": "control_plane" | "worker",
               "state": "live" | "degraded" | "lost", "last_seen_ms",
               "always_on": true | false,              // false: intermittent (issue #622)
               "slots": {"agent_used", "agent_total", "gate_used", "gate_total"}}] // optional, omitted when zero/unavailable
  },
  "supervisor": {
    "state": {"kind": "active", "session_id", "agent_id", "host", "last_seen_ms", "since_ms", "task_label", "summary"}
           | {"kind": "idle", "session_id", "agent_id", "host", "last_seen_ms", "since_ms", "summary"}
           | {"kind": "needs_human", ..., "reason_code": "permission"|"question"|"end_stalled", "question": its own words or null, "summary"}
           | {"kind": "unreachable", "session_id", "agent_id", "host", "last_seen_ms", "reason": "not_watched"}
           | {"kind": "not_started", "reason": {"kind": "not_configured"} | {"kind": "no_session"}
                                             | {"kind": "ended", "how", "at_ms"}},
    "latest_notes": [{"text", "at_ms", "standing": "current"|"earlier"|"settled", "tasks": [{"id", "state"}]}],
    "all_notes": [...], "all_notes_count": 3
  },
  "always_on": {"running", "expected", "restarts_24h",
                "missing": [{"id", "role": "supervisor"|"resident", "name",
                             "reason": "no_session"|"ended"|"unreachable"}],
                "residents": [{"name", "remote": true|false,
                               "state": {"kind": "idle"}
                                      | {"kind": "working", "task"}
                                      | {"kind": "waiting", "children": [...]}
                                      | {"kind": "down", "reason": "no_session"|"ended"|"unreachable"}}]},
  "agents": {"running", "idle", "waiting_human", "unreachable", "total",
             "items": [{"session_id", "agent_id", "role": {"kind": "supervisor"|"worker"} | {"kind": "resident", "name"},
                        "bucket": "running"|"waiting_human"|"idle"|"unreachable", "since_ms", "label",
                        "task": null | {"mission_id", "mission_name", "task_id", "title", "state_label"},
                        "doing": {"kind": "tool", "tool", "summary"} | {"kind": "job", "job_kind"}
                               | {"kind": "task_step", "state_label"} | {"kind": "status"}}]},
  "missions": {"active", "halted", "paused", "idle", "completed", "total",
               "tasks": {"total", "completed", "in_flight", "blocked", "landed_today", "completion_pct"},
               "items": [{"id", "name", "total_tasks", "completed_tasks", "in_flight_tasks", "blocked_tasks",
                          "completion_pct", "landed_today", "last_rejection",
                          "in_flight": [{"task_id", "title", "state_label", "since_ms", "conflicts", "earlier_conflicts"}],
                          "status": {"kind": "halted", "reason", "at_ms", "halt_event", "gone"}
                                  | {"kind": "active"} | {"kind": "paused", "reason"} | {"kind": "idle"}}]},
  "action_required": {"act_count", "know_count",
    "items": [{"key", "tone": "act" | "know", "since_ms", "session_id", "agent_id",
               "subject": {"kind": "supervisor_question" | "escalation" | "mission_halted" | "source_held"
                                 | "alert" | "task_stall" | "task_recovery" | "prompt" | "agent_waiting", ...},
               "capability": {"kind": "choices", "approval_id", "session_id", "options": [{"id", "label", "action", "keys", "danger"}]}
                           | {"kind": "inline_text", "session_id", "command"}
                           | {"kind": "resume_mission", "mission", "halt"}
                           | {"kind": "read_only", "command"}
                           | {"kind": "info_only"},
               "attention": {"kind": "active"} | {"kind": "snoozed", "wake_at_ms"}
                          | {"kind": "settled", "settled_at_ms"}}]},
  "upgrade": {                                          // #623: versionSkew + the last self-upgrade
    "server_build_sha": null | "0123456789ab",          // this process's SPAWN_BUILD_SHA (thinkseek/spawn)
    "nodes": [{                                         // enrolled workers that report a build, by name (thinkseek/spawn-node)
      "name": "worker-1",
      "build_sha": "6b698b0be839",
      "node_version": "0.1.21",                         // optional, omitted when unknown
      "rollout": {"state": "current" | "upgrading" | "rolled_back" | "behind", "tag": "v0.1.21" | null} // optional, omitted when none
    }],
    "last": null                                        // no upgrade-state.json, no update_id, or superseded
          | {"kind": "pending" | "trial_prepared", "update_id", "from_version", "to_version"}
          | {"kind": "committed", "update_id", "version", "at_ms"}
          | {"kind": "rolled_back", "update_id", "restored_version", "failed_version", "reason", "at_ms"}
          | {"kind": "rollback_failed", "update_id", "failed_version", "reason", "at_ms"}
  }
}
```

`upgrade.last` is `spawn ops upgrade`'s `upgrade-state.json` (in
`SPAWN_RSI_DIR`, else `SPAWN_LIVE`, else `~/.local/share/spawn-rsi`) read
by its `update_id`; the watchdog's rollback keeps the update_id it undoes.
The page compares `server_build_sha` against its own browser bundle
(`thinkseek/spawn`), while worker nodes (`thinkseek/spawn-node`) are checked
via their `rollout` verdict (when a `spawn_node_release` is active) or
fleet-wide build divergence (`web/src/versionSkew.ts`) and tells a skew, a
commit or a rollback once per event ([ops](ops.md)).

Invariants the server keeps: `agents.running + idle + waiting_human +
unreachable == total` (every agent that has not ended, in the one bucket
its `status` says); `always_on.running + missing.length == expected` (the
supervisor when this host runs one, and every approved resident, or one not
retired that has a session; a resident placed remotely via `objectives.placement`
= `remote` is never marked `resident_missing` for want of a local terminal, and
`home_mission_facts` reports whole-board `open_tasks` and `remote_residents`
so healthy-idle checks never mistake a lost node for an outage when no task is
open and a live worker exists); `missions.active + halted + paused + idle +
completed == total`; `cluster.topology` is `single_host` only when neither
the P1 joins nor the `spawn-node` v1 enrolments name a node (a revoked v1
node is none); `action_required.act_count` counts the active items whose
`tone` is `act` (`know_count` the active `know` ones), and is the sidebar's
badge. Each item's `attention` is its bucket by the owner's triage
(`POST /api/attention/triage`, #620), the server's verdict on its own clock:
`active` unless settled or snoozed, and an item whose `since_ms` is newer
than its triage (a new approval, failure or message) or whose snooze has
passed is `active` again. Each fact is one reason: a lost node is
`node_offline` (never also an `outage_alert`), a down supervisor is
`supervisor_down` (never also `resident_missing`), an unreachable always-on
agent is its own reason (never `agents_unreachable`).

Intermittent nodes (issue #622): a node that sleeps (a laptop, a
workstation) says so with `always_on: false` (a `spawn-node` v1 node by the
spec label `availability:intermittent`, a P1 node by `"always_on": false` in
its join record; every other node, older ones included, is `always_on:
true`). A lost intermittent worker is never `node_offline` while at least
one always-on worker is live, work open or not: `system_status` stays
`healthy` on its account, and its own entry in `cluster.nodes` still says
`lost`. With no always-on worker live it is named like any other, so a
cluster whose always-on workers are all lost is `degraded` as before. The
class changes no scheduling.

**Inbox 决策门槛**。服务端由 `capability` 决定 `tone`。只有以下三类进入 `act`。

- `choices` 至少有两个选项，终端提示不足两项时降为 `inline_text`。审批带上原提示和选项 ID，危险选项需要确认。
- `inline_text` 指向可回复的实时会话：主控提问、等待输入的 Agent，以及主控针对仍开放的告警显式升级的决策请求（`For the owner: [ops:<fired_event_id>] <decision>`，绑定当前活跃主控执行与对应告警触发事件，不因普通告警 `subject` 碰巧匹配在线会话而误报进待办）。若关联任务为 `delivered`，还可重启任务。
- `resume_mission` 只针对 `open` 或 `active` 且有阻断事件、没有 `paused.event_id` 的项目。可以恢复、以 `Paused from Inbox` 暂停，或通过 `/api/master/message` 的 `auto` 模式携项目上下文交主控排查。暂停和恢复会移除该待办，交主控排查保留阻断状态。项目、审批和告警按项目去重。

`read_only` 和 `info_only` 均进入 `know`，包括源码锁、缺少事件的阻断、主控内部通知和只读恢复建议。
远端作业进入死信、租约或宽限期到期、排队超时且尚无恢复记录时，`task_stall` 提供可复制的重启命令。
待处理和仅知悉均可延后 1 小时，仅知悉可用 `settle` 确认，5 秒内可撤回。

**系统健康**。重大故障与安全边界（`deploy_failed`、`integrator_down`、`judge_down`、`postgres_crash`、`rewrite_refused`）始终归入 `outage_alert`（`degraded`）。
普通运维告警在自动化链路健康（`session_supervisor` 在线、无 `judge_down`、未超 4 小时兜底窗口且未触达连错上限、未被主控显式升级给 Owner）时自动分流至主控或运维常驻自愈与复验，记入 `system_status.ops_handling`（可按需展开与查 `/api/alerts` 历史），不进待办、不增角标、不弹桌面通知，且当仅存在 `ops_handling` 时 `system_status.tone` 为 `recovering`（从不把开放故障报绿）。
需要 Owner 凭据/预算边界（`credential_health`、`model_auth`、`cost_budget`）、未知告警类型，或自动化失效/超时/超限的开放运维告警归入 `ops_alert`（`attention`），按类型链接至对应诊断页；主控内部运维摘要不泄漏到待办队列。

## An agent's status (`GET /api/fleet` `agents[].status`)

Each agent of `/api/fleet` carries one closed `status`, the first thing a
page says about it, derived on the server
([`serve/agent_status.rs`](../crates/spawn-cli/src/serve/agent_status.rs))
from the agent's records and from whether a Bridge watches it now:

| `kind` | When | More |
| --- | --- | --- |
| `working` | a turn runs, a tool call is open, or a background job it started runs | `since_ms` |
| `idle` | its turn ended and nothing is pending | `since_ms`: the turn's end |
| `needs_owner` | by a fact of its records: a permission dialog the Observer saw on this turn, a `HUMAN:` question in the reply its turn ended on, an open question tool (`AskUserQuestion`), or an end that keeps failing (`execution.end_stalled`) | `since_ms`, `ask`: `{"what": "permission"}`, `{"what": "question", "text"}` (`text` null for the tool), `{"what": "end_stalled"}` |
| `ended` | its latest execution ended, or it never had one | `at_ms`, `end`: `{"how": "exited", "code"}`, `{"how": "killed", "signal"}`, `{"how": "stopped"}`, `{"how": "lost", "evidence"}`, `{"how": "never_started"}` |
| `unreachable` | recorded running, but no Bridge watches it: nothing can tell whether its engine runs, and nothing typed reaches it | `since_ms`: the last record heard from it |

Only `needs_owner` means "waiting for you". The judge's `state` and
`judgement` stay on the row as its opinion; a page never shows them as the
agent's status.

`watched` is whether a Bridge watches the agent: a Bridge registered for
the shard the session is in (`spawn_bridge_shards`) holds its session lock
(namespace 1399957338, its registered key) in this database, and recorded
a finished pass over its engines within the last 2 minutes
(`checked_ms`, recorded on its first pass after it takes its name and then
every 30 s). Taking the name clears that record, so a restarted Bridge
watches nothing until its first pass has ended the engines that died while
none watched: a dead engine reads `unreachable`, then `ended`, never
running. It is the factory host's own record in this database, so a
control plane with no terminals of its own (GCP) reads it; a running record
a Bridge watches is a running engine as of that Bridge's last pass.

The row's other facts for it: `ended` (`{"cause", "exit_code", "signal",
"evidence"}` of the latest execution's end, null while it runs),
`end_stalled_at_ms`, `delivered_task` (`{id, may_reassign}`: the task a
restart or reassign would move, and whether the store lets it be
reassigned, by the reassign's own rule `spawn_task_may_reassign`, false
for a gated mission closed `done`; null when none) and `activity.turn_seq`,
`activity.current_tool_at_ms`. An agent card offers restart and reassign only with
a `delivered_task` and a status other than `unreachable`, reassign only
when `may_reassign`, and otherwise says why in plain words.

## Fleet storage breakdown & shared build caches (`GET /api/fleet` `health.storage`, PR #180 / PR #184)

`GET /api/fleet` includes `health.storage` computed incrementally inside the
600 s `READ_EVERY_MS` cache window ([`crates/spawn-cli/src/storage.rs`](../crates/spawn-cli/src/storage.rs),
[`crates/spawn-cli/src/serve/storage.rs`](../crates/spawn-cli/src/serve/storage.rs); see also
[storage.md](./storage.md)):

- **`workspaces` (`{path, bytes}` or `null`):** Regular-file apparent bytes
  under `SPAWN_WORKSPACE_ROOT`, excluding `.transcripts`,
  `.transcripts-progress`, the opt-in shared build cache directory `.caches`,
  `.spawn-workspace-backend`, and `test-schemas-seen.json` (plus `.partial`).
- **`workspace_breakdown` (or `null` when no workspace root is configured):**
  Read-only, symlink-safe per-workspace classification across all non-`.`
  directories under the workspace root, bounded globally by
  `WORKSPACE_BREAKDOWN_MAX_ENTRIES = 200_000` directory entries:
  - Shape:
    `{workspace_count, total_bytes, repo_bytes, git_bytes, build_cache_bytes, files, truncated, workspaces}`
    where each entry in `workspaces` has
    `{name, total_bytes, repo_bytes, git_bytes, build_cache_bytes, files, truncated}`.
  - Classification rules: `.git` directories and regular files (such as
    worktree `.git` pointer files) map to `git_bytes`; directories named
    `target`, `.zig-cache`, `zig-out`, `node_modules`, `.venv`, `__pycache__`,
    `.pytest_cache`, `.mypy_cache`, `.ruff_cache`, `.cache`, `dist`, or `build`,
    or containing a regular `CACHEDIR.TAG` file matching the standard
    `Signature: 8a477f597d28d172789f06886806bc55` header (opened
    `O_NOFOLLOW | O_NONBLOCK`, never following symlinks or FIFOs), map to
    `build_cache_bytes`; remaining regular files map to `repo_bytes`.
  - Ordering and cap: `workspaces` is sorted by `total_bytes` descending (ties
    broken ascending by `name`) and truncated to top `32`
    (`WORKSPACE_BREAKDOWN_TOP_LIMIT`), while top-level totals still cover all
    `workspace_count` workspaces (setting `truncated: true` if the global entry
    bound was hit).
- **`shared_build_cache` (or `null`):** Reports `{path, bytes, files, enabled}`
  when shared host build caches are configured (`enabled: true`), or when a
  real non-symlink `<workspace_root>/.caches` directory remains on disk
  (`enabled: false`). Apparent regular-file sizes are summed without following
  symlinks.

## Operator CLI, preflight diagnostics & terminal backend

- **`spawn status [--json] [--all]`** (PR #167; `--all` added in PR #449): Single-command overview of active fleet sessions, open tasks, and uncleared alerts. Prints a human-readable table by default, or `{schema_version: 1, generated_at_ms, summary: {sessions_total, sessions_live, sessions_attention, open_tasks, open_alerts}, sessions, tasks, alerts}` with `--json`. The default projection lists live sessions only and every session row carries its true `live` boolean (`true` for a session whose latest execution has not ended). `--all` additionally lists ended sessions with `"live": false` (their `state` is the latest judged semantic state, e.g. `COMPLETED`); `summary.sessions_live` and `summary.sessions_attention` still count live sessions only, while `summary.sessions_total` counts every session.
- **`spawn scorecard delivery [--mission N] [--since <time>] [--until <time>] [--json] [--tasks]`**: Read-only delivery outcome report over PostgreSQL (no `--root` / transcript archive required; default `--since 7d`). Reports fleet, per-task-type (`gated_objective`, `gated_adhoc`, `review_objective`, `review_adhoc`), and per-mission success rate, P50/P95 creation-to-acceptance latency, failure reasons, coverage rate (`>= 95%` target with itemized gaps), the 6 orthogonal axes (wall clock, compute/queue, cost, event responsibility domains, three-state actors, activity window) with the `wall_gap` and `unclassified` conservation checks, and `intent_drift` evaluated against the embedded `spec/intent/delivery-conservation.intent` conservation witnesses. Pass `--tasks` to print/emit per-task audit records. Exact CLI twin of `GET /api/scorecard/delivery`.
- **`spawn trace --task <id> [--json]`**: Read-only per-task causal aggregation over `spawn_events`, `spawn_remote_jobs`, `spawn_cost_messages`, and the task-stage projection, executed through the configured reader role. `--json` emits one `{schema_version, task, jobs, sessions, stages, recovery, cost, time, missing}` document; the default prints a compact table with every job, session, retry/failover/wake edge and gate/review rework edge. `time` reports `model_ms` (agent job lease-to-finish), `gate_ms` (gate job lease-to-finish), and `queue_ms` (enqueue-to-lease). Cost preserves `"usd": null` when no priced row exists and separately reports `unpriced_tokens`/`unpriced_messages`; the human table prints `unpriced (N tokens)` rather than `$0.00`. `missing` counts absent lease/finish timestamps, agent jobs with no usage/event evidence, cost rows linked only through `execution_id`, and recovery metadata that could not be decoded.
- **`spawn trace --summary [--since <90s|30m|2h|1d|ms>] [--json]`**: Read-only cancellation/failure attribution over `mission_tasks` and `spawn_events` in one repeatable-read transaction (default window: the last 24h). It selects gate rejection/conflict/incompatible, gate abort/host-fault/no-room/stale, task abort/cancel/over-budget records and cancelled task rows, then uses the latest matching event per task. `buckets` contains `gate_rejected`, `host_fault`, `timeout`, `superseded`, `manual_cancel`, and `unknown`; `unknown` is retained for budget yields and other causes outside that taxonomy instead of being guessed. JSON reports `window`, `basis`, `totals`, `buckets`, `missing`, and per-task evidence. `missing` separately counts events without a parsable task id, events whose mission task is absent, cancelled tasks with no in-window event, tasks without verdict/reason/actor detail, and unclassified tasks. `--task` and `--summary` are mutually exclusive.
- **`spawn dataset export --out <dir> [--since-ms N] [--until-ms N] [--limit N] [--max-steps N] [--max-text CHARS] [--include-open]`** (read-only owner export for ledger item #11): Connects with the normal database URL (run it with the `spawn_reader_<db>` login and `default_transaction_read_only=on` in production) and writes `<dir>/swe-trajectories.jsonl` (one JSON record per finished task: `landed`/`accepted`/`cancelled`; `--include-open` adds in-flight tasks) plus `<dir>/swe-summary.json`. Each record carries the goal/report, ordered projected steps (`command.*`, `tool.*`, `turn.stopped`, `execution.*`, `artifact.committed`, `model.usage`), commit/file lists (line-level diff stats are not persisted and are emitted as `diff_stats: null`), gate verdicts/reviews, rework lineage edges and counters, final outcome/timestamps, per-task tokens and honest cost (`cost.usd_total` is `null` when any message is unpriced; tokens still count; never a `0.00`), served models and attached `spawn_remote_jobs`. All string values pass one shared pattern redactor (`secrets`, `emails`, `network_hosts`, `home_paths`, `repo_urls`, `host_paths`); host-ish JSON keys are masked. Records are ordered by task id and steps by event id; the output directory is created `0700` and files `0600`. The command issues `SELECT` only and never migrates. Missing data is reported as per-record `missing[]` flags and summary counts (including `tasks_excluded_open`, `tasks_without_*`, `remote_jobs_in_ledger` and redaction totals).
- **`spawn say <agent> <message> [--session <sid>] [--key <idempotency-key>] [--principal <name>] [--json]`** (PR #167): Shorthand for `{"type":"input","text":"<message>"}` to `<agent>` (default `--principal`: `human`). Omitting `--session` auto-resolves the agent's single live session (refuses if 0 or >1 live sessions exist); omitting `--key` auto-generates `say-<ms>-<pid>-<seq>-<hex>`. With `--json`, prints `{schema_version: 1, command_id, agent_id, session_id, idempotency_key, principal, action: "input"}`.
- **`spawn submit` smart defaults** (PR #167): `spawn submit --agent <agent id> [--session <session id>] [--key <idempotency key>] --action <command action JSON> [--principal <name>]` makes `--session` and `--key` optional (auto-resolving a single live session and auto-generating a unique key while keeping default principal `spawn` and full compatibility with explicit callers).
- **`spawn mission episodes [--mission N] [--strict] [--verify-parity] [--json]`**: Replays `session_control` into typed `TaskEpisode`s and optionally verifies 100% parity against `mission_tasks` SQL projections (`--verify-parity` exits `0` on match, `1` on drift).
- **`spawn doctor [--config <path>] [--root <dir>] [--json]` & startup model preflight** (PR #165): `doctor` reports `model_endpoints` (`preflight_mode`, `model_relay` and `judge` health probes with `status`, `target`, `latency_ms`, `detail`, `remediation`, and `model_slots: {default, cheap, small}`). Startup preflight honors `SPAWN_MODEL_PREFLIGHT=warn|strict|off` (default `warn`; `strict` aborts startup when configured endpoints fail preflight; `off` skips probes) and `SPAWN_CHEAP_FALLBACK` (enabled by default in `warn` mode: unreachable `SPAWN_MODEL_RELAY` is cleared at startup so sessions fall back to direct/default; set `SPAWN_CHEAP_FALLBACK=off` — or `0`/`false`/`no`/`keep-relay` — to retain the relay).
- **Opt-in shared host build caches & `spawn doctor` diagnostics** (PR #180): Default-off opt-in cache sharing via `SPAWN_SHARED_BUILD_CACHES` (`1|true|yes|on` enables `<workspace_root>/.caches`; `0|false|no|off` or unset disables; invalid values fail closed) and `SPAWN_SHARED_BUILD_CACHE_DIR=<abs-dir>` (explicit validated absolute path rejecting relative paths, `..`, control characters, bare system dirs, sensitive subtrees such as `/run/keep*` and `/var/run/keep*`, `$HOME` directly, and symlinks resolving into forbidden paths). Materializes eight zero-secret toolchain variables (`ZIG_GLOBAL_CACHE_DIR`, `CCACHE_DIR`, `UV_CACHE_DIR`, `SCCACHE_DIR`, `PIP_CACHE_DIR`, `NPM_CONFIG_CACHE`, `GOMODCACHE`, `GOCACHE`) while preserving non-empty caller overrides, binds a deduplicated writable `ExtraMount` into sandboxed engines (`BwrapView` / `ContainerView`), and adds the active root to [`host.storage_bytes`](../crates/spawn-cli/src/storage_bytes.rs) `build_cache` canonical extent accounting. [`spawn doctor --json`](../crates/spawn-cli/src/config_file.rs) performs a strictly read-only check (never creating directories and redacting secrets in validation errors) and reports `shared_build_caches: {enabled, status ("disabled"|"ok"|"not_writable"|"not_a_directory"|"invalid"), path, exists, writable, managed_env_vars, error}`.
- **Single Herdr terminal backend** (PR #150, converged in AR-4B2, independent unit `#556`): `SPAWN_TERMINAL_BACKEND` supports `herdr` only (embedded `herdr-core` via sibling `spawn-hc`, `SPAWN_HERDR_SHARDS=1..=64`, run in its own `deploy/systemd/spawn-hc.service` user unit). Legacy external `herdr` (`SPAWN_HERDR_MODE=legacy`) and `tmux` (`SPAWN_TERMINAL_BACKEND=tmux` / `[terminal].backend = "tmux"`) are refused fail-closed.
- **`spawn project up --source <dir> [--gate <dir>] [--placement local|remote] [--root <dir>]`** (PR #494): Idempotently creates one approved resident and one gated objective mission per FeatureMap domain (reading mirror-backed backlogs at `docs/feature-map/backlog/<domain>`).
- **`spawn task assign ... --placement local|remote`**: where one ephemeral task runs, over its mission's `objectives.placement`; the owner or the supervisor's login may give it (the sandboxed supervisor gains no credential: the integrator dispatches with the owner's, and the CLI reads none of the integrator's settings such as `SPAWN_REMOTE_AGENT_AUTO_REDISPATCH`). Recorded on `task.assigned` as `placement` and folded into `mission_tasks.placement` (set once, carried by a reissue or reassign); the local dispatcher (`DELIVERY_TASKS`) and the integrator's first deliveries (`remote_placement_assigned_waiting`) both read `coalesce(k.placement, m.objectives ->> 'placement', 'local')`, and `spawn_task_delivery_submit` submits nothing locally for a task placed `remote`, so the two never race. Refused for a resident and, for `remote`, a mission without a source.
- **`spawn follow-up set|list|cancel`** (PR #418): Manages the dispatcher's Wake-on-Record one-shot scheduled reminders (`follow_up.*` control records).
- **`spawn remote-agent enqueue|status|recover`** (PR #400 / #408): Queues, inspects, and recovers remote `JobKind::Agent` runs on enrolled `spawn-node` v1 workers.
- **`spawn context show|export-chain|verify-chain|preflight|intent`** (PR #535): Inspects context records, exports/verifies causal acceptance chains, runs offline preflight checks, and checks/audits `.intent`/JSON intent specifications.
- **`spawn context intent check|adversarial-brief|witness-from-delivery`** (source [`coord_cli/intent_cmd.rs`](../crates/spawn-cli/src/coord_cli/intent_cmd.rs)):
  - `spawn context intent check [--require-leaf-oracles] [--json] <file|->`: parses a `.intent` DSL or JSON intent chain and verifies node clarity, monotone `must_not` inheritance, witness/oracle refinement, and cross-model tightness; prints `{"ok": true, "receipt": ...}` (exit `0`) or `{"ok": false, "violations": [...]}` (exit `1`).
  - `spawn context intent adversarial-brief (--node <id> <file|-> | --task <id>) [--json]`: isolates `<id>` (or the active held contract's `intent` for `--task <id>`) while stripping all parent, sibling, refinement-edge, and prior tightness-check text, emitting `{node, blind_round_trip_prompt, adversarial_spec_gaming_prompt, expected_tightness_receipt_schema}` for independent cross-model blind round-trip and adversarial spec-gaming audits.
  - `spawn context intent witness-from-delivery [--report <file|->] [--since <time>] [--until <time>] [--mission N] [--format dsl|json] [--json]`: reads `store.delivery_outcome_report(...)` (or offline `DeliveryOutcome` JSON via `--report <file|->` with zero PG connection) and translates delivery anomalies (`wall_gap_ms > 0`, non-empty `events.unclassified` in cohort or `activity_window`, `actors.ambiguous > 0`, and top-2 abnormal `failure_reasons`) into `Witness::Counterexample` conservation witnesses (`--format dsl` prints paste-ready `.intent` lines; `--format json` prints `{since_ms, until_ms, mission_id, witnesses}`).
- **`spawn context preflight --repo-root <dir> [--git-base <ref>] [--intent <file|->]`** (PR #3): The one-command sub-50 ms L1. With `--repo-root` and no `--touched` it auto-discovers changed/untracked paths via `git status --porcelain -z` plus `git diff --name-only -z <ref>...HEAD` (default base optional) and enforces `docs/feature-map/registry.json` coverage whenever that registry exists, even without `--contract`; `--git-base <ref>` and `--intent <file|->` also appear in the usage lockstep (`PREFLIGHT_USAGE` / `MORE_USAGE` / `CONTEXT_USAGE`). `--intent <file|->` verifies `.intent`/JSON specs with leaf oracle enforcement, and `--contract <file>` carrying `intent` runs `verify_intent_node` plus witness-oracle `acceptance` coverage checks (also enforced at write time in `spawn task contract`). Every response carries `stage_progress` (`{reached:{stage},failed_checks}`; `accepted` when clear, else `contract_hygiene` with the violation count) built from the closed `spawn_core::stage_progress::{GateStage,ProgressDelta,GateStageProgress,AbBenchVerdict}` ADT; explicit `--touched/--contract/--protected` behavior is unchanged.
- **`spawn node release <tag> [--dir <path>] [--build-sha <sha>]` / `off`** (PR #464): Stages signed node binaries and arms/disarms the fleet-wide one-at-a-time heartbeat auto-upgrade offer.
- **`spawn node toolchain set --manifest <path>` / `off` / `status [--json]`**: Arms/disarms the singleton `spawn_node_gate_toolchain` auto-push target from a manifest and inspects per-gate-node toolchain sync/probe state.
- **Cryptographic `single_truth` rollup & `.intent` refinement**: Multi-hop parent→child refinement is verified natively in `.intent` / `IntentChain` via `spawn context intent check` (replacing legacy task-level `spawn task split`). Signed chain evidence from `spawn context export-chain` / `verify-chain` feeds the closed five-variant `single_truth` ADT attached to every feature row of `GET /api/features` ([`feature_map/chain_proof.rs`](../crates/spawn-cli/src/serve/feature_map/chain_proof.rs)): an internally tagged enum (`"kind"`, `snake_case`, `deny_unknown_fields`) with exactly the variants `undefined` (the registry feature has no `verification` proposition), `unproven` (defined but without a cryptographic proof, or with unverified children/dependencies), `verified` (the candidate commit and all children/dependencies pass `verify_chain`), `live` (the verified commit matches the live deploy anchor), and `unverified_live_drift` (a legacy `live` claim with no chain proof); the mission `graph` also carries `single_truth_counts` over all five kinds and `single_truth_root_proof_hash`.

---

<a id="local-ipc-v1"></a>

## Local IPC Protocol Contract (`spawn-ipc-v1`, Option B2)

> **Status**: Frozen Wire Contract, Live Split Deployment (Master Issue [#113](https://github.com/thinkseek/spawn/issues/113) Decision D3, Option B2 — deployed via `spawn-core.service`, `spawn-node-edge.service`, `spawn-node-gw.service`, and `spawn-node-out.service`).
> **Golden Fixtures**: [`crates/spawn-core/testdata/spawn-ipc-v1/`](../crates/spawn-core/testdata/spawn-ipc-v1/). Every `/api/*` route's response schema and status semantics remain owned by the HTTP tables above and Rust `serve`.

### 1. Transport, Socket Lifecycle & Authentication

HTTP/1.1 over UNIX domain stream socket (`AF_UNIX`, `SOCK_STREAM`) at `$XDG_RUNTIME_DIR/spawn/core.sock` (dir `0700`; **never TCP**):

- **Atomic Bind (`serve/ipc/mod.rs::bind_uds`)**: acquire exclusive `.lock` `flock`, bind temp socket, chmod `0600`, publish via `link(2)` (`EEXIST` fails closed), unlink temp name.
- **Mutual UID Auth (No Bearer Token)**: Go dialer `Lstat`s `core.sock` (rejects symlink, non-socket, foreign UID, `mode & 0o077 != 0`); Rust checks `SO_PEERCRED` (`peer_uid == geteuid()`).
- **No `ActorContext`**: DB principal comes strictly from the static Route → PG Role matrix (§4 below).
- **Split Systemd Discipline**: `spawn-core.service` derives `spawn_reader`/`spawn_human`/`spawn_node_gateway` URLs and drops owner `SPAWN_DATABASE_URL`; `spawn-node-edge.service` and `spawn-node-gw.service` front HTTP/SSE/node gateway; `spawn-node-out.service` serves `POST /out/v1/jev/call` over `out.sock` (`0600`, `LoadCredential=typesafe.api-key`, validated by `spawn-jev::validate_out_sock`). Go units never load `spawn.env` or `*DATABASE_URL*` (`scripts/keep/credential-health.sh::go_unit_pg_isolation`).

### 2. Framing, Connection Pools & Hard Size Caps

| Rule | Value | Refusal Status |
| --- | --- | --- |
| Protocol | HTTP/1.1 over UDS | `400 bad_request` |
| Transfer encoding on requests | **Forbidden** (`Content-Length` mandatory on all non-empty bodies and all non-GET requests) | `411 length_required` |
| Max request body size | **`4 MiB` (`4_194_304` bytes)** (`MAX_IPC_BODY_BYTES`) | `413 payload_too_large` |
| Max NDJSON line size (`/ipc/v1/events`) | **`4 MiB` (`4_194_304` bytes)** (reuses `MAX_IPC_BODY_BYTES` in `serve/ipc/http.rs` & `serve/ipc/events.rs`; golden fixture key `max_ndjson_line_bytes: 4194304`) | Close stream with `resync` / `slow_consumer` |
| `Idempotency-Key` header | **Mandatory on every non-GET request** (`1..=256` bytes, no control characters; must equal JSON `key` when both are sent) | `400 bad_request` |
| Go UDS `IdleConnTimeout` | **`30s`** (strictly less than Rust server idle timeout **`60s`** to avoid half-closed keep-alive races) | — |
| Rust UDS stream write timeout | **`10s`** (`WRITE_TIMEOUT`) + bounded `SyncSender` channel | Drop slow consumer (`slow_consumer`) |

#### Admission Pool Sizes (`crates/spawn-cli/src/serve/ipc/mod.rs`)

| Pool | Default Slots | Used By |
| --- | --- | --- |
| `reads` | **`6`** | All 37 canonical `GET /api/*` routes, out-of-table `GET\|HEAD` read routes (`/api/features/truth`, `/api/episodes`, `/api/hardware`, `/api/scorecard/delivery`), `GET /api/agents/<addr>/queue`, and `GET /ipc/v1/hello` (`spawn_reader`) |
| `writes` | **`2`** | All 15 canonical `POST /api/*` routes plus agent queue mutations (`/api/agents/<addr>/queue*`) and `POST /api/agents/<addr>/events/sync` (`spawn_human` backs the 11 SQL writes + queue storage; PG role `none` backs the two feature-map routes, side-chat, and node guardian ensure bridge) |
| `node` | **`6`** | All 7 `POST /ipc/v1/node/*` routes (`spawn_node_gateway` for the 6 ledger bridges; `none` for `/ipc/v1/node/cas`) |
| `events` | **`2`** | `GET /ipc/v1/events` long-lived NDJSON upstream subscription (`spawn_reader`) |

`SPAWN_SERVE_{READS,WRITES,NODE,EVENTS}_POOL` override defaults (`>= 1`, fail closed). With `SPAWN_NODE_GATEWAY_DB_POOL` at its default `6`, the gateway's workers share that bounded pool and total PG connections stay `<= 22` ([ops.md](./ops.md)).

### 3. Canonical IPC Endpoints

- **`GET /ipc/v1/hello`**: `{"proto":"spawn-ipc-v1","build":"<ver|rev>","schema":1,"epoch":"<boot>","latest_id":12345}`.
- **`GET|POST /api/*`**: Exact byte passthrough via Go `httputil.ReverseProxy` over UDS (39 GET + 20 POST canonical patterns, 3 out-of-table `GET|HEAD` routes, 14 legacy aliases, and the `/api/agents*` / queue family with 16 KiB body cap and `ipc_agent_principal` RBAC).
- **`POST /ipc/v1/node/*`** (7 typed bridges requiring `Idempotency-Key` and `Content-Length <= 4 MiB`, with stricter `256 KiB` `Limit::AgentEvents` on `agent-events`; large artifacts stream directly from host CAS/results dirs without crossing `core.sock`):

| Endpoint | Request Body | Purpose / PG Procedure |
| --- | --- | --- |
| `/ipc/v1/node/key` | `{"node_id": "<64 hex>"}` | Cached/ledger node public-key lookup (`spawn_reader` / `spawn_node_gateway`) |
| `/ipc/v1/node/enroll` | `{"token_sha256_hex", "pubkey_b64", "boot_id", "spec_sha256", "spec"}` | `spawn_node_gw_enroll` |
| `/ipc/v1/node/beat` | `{"node_id", "boot_id", "seq", "beat"}` | `spawn_node_gw_beat` (heartbeat, lease fencing, up to 2 grants) |
| `/ipc/v1/node/spec` | `{"node_id", "boot_id", "spec_sha256", "spec"}` | `spawn_node_gw_spec` |
| `/ipc/v1/node/result` | `{"node_id", "job_id", "lease_epoch", "result"}` | `spawn_node_gw_result` |
| `/ipc/v1/node/agent-events` | `{"node_id", "boot_id", "terminal", "events"}` | `spawn_node_gw_agent_events` (`<node_name>/<terminal>` authoritative prefix) |
| `/ipc/v1/node/cas` | `{"action": "register" \| "pin" \| "stat", "digest": "sha256:<64 hex>", "namespace": "artifacts", ...}` | Host-side CAS metadata/pin registration under `spawn-cas` `pins/.lock` |

- **`GET /ipc/v1/events?after=<id>|tail=<n>`**: Long-lived NDJSON upstream stream (`<= 4 MiB`/line) feeding Go `front` edge SSE fan-out (`>= 4096`-entry ring buffer). Frames: `ready`, `event` (identical shape to `/api/events`), `resync` (`behind|cursor_ahead|stream_reset|slow_consumer`), and `hb` (every `5s`). Cursors carry `(id, recorded_at_ms)`; aborted PG txns skip `id` without triggering `resync`.

### 4. Static Route → PostgreSQL Role → Pool Matrix

Locked by `crates/spawn-cli/src/serve.rs::ipc_route_table_covers_every_canonical_route` and `crates/spawn-core/tests/spawn_ipc_v1.rs` against `crates/spawn-core/testdata/spawn-ipc-v1/routes.json`. Neither `owner` nor `spawn_supervisor` is ever valid in `routes.json`.

| Pool (`Slots`) | Method | Route Pattern(s) | PG Role | `Idempotency-Key` |
| --- | --- | --- | --- | --- |
| `reads` (`6`) | `GET` | `/ipc/v1/hello` | `spawn_reader` | Not required |
| `reads` (`6`) | `GET` | All 37 canonical `GET /api/*` routes (`ROUTES`, incl. `/api/home`, `/api/subscriptions`, `/api/automations`, `/api/deliverables`, `/api/deliverables/media/<sha256>`, `/api/tasks/<n>/checkpoints`) | `spawn_reader` | Not required |
| `reads` (`6`) | `GET` \| `HEAD` | `/api/features/truth`, `/api/episodes`, `/api/hardware`, `/api/scorecard/delivery` (out-of-table contract) | `spawn_reader` | Not required (`405 Allow: GET` otherwise) |
| handler path | `GET` \| `HEAD` | `/api/agents`, `/api/agents/<addr>/snapshot`, `/api/agents/<addr>/events` (`HerdrGlobalClient` / `gateway_bridge`; no PG-pool slot) | – (no PG login) | Not required |
| `events` (`2`) | `GET` | `/ipc/v1/events` | `spawn_reader` | Not required |
| `writes` (`2`) | `POST` | `/api/sessions/<id>/input`, `.../key`, `.../restart`, `.../reassign`, `/api/missions/<id>/{resume,pause}`, `/api/master/message`, `/api/approvals/<session_id>/act`, `/api/attention/triage`, `/api/alerts/resolve`, `/api/tasks/<n>/checkpoints/action`, `/api/automations/act`, `/api/push/settings`, `/api/push/subscriptions`, `/api/push/subscriptions/unregister` | `spawn_human` | **Mandatory** |
| `writes` (`2`) | `POST` | `/api/sessions/<id>/side-chat`, `/api/features/scan`, `/api/features/associate`, `/api/nodes/<name>/guardian/ensure` | `none` | **Mandatory** |
| handler path | `POST` | `/api/agents/<addr>/action` (`HerdrGlobalClient` / `gateway_bridge`; no PG pool) | handler principal (`ipc_agent_principal`) | **Mandatory** (framing rule) |
| `writes` (`2`) | `POST` | `/api/agents/<addr>/events/sync` | `spawn_human` | **Mandatory** (framing rule) |
| `reads` (`6`) / `writes` (`2`) | `GET` \| `HEAD` \| `POST` \| `PATCH` \| `DELETE` | `/api/agents/<addr>/queue` (incl. `…/queue/drain`) and `…/queue/<item>` (`reorder`/`promote`/`requeue`) | `spawn_reader` (GET) / `spawn_human` (mutations) | **Mandatory** on every non-GET/HEAD |
| `node` (`6`) | `POST` | `/ipc/v1/node/{key,enroll,beat,spec,result,agent-events}` | `spawn_node_gateway` | **Mandatory** |
| `node` (`6`) | `POST` | `/ipc/v1/node/cas` | `none` | **Mandatory** |
