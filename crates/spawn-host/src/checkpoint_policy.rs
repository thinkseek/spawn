//! Pre-commit verifiable workspace checkpoint capture, credential/cache/build
//! exclusion, per-file digest verification, safe corruption fallback,
//! non-destructive fork/rollback, and isolated restore drills (`#736`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use spawn_cas::{
    CasError, CommitActor, CommitIntent, CommitObject, CommitOrigin, Digest, NS_BLOB, OnDamage,
    Store, Tree, TreeEntry, TreeEntryKind, TreeMutation, WorkBoundary, WorkChange,
    empty_tree_digest, sha256_of, sha256_reader,
};
use spawn_core::redact::redact;

use crate::cas_merkle::{
    BUILD_OUTPUT, CasMerkleStore, D6RefKind, D6StoreError, PublishCommitV2Request,
    PublishedSnapshot, RefLedger, TrackedSetPolicy,
};
use crate::workspace_rules::{DEFAULT_MAX_FILE_BYTES, ENGINE_RUNTIME_FILES};

/// Standard `CACHEDIR.TAG` header prefix defined by the Cache Directory Tagging
/// Specification.
const CACHEDIR_TAG_PREFIX: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// Maximum file size scanned for inline credential material (1 MiB).
const MAX_SECRET_SCAN_BYTES: u64 = 1024 * 1024;

/// Maximum Merkle tree depth inspected during verification.
const MAX_VERIFY_TREE_DEPTH: usize = 128;

/// Directory names always excluded as untracked build caches or build artifacts
/// when capturing a verifiable workspace checkpoint.
pub const CHECKPOINT_BUILD_CACHE_DIRS: &[&str] = &[
    "target",
    ".spawn",
    ".zig-cache",
    "zig-out",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".cache",
    ".cargo",
    ".next",
    ".nuxt",
    ".turbo",
    ".parcel-cache",
    ".gradle",
    "dist",
    "build",
    "out",
    "coverage",
    ".tox",
];

/// Closed reason classifying why a workspace path was excluded from a
/// verifiable checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CheckpointExclusionReason {
    /// Excluded because its filename or directory matches a credential/secret pattern.
    CredentialPath {},
    /// Excluded because file contents triggered credential/secret detection.
    CredentialContent {},
    /// Excluded as a build or dependency cache directory (`CACHEDIR.TAG`, `.cache`, etc.).
    BuildCache {},
    /// Excluded as a build output artifact (`target`, `dist`, `build`, `*.o`, etc.).
    BuildArtifact {},
    /// Excluded as an engine-private runtime state file.
    EngineRuntime {},
    /// Excluded by `.gitignore` or repository exclude rules.
    GitIgnore {},
    /// Excluded because file size exceeded the workspace single-file cap.
    Oversized {},
}

/// Closed classification of a tracked file delta relative to the base tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TrackedDiffKind {
    /// Tracked file content or mode changed relative to base.
    Modified {},
    /// Tracked file present in base was deleted in workspace.
    Deleted {},
}

/// One tracked file change captured in a verifiable checkpoint manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedFileDiff {
    /// Repository-relative POSIX path.
    pub path: String,
    /// Kind of tracked change.
    pub change: TrackedDiffKind,
    /// Base tree blob digest (`sha256:...`).
    pub base_digest: String,
    /// New blob digest (`sha256:...`), or `None` when deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_digest: Option<String>,
}

/// One allowed untracked file captured in a verifiable checkpoint manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncludedUntrackedFile {
    /// Repository-relative POSIX path.
    pub path: String,
    /// Content digest (`sha256:...`).
    pub digest: String,
    /// Uncompressed file size in bytes.
    pub size_bytes: u64,
}

/// One workspace path excluded during verifiable checkpoint capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcludedCheckpointEntry {
    /// Repository-relative POSIX path.
    pub path: String,
    /// Explicit closed exclusion reason.
    pub reason: CheckpointExclusionReason,
}

/// Closed status of one verification/acceptance step recorded in a checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VerificationStepStatus {
    /// Step passed against the captured state.
    Passed {},
    /// Step failed against the captured state.
    Failed {},
    /// Step has not yet been executed.
    Pending {},
    /// Step was intentionally skipped.
    Skipped {},
}

/// One acceptance or test verification item recorded alongside a checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationProgressItem {
    /// Human-readable check or test name.
    pub name: String,
    /// Closed execution status.
    pub status: VerificationStepStatus,
    /// Optional CAS digest of evidence output/log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_digest: Option<String>,
}

/// Task context persisted inside a verifiable checkpoint manifest so any
/// successor host or authorized model can continue without guessing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointTaskContext {
    /// Optional task numeric ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<i64>,
    /// Optional mission identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mission_id: Option<String>,
    /// Primary task goal.
    pub goal: String,
    /// Non-negotiable constraints, invariants, or file-lease boundaries.
    #[serde(default)]
    pub constraints: Vec<String>,
    /// Optional data-boundary tag (e.g. cell/project boundary).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_boundary: Option<String>,
    /// Engine name active when the checkpoint was captured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Model identifier active when the checkpoint was captured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Canonical CAS-stored manifest (`context_bundle_digest`) describing a
/// pre-commit verifiable workspace checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiableCheckpointManifest {
    /// Format version (`1`).
    pub version: u32,
    /// Root `spawn-commit-v2` / `spawn-snapshot-v1` digest (`sha256:...`).
    pub snapshot_digest: String,
    /// Root `spawn-tree-v1` digest (`sha256:...`).
    pub tree_digest: String,
    /// Base snapshot digest this checkpoint built upon, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_snapshot_digest: Option<String>,
    /// Tracked file modifications and deletions relative to base.
    pub tracked_diffs: Vec<TrackedFileDiff>,
    /// Allowed untracked files included in the checkpoint tree.
    pub untracked_included: Vec<IncludedUntrackedFile>,
    /// Paths excluded (credentials, caches, build artifacts, ignored, oversized).
    pub excluded: Vec<ExcludedCheckpointEntry>,
    /// Required task context (goal, constraints, boundary, engine/model).
    pub task_context: CheckpointTaskContext,
    /// Acceptance/test verification progress recorded at checkpoint time.
    pub verification_progress: Vec<VerificationProgressItem>,
    /// Unix millisecond timestamp when captured.
    pub recorded_at_ms: i64,
}

