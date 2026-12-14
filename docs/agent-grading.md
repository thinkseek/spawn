# Agent grading (phases 1 and 2)

Routes each task to the cheapest preset proven sufficient for its difficulty, steps rework up on quality rejections, and calibrates grades from judged outcomes.

## Naming

| Term | Location / Wire | Meaning | Not to be confused with |
| --- | --- | --- | --- |
| grading catalog | `grading_presets`, `PostgresStore::grading_catalog()` | All graded presets | Resident roster (`mission_residents`) |
| `GradedPreset` / `preset_id` | `[a-z0-9][a-z0-9_-]{0,63}`, `--preset` | Catalog entry (`mission_tasks.preset_id`) | `ModelProfile` (`--model default\|cheap`), resident, node |
| `model_profile` | column / field | Worker runtime profile (`default` \| `cheap`) | Separate model switch |
| `engine_label`, `model_label` | columns / fields | Registered driver (`claude`, `agy`) + model label (`label_only` if unregistered) | `ModelProfile` |
| `SkillGrade` (`l1`..`l3`) | `onboarded_grade`, `calibrated_grade`, `locked_grade` | Proven preset capability (`smallint` rank `1..3` in SQL) | Feature Map capability |
| `routing_grade()` | `GradedPreset` | `locked_grade` else `calibrated_grade` (routable only) | `active` state |
| `TaskDifficulty` (`l1`..`l3`) | `mission_tasks.difficulty` (default `l2`) | Required task tier | Priority / size |
| `PresetState` | `unexamined`, `active`, `demoted`, `disabled` | Routable iff `active` or `demoted` | Resident approval state |
| lock / unlock | `spawn grade lock-grade`, `preset.grade_locked` | Human-pinned grade skipped by calibration | Task `--pin` (`mission_tasks.pinned`) |
| rework step-up / reroute | `TaskDifficulty::for_rework`, `task.rerouted` | Harder preset after quality rejections | Dispatcher escalation |
| `quality_rejections` | `mission_tasks` | Review `revise` + gate `rejected` only | `revisions` (also counts `conflict`/`incompatible`/`quality: false`) |
| `window_start_ms` | `grading_presets` | Calibration window start | Grading timestamp |
| onboarding exam / calibration | `evals/onboarding/`, `spawn grade exam\|calibrate` | Offline exam / rolling 10-outcome regrade | RSI gate / Scorecard |

## Phase 1 runs on `ModelProfile`

Workers receive `model_profile` (`default` or `cheap`). Two presets sharing a `model_profile` track calibration separately; rerouting between them updates
attribution (`same_model_profile: true`).

## The engine a preset runs (Herdr PR 4, design 7.1)

`GradedPreset::driver_id()` (`spawn_core::grading::preset_driver`) maps `engine_label` to a registered driver (`claude`, `agy`; else `claude` with `label_only:
true`). Routing (`route_preset`) stays pure (`grade`, `cost_rank`, `preset_id`). Delivery (`crates/spawn-cli/src/deliver/mod.rs`) launches `agy` with
`CommandAction::Start.model_label` (stops/restarts ephemeral workers on engine/model switch via `switch-engine-<task>-<rev>`; residents keep one engine; resumes
preserve `execution.started` launch `model`). Unavailable engine or unlisted `agy models` label blocks start and escalates `engine_unavailable` (never silently
falls back to Claude).

## Top-Down 3-Tier Grading Stack

| Tier | Grade | `tier_role` | Default preset (`init-topdown`) | Engine / Model | Execution profile | Cost rank | Initial state |
| --- | --- | --- | --- | --- | --- | --- | --- |
| **T3** | `l3` | `top-decision` | `topdown-l3-fable` | `claude` / `claude-fable-5-2` | `fable-5-2` | `30` | Locked `l3` (`default`): architecture, security, migrations, final rework fallback |
| **T2** | `l2` | `mainline` | `topdown-l2-neon` | `agy` / `gemini-pro-orchestrator-neon` | `neon-mainline` | `20` | Locked `l2` (`default`): supervisor & default strong mainline |
| **T1** | `l1` | `mechanical-offload` | `topdown-l1-mechanical` (`--with-l1`) | `claude` / `deepseek-v4` | `mechanical-l1` | `10` | Onboarded `l1` (`cheap`), unlocked |

### Top-Down Guarantees

- **Idempotent seeding**: `spawn grade init-topdown [--with-l1] [--l1-model <label>] [--json]` seeds `T3`/`T2` (and optional `T1`) without mutating existing
  rows.
