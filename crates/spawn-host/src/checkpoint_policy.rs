//! Pre-commit verifiable workspace checkpoint capture, credential/cache/build exclusion,
//! per-file digest verification, safe corruption fallback, non-destructive fork/rollback,
//! and isolated restore drills.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use spawn_cas::{
    CasError, CommitActor, CommitIntent, CommitObject, CommitOrigin, Digest, MAX_TREE_DEPTH,
    NS_BLOB, OnDamage, Store, Tree, TreeEntry, TreeEntryKind, TreeMutation, WorkBoundary,
    WorkChange, empty_tree_digest, sha256_of, sha256_reader,
};
use spawn_core::redact::redact;

use crate::cas_merkle::{
    BUILD_OUTPUT, CasMerkleStore, D6RefKind, D6StoreError, PublishCommitV2Request,
    PublishedSnapshot, RefLedger, TrackedSetPolicy, has_descendant, split_path,
};
use crate::workspace_rules::{DEFAULT_MAX_FILE_BYTES, ENGINE_RUNTIME_FILES};

const CACHEDIR_TAG_PREFIX: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
const MAX_SECRET_SCAN_BYTES: u64 = 1024 * 1024;
const MAX_VERIFY_TREE_DEPTH: usize = 128;

/// Directory names always excluded as untracked build caches or build artifacts.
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

/// Closed reason classifying why a workspace path was excluded from a checkpoint.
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

/// Task context persisted inside a verifiable checkpoint manifest.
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
    /// Optional data-boundary tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_boundary: Option<String>,
    /// Engine name active when the checkpoint was captured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Model identifier active when the checkpoint was captured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Canonical CAS-stored manifest (`context_bundle_digest`) describing a checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiableCheckpointManifest {
    /// Format version (`1`).
    pub version: u32,
    /// Root commit/snapshot digest (`sha256:...`).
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
    /// Paths excluded during capture.
    pub excluded: Vec<ExcludedCheckpointEntry>,
    /// Required task context.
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
        /// Corrupted CAS digests (`sha256:...`).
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

/// Result of verifying every materialized file on disk against a checkpoint's tree digest.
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
    /// Credential paths detected in the materialized tree.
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
    /// Optional monotonic turn sequence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_seq: Option<u64>,
    /// Optional lease epoch.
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
    /// One or more newer checkpoints were damaged; fell back to an earlier valid checkpoint.
    FallbackToPreviousValid {
        /// Selected earlier valid checkpoint.
        chosen: CheckpointCandidate,
        /// Full verification proof of the chosen fallback.
        verification: CheckpointVerification,
        /// Newer checkpoints skipped due to verification failure.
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
    /// Published D6 snapshot digest.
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

/// Outcome of a non-destructive rollback (append-only revert commit) to a verified checkpoint.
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
    /// True if the newest checkpoint was damaged and drill fell back.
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
    /// Target branch or checkpoint ref name.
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
    /// Maximum allowed single-file size (defaults to [`DEFAULT_MAX_FILE_BYTES`]).
    pub max_file_bytes: Option<u64>,
    /// Unix millisecond timestamp for the commit and manifest.
    pub now_ms: i64,
}

fn bad_input(msg: impl Into<String>) -> D6StoreError {
    D6StoreError::InvalidInput(msg.into())
}