/// Closed integrity verdict returned by [`verify_checkpoint_migration_ready`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CheckpointIntegrity {
    /// Every snapshot, tree, file blob, chunk, and context object verified by SHA-256.
    Verified {
        /// Total verified files/symlinks in the workspace tree.
        verified_files: usize,
        /// Total verified payload bytes across all files in the tree.
        total_bytes: u64,
        /// Whether a valid `VerifiableCheckpointManifest` context bundle was verified.
        manifest_present: bool,
    },
    /// Root tree parsed, but one or more blobs/subtrees/context objects are missing or damaged.
    Partial {
        /// Count of intact files whose SHA-256 verified cleanly.
        verified_files: usize,
        /// Missing CAS digests (`sha256:...`).
        missing_digests: Vec<String>,
        /// Corrupted CAS digests (`sha256:...`) that failed SHA-256 verification.
        corrupted_digests: Vec<String>,
        /// Workspace paths affected by missing or damaged objects.
        affected_paths: Vec<String>,
        /// Honest human-readable description of what can and cannot be recovered.
        recoverable_scope: String,
    },
    /// Snapshot or root tree itself is missing or corrupted.
    Unrecoverable {
        /// Explicit failure reason.
        reason: String,
        /// Missing CAS digests.
        missing_digests: Vec<String>,
        /// Corrupted CAS digests.
        corrupted_digests: Vec<String>,
    },
}

/// Result of pre-migration or pre-restore checkpoint digest verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointVerification {
    /// Snapshot digest verified.
    pub snapshot_digest: String,
    /// Tree digest verified (from snapshot header or expectation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree_digest: Option<String>,
    /// Closed integrity verdict.
    pub integrity: CheckpointIntegrity,
    /// Parsed manifest if `context_bundle_digest` was present and verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<VerifiableCheckpointManifest>,
}

impl CheckpointVerification {
    /// Migration is permitted ONLY when every single object and digest verified cleanly.
    pub fn is_migration_allowed(&self) -> bool {
        matches!(self.integrity, CheckpointIntegrity::Verified { .. })
    }
}

/// Result of verifying every materialized file on a destination host against a
/// checkpoint's expected `spawn-tree-v1` digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaterializedVerification {
    /// Expected root tree digest.
    pub tree_digest: String,
    /// Number of files/symlinks verified byte-for-byte by SHA-256.
    pub verified_files: usize,
    /// Total verified bytes on disk.
    pub total_bytes: u64,
    /// Expected paths missing on disk.
    pub missing_files: Vec<String>,
    /// Paths whose on-disk SHA-256 did not match the tree digest.
    pub mismatched_files: Vec<String>,
    /// Credential paths detected in the materialized tree (must always be empty).
    pub credential_leaks: Vec<String>,
}

impl MaterializedVerification {
    /// True only when every expected file is present, digest-matched, and credential-free.
    pub fn is_clean(&self) -> bool {
        self.missing_files.is_empty()
            && self.mismatched_files.is_empty()
            && self.credential_leaks.is_empty()
    }
}

/// One candidate confirmed checkpoint evaluated in newest-to-oldest order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointCandidate {
    /// Optional monotonic turn sequence (remote checkpoints).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_seq: Option<u64>,
    /// Optional lease epoch (remote checkpoints).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_epoch: Option<u64>,
    /// Snapshot digest (`sha256:...`).
    pub snapshot_digest: String,
    /// Expected root tree digest (`sha256:...`).
    pub tree_digest: String,
    /// Optional context bundle digest (`sha256:...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_bundle_digest: Option<String>,
    /// Optional transcript tail digest (`sha256:...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_tail_digest: Option<String>,
    /// Confirmation timestamp in Unix milliseconds.
    pub recorded_at_ms: i64,
}

/// Record of a damaged candidate checkpoint skipped during fallback selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DamagedCheckpoint {
    /// Snapshot digest of the skipped checkpoint.
    pub snapshot_digest: String,
    /// Optional turn sequence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_seq: Option<u64>,
    /// Closed integrity failure details.
    pub integrity: CheckpointIntegrity,
}

/// Closed selection result returned by [`select_valid_checkpoint`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CheckpointSelection {
    /// The newest confirmed checkpoint verified completely intact.
    LatestValid {
        /// Selected newest checkpoint.
        candidate: CheckpointCandidate,
        /// Full verification proof.
        verification: CheckpointVerification,
    },
    /// One or more newer checkpoints were damaged; safely fell back to a valid predecessor.
    FallbackToPreviousValid {
        /// Selected earlier valid checkpoint.
        chosen: CheckpointCandidate,
        /// Full verification proof of the chosen fallback.
        verification: CheckpointVerification,
        /// Newer checkpoints that failed digest verification and were skipped.
        skipped_damaged: Vec<DamagedCheckpoint>,
    },
    /// No confirmed checkpoint in the candidate chain passed verification.
    NoneValid {
        /// Every inspected damaged checkpoint.
        damaged: Vec<DamagedCheckpoint>,
    },
}

/// Output of [`capture_verifiable_checkpoint`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturedVerifiableCheckpoint {
    /// Published D6 snapshot metadata.
    pub snapshot_digest: String,
    /// Root tree digest (`sha256:...`).
    pub tree_digest: String,
    /// Projected 40-hex Git OID.
    pub git_oid: String,
    /// CAS digest storing the serialized [`VerifiableCheckpointManifest`].
    pub context_bundle_digest: String,
    /// Ledger ref log sequence number.
    pub ref_seq: u64,
    /// The captured manifest.
    pub manifest: VerifiableCheckpointManifest,
    /// Pre-migration verification proof (guaranteed `Verified`).
    pub verification: CheckpointVerification,
}

/// Outcome of a non-destructive branch fork from a verified checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointForkOutcome {
    /// Newly created branch ref name.
    pub new_branch: String,
    /// Snapshot digest the forked branch points to.
    pub snapshot_digest: String,
    /// Tree digest of the forked branch.
    pub tree_digest: String,
    /// True if corruption forced fallback to an earlier valid checkpoint.
    pub fallback_used: bool,
    /// Skipped damaged checkpoints, if any.
    pub skipped_damaged: Vec<DamagedCheckpoint>,
    /// Verification proof of the forked checkpoint.
    pub verification: CheckpointVerification,
}

/// Outcome of a non-destructive rollback (append-only revert commit) to a
/// verified checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointRollbackOutcome {
    /// Branch rolled back via non-destructive revert commit.
    pub branch: String,
    /// Previous head snapshot preserved as the revert commit's parent.
    pub preserved_head_snapshot: String,
    /// New revert commit snapshot digest now at branch head.
    pub revert_snapshot_digest: String,
    /// Restored target checkpoint snapshot digest.
    pub target_checkpoint_snapshot: String,
    /// Restored target tree digest.
    pub restored_tree_digest: String,
    /// True if corruption forced fallback to an earlier valid checkpoint.
    pub fallback_used: bool,
    /// Skipped damaged checkpoints, if any.
    pub skipped_damaged: Vec<DamagedCheckpoint>,
}