- **Upward-only fallback (`resolve_routing_difficulty`)**: missing `l1` falls back upward to `l2`; missing `l3` **never** downgrades to `l2` (falls back to
  `--model default` with explicit `routing_fallback`).
- **Active over Demoted**: within equal grade, `Active` beats `Demoted` before `cost_rank` and `preset_id`.
- **Strict L1 offload (`can_offload_to_l1` + `brief-v3`)**: only deterministic `l1` work with an `Active` `l1` preset uses `T1`; first quality rejection steps
  immediately to `l2`.
- **Propagation & re-probe**: `RoutingDecision` and `spawn task assign` emit `engine_label`, `model_label`, and `execution_profile`.
  `SPAWN_GRADING_REPROBE_SECS` defaults to `0` (opt-in off).

## Rules (`spawn_core::grading`, pure, integer-only)

- **Rework step-up (`for_rework`)**: after `q` quality rejections, `l1 → l2` at `q >= 1`, `l1 → l3` at `q >= 3`, `l2 → l3` at `q >= 2`;
  `conflict`/`incompatible` never count.
- **Routing (`route_preset`)**: named `--preset` must be routable and `>= required`; else minimum `(grade, Active>Demoted, cost_rank, preset_id)`.
- **Onboarding (`evaluate_onboarding`)**: highest grade `G` where every grade `<= G` has `>= 1` case and 100% pass; failing `l1` → `disabled`.
- **Calibration (`calibrate_preset`)**: over newest 10 *judged* outcomes (locked/unroutable hold; `Unjudged` excluded): `total >= 5` & `first_pass*100 <
  total*60` → demote 1 grade (`disabled` at `l1`); below onboarded with `total >= 8` & `first_pass*100 >= total*90` → restore 1 grade.
- **Two orthogonal books (objective 680)**: `TaskDualLedger` keeps `AgentTaskVerdict` (`FirstPass`/`Unjudged`/etc.) orthogonal from `FrictionIncident`s.

## Assigning (`spawn task assign`)

- `--model`: legacy explicit profile (mutually exclusive with `--difficulty`/`--preset`).
- `--difficulty` / `--preset`: strict catalog routing (errors if uncovered).
- Unflagged `--kind resident`: stays on `--model default`.
- Unflagged ephemeral: classified via `brief-v3` and routed through catalog (falls back to `--model default` + `routing_fallback` if uncovered; never blocks
  fleet assignment).

## Rework (`spawn task reject`)

Atomically sends back and reroutes to the minimum-sufficient preset when stepped-up difficulty exceeds current preset (or preset is unroutable); reports
`reroute_error` if none suffices. Gate `rejected` reroutes identically (phase 2).

## Storage (`crates/spawn-postgres/sql/schema.sql`)

- **`grading_presets`**: folded from `grading.recorded` (`GradingRecordKind` 5 variants in `crates/spawn-core/src/control/grading.rs`, beside 71+
  `ControlRecord` variants in `control/record.rs`). Written owner-only via `spawn_grading_record`; `spawn_grading_refold()` rebuilds independently of
  `spawn_control_refold`. Deploy readers before first `spawn grade register`.
- **Record types**: `preset.registered`, `preset.onboarded`, `preset.regraded`, `preset.grade_locked`, `preset.state_changed`. Re-onboarding a previously graded
  disabled preset requires re-enabling first; unlocking the sole grade transitions to `unexamined`.
- **`mission_tasks` columns** (additive `alter table` only): `difficulty`, `preset_id`, `first_preset_id` (immutable from assignment), `quality_rejections`
  (excludes `quality: false` refusals). Carried across re-issues, reassigns, and budget continuations.
- **Writers & calibration query**: `spawn_task_assign` enforces catalog rules on `p_difficulty`/`p_preset`; `spawn_task_reroute` appends `task.rerouted` to
  control fold. Calibration reads `mission_tasks_first_preset (first_preset_id, difficulty, updated_at_ms)` (newest 10 landed/accepted or quality-rejected
  cancelled tasks without successors since `window_start_ms`).

## 登记模型单价

`spawn grade register` 先按完整模型名查价，再依次去掉推理档位与日期后缀；未命中时须指定价格（四个数为每百万 input/output/cache_write/cache_read 美元单价）：

```sh
spawn grade register demo --engine-label claude --model-label demo-v1 --cost-rank 1 --price 1,4,1.25,0.1
spawn cost price set demo-alias --price-like demo-v1
spawn cost price set internal-demo --price-free
spawn grade init-topdown --with-l1 --l1-model demo-v1
```

`--price-like` 静态复制费率；`--price-free` 仅用于确认免费模型；登记价格优先于环境变量并在同事务回填主账与会话账中的空费率记录。

