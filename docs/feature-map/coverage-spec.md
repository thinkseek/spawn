# Feature Map Coverage & Unassociated-File ("野文件") Scan Specification

- **Registry**: `docs/feature-map/registry.json` (`schema_version: 1`, Initiative `t559u`)
- **Pure core / adapters / UI**: `crates/spawn-core/src/feature_coverage.rs` (zero IO), `crates/spawn-cli/src/{feature_inventory,serve}.rs`, `#/coverage` (`CoveragePage.tsx`, `WildFileScanPanel.tsx`)

## 1. Purpose

`GET /api/features/coverage`, `POST /api/features/scan`, `#/coverage`, and `spawn features check` verify every in-scope repo file belongs to at least one feature with zero wild files (野文件), stale
links, or broken graph relations.

## 2. Disclosed Project File-Universe Boundary

`BoundaryPolicy` in `docs/feature-map/registry.json` declares both in-scope and excluded paths.

### 2.1 In-scope file categories

1. `tracked-source` (`crates/**`, `web/src/**`, `scripts/**`), `tests` (`web/test/**`, Rust/shell/Python tests & fixtures), `docs` (`docs/**`, `README*.md`), `config` (`Cargo.{toml,lock}`,
   `rust-toolchain.toml`, `rustfmt.toml`, `.gitignore`, `web/{package.json,pnpm-lock.yaml,tsconfig.json,vite.config.ts}`), `assets`, `deploy-and-scripts` (`deploy/**`, `scripts/**`),
   `rsi-scenarios-and-backlogs` (`rsi/{backlog,scenarios}/**`), and `untracked-in-scope-artifacts` (any untracked non-excluded file on disk).

### 2.2 Explicit exclusion policy (never counted as covered)

Every excluded path matches `ExclusionRule { id, pattern, category, reason }`:

| Category | Rule IDs / Patterns | Reason |
| --- | --- | --- |
| `vcs` | `.git/**` | Git internal object store, worktree `.git` pointers, and repository metadata |
| `build-cache` | `target/**`, `web/dist/**`, `**/.cache/**`, `**/__pycache__/**` | Derived, rebuildable build and tool caches |
| `dependency-cache` | `**/node_modules/**`, `**/.pnpm-store/**` | Third-party installed packages and local pnpm store, not authored project files |
| `runtime-state` | `.spawn/**`, `.claude/**`, `rsi/.gate-owner/**`, `.controller` (`deployed-controller-marker`, bare exact-name root marker) | Ephemeral agent/engine execution markers, local worktrees, and gitignored gate-owner leases; plus the root `.controller` file holding the 41-byte deployed-controller commit id written by `deploy/controller.sh` into a deployed controller tree (runtime state, not an authored project artifact; the same rule is the built-in default at `crates/spawn-core/src/feature_coverage.rs:278-281`) |
| `secrets` | `**/.env`, `**/.env.*`, `**/*.env`, `**/*.key`, `**/*.pem`, `**/*.gpg`, `**/secrets/**` | Credentials, private keys, and encrypted secrets are never crawled, hashed, or indexed |
| `editor-temp` | `**/.DS_Store`, `**/*.swp`, `**/*.swo`, `**/*~`, `**/*.rs.bk`, `Cargo.lock.bak` | OS metadata and transient editor/formatter backup files |
| `transient` | `**/*.log`, `**/*.tmp`, `**/*.part` | Transient diagnostic logs, scratch files, and partial downloads |

**Hard invariants**: excluded paths appear only in `excluded_files` (never `in_scope`, `covered`, or `unassociated_files`); whole-subtree `/**` rules collapse in `match_directory_exclusion` without
`read_dir` (bare `.controller` matches only the root marker); associating or listing an excluded/secret path fails validation; walker refuses escaping symlinks, symlinked dirs, and `$HOME`.

### 2.3 Semantic Association Rules (No Catch-All Buckets, No Fabricated Links)

1. **No catch-all buckets**: backlogs, scenarios, docs, and systemd units attach to their owning functional capabilities.
2. **Domain roots own zero direct files**: `domain` nodes organize children via `contains`/`parent`; concrete files live on capability/subsystem/initiative/slice nodes.
3. **No fabricated placeholder links**: unmerged slices list only files genuinely present on the branch (or `[]` + `status_note`).

## 3. Data Model & Invariants

### 3.1 Bidirectional Many-to-Many Index

Materialized every scan: `bidirectional_index.{feature_to_files, file_to_features}` and `counts.multi_feature_files` (files linked to `>= 2` features).

### 3.2 Strict Separation of Drift Classes

| Class | Meaning | Count Field | Never Conflated With |
| --- | --- | --- | --- |
| **Unassociated ("wild" / 野文件)** | File exists on disk, is in scope, and has `0` feature associations | `counts.unassociated_wild` | Stale refs or exclusions |
| **Stale / missing reference** | Feature node links to a path absent from current inventory | `counts.stale_references` | Existing wild files |
| **Explicit exclusion** | Observed path matches a disclosed `ExclusionRule` | `counts.explicit_exclusions` | `in_scope`, `covered`, or wild files |

Identities: `covered + unassociated_wild == in_scope`; `in_scope + explicit_exclusions == total_seen`.

### 3.3 Registry Graph Consistency Checks

`validate_registry` checks `duplicate_feature_ids`, `dangling_relations`, `self_links`, `cycle_errors` (`parent`/`depends_on`/`contains`), `orphan_features` (non-root kinds unreachable from
`domain`/`initiative`/`research-initiative`), `invalid_paths` (malformed/absolute/`..`/duplicate/excluded in `files` or provenance `artifacts`/`tests`), and `stale_references` during `scan_coverage`.

### 3.4 Non-Destructive Safety Guarantee

No code path deletes or edits repo files; `associate_file` only atomically updates `docs/feature-map/registry.json` (temp + `sync_all` + `rename`).

## 4. CLI, HTTP API & UI Contract

### 4.1 CLI (`spawn features`)

```bash
spawn features scan|check [--root <dir>] [--registry <file>] [--json]
spawn features associate --path <rel> --feature <id>... [--root <dir>] [--registry <file>] [--json]
```

`scan` prints `ScanReport` (exit 0); `associate` validates & atomically updates `registry.json`; `check` exits 0 iff `unassociated_wild == 0 && stale_references == 0 && consistency.is_clean()`.

### 4.2 HTTP API (`spawn serve`)

Configured by `SPAWN_FEATURE_ROOT` / `SPAWN_FEATURE_REGISTRY`: `GET /api/features/coverage`, `POST /api/features/scan` (read-only), and `POST /api/features/associate` (`{"path","features"}`, atomic
registry write under `write_body` guard).

### 4.3 Web UI (`#/coverage`)

One-click wild-file scan, boundary/exclusion viewer, six separated metric tiles, multi-select wild-file linker, stale-reference table, and initiative/consistency overview.

## 5. Landing Note: `t559u` (`0cb7eece3`), 2026-11-23

Records the gate-accepted landing over the ungated `0cb7eece` owner push via `spawn mission push --gated` without altering `in_scope` file counts.
