# Recoverable Content-Addressed Storage & Deterministic Keys (`fm-cas/v1`)

Specification for `fm-cas/v1` implemented in `crates/spawn-cli/src/backup/recoverable.rs` (`spawn backup cas`). Strictly additive alongside legacy `spawn
backup` (`postgres/`, `bundles/`, `.backup-sync-manifest.json`) and `spawn store` v2 (`transcripts/`, `sessions/`).

## 1. Goals & Granularity

1. **Self-verifying disaster recovery**: preserves POSIX modes, nanosecond `mtime_ns`, symlinks, empty dirs/files, arbitrary binaries, and chunked large files.
2. **First-class Feature-Map preservation**: embeds features, typed relations, bidirectional file associations, boundaries, and provenance in immutable
   snapshots.

### Smallest Independently Recoverable Units

| Unit | Key Prefix | Store Path (`<store>/fm-cas/v1/`) | Purpose |
| --- | --- | --- | --- |
| Content Blob | `fm-cas/v1/blob/sha256/<hex>` | `blobs/<aa>/<hex>` | Regular file `<= chunk_size` (default 4 MiB) |
| Content Chunk | `fm-cas/v1/chunk/sha256/<hex>` | `chunks/<aa>/<hex>` | Fixed-size chunk of file `> chunk_size` (manifest still records whole-file `blob_key`) |
| Symlink Blob | `fm-cas/v1/symlink/sha256/<hex>` | `blobs/sym/<aa>/<hex>` | Exact UTF-8 symlink target (never followed) |
| FM Graph | `fm-cas/v1/fm-graph/sha256/<hex>` | `graphs/<aa>/<hex>.json` | Canonical JSON of features, relations, boundaries, provenance |
| Snapshot Root | `fm-cas/v1/snapshot/sha256/<hex>` | `snapshots/<aa>/<hex>.json` | Immutable manifest binding entries, metadata, parent, FM graph |

## 2. Deterministic Key Derivation & Domain Separation

All keys use domain-separated SHA-256 (64 lowercase hex; binary objects prepend `u64_be(len)` after NUL; zero random UUIDs):

| Key Kind | Formula | String Representation |
| --- | --- | --- |
| `blob_key` | `SHA-256("spawn.cas.v1.blob\0" \|\| u64_be(len) \|\| raw_bytes)` | `fm-cas/v1/blob/sha256/<hex>` |
| `chunk_key` | `SHA-256("spawn.cas.v1.chunk\0" \|\| u64_be(len) \|\| chunk_bytes)` | `fm-cas/v1/chunk/sha256/<hex>` |
| `symlink_blob_key` | `SHA-256("spawn.cas.v1.symlink\0" \|\| u64_be(len) \|\| target_utf8)` | `fm-cas/v1/symlink/sha256/<hex>` |
| `logical_file_id` | `SHA-256("spawn.cas.v1.logical\0" \|\| canonical_posix_path)` | `fm-cas/v1/logical/sha256/<hex>` |
| `fm_graph_key` | `SHA-256("spawn.cas.v1.fm-graph\0" \|\| canonical_json)` | `fm-cas/v1/fm-graph/sha256/<hex>` |
| `snapshot_key` | `SHA-256("spawn.cas.v1.snapshot\0" \|\| canonical_manifest_body)` | `fm-cas/v1/snapshot/sha256/<hex>` |

### Optional Blinded Remote Transport Key

```text
transport_key(master_key, canonical_key) =
    hex(HMAC-SHA256(master_key, "spawn.cas.v1.transport\0" || canonical_key))
```

Deterministic per `(master_key, canonical_key)` across hosts; blinds inner hashes/types on remote object listings while preserving deduplication and `PUT
If-None-Match: *`.

## 3. Versioning & Canonicalization

### Explicit Versioning

Every key carries `fm-cas/v1/` and every JSON object embeds `"schema_version": "fm-cas/v1"`. Breaking changes require a new version prefix/domain tag
(`fm-cas/v2`).