fn join_rel_str(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

/// Returns true if `dir` carries a valid `CACHEDIR.TAG` marker file (rejecting symlinks).
pub fn is_cachedir_tagged(dir: &Path) -> bool {
    let tag_path = dir.join("CACHEDIR.TAG");
    if !fs::symlink_metadata(&tag_path).is_ok_and(|m| m.file_type().is_file()) {
        return false;
    }
    let mut buf = [0u8; 43];
    fs::File::open(&tag_path).is_ok_and(|mut f| f.read_exact(&mut buf).is_ok())
        && buf == CACHEDIR_TAG_PREFIX
}

/// Returns `Some(reason)` if a path segment or file extension identifies a build cache or artifact.
pub fn classify_build_or_cache_path(
    rel_path: &str,
    is_dir: bool,
) -> Option<CheckpointExclusionReason> {
    let lower = rel_path.to_ascii_lowercase();
    for seg in lower.split('/') {
        if BUILD_OUTPUT.contains(&seg) || matches!(seg, "dist" | "build" | "out" | "zig-out") {
            return Some(CheckpointExclusionReason::BuildArtifact {});
        }
        if CHECKPOINT_BUILD_CACHE_DIRS.contains(&seg) || seg.ends_with(".egg-info") {
            return Some(CheckpointExclusionReason::BuildCache {});
        }
    }
    let ext = (!is_dir)
        .then(|| {
            Path::new(lower.rsplit('/').next().unwrap_or(&lower))
                .extension()
                .and_then(|e| e.to_str())
        })
        .flatten()
        .unwrap_or_default();
    matches!(
        ext,
        "o" | "a" | "so" | "dylib" | "pyc" | "pyo" | "class" | "rlib" | "rmeta" | "tsbuildinfo"
    )
    .then_some(CheckpointExclusionReason::BuildArtifact {})
}

/// Returns true when `rel_path` matches a known credential, private key, or secret config path.
pub fn is_credential_path(rel_path: &str) -> bool {
    const SECRET_FILES: &[&str] = &[
        "id_rsa",
        "id_ed25519",
        "id_ecdsa",
        "id_dsa",
        ".netrc",
        ".npmrc",
        ".pypirc",
        ".pgpass",
        "credentials.json",
        "secrets.json",
        "secrets.yaml",
        "secrets.yml",
        "master.key",
    ];
    let lower = rel_path.to_ascii_lowercase();
    if lower
        .split('/')
        .any(|s| matches!(s, ".ssh" | ".gnupg" | ".aws" | ".kube"))
    {
        return true;
    }
    let Some(name) = lower.rsplit('/').next() else {
        return false;
    };
    let is_env = name == ".env"
        || (name.starts_with(".env.")
            && !matches!(
                name,
                ".env.example" | ".env.sample" | ".env.template" | ".env.dist"
            ));
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();
    is_env
        || SECRET_FILES.contains(&name)
        || (name.starts_with("service-account") && ext == "json")
        || matches!(ext, "pem" | "key" | "p12" | "pfx" | "jks" | "kdbx")
}

/// Returns true when `bytes` contain recognizable credential/secret material.
pub fn contains_credential_material(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let half = (MAX_SECRET_SCAN_BYTES / 2) as usize;
    if bytes.len() as u64 > MAX_SECRET_SCAN_BYTES {
        scan_credential_window(&bytes[..half])
            || scan_credential_window(&bytes[bytes.len() - half..])
    } else {
        scan_credential_window(bytes)
    }
}

fn scan_credential_window(window: &[u8]) -> bool {
    let text = String::from_utf8_lossy(window);
    (text.contains("-----BEGIN ") && text.contains("PRIVATE KEY-----")) || redact(&text) != text
}

fn file_contains_credential_material(path: &Path, size: u64) -> Result<bool, D6StoreError> {
    if size == 0 {
        return Ok(false);
    }
    if size <= MAX_SECRET_SCAN_BYTES {
        return Ok(contains_credential_material(&fs::read(path)?));
    }
    let window_u64 = MAX_SECRET_SCAN_BYTES / 4;
    let mut file = fs::File::open(path)?;
    let mut buf = vec![0u8; usize::try_from(window_u64).unwrap_or(256 * 1024)];
    let n_head = file.read(&mut buf)?;
    if scan_credential_window(&buf[..n_head]) {
        return Ok(true);
    }
    file.seek(SeekFrom::Start(size.saturating_sub(window_u64)))?;
    let n_tail = file.read(&mut buf)?;
    Ok(scan_credential_window(&buf[..n_tail]))
}

fn classify_excluded_path(
    rel: &str,
    is_dir: bool,
    disk_dir: Option<&Path>,
) -> Option<CheckpointExclusionReason> {
    if is_credential_path(rel) {
        Some(CheckpointExclusionReason::CredentialPath {})
    } else if ENGINE_RUNTIME_FILES.iter().any(|p| {
        let p = p.strip_suffix('/').unwrap_or(p);
        rel == p || rel.strip_prefix(p).is_some_and(|r| r.starts_with('/'))
    }) {
        Some(CheckpointExclusionReason::EngineRuntime {})
    } else if disk_dir.is_some_and(is_cachedir_tagged) {
        Some(CheckpointExclusionReason::BuildCache {})
    } else {
        classify_build_or_cache_path(rel, is_dir)
    }
}

#[derive(Default)]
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
        if prev.is_some_and(|p| {
            p.kind == kind && p.id == stored_digest.as_bytes() && p.size == stored_size
        }) {
            return;
        }
        self.mutations.push(TreeMutation::Upsert {
            path: split_path(rel_bytes),
            kind,
            id: stored_digest.as_bytes(),
            size: stored_size,
        });
        if let Some(prev) = prev {
            self.tracked_diffs.push(TrackedFileDiff {
                path: rel_str,
                change: TrackedDiffKind::Modified {},
                base_digest: Digest::from_raw_sha256(prev.id).to_string(),
                new_digest: Some(stored_digest.to_string()),
            });
        } else {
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
        .map_err(|_| bad_input("non-utf8 workspace path"))?
        .to_string();
    let in_base = base_map.contains_key(rel_bytes);
    let excluded = if is_credential_path(&rel_str) {
        Some(CheckpointExclusionReason::CredentialPath {})
    } else if !in_base {
        classify_build_or_cache_path(&rel_str, false).or_else(|| {
            has_cachedir_ancestor(req.workspace_dir, &rel_str)
                .then_some(CheckpointExclusionReason::BuildCache {})
        })
    } else {
        None
    };
    if let Some(reason) = excluded {
        acc.excluded_map.insert(rel_str, reason);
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

/// Scan `workspace_dir`, exclude credentials/caches/artifacts/ignored/oversized paths,
/// persist diffs + manifest into CAS, publish a `CommitV2` ref, and verify all digests.
pub fn capture_verifiable_checkpoint(
    store: &CasMerkleStore,
    ledger: &dyn RefLedger,
    req: &CaptureCheckpointRequest<'_>,
) -> Result<CapturedVerifiableCheckpoint, D6StoreError> {
    let base_digest = req.base_tree.cloned().unwrap_or_else(empty_tree_digest);
    let base_map = store.flatten_tree(&base_digest)?;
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
    let mut acc = CaptureAcc::default();
    collect_excluded_entries(
        req.workspace_dir,
        "",
        &base_map,
        &scanned_paths,
        &mut acc.excluded_map,
        0,
    )?;
    for entry in scanned {
        ingest_scanned_entry(
            store,
            req,
            &base_map,
            max_file_bytes,
            entry.path.as_path(),
            entry.path.as_bytes(),
            &mut acc,
        )?;
    }
    for (existing_path, prev) in &base_map {
        if !acc.seen_paths.contains(existing_path) {
            acc.mutations.push(TreeMutation::Remove {
                path: split_path(existing_path),
            });
            acc.tracked_diffs.push(TrackedFileDiff {
                path: String::from_utf8_lossy(existing_path).to_string(),
                change: TrackedDiffKind::Deleted {},
                base_digest: Digest::from_raw_sha256(prev.id).to_string(),
                new_digest: None,
            });
        }
    }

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
    finalize_checkpoint(store, req, &published, acc)
}

fn finalize_checkpoint(
    store: &CasMerkleStore,
    req: &CaptureCheckpointRequest<'_>,
    published: &PublishedSnapshot,
    acc: CaptureAcc,
) -> Result<CapturedVerifiableCheckpoint, D6StoreError> {
    let manifest = VerifiableCheckpointManifest {
        version: 1,
        snapshot_digest: published.snapshot.to_string(),
        tree_digest: published.tree.to_string(),
        base_snapshot_digest: req.base_snapshot.map(ToString::to_string),
        tracked_diffs: acc.tracked_diffs,
        untracked_included: acc.untracked_included,
        excluded: acc
            .excluded_map
            .into_iter()
            .map(|(path, reason)| ExcludedCheckpointEntry { path, reason })
            .collect(),
        task_context: req.task_context.clone(),
        verification_progress: req.verification_progress.clone(),
        recorded_at_ms: req.now_ms,
    };
    let context_digest = store.cas().put_bytes(
        NS_BLOB,
        &serde_json::to_vec(&manifest)
            .map_err(|e| bad_input(format!("encode checkpoint manifest: {e}")))?,
    )?;
    store.cas().sync_store()?;
    let verification = verify_checkpoint_migration_ready(
        store.cas(),
        &published.snapshot,
        Some(&published.tree),
        Some(&context_digest),
        None,
    );
    if !verification.is_migration_allowed() {
        return Err(bad_input(format!(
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
    parts.iter().take(parts.len().saturating_sub(1)).any(|seg| {
        cur.push(seg);
        is_cachedir_tagged(&cur)
    })
}

fn collect_excluded_entries(
    dir: &Path,
    rel_prefix: &str,
    base_map: &BTreeMap<Vec<u8>, TreeEntry>,
    scanned_paths: &BTreeSet<String>,
    excluded: &mut BTreeMap<String, CheckpointExclusionReason>,
    depth: usize,
) -> Result<(), D6StoreError> {
    if depth > MAX_TREE_DEPTH {
        return Err(bad_input(format!(
            "workspace directory depth exceeds maximum {MAX_TREE_DEPTH}"
        )));
    }
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name();
        let Some(name_str) = name.to_str().filter(|&s| s != ".git") else {
            continue;
        };
        let rel = join_rel_str(rel_prefix, name_str);
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.file_type().is_dir() {
            if !has_descendant(base_map, rel.as_bytes())
                && let Some(reason) = classify_excluded_path(&rel, true, Some(&entry.path()))
            {
                excluded.insert(rel, reason);
                continue;
            }
            collect_excluded_entries(
                &entry.path(),
                &rel,
                base_map,
                scanned_paths,
                excluded,
                depth + 1,
            )?;
        } else if !scanned_paths.contains(&rel) && !base_map.contains_key(rel.as_bytes()) {
            let reason = classify_excluded_path(&rel, false, None)
                .unwrap_or(CheckpointExclusionReason::GitIgnore {});
            excluded.insert(rel, reason);
        }
    }
    Ok(())
}

#[derive(Default)]
struct TreeVerifyAcc {
    seen_trees: BTreeSet<Digest>,
    verified_files: usize,
    total_bytes: u64,
    missing: Vec<String>,
    corrupted: Vec<String>,
    affected_paths: Vec<String>,
}

impl TreeVerifyAcc {
    fn record_cas_err(&mut self, error: &CasError, digest: &Digest, path: Option<&str>) {
        if error.is_not_found() {
            self.missing.push(digest.to_string());
        } else {
            self.corrupted.push(digest.to_string());
        }
        if let Some(p) = path {
            self.affected_paths.push(p.to_string());
        }
    }

    fn record_corrupt(&mut self, digest: &Digest, path: Option<&str>) {
        self.corrupted.push(digest.to_string());
        if let Some(p) = path {
            self.affected_paths.push(p.to_string());
        }
    }

    fn unrecoverable(
        self,
        snapshot_digest: &Digest,
        tree_digest: Option<String>,
        reason: String,
    ) -> CheckpointVerification {
        CheckpointVerification {
            snapshot_digest: snapshot_digest.to_string(),
            tree_digest,
            integrity: CheckpointIntegrity::Unrecoverable {
                reason,
                missing_digests: self.missing,
                corrupted_digests: self.corrupted,
            },
            manifest: None,
        }
    }
}

/// Verify every CAS object belonging to a checkpoint without mutating CAS.
pub fn verify_checkpoint_migration_ready(
    cas: &Store,
    snapshot_digest: &Digest,
    expected_tree_digest: Option<&Digest>,
    context_bundle_digest: Option<&Digest>,
    transcript_tail_digest: Option<&Digest>,
) -> CheckpointVerification {
    let mut acc = TreeVerifyAcc::default();
    let exp_str = expected_tree_digest.map(ToString::to_string);
    let commit_bytes = match cas.read_with(snapshot_digest, OnDamage::Keep) {
        Ok(bytes) => bytes,
        Err(error) => {
            acc.record_cas_err(&error, snapshot_digest, None);
            return acc.unrecoverable(
                snapshot_digest,
                exp_str,
                format!("snapshot object unreadable: {error}"),
            );
        }
    };
    let commit_obj = match CommitObject::decode(&commit_bytes) {
        Ok(obj) => obj,
        Err(error) => {
            acc.corrupted.push(snapshot_digest.to_string());
            return acc.unrecoverable(
                snapshot_digest,
                exp_str,
                format!("snapshot envelope malformed: {error}"),
            );
        }
    };
    let tree_digest = commit_obj.tree().clone();
    if let Some(expected) = expected_tree_digest
        && *expected != tree_digest
    {
        acc.corrupted.push(tree_digest.to_string());
        return acc.unrecoverable(
            snapshot_digest,
            Some(tree_digest.to_string()),
            format!("snapshot tree digest {tree_digest} does not match expected {expected}"),
        );
    }
    if tree_digest != empty_tree_digest()
        && !verify_tree_recursive(cas, &tree_digest, "", 0, &mut acc)
        && acc.verified_files == 0
        && acc.affected_paths.is_empty()
    {
        return acc.unrecoverable(
            snapshot_digest,
            Some(tree_digest.to_string()),
            "root tree object missing or corrupted".to_string(),
        );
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
        let recoverable_scope = format!(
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
            recoverable_scope,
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
                let parsed = serde_json::from_slice::<VerifiableCheckpointManifest>(&bytes)
                    .ok()
                    .filter(|m| {
                        m.version == 1
                            && m.snapshot_digest == snapshot_digest.to_string()
                            && m.tree_digest == tree_digest.to_string()
                    });
                if parsed.is_some() {
                    manifest = parsed;
                } else {
                    acc.record_corrupt(ctx_digest, Some("<context_bundle>"));
                }
            }
            Err(error) => acc.record_cas_err(&error, ctx_digest, Some("<context_bundle>")),
        }
    }
    if let Some(tail_digest) = transcript_tail_digest
        && let Err(error) = cas.verify(tail_digest)
    {
        acc.record_cas_err(&error, tail_digest, Some("<transcript_tail>"));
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
        acc.record_corrupt(
            tree_digest,
            Some(if prefix.is_empty() { "<root>" } else { prefix }),
        );
        return false;
    }
    if !acc.seen_trees.insert(tree_digest.clone()) {
        return true;
    }
    let prefix_opt = (!prefix.is_empty()).then_some(prefix);
    let tree_bytes = match cas.read_with(tree_digest, OnDamage::Keep) {
        Ok(bytes) => bytes,
        Err(error) => {
            acc.record_cas_err(&error, tree_digest, prefix_opt);
            return false;
        }
    };
    let Ok(tree) = Tree::decode(&tree_bytes) else {
        acc.record_corrupt(tree_digest, prefix_opt);
        return false;
    };
    for entry in &tree.entries {
        let rel = join_rel_str(prefix, &String::from_utf8_lossy(&entry.name));
        match entry.kind {
            TreeEntryKind::Dir => {
                verify_tree_recursive(
                    cas,
                    &Digest::from_raw_sha256(entry.id),
                    &rel,
                    depth + 1,
                    acc,
                );
            }
            TreeEntryKind::File | TreeEntryKind::Executable | TreeEntryKind::Symlink => {
                let blob = Digest::from_raw_sha256(entry.id);
                let res = if cas.chunk_index_path(&blob).exists() {
                    cas.verify_stored_chunk_index(&blob).map(|_| ())
                } else {
                    cas.verify(&blob)
                };
                match res {
                    Ok(()) => {
                        acc.verified_files += 1;
                        acc.total_bytes = acc.total_bytes.saturating_add(entry.size);
                    }
                    Err(error) => acc.record_cas_err(&error, &blob, Some(&rel)),
                }
            }
            TreeEntryKind::Gitlink => acc.verified_files += 1,
        }
    }
    true
}

/// Verify every file materialized on disk at `target_dir` against `tree_digest` in `cas`.
pub fn verify_materialized_workspace(
    cas: &Store,
    tree_digest: &Digest,
    target_dir: &Path,
) -> Result<MaterializedVerification, D6StoreError> {
    let flat = CasMerkleStore::from_store(Store::open(cas.root())?).flatten_tree(tree_digest)?;
    let (mut verified_files, mut total_bytes) = (0usize, 0u64);
    let (mut missing_files, mut mismatched_files, mut credential_leaks) =
        (Vec::new(), Vec::new(), Vec::new());

    for (rel_bytes, entry) in &flat {
        let rel = String::from_utf8_lossy(rel_bytes).to_string();
        let path = Path::new(&rel);
        if rel.is_empty()
            || path.is_absolute()
            || !path
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            mismatched_files.push(rel);
            continue;
        }
        if is_credential_path(&rel) {
            credential_leaks.push(rel.clone());
        }
        let disk_path = target_dir.join(&rel);
        let expected = Digest::from_raw_sha256(entry.id);
        match entry.kind {
            TreeEntryKind::File | TreeEntryKind::Executable | TreeEntryKind::Symlink => {
                let Ok(meta) = fs::symlink_metadata(&disk_path) else {
                    missing_files.push(rel);
                    continue;
                };
                let actual = if entry.kind == TreeEntryKind::Symlink {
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
                    sha256_of(link.as_os_str().as_bytes())
                } else {
                    if !meta.file_type().is_file() {
                        mismatched_files.push(rel);
                        continue;
                    }
                    let Ok(mut file) = fs::File::open(&disk_path) else {
                        missing_files.push(rel);
                        continue;
                    };
                    sha256_reader(&mut file)?
                };
                if actual == expected {
                    verified_files += 1;
                    total_bytes = total_bytes.saturating_add(entry.size);
                } else {
                    mismatched_files.push(rel);
                }
            }
            TreeEntryKind::Gitlink => verified_files += 1,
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

/// Evaluate `candidates` (newest-first) and select the newest confirmed checkpoint passing SHA-256 verification.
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
        let mut malformed: Option<(&str, String)> = None;
        let tree_digest = if let Ok(d) = Digest::parse(&cand.tree_digest) {
            Some(d)
        } else {
            malformed = Some(("invalid tree digest syntax", cand.tree_digest.clone()));
            None
        };
        let parse_opt = |field: &Option<String>, reason: &'static str| match field {
            Some(raw) => match Digest::parse(raw) {
                Ok(d) => Ok(Some(d)),
                Err(_) => Err((reason, raw.clone())),
            },
            None => Ok(None),
        };
        let (context_bundle_digest, transcript_tail_digest) = if malformed.is_none() {
            let ctx = parse_opt(
                &cand.context_bundle_digest,
                "invalid context_bundle_digest syntax",
            );
            let tail = parse_opt(
                &cand.transcript_tail_digest,
                "invalid transcript_tail_digest syntax",
            );
            match (ctx, tail) {
                (Ok(ctx), Ok(tail)) => (ctx, tail),
                (Err(bad), _) | (_, Err(bad)) => {
                    malformed = Some(bad);
                    (None, None)
                }
            }
        } else {
            (None, None)
        };
        if let Some((reason, raw)) = malformed {
            skipped_damaged.push(DamagedCheckpoint {
                snapshot_digest: cand.snapshot_digest.clone(),
                turn_seq: cand.turn_seq,
                integrity: CheckpointIntegrity::Unrecoverable {
                    reason: reason.to_string(),
                    missing_digests: Vec::new(),
                    corrupted_digests: vec![raw],
                },
            });
            continue;
        }
        let verification = verify_checkpoint_migration_ready(
            cas,
            &snap_digest,
            tree_digest.as_ref(),
            context_bundle_digest.as_ref(),
            transcript_tail_digest.as_ref(),
        );
        if verification.is_migration_allowed() {
            return if idx == 0 && skipped_damaged.is_empty() {
                CheckpointSelection::LatestValid {
                    candidate: cand.clone(),
                    verification,
                }
            } else {
                CheckpointSelection::FallbackToPreviousValid {
                    chosen: cand.clone(),
                    verification,
                    skipped_damaged,
                }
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

/// Create a brand-new branch pointing to the newest valid checkpoint in `candidates`.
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
        return Err(bad_input(format!(
            "fork target branch {new_branch:?} already exists; refusing to overwrite"
        )));
    }
    let (chosen, verification, fallback_used, skipped_damaged) =
        select_unpacked(store.cas(), candidates)?;
    let snap = Digest::parse(&chosen.snapshot_digest).map_err(|e| bad_input(e.to_string()))?;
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

/// Non-destructively roll `branch` back to the newest valid checkpoint in `candidates`.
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
        .ok_or_else(|| bad_input(format!("branch {branch:?} not found for rollback")))?;
    let (chosen, _, fallback_used, skipped_damaged) = select_unpacked(store.cas(), candidates)?;
    let target_tree = Digest::parse(&chosen.tree_digest).map_err(|e| bad_input(e.to_string()))?;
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

/// Run an isolated checkpoint restore drill into an empty `drill_dir`.
pub fn run_checkpoint_restore_drill(
    store: &CasMerkleStore,
    candidates: &[CheckpointCandidate],
    drill_dir: &Path,
) -> Result<CheckpointDrillReport, D6StoreError> {
    if drill_dir.exists() && fs::read_dir(drill_dir)?.next().is_some() {
        return Err(bad_input(format!(
            "restore drill target {} must be empty",
            drill_dir.display()
        )));
    }
    fs::create_dir_all(drill_dir)?;
    let (chosen, _, fallback_used, skipped_damaged) = select_unpacked(store.cas(), candidates)?;
    let tree_digest = Digest::parse(&chosen.tree_digest).map_err(|e| bad_input(e.to_string()))?;
    store.materialize_tree(&tree_digest, drill_dir, None, None)?;
    let materialized = verify_materialized_workspace(store.cas(), &tree_digest, drill_dir)?;
    if !materialized.is_clean() {
        return Err(bad_input(format!(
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

type UnpackedSelection = (
    CheckpointCandidate,
    CheckpointVerification,
    bool,
    Vec<DamagedCheckpoint>,
);

fn select_unpacked(
    cas: &Store,
    candidates: &[CheckpointCandidate],
) -> Result<UnpackedSelection, D6StoreError> {
    match select_valid_checkpoint(cas, candidates) {
        CheckpointSelection::LatestValid {
            candidate,
            verification,
        } => Ok((candidate, verification, false, Vec::new())),
        CheckpointSelection::FallbackToPreviousValid {
            chosen,
            verification,
            skipped_damaged,
        } => Ok((chosen, verification, true, skipped_damaged)),
        CheckpointSelection::NoneValid { damaged } => Err(bad_input(format!(
            "no valid confirmed checkpoint available ({} damaged candidate(s))",
            damaged.len()
        ))),
    }
}
