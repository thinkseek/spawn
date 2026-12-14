# Universal file provenance

Append-only attribution index over Git history and non-Git data snapshots: which Change produced each file, who made it (agent, execution, task, preset, model),
and what inputs it consumed.

- **PV1**: append-only tables `prov_changes`, `prov_entries`, `prov_edges` + owner-only writer `spawn_prov_record_change`
  ([`crates/spawn-postgres/src/provenance.rs`](../crates/spawn-postgres/src/provenance.rs), `sql/schema.sql`).
- **PV2**: `spawn prov index|who|show` ([`provenance.rs`](../crates/spawn-cli/src/provenance.rs),
  [`provenance/index.rs`](../crates/spawn-cli/src/provenance/index.rs)) + `GET /api/prov/{who,change/<id>}`
  ([`serve/prov.rs`](../crates/spawn-cli/src/serve/prov.rs), [docs/api.md](./api.md)).
- **PV3a**: post-landing `land` hook + `Spawn-Change` trailer; `spawn prov blast` + `GET /api/prov/blast`; planning verbs `revert|split|compose --plan`
  ([`provenance/plan.rs`](../crates/spawn-cli/src/provenance/plan.rs)).
- **PV3b**: data domain (`spawn prov snapshot|refs|rollback [--plan]` + cross-domain `blast`,
  [`provenance/data.rs`](../crates/spawn-cli/src/provenance/data.rs)) backed by `spawn-cas` `manifest-v1`
  ([`crates/spawn-cas/src/manifest.rs`](../crates/spawn-cas/src/manifest.rs)).
- **PV4**: dispatcher-brief `supersedes` edges, oversized file digests (D6), and shadow report `spawn prov durability`
  ([`provenance/durability.rs`](../crates/spawn-cli/src/provenance/durability.rs)).

## The model

- **Object / Snapshot**: prefixed immutable digest (`git1:<oid>` in Git; `sha256:<hex>` in data).
- **Change (`prov_changes`)**: `(change_id, rev)` with `kind`, attribution, `base`/`result` snapshots, boundary, and timestamp.
- **Entry (`prov_entries`)**: touched path, `before`/`after` digests, size, class (`content`/`mechanical`/`generated`/`tree`), and `origin` revision.
- **Edge (`prov_edges`)**: typed relation (`includes`, `used`, `supersedes`).

| Kind | Scope | Boundary | Attribution |
| --- | --- | --- | --- |
| `edit` | `spawn checkpoint` commit (landed 2nd-parent, 1st-parent, or unlanded `spawn/*`) | `checkpoint` | `host` or `inferred` |
| `land` | First-parent `main` commit carrying `Spawn-Task` | `land` | task's (`host`) or `inferred` |
| `import` | Any other first-parent `main` commit | `backfill` | `imported` |

## Identity (decisions B2, binding)

Shared by indexer and landing hook:

- **Deterministic `change_id`**: `c` + first 26 lowercase base32 chars of `sha256("spawn-change-v1\0" || domain || "\0" || key)`.
  - Git domain `git:<source>`: `edit:task:<task>`, `edit:branch:<ref>:<merge_base>`, `land:<task>:<Spawn-Head>`, `import:<commit>`.
  - Data domain `data:<ref>`: `data:<ref>`.
- **`rev` & idempotency**: `max(rev) + 1` per unrecorded commit; commits already recorded in domain are skipped. Commit IDs resolve via `spawn_commit_now`.
- **Attribution**: read from `spawn_events` (`execution.started` → `host`, else `inferred` / `imported`); copies `preset_id` and `model_label` by value. Landing
  trailers read from last paragraph only (`landing_message` indents report lines).
- **Entries & origin**: `git diff-tree -r -z --no-renames` against 1st parent (multi-parent checkpoints keep only paths differing from all other parents).
  Mode-only → `mechanical`; `Cargo.lock` & `docs/feature-map/registry.json` → `generated`; `.gitattributes` `spawn-prov` overrides. `> 10,000` entries fold into
  per-top-level-dir `tree` rows. Landing entry `origin` points to the latest included checkpoint with matching `after` (else `null` for merge resolution).
  Provenance writes never fail/delay landings.