## Commands

```
spawn grade init-topdown [--with-l1] [--l1-model <label>] [--json]
spawn grade register <preset_id> --engine-label <e> --model-label <m> --cost-rank <n> [--model-profile default|cheap] [--execution-profile <name>]
spawn grade list|status [--json]
spawn grade exam --workspaces <dir> [--suite evals/onboarding]
spawn grade onboard <preset_id> --results <json>
spawn grade lock-grade <preset_id> --grade l1|l2|l3 | unlock-grade <preset_id>
spawn grade enable|disable <preset_id>
spawn grade calibrate|upkeep [--apply] [--json]
spawn grade route ... | spawn grade replay ...
spawn mission list [--limit N] [--json | --table]
spawn mission episodes [--mission <id>] [--strict] [--verify-parity] [--json]
spawn task assign ... (--brief <text|-> | --brief-file <path>) [--difficulty l1|l2|l3] [--preset <id>] [--policy <p>]
spawn task reassign --id N [--reason <text|-> | --reason-file <path>]
spawn task reject --id N --note <text>
```

## Brief-file and Stdin Dispatch (`#119`)

`spawn task assign` supports `--brief-file <path>` / `--brief -` and `spawn task reassign` supports `--reason-file <path>` / `--reason -` (mutually exclusive
with inline flags; blank rejected). Prefer `--brief-file` for multi-line briefs.

## Onboarding suite

`evals/onboarding/l<n>-<name>/` (`spec.md`, `check.sh <ws>` exit 0/1/2, `reference/`). `spawn grade exam` enforces a 30 s per-check timeout (exit
2/signal/timeout halts as harness fault; unsandboxed; workspace must not see `evals/`).

## Phase 2 (GitHub issue #99)

All phase-1 calls/records remain backward-compatible.

### Difficulty classifier (`classify_difficulty`, rules `brief-v3`)

Pure integer scoring over words and path segments (e.g. `sql/schema.sql` triggers `migration`):

| Rule | Points | Triggers |
| --- | --- | --- |
| `security` | +4 | `security`, `vulnerab*`, `exploit`, `cve-`, `authenticat*`, `authoriz*`, `credential`, `password`, `privilege`, `injection`, `csrf`, `xss`, `sandbox`, `secret`, ZH 安全/凭据/密钥/权限/沙箱 |
| `migration` | +4 | `migrat*`, `schema`, `backfill`, `refold`, `alter table`, `data loss`, `breaking change`; ZH `迁移`/`数据库表`/`不可逆`/`破坏性变更` |
| `architecture` | +3 | `architecture*`, `rfc`, `adr`, `protocol`, `consensus`, `threat model`, `key rotation`; ZH `重大决策`/`架构设计`/`架构重构`/`核心架构`/`协议设计`/`分级重构`/`全局重构`/`顶层设计`/`共识` |
| `concurrency` | +2 | `deadlock`, `concurren*`, `transaction`, `atomic`, `race condition`, `advisory lock`; ZH `并发`/`死锁`/`竞态`/`锁顺序`/`原子性` |
| `cross_cutting` | +2 | `refactor`, `redesign`, `architect*`, `rewrite`, `across crates`, `every crate`, `backwards compat`; ZH `跨模块`/`跨crate`/`全局改造` |
| `multi_step` | +1/+2, +1 | `>= 3` (`>= 6`) enumerated steps; `phase`/`pipeline`/`end-to-end`/`multi-step` |
| `file_scope` / `crate_scope` / `long_brief` | +1/+2, +1/+2, +1 | `>= 3` (`>= 6`) paths; `>= 2` (`>= 3`) crates; `> 2000` chars |
| `low_risk` | -2 | Mechanical/tagging (`typo*`, `formatting*`, `rustfmt*`, `cargo fmt`, `registry entry`, opening `tag`/`label`/`bulk-*`, `regenerat*` fixtures); cancelled by risk/change verbs |

- **Thresholds**: `>= 4` → `l3`; `<= -2` with zero risk rules, `<= 1` path, `<= 400` chars → `l1`; else `l2`. Records `classification` on `task.assigned` with
  rule vocabulary only (never raw brief text).

### Gate step-up

Gate `rejected` verdicts (`is_quality_rejection`) atomically invoke `spawn_integrator_record` + `spawn_task_reroute` (`integrator_record_rerouted`); if catalog
cannot satisfy step-up, verdict still records cleanly.

### Upkeep and the anti-starvation re-probe