/// Structured report produced by [`run_checkpoint_restore_drill`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointDrillReport {
    /// Snapshot digest restored in the drill.
    pub selected_snapshot_digest: String,
    /// Tree digest restored in the drill.
    pub selected_tree_digest: String,
    /// True if the newest checkpoint was damaged and drill safely fell back.
    pub fallback_used: bool,
    /// Newer checkpoints skipped due to missing or corrupted objects.
    pub skipped_damaged: Vec<DamagedCheckpoint>,
    /// Per-file on-disk verification report inside the isolated drill directory.
    pub materialized: MaterializedVerification,
}

/// Parameters for [`capture_verifiable_checkpoint`].
pub struct CaptureCheckpointRequest<'a> {
    /// Project identifier in `RefLedger`.
    pub project: &'a str,
    /// Target branch or checkpoint ref name (e.g. `agent/task-1` or `wip/ckpt-1`).
    pub ref_name: &'a str,
    /// Ref kind in `RefLedger`.
    pub ref_kind: D6RefKind,
    /// Workspace directory to scan.
    pub workspace_dir: &'a Path,
    /// Base snapshot digest (optional parent commit).
    pub base_snapshot: Option<&'a Digest>,
    /// Base tree digest (tracked file baseline).
    pub base_tree: Option<&'a Digest>,
    /// Main tree digest (used for tracked-in-both checks).
    pub main_tree: Option<&'a Digest>,
    /// Expected current snapshot on `ref_name` for optimistic CAS ref update.
    pub expected_ref: Option<&'a Digest>,
    /// Commit actor metadata.
    pub actor: CommitActor,
    /// Human-readable checkpoint summary/message.
    pub message: String,
    /// Required task context persisted inside the checkpoint manifest.
    pub task_context: CheckpointTaskContext,
    /// Verification/acceptance progress persisted inside the checkpoint manifest.
    pub verification_progress: Vec<VerificationProgressItem>,
    /// Maximum allowed single-file size (defaults to [`DEFAULT_MAX_FILE_BYTES`] when `None`).
    pub max_file_bytes: Option<u64>,
    /// Unix millisecond timestamp for the commit and manifest.
    pub now_ms: i64,
}

/// Returns true if `dir` carries a valid `CACHEDIR.TAG` marker file (rejecting symlinks).
pub fn is_cachedir_tagged(dir: &Path) -> bool {
    let tag_path = dir.join("CACHEDIR.TAG");
    let Ok(meta) = fs::symlink_metadata(&tag_path) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let Ok(mut file) = fs::File::open(&tag_path) else {
        return false;
    };
    let mut buf = [0u8; 43];
    file.read_exact(&mut buf).is_ok() && buf == CACHEDIR_TAG_PREFIX
}

