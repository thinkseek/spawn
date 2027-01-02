# Feature map

The feature map answers **how far each capability has actually got** across four evidence states (`planned`, `implemented`, `verified`, `live`). A merged PR, accepted task, or review is never `live`.
It is computed on read from existing Spawn records; only the optional capability-to-provenance mapping is durable and holds no status.

## 1. Where it lives

| Object | Where | Purpose |
| --- | --- | --- |
| API | `crates/spawn-cli/src/serve/feature_map/mod.rs` (handler `feature_map/answer.rs`), `GET /api/features` | Derives the map from the records below |
| UI | `web/src/components/features/FeatureMapView.tsx`, `#/features` | Four columns, evidence and gaps |
| Read model | `web/src/features.ts`, `web/test/featuresCore.test.ts` | Normalization and words only; never derives a state |
| Store reads | `crates/spawn-postgres/src/features.rs` | `deploy_facts`, `live_deploy_fact`, `mission_blockers` |
| Mission setting | `objectives.features` (`spawn mission configure --features <file>`) | The absolute path of a mapping file (or mirror-backed `docs/feature-map/registry.json` at the source's `main` when `objectives.backlog` is source-relative, as provisioned by `spawn project up`) |
| Mapping file | any JSON file the owner keeps in the project tree | Capability ids, titles and provenance sources |

Reuses the RSI/`spawn verify` reads (`objective_missions`, `verification_facts`, `objective.verified`) plus deploy records and mission blockers; computed on read with no materialized view.

## 2. What each state means

A capability takes the lowest stage supported by **every named objective** (ladder: `live > verified > implemented > planned`), while the four booleans stay independent (e.g. live without verified).

| State | Evidence required | Not enough |
| --- | --- | --- |
| **planned** | A capability exists in the mapping, or a backlog objective exists, and nothing landed | a task assigned, delivered, reported, accepted or reviewed; a merged PR or issue |
| **implemented** | For **every** named objective: a `task.landed` record, or an `objective.solved` (its scenario passes at the base) | one named objective without a landing (the capability stays planned); an accepted task; a branch; a report |
| **verified** | For **every landed** objective: the newest `objective.verified` after that objective's newest landing is `pass` | a verification recorded before the landing; a verification of another objective |
| **live** | Either (a) Spawn's own deploy (`deploy.finished` after newest landing for `/missions/spawn.git`), **or** (b) for any cross-repo mission, a fresh `mission_feature_runtime_probes` (`Healthy`) observation matching the verified commit (unless `effect_probe` is `parked_until_consumer`) | a landing without runtime proof; a failed or expired probe; a `parked_until_consumer` node |

Key rules:
- **Undeployed Spawn vs cross-repo missions**: Spawn's own repo (`/missions/spawn.git`) always requires a `deploy.finished` anchor and stops at `verified`/`implemented` when undeployed; cross-repo missions promote `verified` to `live` only when a fresh `mission_feature_runtime_probes` (`Healthy`) observation matches the verified commit (otherwise stopping with gap `live_not_observable`, and `parked_until_consumer` nodes always stay `verified`).
- **Multi-objective minimum**: every named objective must land/verify; lagging objectives appear in `gaps`.
- **Files-only capabilities** (no objectives): code/config/scripts win over docs; land via gated `spawn mission push` or first-parent main commits in `feature-landings.json` (§5); never `verified`.
- **Domain rollup**: takes the lowest state among direct deliverable children (excluding research initiatives/sub-domains) plus own objectives (`rollup`).
- **Iteration layer (`iteration`)**: server-derived `"iterating"` (open task), `"stable"` (`verified`, nothing in flight/blocking), or `"pending"` — orthogonal to the four evidence columns.

## 3. The mapping (identity only)

```bash
spawn mission configure --id 4 --features /path/to/features.json
```
`spawn mission add` accepts `--features` beside `--backlog`/`--resident`/`--gate` (refused without `--gate`). Path must parse as a map; `--no-features` clears it (`mission.configured`).

```json
{"features":[{"id":"feature-map","title":"Feature map","summary":"planned, implemented, verified and live capabilities",
  "sources":[{"kind":"objective","objective":488},{"kind":"issue","ref":"63","url":"https://github.com/thinkseek/spawn/issues/63"},
             {"kind":"pr","ref":"69","url":"https://github.com/thinkseek/spawn/pull/69"},{"kind":"request","ref":"owner-2026-11-21","title":"make it first-class"}]}]}
```

### 3.1 Sources, native and external

Each source has `kind`, canonical reference, and optional `url`/`title` (duplicates merge):

| `kind` | Fields | Canonical reference | Linked to |
| --- | --- | --- | --- |
| `objective` | `objective` (from 1), optional `mission` | `objective:4/488` | the backlog row; **this decides the state** |
| `verification` | `objective`, optional `mission` | `verification:4/488` | the `objective.verified` records |
| `mission` | `mission` | `mission:7` | the mission (an owner request) |
| `task` | `task` | `task:544` | the task, its agent and session |
| `deploy` | `event` | `deploy:1234` | the `deploy.finished` record |
| anything else | `ref`, optional `url`, `title` | `<kind>:<ref>` | an external link only |

In a plain map, one objective belongs to at most one capability (duplicates refused); external sources may repeat and never affect state.

### 3.2 The curated registry as the mapping

`docs/feature-map/registry.json` (`"schema_version": 1`) works directly as `--features`. Top level: `schema_version`, `initiative_id`, `boundary`, `features`.
Node fields: `id`, `title`, `summary`, `kind`, `parent`, `tags`, `files`, `relations`, `provenance`, `status_note`, `verification`, `derives_from`, `chain_tier` (`"main" | "core" | "support"`, optional SSOT criticality tier; omitted defaults to `"support"`), `effect_probe` (optional closed ADT connecting verified code to real-world effect: `http_health` / `service_active` / `cross_repo_consumer` / `external_outcome` / `parked_until_consumer`; unknown fields or plain-map `sources` refused). `provenance` maps to sources:

| `provenance` list | Entry | Source |
| --- | --- | --- |
| `objectives` | `"001"` or `"4/001"` (this mission, or single-mission registry rebound to the host's mission id) | native `objective:<mission>/001`: **decides the state** |
| `objectives` | anything else (`"t559u"`, or `"5/003"` in a multi-mission registry) | `external-objective:<entry>` link |
| `tasks` | a whole number | native `task:<n>` |
| `tasks` | a name (`"slice-a"`) | `external-task:<entry>` link |
| `deploys` | a whole number | native `deploy:<event>` |
| `deploys` | a name | `external-deploy:<entry>` link |
| `agents`, `commits`, `tests`, `artifacts`, `discussions` | any | `agent:`, `commit:`, `test:`, `artifact:`, `discussion:` links |

Registries allow an objective on both parent and child; duplicate entries within one node merge. For mirror-backed backlogs (`BacklogAt::Mirror`, e.g. `docs/feature-map/backlog/<domain>/` via
`spawn project up`), `spawn serve` reads `docs/feature-map/registry.json` from the mission source's `main` mirror.

### 3.3 What the page adds

Native sources (objectives, human-assigned tasks `created_by: human`, decisive verifications, live deploy) are auto-attached. Without a mapping (or on read error, surfaced on page), each backlog
objective becomes its own capability with `objective:<mission>/<NNN>`.

## 4. Gaps, unowned and blocked

The map names concrete missing evidence instead of percentages:

| Gap | Meaning |
| --- | --- |
| `not_landed` | the capability names an objective with no landing |
| `unverified` | landed, and no pass recorded after the newest landing |
| `verification_failed` | the newest verification after the landing is a fail |
| `not_deployed` | landed after the newest successful deploy |
| `no_deploy_record` | the mission is shipped by a deploy and none has been recorded |
| `live_not_observable` | no Spawn deploy ships this repo and no fresh matching `Healthy` runtime probe has promoted it |
| `no_task` | planned, no task has ever been assigned, and the provenance names none |
| `accepted_without_landing` | an accepted task of a mission with no gate: it never lands |
| `objective_missing` | the mapping names an objective the backlog does not hold |
| `no_objective` | the mapping names no objective at all |

**Unowned**: no task in flight and not live (shows `owner` or `last_owner`). **Blocked**: halted/paused mission, red main (`mission_source_reds`), newest task cancelled, or accepted task without gate.

## 5. The API

`GET /api/features[?mission=<id>][&limit=<missions>]` (max 50, default 10):

```text
{ "generated_at_ms": ..., "deploy": {...}|null, "live_anchor": {...}|null,
  "main_landings": {"state": "read"|"not_in_release"|"unreadable"|"no_release", ...},
  "missions": [{
    "id": 4, "text": "...", "state": "active", "halted": null, "baseline": "...",
    "sources": ["/.../missions/spawn.git"], "gate": "/...", "accept": "gate", "resident": {...}|null,
    "backlog": "/...", "backlog_error": "..."|null, "source": {...},
    "mapping": {"kind": "file"|"objectives", "path": "...", "error": null},
    "blocker": {"kind": "mission_paused", "reason": "...", "event": 7, "at_ms": ...}|null,
    "shipped_by_deploy": true,
    "counts": {"features": 4, "planned": 1, "implemented": 1, "verified": 1, "live": 1, "blocked": 0, "unowned": 3, "complete": 1},
    "features": [{
      "id": "objective-002", "title": "...", "summary": null, "state": "verified", "iteration": "stable",
      "planned": false, "implemented": true, "verified": true, "live": false, "complete": false,
      "objectives": [2], "objective_rows": [{...}], "sources": [{...}], "owner": {...}|null, "last_owner": {...}|null,
      "unowned": true, "blocked": null, "gaps": [{"kind": "not_deployed", "objectives": [2], "detail": "..."}],
      "evidence": {"tasks_total": 1, "tasks": [{...}], "landings": [{...}], "verifications": [{...}], "deploy": null, "last_deploy": {...}|null, "newest_landing_at_ms": ...}
    }],
    "unmapped": [{"objective": 5, "title": "...", "status": "open"}]
  }] }
```

`deploy` is the newest deploy in a bounded window; `live_anchor` is the newest successful deploy across the entire log. `main_landings` backs files-only landings on Spawn's repo via release
`feature-landings.json` (`spawn features landings` in `scripts/fleet-build-manifest.sh`, evidence row `{"kind":"main_commit","commit","pr","commits","at_ms"}`). Missing/unreadable backlogs populate
`backlog_error` rather than silently showing empty columns.

### 5.1 The release triple is bound to one commit and one registry digest

Releases stage three bound artifacts: `registry.json`, `feature-coverage.json` (`spawn features scan --snapshot`), and `feature-landings.json` (`spawn features landings`).

- `feature-coverage.json` adds `snapshot_head` (40/64 lowercase hex; absent on non-git scratch) and `registry_sha256` (64-hex SHA-256 of `registry.json`); live API payload omits both.
- `feature-landings.json` strictly allows only `schema_version`, `head`, `registry_sha256`, `cards` (`id -> [{sha,at_ms,pr}]`), and `deliverables` (`id -> sorted canonical relative paths`).
- Canonical deliverables strip leading `./`, sort/dedup, prefer non-doc paths (not `docs/`, `.md`, `.txt`), and reject `/`, `\`, `.`, `..` (file-less cards bind `[]`).

`scripts/fleet-build-manifest.sh` (`validate_feature_artifacts_consistent`) checks all three `registry_sha256` digests, `snapshot_head == head`, 4-way card-id equality, and deliverables before
publishing `SHA256SUMS` (tested with negative fixtures in `scripts/test-fleet-build-manifest.sh`). At runtime `MainLandings::of` re-verifies the sibling triple; any mismatch reports
`main_landings.state = "unreadable"` with zero `MainFacts` history, and local cards inherit main commits only when their normalized files equal `deliverables[card_id]`.

## 6. The page

`#/features` displays one mission across four columns, rendering title, objectives, provenance sources (unlinked native sources read `"missing"`), owner/last-owner timeline link, newest landing /
verification / deploy / review evidence, gap chips, blocker, and `"unowned"` badge. Error banners surface unreadable mapping/backlog files; `deployed` shows only the card's own anchor. The view never
recomputes state.

## 7. Tests

| What | Where |
| --- | --- |
| Four-state ladder, multi-objective min, ms boundaries, live anchor, unshipped missions, blocked/unowned, mapping | `serve/feature_map/tests/` (14 files) + `feature_map/mod.rs` |
| Missing backlog error, `mission add --features` (requires `--gate`), `/api/features` route & ETag clock exclusion | `objectives.rs`, `missions.rs`, `serve.rs`, `serve/answers.rs` tests |
| Bounded deploys, full-log live anchor, halt/pause/red-main blockers, `objectives.features` path | `crates/spawn-postgres/tests/features.rs` |
| UI normalization, 4 columns, live-without-verified, deploy anchor, backlog banner, keyed truth | `web/test/featuresCore.test.ts`, `web/test/featureContract.test.ts`, `web/test/featureCoverage.test.ts`, `web/test/featuresGraph.test.ts`, `check-web.sh` |
| Release-triple head/digest/card-set/deliverables binding & negatives (106 shell checks) | `feature_{landings,inventory}.rs`, `features_sync.rs`, `test-fleet-build-manifest.sh` |

## 8. Mind Map View & Graph Engine (`#/features`)

`#/features` defaults to `viewMode = "mindmap"` (`FeatureMindMap.tsx`) alongside `spine` (`ActiveSpineView`), `columns` (4-state audit), and `#/features/coverage` (`CoveragePage.tsx`).

- **Seams**: server validation (`serve/feature_map/{mapping,fields,graph,answer}.rs`), client normalization (`web/src/features.ts`), zero-DOM pure graph/layout engine (`web/src/featuresGraph.ts` + `web/src/features-graph/`), pan/zoom canvas (`FeatureMindMap.tsx`), and unified inspector (`FeatureInspector.tsx`).
- **Typed relations**: `depends_on` (acyclic), `contains` (acyclic), `blocks`, `implements`, `extends`, `relates_to`, `supersedes`, `verifies`, `documented_by`. `parent` + `depends_on` + `contains` cycles, self-links, dangling targets, and unsafe paths are rejected fail-closed.
- **Dense layout**: flat missions (`> 12` roots) auto-cluster by `tags[0]` / title prefix / `files[0]` dir / server state with deterministic left-to-right Bezier layout and root-intent highlight filtering.

## 9. Coverage & Wild-File ("野文件") Boundary

`spawn features scan|check|associate`, `GET /api/features/coverage`, `POST /api/features/{scan,associate}`, and `#/features/coverage` enforce 100% in-scope file ownership (`crates/spawn-core/src/feature_coverage.rs`, `crates/spawn-cli/src/feature_inventory.rs`).

- **Accounting identities**: `covered + unassociated_wild == in_scope`; `in_scope + explicit_exclusions == total_seen`. Wild files, stale references, and explicit exclusions are never conflated.
- **Disclosed `BoundaryPolicy` exclusions** (never counted in scope or linked): `vcs` (`.git/**`), `build-cache` (`target/**`, `web/dist/**`, `**/.cache/**`, `**/__pycache__/**`), `dependency-cache` (`**/node_modules/**`, `**/.pnpm-store/**`), `runtime-state` (`.spawn/**`, `.claude/**`, `rsi/.gate-owner/**`, `.controller`), `secrets` (`**/*.env`, `**/*.key`, `**/*.pem`, `**/*.gpg`, `**/secrets/**`), `editor-temp`, and `transient` (`**/*.log`, `**/*.tmp`, `**/*.part`).
- **Semantic rules**: `domain` roots own zero direct files; no catch-all buckets; `spawn features check --purity enforce --deps enforce` exits `0` iff wild files, stale refs, graph issues, purity violations, and undeclared production import edges are all zero.
- **Build dependency**: `cap-dual-arch-release-pipeline → cap-workspace-toolchain` stays `unverifiable` (info) because the import graph cannot observe `scripts/release-spawn.sh` reading the workspace version from `Cargo.toml` and running `cargo build --locked`.

### 9.1 Capability priority

`spawn features priority [--days <N>] [--root <dir>] [--registry <file>] [--json]` (backed by the zero-IO `spawn_core::feature_priority` kernel and its Cairn-verified `spec/cairn/feature_priority.ca` -> `spawn_core::feature_priority_verified` module) ranks capabilities with `score = (55 * fatality + 30 * heat + 15 * blast) / 100` (`P0: 75–100`, `P1: 50–74`, `P2: 0–49`):

- **SSOT `chain_tier` (`Fatality 55%`)**: declared directly in `docs/feature-map/registry.json` (`main = 85`, `core = 60`, `support = 30`, default `support`). Adds `+15` when live `single_truth` is unproven/undefined/drift (offline CLI falls back to missing `verification` spec), `+10` when an active `effect_probe` is declared and the capability is `verified` in code but not yet `live` in production, plus `+5` per recent system-friction hit (capped at `+15`), clamped to `100`. Capabilities declaring `effect_probe: {"kind": "parked_until_consumer", ...}` carry `0` unproven penalty and are capped in `P2` (`<= 25`) so parked assets never steal active compute.
- **Deduplicated code heat (`Heat 30%`)**: counts unique commits over non-doc/non-lockfile code paths (`docs/**`, `*.md`, `*.txt`, lockfiles excluded) and splits shared-file commit credit proportionally across owning capabilities (`100 / owners`) so shared files are never double-counted. `top_hotspots` lists up to 12 code files.
- **Blast radius (`Blast 15%`)**: combines incoming dependency `fan_in` (`depends_on`, `uses`, `verified_by`, `implements`, `extends`) with cross-repo wire-protocol exposure (`+4` when owning `crates/spawn-node-proto/**`, `spec/cairn/**`, `docs/node-protocol-v1.md`, or tagged `cross-repo`/`wire-protocol`/`protocol`/`cairn`).
- **Live runtime & Web wiring**: attached per capability (`priority`) and per mission (`priority_summary`) on `GET /api/features` (feeding live `single_truth` + 14d `grading_frictions` + cached 30d code churn), rendered in `#/features` as `P0/P1/Main` mindmap & card badges, main-chain/P0-P1 filters, priority-sorted columns, and inspector breakdown, used by `objectives::choose_prioritized` (`auto_assign` + `next_objective`) to dispatch high-priority capabilities first, and wired into `integrate` local/remote gate queue priority (`make-main-green = 8 > P0 = 6 > P1 = 3 > P2 = 0`, all below `OWNER_PRIORITY = 10`).

<a id="universal-file-provenance"></a>

## 10. Universal File Provenance (`spawn prov`)

Append-only attribution index over Git history (`git:<source>`) and non-Git CAS data snapshots (`data:<ref>`) backed by `prov_changes`, `prov_entries`, `prov_edges`, and owner-only `spawn_prov_record_change` (`crates/spawn-cli/src/provenance/`).

- **Deterministic identity**: `change_id = 'c' + base32_lower26(sha256("spawn-change-v1\0" || domain || "\0" || key))` (`edit:task:<id>`, `edit:branch:<ref>:<base>`, `land:<task>:<Spawn-Head>`, `import:<commit>`, `data:<ref>`). Landings append `Spawn-Change: <change_id>` and invoke `record_land` asynchronously without ever blocking a push.
- **Queries & plans**: `spawn prov index|who|show|blast` (CLI on `spawn_reader`); `spawn prov revert|split|compose --plan` computes exact target Git tree OIDs in throwaway views (file granularity only).
- **Data snapshots & durability**: `spawn prov snapshot|refs|rollback [--plan]` stores `manifest-v1` (`tree_sha256_v1`, `sha256:<hex>`) in `spawn-cas` `data` namespace (pins file bytes for newest 3 snapshots per ref, all manifests forever; keeps Git commits 100% self-contained with `Spawn-Large` permanently tombstoned). `spawn prov durability` emits a shadow defect-attribution report (`level1_revert`/`level2_bisect` within min(50 landings, 14 days)) without mutating grading calibration.