- **Re-probe (`reprobe_due`, opt-in)**: unlocked routable presets idle at their calibrated difficulty for `SPAWN_GRADING_REPROBE_SECS` (default `0` off) take
  the next matching unflagged assignment (`reprobe: true`; never affects explicit routes/rework).
- **Upkeep (`spawn grade upkeep`)**: loop runs `--apply` every `SPAWN_GRADING_UPKEEP_SECS` (default `21600`, `0` off), applying calibration and reporting due
  re-probes / uncovered `l2`.

### Named execution profiles

`grading_presets.execution_profile` (nullable, `[a-z0-9][a-z0-9_-]{0,63}` excluding `default`/`cheap`) tracks distinct named profiles across `spawn grade list`,
`RoutingDecision`, records, and `GET /api/grading` (`{presets, profiles, calibration_window, system_friction, resource_routing}`, matched by `spawn grade status
--json`).

### The system friction book (objective 680)

Strictly separate from agent calibration; exposed on `GET /api/grading`, `spawn grade status`, and `GET /api/scorecard` (`tax`, `incidents`, `affected_tasks`,
`judged_affected_tasks`, `wasted_secs`, `top`):

| Record | Book | Bucket |
| --- | --- | --- |
| `task.gated` `rejected` / `task.reviewed` `accepted: false` (`quality != false`) | agent | — (quality rejection) |
| `task.gated` `host_fault`, `no_room`, `aborted` | system | `controller_host_fault` |
| `task.gated` `conflict`, `incompatible` | system | `lease_or_patch_cap` |
| `task.reviewed` `quality: false` (`draft_only` / absent) | system | `handoff_schema_reject` |
| `task.reviewed` `quality: false` (`classifier_trip`) | system | `prompt_safety_trip` |
| `task.gated` `accepted`, `stale` | neither | — |

Additional closed buckets: `data_affinity_miss` (historical `#678`) and `infra_retry_jitter`.

### PV5 28-day calibration window observability

`calibration_window` on `GET /api/grading` / `spawn grade status`: `{samples_collected, window_days_elapsed, min_window_days: 28, min_samples: 5,
ready_to_calibrate, window_start_ms, tier_samples: {l1,l2,l3}, per_preset}`. `GET|HEAD /api/episodes[?mission=<id>]` and `spawn mission episodes` replay typed
`ControlRecord` timelines with SQL parity checks; `MISSION_BOARD` / `MISSION_BY_ID` / `GET /api/missions` join `grading_presets` directly in SQL
(`routed_difficulty`, `tier_role`, `rework_step_up`).

## Known limits

- **Objective tasks** (`spawn_objective_assign`): classified from objective title/prompt only (never standing brief/history); explicit mission/objective
  `--model` bypasses catalog; budget continuations (`continues`) preserve grading/step-up (`continuation_route`); post-yield fresh tasks classify afresh.
  Residents on objective missions switch model profiles across objectives.
- Unflagged resident tasks via `spawn task assign` stay on `--model default`.
- `execution_profile` is name-only at dispatch (workers dispatch on `model_profile`).
- Classifier inspects brief text/structure only (not source code); use `--difficulty` when phrasing understates risk.

## Known limits of phase 1 (phase 2 addresses those marked)

- Demoted preset starvation (addressed by phase-2 opt-in re-probe); gate rejections (addressed by phase-2 gate step-up); scheduled calibration (addressed by
  phase-2 upkeep).
- Re-issues/reassigns retain preset without re-checking routability; exam default suite path is cwd-relative.

## Execution resource selection & historical replay (#737)

`spawn_core::grading::{resource_router, resource_replay}` provides deterministic integer-only resource selection across four policies: `auto`,
`subscription-first`, `quality-first`, and `speed-first`.

- **Hard filtering first**: filters by preset routability/grade/cooldown, permissions, locks (`--lock-{preset,model,engine,node}`), model capabilities/context,
  data scope, budget caps (fail-closed on unpriced paid models), node health/resources/sandbox/labels, and shared quota pools (stale past `quota_ttl_secs` →
  `unknown`).
- **Delivery estimation & cold start**: combines peer first-pass rate, timings, incremental cash vs subscription opportunity cost (excluding `FrictionBucket`
  infra faults). `< MIN_EVIDENCE_SAMPLES` (5) falls back deterministically to trusted grading (`trusted_grading_fallback`).
- **Explainability & replay**: `spawn grade route`, `spawn task assign --policy`, and `GET /api/grading` (`resource_routing`) emit selected resource, rationale,
  ranked alternatives, and rejections; `spawn grade replay` benchmarks policies on sanitized historical episodes (`task-NNNN`, `p50`/`p90`/`p95`, cash spend,
  coverage).
