# D6 CAS Format Contract (`d6-cas-v1`)

> **Status**: Phase 0 Frozen Contract (Master Issue [#113](https://github.com/thinkseek/spawn/issues/113) Decision D6, Fine Item 7, and Comment #6 Layout Erratum) + Phase 4 Runtime Wiring & Reversible Cutover (PRs #123–#153).
> **Reference Implementation & Golden Vectors**: [`crates/spawn-cas/`](../crates/spawn-cas/) and [`crates/spawn-cas/testdata/d6-cas-v1/`](../crates/spawn-cas/testdata/d6-cas-v1/) (landed in PR #115 at commit `9754ad18`).
> Where this document and `crates/spawn-cas/testdata/d6-cas-v1/` disagree, the golden fixtures win.

## 1. Content Addressing & Hash Algorithm

- **Single Frozen Algorithm (`sha256`)**: `sha256:<64 lowercase hex>` (`Algo::Sha256`). BLAKE3 and unprefixed digests are rejected (`CasError::BadDigest`), preserving Go `CGO_ENABLED=0` + Rust
  `#![forbid(unsafe_code)]` parity.
- **Logical vs. Physical Separation**: Logical objects (`blob`, `spawn-tree-v1`, `spawn-snapshot-v1`, `manifest-v1`, `tree_sha256_v1`) always hash complete unchunked bytes. Files `> CHUNK_MAX`
  (4 MiB) split via FastCDC v1 into `objects/sha256/` blobs indexed at `chunk-index/sha256/<2 hex>/<file hex>` (Go only reads indexes and verifies chunk SHA-256).
- **No Type Inference from Raw Bytes**: Every write/read verifies raw SHA-256; semantic types flow top-down from PG (`spawn_snapshots`, `spawn_refs`) with explicit magic headers.

## 2. On-Disk Directory Layout & Comment #6 Erratum

```text
<cas>/.spawn-cas                          # marker: "spawn-cas v1\n" (CAS_MARKER)
<cas>/objects/sha256/<2 hex>/<64 hex>     # immutable blobs/chunks/trees/snapshots/manifests (0444)
<cas>/chunk-index/sha256/<2 hex>/<64 hex> # spawn-chunks-v1 index for blobs > 4 MiB
<cas>/pins/<owner>/<name>                 # atomic pins; pins/.lock (flock) serializes pin vs GC
<cas>/access/<ns>/sha256/<64 hex>         # per-namespace LRU mtimes
<cas>/tmp/                                # staging/partials; swept past TMP_MAX_AGE (7 days)
```

### Layout Erratum (`chunk-index/` vs `index/`, Issue #113 Comment #6)

Legacy `cas_dedup` wrote `<cas>/index` as a regular file (`EISDIR` / `CasError::NotPlain`), so both Rust (`Store::LAYOUT`) and Go freeze **`chunk-index/sha256/<2 hex>/<file hex>`**.

### Safety & Crash-Only Invariants

Objects/chunk-indexes open with `O_NOFOLLOW | O_NONBLOCK` (rejecting symlinks/specials via `CasError::NotPlain`), non-empty roots without `.spawn-cas` fail (`CasError::NotCas`), and writes stage
in `tmp/`, verify digest, chmod `0444`, and atomically `rename`.

## 3. Namespaces, Durability Barrier & Garbage Collection

### Namespaces (`crates/spawn-cas/src/gc.rs`)

| Namespace Constant | Wire Name | Eviction Policy | Purpose |
| --- | --- | --- | --- |
| `NS_ARTIFACTS` | `artifacts` | LRU (default 20 GiB) | Job artifacts, controller/registry packs |
| `NS_BASE_CACHE` | `base-cache` | LRU (default 50 GiB) | Layer 0 `base/<commit>` caches |
| `NS_BACKUP` | `backup` | Explicit / unquoted by default | Backup staging cache |
| `NS_DATA` | `data` | Explicit / pin-protected | Data snapshots (`manifest-v1`) |
| `NS_CONTEXT` | `context` | LRU (default 1 GiB); open tasks pin theirs (`pins/context/task-<id>`) | `spawn-context-v1` coordination records (`crates/spawn-core/src/coord/`); a copy of the control log, which keeps every record inline and is the truth |
| `NS_TREE` | `tree` | **Persistent (never LRU-evicted)** | Canonical `spawn-tree-v1` & `spawn-snapshot-v1` objects |
| `NS_BLOB` | `blob` | **Persistent (never LRU-evicted)** | File contents & FastCDC chunks referenced by trees |

### Persistent Publish Order (`Store::sync_store` & `refs.journal`)

1. Write chunks (`> 4 MiB`), `chunk-index`, blobs, child-to-root trees, and snapshot.
2. Call `Store::sync_store()` (`syncfs` on Linux) before PG references objects.
3. Commit PG (`spawn_snapshot_record` / `spawn_ref_cas`). Canonical snapshot identity is `(git_oid, tree, parents)` (`project`/`created_at_ms` are first-writer metadata); concurrent identical writes
   return the existing canonical id instead of `23505`, while differing content still raises `23505`.
4. Append + `fsync` `refs.journal` for backup-restore fast-forward reconciliation.

### Single-Owner GC & Fence

Rust `spawn-cas` holds exclusive GC authority under `pins/.lock` (Go never runs GC). Unpinned persistent objects are collected only after **2 consecutive unreachable sweeps** and `age >= 24h`
(`DEFAULT_PERSISTENT_GC_GRACE = 24h`, inclusive; `TMP_MAX_AGE = 7d`). GC fails closed on mismatched PG cluster identity or when PG trails `refs.journal`.

## 4. Canonical Binary Encodings

Unsigned big-endian integers (`u16be`, `u32be`, `u64be`).

### 4.1 `spawn-tree-v1` (`TREE_MAGIC = "spawn-tree-v1\n"`, 14 bytes)

```text
"spawn-tree-v1\n" [14B] | entry_count u32be | repeat: kind u8 ('f'|'x'|'l'|'d'|'g'), name_len u16be, name, id [32B], size u64be
```

- **Kinds**: `'f'` (`100644`), `'x'` (`100755`), `'l'` (`120000`, target bytes): `id = sha256`, `size = len`. `'d'` (`040000`): child tree sha256, `size = 0`. `'g'` (`160000` gitlink): left-aligned
  OID zero-padded to 32 B, `size = 20|32`.
- **Validation**: strictly ascending raw-byte `name`, no duplicates, non-empty `<= u16::MAX`, no `'/'`/`0x00`/`.`/`..`/case-insensitive `.git`, no empty `'d'` subdirs (`empty_tree_digest()` root
  only), encoded size `<= CHUNK_MAX` (4 MiB).

### 4.2 `spawn-snapshot-v1` (`SNAPSHOT_MAGIC = "spawn-snapshot-v1\n"`, 18 bytes)

```text
"spawn-snapshot-v1\n"
"tree sha256:<64 hex>\n"
repeat 0..N (first-parent order): "parent sha256:<64 hex>\n"
"commit <decimal byte length>\n"<commit_body verbatim raw bytes>
```

Preserves commit headers/signatures/message verbatim for exact Git OID projection; encoded size `<= CHUNK_MAX`.

### 4.3 `spawn-chunks-v1` (`CHUNKS_MAGIC = "spawn-chunks-v1\n"`, 16 bytes)

At `<cas>/chunk-index/sha256/<2 hex>/<file_id hex>`:

```text
"spawn-chunks-v1\n" [16B] | file_id [32B] | file_size u64be | chunker u8 (1=FastCDC_v1) | count u32be | repeat: chunk_id [32B], len u32be
```

Requires `sum(len) == file_size`, `1 <= len <= CHUNK_MAX`, and every `chunk_id` present under `objects/sha256/`.

## 5. FastCDC v1 Specification (`chunker = 1`)

- **Bounds**: `CHUNK_MIN = 262_144` (256 KiB), `CHUNK_AVG = 1_048_576` (1 MiB), `CHUNK_MAX = 4_194_304` (4 MiB).
- **Gear Table (`fastcdc_gear_table`)**: `gear[i] = u64::from_be_bytes(sha256(b"spawn-fastcdc-v1" || [i])[0..8])` for `i in 0..=255`.
- **Cut-Point**: if `buf.len() <= CHUNK_MIN` return `buf.len()`; start `fp = 0` at index `CHUNK_MIN` up to `limit = min(buf.len(), CHUNK_MAX)`: `fp = (fp << 1).wrapping_add(gear[b])`; cut at
  `CHUNK_MAX`, or `len < CHUNK_AVG && (fp & 0xFFFF_FC00_0000_0000) == 0`, or `len >= CHUNK_AVG && (fp & 0xFFFF_C000_0000_0000) == 0`, else `limit`.

## 6. Git OID Projection & `GIT_POINTER_THRESHOLD`

`sha1` stays in `Cargo.lock` strictly for `crates/spawn-cas/src/git_oid.rs` boundary projection (`spawn_commit_map`, `Spawn-Head`, bundles), never CAS identity:

- **`GIT_POINTER_THRESHOLD = 104_857_600` (100 MiB)**: blobs `<= 100 MiB` hash `"blob <len>\0" || content`; blobs `> 100 MiB` hash pointer text
  `"spawn-pointer-v1\nsha256:<64 hex>\nsize <decimal len>\n"` (independent of `SPAWN_MAX_FILE_MB`).
- `project_tree_oid` / `project_snapshot_oid` match `git mktree` / `git commit-tree` (`crates/spawn-cas/tests/d6_cas.rs`).

## 7. Cross-Language Golden Vectors (`d6-cas-v1`)

From [`crates/spawn-cas/testdata/d6-cas-v1/manifest.json`](../crates/spawn-cas/testdata/d6-cas-v1/manifest.json):

| Artifact | Content / Parameter | Expected Digest / Git OID |
| --- | --- | --- |
| PRNG payload (`4,500,000 B`) | `seed = 0xd6ca500000000001` | `sha256:0ccaae4305982d0cd0f1cee834881529401c97b0b892d3e2df7b4630c00b9733` |
| FastCDC chunks (`len`) | `1673558`, `1124851`, `1701591` | `chunks.bin`: `sha256:259114546bd73422f09adda871d973c02e9cc486ab707eb8d94146f840dcf0eb` |
| `fastcdc_gear_table()` | `gear[0]` / `gear[255]` | `5c00726f6e53438d` / `b89aa1d6e03c08da` |
| `child_tree.bin` | `spawn-tree-v1` subtree | `sha256:c16775f31b313ba938438cb4171b938ca806bd44d515b509ef9c6599f6c9b1c8` (`git_oid`: `1796849b16126f89e019a42e46cd230a0f1af5f2`) |
| `tree.bin` | `spawn-tree-v1` root | `sha256:b71871a89314f5692d116601867087bbf9c346b06bb642ea3fcee9a43c237f04` (`git_oid`: `15d93bf21d816cb56df8cc24a88924baa258f2ea`) |
| `snapshot.bin` | `spawn-snapshot-v1` | `sha256:8af322720a065f56189fdeaf56f179f9723048fd650dee075796d10579a55930` (`git_oid`: `3cd44f5bc0e4390b9d8a4b2c73640b9ecd330628`) |
| `parent_snapshot` | Parent snapshot | `sha256:471a4bf181250d3c686b9fdcf7408606bbe106d1838dbaf204d678b8bcef5581` (`git_oid`: `bfeffdef1dcffa8384d823138a3ed8369f256044`) |
| `pointer-100mib.bin` | `size = 104857601` (`> 100 MiB`) | `sha256:00671b57af3a04d3b7e0db1cf050b443f63bea02cf444a3b866f66c6604cc990` (`git_oid`: `66718ac288c87df8bde087664ce9ccf7410dd0d5`) |

## 8. Multi-CAS Format Boundary (Issue #113 Safeguard #2)

1. **D6 Host CAS (`spawn-cas`)**: `<cas>/{objects,chunk-index,pins,access,tmp}` + `.spawn-cas`; pure-D6 skips legacy `<cas>/<2 hex>` shards ([`docs/upgrading.md`](./upgrading.md)).
2. **`fm-cas/v1` Backup CAS** ([`docs/storage.md#fm-cas-v1`](./storage.md#fm-cas-v1)): `<store_root>/fm-cas/v1/` with `spawn.cas.v1.*` tags and own `.cas.lock`/`snapshots.json`.
3. **`spawn store` Off-Host Segments**: upload-only encrypted `transcripts/` and `sessions/` under `.json.gpg` manifests, independent of D6 CAS.
4. **Tombstoned `Spawn-Large` Trailer** ([`docs/feature-map.md#universal-file-provenance`](./feature-map.md#universal-file-provenance)): permanently forbidden; large files use `spawn-chunks-v1` + `spawn-pointer-v1`.

## 9. Runtime Configuration, Backend Compatibility & Bounded L1 `tmpfs` Tier

`d6` (`D6Workspace`) is the sole workspace backend when `SPAWN_WORKSPACE_BACKEND` is unset, empty, or `"d6"` ([`spawn-host`](../crates/spawn-host/src/workspace.rs),
[`spawn-cli`](../crates/spawn-cli/src/config.rs)); retired names (`git`, `auto`, `cow`, `overlay`, `d6-shadow`) and legacy roots fail closed (see [`docs/upgrading.md`](./upgrading.md)).

### Environment Contract (`crates/spawn-cli/src/config.rs`)

| Environment Variable | Accepted Values / Type | Default | Semantics |
| --- | --- | --- | --- |
| `SPAWN_WORKSPACE_BACKEND` | `d6` (or unset/empty) | `d6` | Selects pure-Rust `D6Workspace` (`LocalWorkspaceStore`) backed by `.d6/cas`, optional bounded `tmpfs` L1, and PostgreSQL `RefLedger` with zero per-agent `git` working trees; retired values (`git`, `auto`, `cow`, `overlay`, `d6-shadow`) fail closed via `WorkspaceBackend::parse_strict` |
| `SPAWN_D6_CAS_DIR` | Absolute directory path | `<root>/.d6/cas` | Overrides CAS Merkle + `refs.journal` root (`CasMerkleStore::open`) |
| `SPAWN_D6_TMPFS_ROOT` | Absolute directory path | `None` (disk-only Layer 0) | Opts into bounded L1 `tmpfs` upperdir mounting (`<tmpfs_root>/<branch>`) |
| `SPAWN_D6_TMPFS_BUDGET_MB` | Positive integer (`u64 > 0`) | `2048` MiB when `SPAWN_D6_TMPFS_ROOT` is set | Hard host-wide L1 RAM ceiling across admitted active branches |

Invalid paths (relative `SPAWN_D6_CAS_DIR` or `SPAWN_D6_TMPFS_ROOT`) or non-positive `SPAWN_D6_TMPFS_BUDGET_MB` fail closed during startup (`WorkspaceSettings::from_env` / `WorkspaceSettings::peek`).

### Root Backend Compatibility Matrix (`backends_compatible`)

[`claim_root` / `root_backend` / `backends_compatible`](../crates/spawn-host/src/workspace.rs) and `WorkspaceSettings::from_env` enforce strict isolation before opening or creating `.d6/cas`:

| Existing Root Marker / Contents | Requested Backend | Outcome | Notes |
| --- | --- | --- | --- |
| Clean / empty root (`.sources/` and `.transcripts/` allowed) | unset or `d6` | **`d6`** | Claims clean root (`<root>/.spawn-workspace-backend` = `d6`) and binds `.d6/cas/.gc-fence` to PG on startup |
| `d6` (`.spawn-workspace-backend` = `d6` or `.d6/` without legacy checkouts) | unset or `d6` | **`d6`** | Opens existing `D6Workspace` root and checks `.gc-fence` against PG |
| Retired markers (`git`, `auto`, `cow`, `overlay`, `d6-shadow`) or unmarked `.cow/`, `.overlay/`, `.d6-shadow/`, or `.git` workspace checkouts | any | **Refused** | Fails closed in `root_backend` / `WorkspaceBackend::parse_strict` before touching `.d6/cas`; migrate via fresh root or two-step `5fc1aeaa` bridge ([`docs/upgrading.md`](./upgrading.md)) |

### Bounded L1 `tmpfs` Admission & Pressure Policy (`crates/spawn-host/src/d6_workspace.rs`)

- **Host Reserve Floor**: `max(min(64 GiB, total_ram / 2), 15% total_ram)`.
- **Fallback (`L1Admission::FallbackDisk`)**: mounts `<root>/<branch>` on `Disabled`, `HostMemoryBelowReserve`, `BudgetExceeded`, `TmpfsFreeSpaceInsufficient`, or `TmpfsUnavailable`.
- **Pressure & Periodic Flush**: `usage_pct >= 80%` or elapsed `>= 60s` flushes via `flush_l1_workspace` into CAS + PG `RefLedger`; `UsageThreshold` demotes to disk and reclaims quota.

## 10. Border Mirror, Crash-Recovery & Operational Runbook

1. **Startup `.gc-fence` & Migration ([`docs/upgrading.md`](./upgrading.md))**: Fresh `d6` roots write `.spawn-workspace-backend`, initialize `.spawn-cas`, and bind `.gc-fence` to PG
   (`db_system_id`, `db_oid`, `schema_name`). Mismatched DBs or lagging PG fail closed (`GcFenceMismatch` / `GcFenceBehindJournal`). Pre-Purge-1 roots use a fresh root or two-step `5fc1aeaa` cutover.
2. **External Border (`GitBorderAdapter`)**: `export_project`/`export_branch` exports `spawn_refs` (`> 100 MiB` via `spawn-pointer-v1`) to bare repo or `git bundle` (`git fsck --full --strict`).
3. **GC Fence & `refs.journal` Recovery**: `spawn storage reconcile [--root] [--cas-dir] [--reason] [--json]` replays trailing `refs.journal` entries (`seq > pg_latest_ref_seq`, ignoring torn tail)
   until `gc_fence_aligned == true`; `spawn storage gc [--grace-secs >= 1]` runs 2-sweep / `>= 24h` persistent GC; `spawn storage verify-bundle --bundle <new-path>` verifies R2 bundle round-trip
   with symlink-free ancestor checks and reports `local_only_large_files`.
4. **Worker Head Preservation (`D6Workspace::pin_worker_head`)**: Pure-Rust under `<cas_root>/.refs-journal.lock` (zero git subprocesses), validates `refs/spawn/...` names, rejects symlinks and `.git`
   pointers, scans working tree (honoring `.git/info/exclude`), derives from live `branch` snapshot (falling back to `refs/spawn/workers/<branch>/head`), and commits PG first then `refs.journal` with
   retry self-healing.