### Canonical POSIX Paths

Repo-relative UTF-8 paths using `/`, no NUL, no leading/trailing `/`, no empty/`.`/`..` segments. `.git` components are skipped on capture and refused on
canonicalization/restore.

### Canonical JSON Encoding

`canonical_json_bytes` sorts all unordered collections (`entries` by `path`, `feature_ids`, `skipped_specials`, `features` by `id`, `relations` by `(from, to,
kind)`, `boundaries.*`), keeps `chunks` ordered by `index`, recursively sorts all JSON object keys lexicographically, and emits compact UTF-8 with no trailing
newline. Wall-clock `recorded_at_ms` lives only in `snapshots.json`, never in `SnapshotManifestBody`.

## 4. Identity Model: Blob vs. Logical File vs. Snapshot Membership

1. **Blob Identity (`blob_key` / `symlink_blob_key`)**: immutable bytes deduplicated across paths.
2. **Logical File Identity (`logical_file_id`)**: canonical repo path.
3. **Snapshot Membership (`snapshot_key` + `entries[]`)**: binds `(logical_file_id, blob_key, metadata, feature_ids)` along `parent_snapshot_key`.

### Rename Detection Across Snapshots

With `--parent <snapshot-key>`, newly appearing `logical_file_id`s matching a disappeared content key record `renamed_from` (lexicographically smallest
disappeared path first) with zero new blob writes.

## 5. Schemas

### Snapshot Manifest (`fm-cas/v1/snapshots/<aa>/<digest>.json`)

```json
{
  "snapshot_key": "fm-cas/v1/snapshot/sha256/<64-hex>",
  "schema_version": "fm-cas/v1",
  "chunk_size": 4194304,
  "parent_snapshot_key": "fm-cas/v1/snapshot/sha256/<64-hex>",
  "fm_graph_key": "fm-cas/v1/fm-graph/sha256/<64-hex>",
  "entries": [{
    "path": "bin/tool.sh", "logical_file_id": "...", "kind": "regular",
    "mode": 493, "mtime_ns": 1750000000123456789, "size": 17,
    "blob_key": "...", "renamed_from": null, "feature_ids": ["core-storage"]
  }],
  "skipped_specials": [{ "path": "run/ctrl.sock", "kind": "socket" }],
  "unsupported_semantics": {
    "posix_acls": "not_preserved", "extended_attributes": "not_preserved",
    "hardlink_inodes": "restored_as_independent_files_sharing_blob_key",
    "special_files": "skipped_and_recorded_in_skipped_specials",
    "uid_gid_ownership": "not_preserved_non_root_restore",
    "ctime_and_birthtime": "not_preserved"
  },
  "compatibility": { "namespace": "fm-cas/v1", "legacy_areas_untouched": [".backup-sync-manifest.json", "bundles/", "postgres/", "sessions/", "transcripts/"] }
}
```

### Feature-Map Graph Snapshot (`fm-cas/v1/graphs/<aa>/<digest>.json`)

`{schema_version, features: [{id, title, summary, parent_id, files: [{path, status}], provenance: [{kind, reference, title, url}]}], relations: [{from, to,
kind}], boundaries: {include_roots, exclude_globs}}`.
- Relation kinds: `parent_of`, `depends_on`, `implements`, `verifies`, `related_to`.
- File association statuses: `present`, `external`, `missing`.

## 6. Supported vs. Unsupported Restore Semantics

### Preserved & Restored

- Canonical POSIX `path`; kinds `regular`, `directory` (incl. empty), `symlink`.
- `mode & 0o777` (strips setuid/setgid/sticky `0o7000`; applied after `mtime_ns`, reverse-depth on dirs).
- Nanosecond `mtime_ns` (incl. pre-1970; `utimensat(..., AT_SYMLINK_NOFOLLOW)` on dirs/symlinks so `snapshot -> restore -> re-snapshot` reproduces
  `snapshot_key`).