## The walk

`spawn prov index --source <source> [--repo <git dir>]` walks oldest-first: (1) first-parent `refs/heads/main` (recording each merge's 2nd-parent `spawn
checkpoint` commits before its `land`/`import` Change), then (2) unlanded `refs/heads/spawn/*` checkpoints. Skips `spawn: merge main` / set-asides. Atomic per
Change, crash-resumable, idempotent (`recorded: 0` on repeat).

## Reading it back

- `spawn prov who <path>[:<line>] --source <source> [--repo <dir>]`: line mode uses `git blame`; path mode returns latest first-parent Change + `origin`
  attribution.
- `spawn prov show <change_id|task|commit>`: revisions, entries (`origin_change_id`/`origin_rev`), and edges.
- `GET /api/prov/who?path=<p>[&source=<s>]` & `GET /api/prov/change/<id>`: DB-only via `spawn_reader` (rejects `line` with 400).

## At landing (PV3a)

- **`Spawn-Change` (D1)**: `landing_candidate` ([`integrate/landing.rs`](../crates/spawn-cli/src/integrate/landing.rs)) appends `Spawn-Change: <change_id>`
  (`edit:task:<id>`) after `Spawn-{Task,Objective,Head}` whenever a landing brings in checkpoints.
- **Hook**: right after push + `task.landed`, `record_land` runs the indexer walk on a throwaway alternates view if 1st parent is already indexed. Errors/panics
  are logged and never block landing; `spawn prov index` produces identical rows.

## Blast radius

`spawn prov blast <change_id|task|commit>` / `GET /api/prov/blast?target=<id>` returns `changes`, `later` (subsequent Changes touching overlapping paths),
`landed_by`, `radius` (transitive edge/`origin` dependents with shortest `change_id#rev` path), and `used` (subset via `used` edges).

## Plans

`spawn prov revert|split|compose --plan` (`--source`, optional `--repo`, `--onto`, `--paths`) computes exact target tree OIDs and git commands in a throwaway
view without mutating refs/objects; execute via an ordinary gated task (`test "$(git write-tree)" = <tree>`).
- `revert`: `git revert --no-commit [-m 1]`; `split`: partitions into named `--paths` vs remainder; `compose`: sequential `git cherry-pick --no-commit [-m 1]`.
- **File granularity (B4, B7)**: line-range targets (`path:line`) fail with `"granularity": "file"` (exit 1).

## Data snapshots (PV3b)

Data refs (`--ref <name>`, `[A-Za-z0-9_][A-Za-z0-9._-]{0,127}`, not 64 hex) record state revisions in domain `data:<ref>`; head = newest revision (`prov_head`).

### manifest-v1 and the snapshot's identity

Identical to `spawn-node` v1 `tree_sha256_v1` ([docs/node-protocol-v1.md](./node-protocol-v1.md) §7): sorted `<64-hex>  <path>\n` lines for regular files only
(symlinks/specials excluded; escaping symlinks refused). Snapshot ID = `sha256:<digest>` (unprefixed rejected everywhere; empty dir = `sha256:e3b0c442...`;
shared test fixture `sha256:191e8f57890fd35474a61e33b8876130b98c63388e00d05e7b4a36f4eb4e4707`).

### `spawn prov snapshot`

`spawn prov snapshot <dir> --ref <name> [--cas <dir>] [--input <ref|digest>]... [--code <commit>]... [--config <file>]... [--task N] [--digest-only]`:
1. **Root guard (D5)**: refuses roots overlapping `SPAWN_WORKSPACE_ROOT`, containing `.transcripts*`, outside `SPAWN_DATA_ROOT` (if set), containing `--cas`, or
   escaping symlinks.
2. **CAS ingest**: stores verified objects in `spawn-cas` namespace `data` (`--cas` or `<root>/.cas`; `--digest-only` stores manifest only).
3. **Revision & edges**: records `derive` (with `--input`) or `import` (`boundary: job`) when differing from head (equal to head → `recorded: false`); folds `>
   10,000` entries to top-level dirs or single `.` row; writes `used` edges for `--input`/`--code`/`--config`.
4. **Retention & crash safety (D3, Class B)**: `pins/prov/<ref>` pins file bytes for the **3 newest distinct snapshots** (`KEEP_SNAPSHOTS`, dropping older
   unreferenced data-only blobs) while pinning **all manifests forever**. Crash-only order: verified objects → atomic DB head insert → atomic pin rename.

### `spawn prov refs` and `spawn prov rollback`

- `spawn prov refs [--cas <dir>]`: lists `data:<ref>` heads, revision counts, and pinned snapshots.
- `spawn prov rollback [--plan] <ref> <snapshot> [--cas <dir>] [--task N]`: appends a `revert` revision pointing head to a previously recorded, still-pinned
  snapshot (never touches directory; refuses dropped or `--digest-only` targets).

### Blast across data snapshots

`spawn prov blast` accepts `data:<ref>` and `sha256:<hex>`, traversing `used` edges from commits (`--code`), manifests, or file digests (`--input`) and
returning `snapshots` ordered by depth (`crates/spawn-cli/tests/prov_data.rs`).

### Why no chunk store (decision D7)

Spawn's earlier `Spawn-Large` local chunk store (`9e39dd8c`, removed in `198cf5de`) made Git commits incomplete without host-local chunks. PV3b keeps **Git
commits 100% self-contained**: data lives outside workspaces in `spawn-cas`, and data snapshots link to commits via `used` edges to `git1:<commit>`.

## PV4: what a landing supersedes, files over the cap, durability

### `supersedes` from the dispatcher's brief

Parsed strictly from the first `task.assigned` brief (`prov_task_briefs`; never agent reports/commits):

| Directive line | Edge `detail` |
| --- | --- |
| `reverts: task N` | `reason: "defect"`, `evidence: "level1_revert"` if landing restores all non-`generated` paths N touched (else `"unverified_revert"`) |
| `fixes: task N` | `reason: "defect"`, `evidence: "dispatcher_fixes"` (reported, never scored) |
| `supersedes: task N (refactor\|format\|planned\|requirement)` | `reason: <that>`, `evidence: "dispatcher_supersedes"` (never a liability) |

Edges point to task `N`'s `land` Change in the same domain and are written identically by hook and indexer (`level2_bisect` reserved for future writer).

### Files over the cap (decision D6)

`<root>/.oversized/<agent>` appends `sha256:<hex>` digests (`oversized_record`, symlink-safe). For `main`'s newest landing, the indexer/hook records
non-overlapping oversized files (`before: null`, `after: sha256:...`, `size`, `class: content`).

### `spawn prov durability` (decisions D4, B6)

`spawn prov durability [--source <s>] [--window-landings 50] [--window-days 14] [--json]` is a **shadow report** (`shadow: true`; does not affect
routing/calibration):
1. Charges the task/preset whose landing introduced the content (never reviewers/later editors; composed landings trace `origin`, ambiguous → `unattributed`).
2. Counts only confirmed defects (`reason: "defect"` + `level1_revert` or `level2_bisect`) within min(50 landings, 14 days), max 1 liability per task.
3. Excludes non-defect `supersedes`, `redacts`, self-edges, `dispatcher_fixes` (listed separately in `fixes_reported`), and `unverified_revert`. No survival
   score or LOC columns.

## Limits

- Domain matches `--source` literally; already-recorded landings are skipped without re-walking branches; owner landings without `Spawn-Task` carry no
  `Spawn-Change` and rely on `spawn prov index`.
- `GET /api/prov/who` reads `land`/`import` Changes only (CLI `who` reads git for fast-forward checkpoints).
- Oversized digests attach only while the landing is `main`'s newest and workspace record exists; `supersedes` edges are written at index time only
  (append-only).
- Data snapshots have no `refs` HTTP route yet, do not rewrite directories on rollback, forbid newlines in paths, and retain file bytes only for the 3 newest
  snapshots per ref (manifests stay forever).