/// Returns `Some(reason)` if a path segment or file extension identifies a
/// build cache or build artifact directory/file.
pub fn classify_build_or_cache_path(
    rel_path: &str,
    is_dir: bool,
) -> Option<CheckpointExclusionReason> {
    let lower = rel_path.to_ascii_lowercase();
    for segment in lower.split('/') {
        if BUILD_OUTPUT.contains(&segment)
            || matches!(segment, "dist" | "build" | "out" | "zig-out")
        {
            return Some(CheckpointExclusionReason::BuildArtifact {});
        }
        if CHECKPOINT_BUILD_CACHE_DIRS.contains(&segment) || segment.ends_with(".egg-info") {
            return Some(CheckpointExclusionReason::BuildCache {});
        }
    }
    if !is_dir {
        let file_name = lower.rsplit('/').next().unwrap_or(&lower);
        let ext = Path::new(file_name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default();
        if matches!(
            ext,
            "o" | "a" | "so" | "dylib" | "pyc" | "pyo" | "class" | "rlib" | "rmeta" | "tsbuildinfo"
        ) {
            return Some(CheckpointExclusionReason::BuildArtifact {});
        }
    }
    None
}

/// Returns true when `rel_path` matches a known credential, private key, or
/// secret configuration filename/directory.
pub fn is_credential_path(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    let segments: Vec<&str> = lower.split('/').collect();
    if segments
        .iter()
        .any(|seg| matches!(*seg, ".ssh" | ".gnupg" | ".aws" | ".kube"))
    {
        return true;
    }
    let Some(&file_name) = segments.last() else {
        return false;
    };
    if file_name == ".env"
        || (file_name.starts_with(".env.")
            && !matches!(
                file_name,
                ".env.example" | ".env.sample" | ".env.template" | ".env.dist"
            ))
    {
        return true;
    }
    if matches!(
        file_name,
        "id_rsa"
            | "id_ed25519"
            | "id_ecdsa"
            | "id_dsa"
            | ".netrc"
            | ".npmrc"
            | ".pypirc"
            | ".pgpass"
            | "credentials.json"
            | "secrets.json"
            | "secrets.yaml"
            | "secrets.yml"
            | "master.key"
    ) {
        return true;
    }
    let ext = Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    if file_name.starts_with("service-account") && ext == "json" {
        return true;
    }
    matches!(ext, "pem" | "key" | "p12" | "pfx" | "jks" | "kdbx")
}

/// Returns true when `bytes` contain recognizable credential/secret material
/// detected by [`spawn_core::redact::redact`] or PEM private-key headers.
/// Scans both prefix and suffix windows when payloads exceed [`MAX_SECRET_SCAN_BYTES`],
/// and decodes lossily so non-UTF-8 files cannot evade detection.
pub fn contains_credential_material(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let half = (MAX_SECRET_SCAN_BYTES / 2) as usize;
    if bytes.len() as u64 > MAX_SECRET_SCAN_BYTES {
        return scan_credential_window(&bytes[..half])
            || scan_credential_window(&bytes[bytes.len() - half..]);
    }
    scan_credential_window(bytes)
}

fn scan_credential_window(window: &[u8]) -> bool {
    let text = String::from_utf8_lossy(window);
    if text.contains("-----BEGIN ") && text.contains("PRIVATE KEY-----") {
        return true;
    }
    redact(&text) != text
}

fn file_contains_credential_material(path: &Path, size: u64) -> Result<bool, D6StoreError> {
    use std::io::{Seek, SeekFrom};
    if size == 0 {
        return Ok(false);
    }
    if size <= MAX_SECRET_SCAN_BYTES {
        let raw = fs::read(path)?;
        return Ok(contains_credential_material(&raw));
    }
    let window_u64 = MAX_SECRET_SCAN_BYTES / 4;
    let window = usize::try_from(window_u64).unwrap_or(256 * 1024);
    let mut file = fs::File::open(path)?;
    let mut head = vec![0u8; window];
    let n_head = file.read(&mut head)?;
    if scan_credential_window(&head[..n_head]) {
        return Ok(true);
    }
    file.seek(SeekFrom::Start(size.saturating_sub(window_u64)))?;
    let mut tail = vec![0u8; window];
    let n_tail = file.read(&mut tail)?;
    Ok(scan_credential_window(&tail[..n_tail]))
}

fn is_engine_runtime_path(rel_path: &str) -> bool {
    ENGINE_RUNTIME_FILES.iter().any(|prefix| {
        rel_path == *prefix
            || rel_path
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

struct CaptureAcc {
    mutations: Vec<TreeMutation>,
    seen_paths: BTreeSet<Vec<u8>>,
    tracked_diffs: Vec<TrackedFileDiff>,
    untracked_included: Vec<IncludedUntrackedFile>,
    excluded_map: BTreeMap<String, CheckpointExclusionReason>,
}

impl CaptureAcc {
    fn record_upsert(
        &mut self,
        rel_bytes: &[u8],
        rel_str: String,
        kind: TreeEntryKind,
        stored_digest: &Digest,
        stored_size: u64,
        prev: Option<&TreeEntry>,
    ) {
        self.seen_paths.insert(rel_bytes.to_vec());
        if let Some(prev) = prev {
            let prev_digest = Digest::from_raw_sha256(prev.id);
            if prev.kind != kind || prev.id != stored_digest.as_bytes() || prev.size != stored_size
            {
                self.mutations.push(TreeMutation::Upsert {
                    path: split_rel(rel_bytes),
                    kind,
                    id: stored_digest.as_bytes(),
                    size: stored_size,
                });
                self.tracked_diffs.push(TrackedFileDiff {
                    path: rel_str,
                    change: TrackedDiffKind::Modified {},
                    base_digest: prev_digest.to_string(),
                    new_digest: Some(stored_digest.to_string()),
                });
            }
        } else {
            self.mutations.push(TreeMutation::Upsert {
                path: split_rel(rel_bytes),
                kind,
                id: stored_digest.as_bytes(),
                size: stored_size,
            });
            self.untracked_included.push(IncludedUntrackedFile {
                path: rel_str,
                digest: stored_digest.to_string(),
                size_bytes: stored_size,
            });
        }
    }
}

fn ingest_scanned_entry(
    store: &CasMerkleStore,
    req: &CaptureCheckpointRequest<'_>,
    base_map: &BTreeMap<Vec<u8>, TreeEntry>,
    max_file_bytes: u64,
    entry_path: &Path,
    rel_bytes: &[u8],
    acc: &mut CaptureAcc,
) -> Result<(), D6StoreError> {
    let rel_str = std::str::from_utf8(rel_bytes)
        .map_err(|_| D6StoreError::InvalidInput("non-utf8 workspace path".to_string()))?
        .to_string();
    let in_base = base_map.contains_key(rel_bytes);
    if is_credential_path(&rel_str) {
        acc.excluded_map
            .insert(rel_str, CheckpointExclusionReason::CredentialPath {});
        return Ok(());
    }
    if !in_base && let Some(reason) = classify_build_or_cache_path(&rel_str, false) {
        acc.excluded_map.insert(rel_str, reason);
        return Ok(());
    }
    if !in_base && has_cachedir_ancestor(req.workspace_dir, &rel_str) {
        acc.excluded_map
            .insert(rel_str, CheckpointExclusionReason::BuildCache {});
        return Ok(());
    }

    let disk_path = req.workspace_dir.join(entry_path);
    let meta = fs::symlink_metadata(&disk_path)?;
    let prev = base_map.get(rel_bytes);
    if meta.file_type().is_file() {
        let size = meta.len();
        if size > max_file_bytes {
            acc.excluded_map
                .insert(rel_str, CheckpointExclusionReason::Oversized {});
            if in_base {
                acc.seen_paths.insert(rel_bytes.to_vec());
            }
            return Ok(());
        }
        if file_contains_credential_material(&disk_path, size)? {
            acc.excluded_map
                .insert(rel_str, CheckpointExclusionReason::CredentialContent {});
            return Ok(());
        }
        let kind = if meta.permissions().mode() & 0o111 != 0 {
            TreeEntryKind::Executable
        } else {
            TreeEntryKind::File
        };
        let (digest, stored_size) = store.put_file_blob(&disk_path)?;
        acc.record_upsert(rel_bytes, rel_str, kind, &digest, stored_size, prev);
    } else if meta.file_type().is_symlink() {
        let target = fs::read_link(&disk_path)?;
        if is_credential_path(&target.to_string_lossy()) {
            acc.excluded_map
                .insert(rel_str, CheckpointExclusionReason::CredentialPath {});
            return Ok(());
        }
        let (digest, stored_size) = store.put_bytes_blob(target.as_os_str().as_bytes())?;
        acc.record_upsert(
            rel_bytes,
            rel_str,
            TreeEntryKind::Symlink,
            &digest,
            stored_size,
            prev,
        );
    }
    Ok(())
}

fn scan_checkpoint_mutations(
    store: &CasMerkleStore,
    req: &CaptureCheckpointRequest<'_>,
    base_map: &BTreeMap<Vec<u8>, TreeEntry>,
) -> Result<CaptureAcc, D6StoreError> {
    let max_file_bytes = req.max_file_bytes.unwrap_or(DEFAULT_MAX_FILE_BYTES);
    let policy = TrackedSetPolicy {
        base_tree: req.base_tree,
        main_tree: req.main_tree,
        extra_exclude_files: Vec::new(),
    };
    let scanned = store.scan_workspace_tree(req.workspace_dir, &policy)?;
    let scanned_paths: BTreeSet<String> = scanned
        .iter()
        .filter_map(|e| {
            std::str::from_utf8(e.path.as_bytes())
                .ok()
                .map(str::to_string)
        })
        .collect();
    let mut acc = CaptureAcc {
        mutations: Vec::new(),
        seen_paths: BTreeSet::new(),
        tracked_diffs: Vec::new(),
        untracked_included: Vec::new(),
        excluded_map: BTreeMap::new(),
    };
    collect_excluded_entries(
        req.workspace_dir,
        "",
        base_map,
        &scanned_paths,
        &mut acc.excluded_map,
    )?;

    for entry in scanned {
        ingest_scanned_entry(
            store,
            req,
            base_map,
            max_file_bytes,
            entry.path.as_path(),
            entry.path.as_bytes(),
            &mut acc,
        )?;
    }

    for (existing_path, prev) in base_map {
        if !acc.seen_paths.contains(existing_path) {
            acc.mutations.push(TreeMutation::Remove {
                path: split_rel(existing_path),
            });
            acc.tracked_diffs.push(TrackedFileDiff {
                path: String::from_utf8_lossy(existing_path).to_string(),
                change: TrackedDiffKind::Deleted {},
                base_digest: Digest::from_raw_sha256(prev.id).to_string(),
                new_digest: None,
            });
        }
    }
    Ok(acc)
}

/// Scan `workspace_dir`, exclude credentials/caches/build artifacts/ignored/oversized
/// paths, persist tracked diffs + allowed untracked files + manifest into CAS,
/// publish a `CommitV2` checkpoint ref, and verify every content digest before returning.
pub fn capture_verifiable_checkpoint(
    store: &CasMerkleStore,
    ledger: &dyn RefLedger,
    req: &CaptureCheckpointRequest<'_>,
) -> Result<CapturedVerifiableCheckpoint, D6StoreError> {
    let base_digest = req.base_tree.cloned().unwrap_or_else(empty_tree_digest);
    let base_map = store.flatten_tree(&base_digest)?;
    let acc = scan_checkpoint_mutations(store, req, &base_map)?;
    let next_tree = store.apply_mutations(&base_digest, &acc.mutations)?;
    let parents: Vec<Digest> = req.base_snapshot.into_iter().cloned().collect();
    let published = store.publish_commit_v2(
        ledger,
        &PublishCommitV2Request {
            project: req.project,
            ref_name: req.ref_name,
            kind: req.ref_kind,
            expected_ref: req.expected_ref,
            tree: &next_tree,
            parents: &parents,
            actor: &req.actor,
            intent: &CommitIntent {
                origin: CommitOrigin::Work {
                    change: WorkChange::Edit {},
                    boundary: WorkBoundary::Checkpoint {},
                },
                message: req.message.clone(),
                task_id: req.task_context.task_id,
                transcript_ref: None,
            },
            git_compat_body: None,
            created_at_ms: req.now_ms,
            reason: "checkpoint.verifiable",
            landing_task_id: req.task_context.task_id,
        },
    )?;

    let excluded: Vec<ExcludedCheckpointEntry> = acc
        .excluded_map
        .into_iter()
        .map(|(path, reason)| ExcludedCheckpointEntry { path, reason })
        .collect();
    let manifest = VerifiableCheckpointManifest {
        version: 1,
        snapshot_digest: published.snapshot.to_string(),
        tree_digest: published.tree.to_string(),
        base_snapshot_digest: req.base_snapshot.map(ToString::to_string),
        tracked_diffs: acc.tracked_diffs,
        untracked_included: acc.untracked_included,
        excluded,
        task_context: req.task_context.clone(),
        verification_progress: req.verification_progress.clone(),
        recorded_at_ms: req.now_ms,
    };
    let manifest_bytes = serde_json::to_vec(&manifest).map_err(|error| {
        D6StoreError::InvalidInput(format!("encode checkpoint manifest: {error}"))
    })?;
    let context_digest = store.cas().put_bytes(NS_BLOB, &manifest_bytes)?;
    store.cas().sync_store()?;

    let verification = verify_checkpoint_migration_ready(
        store.cas(),
        &published.snapshot,
        Some(&published.tree),
        Some(&context_digest),
        None,
    );
    if !verification.is_migration_allowed() {
        return Err(D6StoreError::InvalidInput(format!(
            "checkpoint failed pre-migration digest verification: {:?}",
            verification.integrity
        )));
    }

    Ok(CapturedVerifiableCheckpoint {
        snapshot_digest: published.snapshot.to_string(),
        tree_digest: published.tree.to_string(),
        git_oid: published.git_oid.to_string(),
        context_bundle_digest: context_digest.to_string(),
        ref_seq: published.ref_seq,
        manifest,
        verification,
    })
}

fn has_cachedir_ancestor(workspace_dir: &Path, rel_path: &str) -> bool {
    let mut cur = workspace_dir.to_path_buf();
    let parts: Vec<&str> = rel_path.split('/').collect();
    for seg in parts.iter().take(parts.len().saturating_sub(1)) {
        cur.push(seg);
        if is_cachedir_tagged(&cur) {
            return true;
        }
    }
    false
}

fn collect_excluded_entries(
    dir: &Path,
    rel_prefix: &str,
    base_map: &BTreeMap<Vec<u8>, TreeEntry>,
    scanned_paths: &BTreeSet<String>,
    excluded: &mut BTreeMap<String, CheckpointExclusionReason>,
) -> Result<(), D6StoreError> {
    let mut entries: Vec<fs::DirEntry> = Vec::new();
    for entry in fs::read_dir(dir)? {
        entries.push(entry?);
    }
    entries.sort_by_key(fs::DirEntry::file_name);

    for entry in entries {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str == ".git" {
            continue;
        }
        let rel = if rel_prefix.is_empty() {
            name_str.to_string()
        } else {
            format!("{rel_prefix}/{name_str}")
        };
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.file_type().is_dir() {
            let has_base_below = {
                let mut prefix = rel.as_bytes().to_vec();
                prefix.push(b'/');
                base_map
                    .range(prefix.clone()..)
                    .next()
                    .is_some_and(|(k, _)| k.starts_with(&prefix))
            };
            if !has_base_below {
                if is_credential_path(&rel) {
                    excluded.insert(rel, CheckpointExclusionReason::CredentialPath {});
                    continue;
                }
                if is_engine_runtime_path(&rel) {
                    excluded.insert(rel, CheckpointExclusionReason::EngineRuntime {});
                    continue;
                }
                if is_cachedir_tagged(&entry.path()) {
                    excluded.insert(rel, CheckpointExclusionReason::BuildCache {});
                    continue;
                }
                if let Some(reason) = classify_build_or_cache_path(&rel, true) {
                    excluded.insert(rel, reason);
                    continue;
                }
            }
            collect_excluded_entries(&entry.path(), &rel, base_map, scanned_paths, excluded)?;
        } else if !scanned_paths.contains(&rel) && !base_map.contains_key(rel.as_bytes()) {
            let reason = if is_credential_path(&rel) {
                CheckpointExclusionReason::CredentialPath {}
            } else if is_engine_runtime_path(&rel) {
                CheckpointExclusionReason::EngineRuntime {}
            } else if let Some(build_reason) = classify_build_or_cache_path(&rel, false) {
                build_reason
            } else {
                CheckpointExclusionReason::GitIgnore {}
            };
            excluded.insert(rel, reason);
        }
    }
    Ok(())
}

fn split_rel(rel: &[u8]) -> Vec<Vec<u8>> {
    rel.split(|&b| b == b'/').map(<[u8]>::to_vec).collect()
}

/// Verify every CAS object belonging to a checkpoint (snapshot envelope, root &
/// child trees, every file blob or chunk-index + chunks, optional context bundle,
/// and optional transcript tail) without mutating CAS.
///
/// Never reports [`CheckpointIntegrity::Verified`] if any object is missing or
/// fails SHA-256 verification.
#[derive(Default)]
struct TreeVerifyAcc {
    seen_trees: BTreeSet<Digest>,
    verified_files: usize,
    total_bytes: u64,
    missing: Vec<String>,
    corrupted: Vec<String>,
    affected_paths: Vec<String>,
}

fn unrecoverable_verification(
    snapshot_digest: &Digest,
    tree_digest: Option<String>,
    reason: String,
    missing_digests: Vec<String>,
    corrupted_digests: Vec<String>,
) -> CheckpointVerification {
    CheckpointVerification {
        snapshot_digest: snapshot_digest.to_string(),
        tree_digest,
        integrity: CheckpointIntegrity::Unrecoverable {
            reason,
            missing_digests,
            corrupted_digests,
        },
        manifest: None,
    }
}

/// Verify every CAS object belonging to a checkpoint (snapshot envelope, root
/// and child trees, every file blob or chunk-index + chunks, optional context
/// bundle, and optional transcript tail) without mutating CAS.
pub fn verify_checkpoint_migration_ready(
    cas: &Store,
    snapshot_digest: &Digest,
    expected_tree_digest: Option<&Digest>,
    context_bundle_digest: Option<&Digest>,
    transcript_tail_digest: Option<&Digest>,
) -> CheckpointVerification {
    let mut acc = TreeVerifyAcc::default();
    let commit_bytes = match cas.read_with(snapshot_digest, OnDamage::Keep) {
        Ok(bytes) => bytes,
        Err(error) => {
            classify_cas_err(
                &error,
                snapshot_digest,
                &mut acc.missing,
                &mut acc.corrupted,
            );
            return unrecoverable_verification(
                snapshot_digest,
                expected_tree_digest.map(ToString::to_string),
                format!("snapshot object unreadable: {error}"),
                acc.missing,
                acc.corrupted,
            );
        }
    };
    let commit_obj = match CommitObject::decode(&commit_bytes) {
        Ok(obj) => obj,
        Err(error) => {
            acc.corrupted.push(snapshot_digest.to_string());
            return unrecoverable_verification(
                snapshot_digest,
                expected_tree_digest.map(ToString::to_string),
                format!("snapshot envelope malformed: {error}"),
                acc.missing,
                acc.corrupted,
            );
        }
    };
    let tree_digest = commit_obj.tree().clone();
    if let Some(expected) = expected_tree_digest
        && *expected != tree_digest
    {
        acc.corrupted.push(tree_digest.to_string());
        return unrecoverable_verification(
            snapshot_digest,
            Some(tree_digest.to_string()),
            format!("snapshot tree digest {tree_digest} does not match expected {expected}"),
            acc.missing,
            acc.corrupted,
        );
    }

    if tree_digest != empty_tree_digest() {
        let root_ok = verify_tree_recursive(cas, &tree_digest, "", 0, &mut acc);
        if !root_ok && acc.verified_files == 0 && acc.affected_paths.is_empty() {
            return unrecoverable_verification(
                snapshot_digest,
                Some(tree_digest.to_string()),
                "root tree object missing or corrupted".to_string(),
                acc.missing,
                acc.corrupted,
            );
        }
    }

    let manifest = verify_optional_attachments(
        cas,
        snapshot_digest,
        &tree_digest,
        context_bundle_digest,
        transcript_tail_digest,
        &mut acc,
    );
    let integrity = if acc.missing.is_empty() && acc.corrupted.is_empty() {
        CheckpointIntegrity::Verified {
            verified_files: acc.verified_files,
            total_bytes: acc.total_bytes,
            manifest_present: manifest.is_some(),
        }
    } else {
        let scope = format!(
            "{} file(s) verified intact; {} missing object(s), {} corrupted object(s) prevent full recovery",
            acc.verified_files,
            acc.missing.len(),
            acc.corrupted.len()
        );
        CheckpointIntegrity::Partial {
            verified_files: acc.verified_files,
            missing_digests: acc.missing,
            corrupted_digests: acc.corrupted,
            affected_paths: acc.affected_paths,
            recoverable_scope: scope,
        }
    };

    CheckpointVerification {
        snapshot_digest: snapshot_digest.to_string(),
        tree_digest: Some(tree_digest.to_string()),
        integrity,
        manifest,
    }
}

fn verify_optional_attachments(
    cas: &Store,
    snapshot_digest: &Digest,
    tree_digest: &Digest,
    context_bundle_digest: Option<&Digest>,
    transcript_tail_digest: Option<&Digest>,
    acc: &mut TreeVerifyAcc,
) -> Option<VerifiableCheckpointManifest> {
    let mut manifest = None;
    if let Some(ctx_digest) = context_bundle_digest {
        match cas.read_with(ctx_digest, OnDamage::Keep) {
            Ok(bytes) => {
                let parsed = serde_json::from_slice::<VerifiableCheckpointManifest>(&bytes).ok();
                let matches_envelope = parsed.as_ref().is_some_and(|m| {
                    m.version == 1
                        && m.snapshot_digest == snapshot_digest.to_string()
                        && m.tree_digest == tree_digest.to_string()
                });
                if matches_envelope {
                    manifest = parsed;
                } else {
                    acc.corrupted.push(ctx_digest.to_string());
                    acc.affected_paths.push("<context_bundle>".to_string());
                }
            }
            Err(error) => {
                classify_cas_err(&error, ctx_digest, &mut acc.missing, &mut acc.corrupted);
                acc.affected_paths.push("<context_bundle>".to_string());
            }
        }
    }
    if let Some(tail_digest) = transcript_tail_digest
        && let Err(error) = cas.verify(tail_digest)
    {
        classify_cas_err(&error, tail_digest, &mut acc.missing, &mut acc.corrupted);
        acc.affected_paths.push("<transcript_tail>".to_string());
    }
    manifest
}

fn verify_tree_recursive(
    cas: &Store,
    tree_digest: &Digest,
    prefix: &str,
    depth: usize,
    acc: &mut TreeVerifyAcc,
) -> bool {
    if depth > MAX_VERIFY_TREE_DEPTH {
        acc.corrupted.push(tree_digest.to_string());
        acc.affected_paths.push(if prefix.is_empty() {
            "<root>".to_string()
        } else {
            prefix.to_string()
        });
        return false;
    }
    if !acc.seen_trees.insert(tree_digest.clone()) {
        return true;
    }
    let tree_bytes = match cas.read_with(tree_digest, OnDamage::Keep) {
        Ok(bytes) => bytes,
        Err(error) => {
            classify_cas_err(&error, tree_digest, &mut acc.missing, &mut acc.corrupted);
            if !prefix.is_empty() {
                acc.affected_paths.push(prefix.to_string());
            }
            return false;
        }
    };
    let Ok(tree) = Tree::decode(&tree_bytes) else {
        acc.corrupted.push(tree_digest.to_string());
        if !prefix.is_empty() {
            acc.affected_paths.push(prefix.to_string());
        }
        return false;
    };

    for entry in &tree.entries {
        let name = String::from_utf8_lossy(&entry.name);
        let rel = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        match entry.kind {
            TreeEntryKind::Dir => {
                let child = Digest::from_raw_sha256(entry.id);
                verify_tree_recursive(cas, &child, &rel, depth + 1, acc);
            }
            TreeEntryKind::File | TreeEntryKind::Executable | TreeEntryKind::Symlink => {
                let blob_digest = Digest::from_raw_sha256(entry.id);
                if verify_blob_or_chunks(cas, &blob_digest, &mut acc.missing, &mut acc.corrupted) {
                    acc.verified_files += 1;
                    acc.total_bytes = acc.total_bytes.saturating_add(entry.size);
                } else {
                    acc.affected_paths.push(rel);
                }
            }
            TreeEntryKind::Gitlink => {
                acc.verified_files += 1;
            }
        }
    }
    true
}

fn verify_blob_or_chunks(
    cas: &Store,
    blob_digest: &Digest,
    missing: &mut Vec<String>,
    corrupted: &mut Vec<String>,
) -> bool {
    if cas.chunk_index_path(blob_digest).exists() {
        match cas.verify_stored_chunk_index(blob_digest) {
            Ok(_) => true,
            Err(error) => {
                classify_cas_err(&error, blob_digest, missing, corrupted);
                false
            }
        }
    } else {
        match cas.verify(blob_digest) {
            Ok(()) => true,
            Err(error) => {
                classify_cas_err(&error, blob_digest, missing, corrupted);
                false
            }
        }
    }
}

fn classify_cas_err(
    error: &CasError,
    digest: &Digest,
    missing: &mut Vec<String>,
    corrupted: &mut Vec<String>,
) {
    if error.is_not_found() {
        missing.push(digest.to_string());
    } else {
        corrupted.push(digest.to_string());
    }
}

fn is_safe_rel_path(rel: &str) -> bool {
    let path = Path::new(rel);
    !rel.is_empty()
        && !path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// Verify every file materialized on disk at `target_dir` against the canonical
/// `spawn-tree-v1` digest in `cas` (per-file SHA-256 check on the new host).
pub fn verify_materialized_workspace(
    cas: &Store,
    tree_digest: &Digest,
    target_dir: &Path,
) -> Result<MaterializedVerification, D6StoreError> {
    let store = CasMerkleStore::from_store(Store::open(cas.root())?);
    let flat = store.flatten_tree(tree_digest)?;
    let mut verified_files = 0usize;
    let mut total_bytes = 0u64;
    let mut missing_files = Vec::new();
    let mut mismatched_files = Vec::new();
    let mut credential_leaks = Vec::new();

    for (rel_bytes, entry) in &flat {
        let rel = String::from_utf8_lossy(rel_bytes).to_string();
        if !is_safe_rel_path(&rel) {
            mismatched_files.push(rel);
            continue;
        }
        if is_credential_path(&rel) {
            credential_leaks.push(rel.clone());
        }
        let disk_path = target_dir.join(&rel);
        let expected = Digest::from_raw_sha256(entry.id);
        match entry.kind {
            TreeEntryKind::File | TreeEntryKind::Executable => {
                let Ok(meta) = fs::symlink_metadata(&disk_path) else {
                    missing_files.push(rel);
                    continue;
                };
                if !meta.file_type().is_file() {
                    mismatched_files.push(rel);
                    continue;
                }
                let Ok(mut file) = fs::File::open(&disk_path) else {
                    missing_files.push(rel);
                    continue;
                };
                let actual = sha256_reader(&mut file)?;
                if actual == expected {
                    verified_files += 1;
                    total_bytes = total_bytes.saturating_add(entry.size);
                } else {
                    mismatched_files.push(rel);
                }
            }
            TreeEntryKind::Symlink => {
                let Ok(meta) = fs::symlink_metadata(&disk_path) else {
                    missing_files.push(rel);
                    continue;
                };
                if !meta.file_type().is_symlink() {
                    mismatched_files.push(rel);
                    continue;
                }
                let Ok(link) = fs::read_link(&disk_path) else {
                    missing_files.push(rel);
                    continue;
                };
                if is_credential_path(&link.to_string_lossy()) {
                    credential_leaks.push(rel.clone());
                }
                let actual = sha256_of(link.as_os_str().as_bytes());
                if actual == expected {
                    verified_files += 1;
                    total_bytes = total_bytes.saturating_add(entry.size);
                } else {
                    mismatched_files.push(rel);
                }
            }
            TreeEntryKind::Gitlink => {
                verified_files += 1;
            }
            TreeEntryKind::Dir => {}
        }
    }

    Ok(MaterializedVerification {
        tree_digest: tree_digest.to_string(),
        verified_files,
        total_bytes,
        missing_files,
        mismatched_files,
        credential_leaks,
    })
}

/// Evaluate `candidates` (newest-first) and return the newest confirmed
/// checkpoint whose full CAS closure passes SHA-256 verification. If the newest
/// checkpoint is damaged or incomplete, safely falls back to the previous valid
/// checkpoint and records every skipped damaged entry.
pub fn select_valid_checkpoint(
    cas: &Store,
    candidates: &[CheckpointCandidate],
) -> CheckpointSelection {
    let mut skipped_damaged = Vec::new();
    for (idx, cand) in candidates.iter().enumerate() {
        let Ok(snap_digest) = Digest::parse(&cand.snapshot_digest) else {
            skipped_damaged.push(DamagedCheckpoint {
                snapshot_digest: cand.snapshot_digest.clone(),
                turn_seq: cand.turn_seq,
                integrity: CheckpointIntegrity::Unrecoverable {
                    reason: "invalid snapshot digest syntax".to_string(),
                    missing_digests: Vec::new(),
                    corrupted_digests: vec![cand.snapshot_digest.clone()],
                },
            });
            continue;
        };
        let tree_digest = Digest::parse(&cand.tree_digest).ok();
        let ctx_digest = cand
            .context_bundle_digest
            .as_deref()
            .and_then(|d| Digest::parse(d).ok());
        let tail_digest = cand
            .transcript_tail_digest
            .as_deref()
            .and_then(|d| Digest::parse(d).ok());

        let verification = verify_checkpoint_migration_ready(
            cas,
            &snap_digest,
            tree_digest.as_ref(),
            ctx_digest.as_ref(),
            tail_digest.as_ref(),
        );
        if verification.is_migration_allowed() {
            if idx == 0 && skipped_damaged.is_empty() {
                return CheckpointSelection::LatestValid {
                    candidate: cand.clone(),
                    verification,
                };
            }
            return CheckpointSelection::FallbackToPreviousValid {
                chosen: cand.clone(),
                verification,
                skipped_damaged,
            };
        }
        skipped_damaged.push(DamagedCheckpoint {
            snapshot_digest: cand.snapshot_digest.clone(),
            turn_seq: cand.turn_seq,
            integrity: verification.integrity,
        });
    }

    CheckpointSelection::NoneValid {
        damaged: skipped_damaged,
    }
}

/// Create a brand-new branch pointing to the newest valid checkpoint in
/// `candidates` (with automatic fallback on corruption). Never overwrites an
/// existing branch or newer commits.
pub fn fork_branch_from_checkpoint(
    store: &CasMerkleStore,
    ledger: &dyn RefLedger,
    project: &str,
    new_branch: &str,
    candidates: &[CheckpointCandidate],
) -> Result<CheckpointForkOutcome, D6StoreError> {
    if ledger
        .list_refs(Some(project))?
        .iter()
        .any(|r| r.name == new_branch)
    {
        return Err(D6StoreError::InvalidInput(format!(
            "fork target branch {new_branch:?} already exists; refusing to overwrite"
        )));
    }
    let (chosen, verification, fallback_used, skipped_damaged) =
        unpack_selection(select_valid_checkpoint(store.cas(), candidates))?;
    let snap = Digest::parse(&chosen.snapshot_digest)
        .map_err(|e| D6StoreError::InvalidInput(e.to_string()))?;

    let _lock = store.lock_refs_journal()?;
    ledger.cas_ref(
        project,
        new_branch,
        D6RefKind::Branch,
        None,
        &snap,
        "checkpoint.fork",
    )?;

    Ok(CheckpointForkOutcome {
        new_branch: new_branch.to_string(),
        snapshot_digest: chosen.snapshot_digest,
        tree_digest: chosen.tree_digest,
        fallback_used,
        skipped_damaged,
        verification,
    })
}

/// Non-destructively roll `branch` back to the newest valid checkpoint in
/// `candidates` by appending a `WorkChange::Revert` `CommitV2` whose parent is
/// the current branch head — newer commits remain intact in history.
pub fn rollback_branch_non_destructive(
    store: &CasMerkleStore,
    ledger: &dyn RefLedger,
    project: &str,
    branch: &str,
    candidates: &[CheckpointCandidate],
    actor: &CommitActor,
    now_ms: i64,
) -> Result<CheckpointRollbackOutcome, D6StoreError> {
    let current_ref = ledger
        .list_refs(Some(project))?
        .into_iter()
        .find(|r| r.name == branch)
        .ok_or_else(|| {
            D6StoreError::InvalidInput(format!("branch {branch:?} not found for rollback"))
        })?;
    let (chosen, _verification, fallback_used, skipped_damaged) =
        unpack_selection(select_valid_checkpoint(store.cas(), candidates))?;
    let target_tree = Digest::parse(&chosen.tree_digest)
        .map_err(|e| D6StoreError::InvalidInput(e.to_string()))?;

    let published: PublishedSnapshot = store.publish_commit_v2(
        ledger,
        &PublishCommitV2Request {
            project,
            ref_name: branch,
            kind: current_ref.kind,
            expected_ref: Some(&current_ref.snapshot),
            tree: &target_tree,
            parents: std::slice::from_ref(&current_ref.snapshot),
            actor,
            intent: &CommitIntent {
                origin: CommitOrigin::Work {
                    change: WorkChange::Revert {},
                    boundary: WorkBoundary::Checkpoint {},
                },
                message: format!(
                    "rollback branch {branch} to verified checkpoint {}",
                    chosen.snapshot_digest
                ),
                task_id: None,
                transcript_ref: None,
            },
            git_compat_body: None,
            created_at_ms: now_ms,
            reason: "checkpoint.rollback",
            landing_task_id: None,
        },
    )?;

    Ok(CheckpointRollbackOutcome {
        branch: branch.to_string(),
        preserved_head_snapshot: current_ref.snapshot.to_string(),
        revert_snapshot_digest: published.snapshot.to_string(),
        target_checkpoint_snapshot: chosen.snapshot_digest,
        restored_tree_digest: published.tree.to_string(),
        fallback_used,
        skipped_damaged,
    })
}

/// Run an isolated checkpoint restore drill: select the newest valid checkpoint
/// (falling back to the previous valid one on corruption), materialize into an
/// empty `drill_dir` without touching any live workspace, and verify every
/// materialized file's SHA-256 digest and credential cleanliness.
pub fn run_checkpoint_restore_drill(
    store: &CasMerkleStore,
    candidates: &[CheckpointCandidate],
    drill_dir: &Path,
) -> Result<CheckpointDrillReport, D6StoreError> {
    if drill_dir.exists() && fs::read_dir(drill_dir)?.next().is_some() {
        return Err(D6StoreError::InvalidInput(format!(
            "restore drill target {} must be empty",
            drill_dir.display()
        )));
    }
    fs::create_dir_all(drill_dir)?;

    let (chosen, _verification, fallback_used, skipped_damaged) =
        unpack_selection(select_valid_checkpoint(store.cas(), candidates))?;
    let tree_digest = Digest::parse(&chosen.tree_digest)
        .map_err(|e| D6StoreError::InvalidInput(e.to_string()))?;

    store.materialize_tree(&tree_digest, drill_dir, None, None)?;
    let materialized = verify_materialized_workspace(store.cas(), &tree_digest, drill_dir)?;
    if !materialized.is_clean() {
        return Err(D6StoreError::InvalidInput(format!(
            "restore drill verification failed: missing={}, mismatched={}, credential_leaks={}",
            materialized.missing_files.len(),
            materialized.mismatched_files.len(),
            materialized.credential_leaks.len()
        )));
    }

    Ok(CheckpointDrillReport {
        selected_snapshot_digest: chosen.snapshot_digest,
        selected_tree_digest: chosen.tree_digest,
        fallback_used,
        skipped_damaged,
        materialized,
    })
}

fn unpack_selection(
    selection: CheckpointSelection,
) -> Result<
    (
        CheckpointCandidate,
        CheckpointVerification,
        bool,
        Vec<DamagedCheckpoint>,
    ),
    D6StoreError,
> {
    match selection {
        CheckpointSelection::LatestValid {
            candidate,
            verification,
        } => Ok((candidate, verification, false, Vec::new())),
        CheckpointSelection::FallbackToPreviousValid {
            chosen,
            verification,
            skipped_damaged,
        } => Ok((chosen, verification, true, skipped_damaged)),
        CheckpointSelection::NoneValid { damaged } => Err(D6StoreError::InvalidInput(format!(
            "no valid confirmed checkpoint available ({} damaged candidate(s))",
            damaged.len()
        ))),
    }
}