- Exact raw bytes (`O_NOFOLLOW` + single-fd `fstat` + size-drift check), exact UTF-8 symlink targets (validated against escaping/loops), and complete
  `FmGraphSnapshot` + bidirectional `entry.feature_ids`.

### Explicitly Unsupported (Encoded in `unsupported_semantics`)

POSIX ACLs, `xattr`, hardlink inode sharing (restored as independent files sharing one `blob_key`), special files (FIFOs/sockets/devices → `skipped_specials`),
UID/GID ownership, and `ctime`/`birthtime`.

## 7. Integrity, Failure Modes & Concurrency Guarantees

### Corruption & Missing Object Detection

`verify` and `restore` open `--store` strictly read-only (`CasStore::open_read_only`) and pre-flight verify:
1. `snapshot_key`, strict schema (`deny_unknown_fields`, `chunk_size > 0`), and exact canonical manifest bytes on disk.
2. `parent_snapshot_key` syntax & non-self-parent (parent object not required locally).
3. `fm_graph_key`, canonical graph bytes, unique IDs, acyclic `parent_id`/`parent_of`/`depends_on`, and bidirectional `entries[] <-> present` consistency.
4. Per-entry invariants (mode `<= 0o777`, no path hierarchy collisions, size consistency per `blob_key`) and every blob, chunk (including whole-file
   reassembly), and symlink blob hash. Any defect returns `CasError` naming key + affected paths.

### Atomic Commits, Concurrent Writers & Crash Recovery

Objects stage in `fm-cas/v1/staging/.tmp-<pid>-<seq>`, `sync_all()`, and commit via write-once hard link + dir `fsync` (rename fallback only if hard links
unsupported). Existing target objects are re-hashed to catch pre-existing corruption. `snapshots.json` updates under `fm-cas/v1/.cas.lock` via atomic rename.
`sweep_staging` cleans dead-PID regular `.tmp-*` files only.

### Restore Target Safety & Rollback

Pre-flight validates `--restore-fm` (non-existent via `lstat`, disjoint from `--into`), refuses non-empty/non-dir/symlink `--into`, rejects
traversal/`.git`/absolute/escaping/looping symlinks (up to 40 hops), restores dirs → files → symlinks → reverse-depth dir `mtime_ns`+modes, and cleans up
partial state (incl. `0o555` dirs) on any mid-restore error.

## 8. Known & Remaining Limitations (Honest Scope of `fm-cas/v1`)

1. Fixed-size chunking (4 MiB), not FastCDC.
2. `snapshot_key` hashes `mtime_ns`/`mode` (coarser FS or cross-OS symlink modes alter `snapshot_key`, not blob/chunk/graph keys).
3. Case-insensitive / Unicode-normalizing targets refuse collisions via `create_new` + rollback.
4. Single-host POSIX locking / PID namespace (no shared mutable NFS/SMB stores).
5. Content-only `--parent` rename heuristic; parent snapshot not required locally.
6. No local GC or local encryption-at-rest; absolute/escaping symlinks refused on restore; non-UTF-8 paths rejected at snapshot time.

## 9. CLI Reference

```bash
spawn backup cas snapshot --source <dir> --store <dir> [--fm-graph <file>] [--parent <key>] [--json]
spawn backup cas verify   --store <dir> --snapshot <key> [--json]
spawn backup cas restore  --store <dir> --snapshot <key> --into <dir> [--restore-fm <file>] [--json]
spawn backup cas key-of   --file <path> [--logical-path <rel-path>] [--json]
```

## 10. Legacy Coexistence & Multi-Machine Replication (`t567u` / `t568u`)

### Non-Destructive Coexistence

All state lives under `<store_root>/fm-cas/v1/`; existing `spawn backup` and `spawn store` paths remain untouched.

### Bridging to Multi-Machine Replication (`t567u` / `t568u`)

Content-derived canonical keys yield zero-coordination cross-host deduplication, delta sync by missing-key set difference, and zero-plaintext-oracle R2 upload
via `transport_key` + `PUT If-None-Match: *`.
