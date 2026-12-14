//! `spawn backup cas`: recoverable content-addressed storage (`fm-cas/v1`).
//! Layout under `<store_root>/fm-cas/v1/`: `blobs/<aa>/<digest>`, `blobs/sym/<aa>/<digest>`,
//! `chunks/<aa>/<digest>`, `graphs/<aa>/<digest>.json`, `snapshots/<aa>/<digest>.json`,
//! `staging/.tmp-<pid>-<seq>`, `.cas.lock`, `snapshots.json`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::Flags;

pub(crate) const SCHEMA_VERSION: &str = "fm-cas/v1";
pub(crate) const DEFAULT_CHUNK_SIZE: usize = 4 * 1024 * 1024;

const DOMAIN_BLOB: &[u8] = b"spawn.cas.v1.blob\0";
const DOMAIN_CHUNK: &[u8] = b"spawn.cas.v1.chunk\0";
const DOMAIN_SYMLINK: &[u8] = b"spawn.cas.v1.symlink\0";
const DOMAIN_LOGICAL: &[u8] = b"spawn.cas.v1.logical\0";
const DOMAIN_FM_GRAPH: &[u8] = b"spawn.cas.v1.fm-graph\0";
const DOMAIN_SNAPSHOT: &[u8] = b"spawn.cas.v1.snapshot\0";

const PREFIX_BLOB: &str = "fm-cas/v1/blob/sha256/";
const PREFIX_CHUNK: &str = "fm-cas/v1/chunk/sha256/";
const PREFIX_SYMLINK: &str = "fm-cas/v1/symlink/sha256/";
const PREFIX_LOGICAL: &str = "fm-cas/v1/logical/sha256/";
const PREFIX_FM_GRAPH: &str = "fm-cas/v1/fm-graph/sha256/";
const PREFIX_SNAPSHOT: &str = "fm-cas/v1/snapshot/sha256/";

pub(super) const CAS_USAGE: &str = "\
usage: spawn backup cas snapshot --source <dir> --store <dir> [--fm-graph <file>] [--parent <snapshot-key>] [--json]
       spawn backup cas restore --store <dir> --snapshot <snapshot-key> --into <dir> [--restore-fm <file>] [--json]
       spawn backup cas verify --store <dir> --snapshot <snapshot-key> [--json]
       spawn backup cas key-of --file <path> [--logical-path <rel-path>] [--json]";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

macro_rules! ensure {
    ($cond:expr, $err:expr) => {
        if !($cond) {
            return Err($err);
        }
    };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CasError {
    InvalidPath {
        path: String,
        reason: String,
    },
    InvalidKey {
        key: String,
        reason: String,
    },
    MissingObject {
        key: String,
        affected_paths: Vec<String>,
    },
    CorruptedObject {
        key: String,
        expected_digest: String,
        actual_digest: String,
        affected_paths: Vec<String>,
    },
    SizeMismatch {
        key: String,
        expected: u64,
        actual: u64,
        affected_paths: Vec<String>,
    },
    ManifestIntegrity {
        snapshot_key: String,
        reason: String,
    },
    FmGraphIntegrity {
        fm_graph_key: String,
        reason: String,
    },
    FmGraphConsistency {
        reason: String,
    },
    UnsafeRestoreTarget {
        path: String,
        reason: String,
    },
    Io {
        context: String,
        message: String,
    },
    Json {
        context: String,
        message: String,
    },
}

impl CasError {
    fn invalid_path(path: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::InvalidPath {
            path: path.into(),
            reason: reason.into(),
        }
    }
    fn invalid_key(key: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::InvalidKey {
            key: key.into(),
            reason: reason.into(),
        }
    }
    fn missing(key: impl Into<String>, affected: &[String]) -> Self {
        Self::MissingObject {
            key: key.into(),
            affected_paths: affected.to_vec(),
        }
    }
    fn corrupted(
        key: impl Into<String>,
        expected: impl Into<String>,
        actual: impl Into<String>,
        affected: &[String],
    ) -> Self {
        Self::CorruptedObject {
            key: key.into(),
            expected_digest: expected.into(),
            actual_digest: actual.into(),
            affected_paths: affected.to_vec(),
        }
    }
    fn size_mismatch(
        key: impl Into<String>,
        expected: u64,
        actual: u64,
        affected: &[String],
    ) -> Self {
        Self::SizeMismatch {
            key: key.into(),
            expected,
            actual,
            affected_paths: affected.to_vec(),
        }
    }
    fn manifest(snapshot_key: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::ManifestIntegrity {
            snapshot_key: snapshot_key.into(),
            reason: reason.into(),
        }
    }
    fn fm_graph(fm_graph_key: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::FmGraphIntegrity {
            fm_graph_key: fm_graph_key.into(),
            reason: reason.into(),
        }
    }
    fn fm_consistency(reason: impl Into<String>) -> Self {
        Self::FmGraphConsistency {
            reason: reason.into(),
        }
    }
    fn unsafe_target(path: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::UnsafeRestoreTarget {
            path: path.into(),
            reason: reason.into(),
        }
    }
    fn json(context: impl Into<String>, err: &serde_json::Error) -> Self {
        Self::Json {
            context: context.into(),
            message: err.to_string(),
        }
    }
}

impl fmt::Display for CasError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let aff = |p: &[String]| {
            if p.is_empty() {
                "<none>".to_string()
            } else {
                p.join(", ")
            }
        };
        match self {
            Self::InvalidPath { path, reason } => write!(f, "invalid path {path:?}: {reason}"),
            Self::InvalidKey { key, reason } => write!(f, "invalid key {key:?}: {reason}"),
            Self::MissingObject {
                key,
                affected_paths,
            } => {
                write!(
                    f,
                    "missing object {key} (affected paths: {})",
                    aff(affected_paths)
                )
            }
            Self::CorruptedObject {
                key,
                expected_digest,
                actual_digest,
                affected_paths,
            } => write!(
                f,
                "corrupted object {key}: expected digest {expected_digest}, actual {actual_digest} (affected paths: {})",
                aff(affected_paths)
            ),
            Self::SizeMismatch {
                key,
                expected,
                actual,
                affected_paths,
            } => write!(
                f,
                "size mismatch for {key}: expected {expected} bytes, actual {actual} bytes (affected paths: {})",
                aff(affected_paths)
            ),
            Self::ManifestIntegrity {
                snapshot_key,
                reason,
            } => {
                write!(f, "manifest integrity failure for {snapshot_key}: {reason}")
            }
            Self::FmGraphIntegrity {
                fm_graph_key,
                reason,
            } => {
                write!(f, "fm-graph integrity failure for {fm_graph_key}: {reason}")
            }
            Self::FmGraphConsistency { reason } => {
                write!(f, "fm-graph consistency failure: {reason}")
            }
            Self::UnsafeRestoreTarget { path, reason } => {
                write!(f, "unsafe restore target {path:?}: {reason}")
            }
            Self::Io { context, message } => write!(f, "io error ({context}): {message}"),
            Self::Json { context, message } => write!(f, "json error ({context}): {message}"),
        }
    }
}

impl std::error::Error for CasError {}

fn io_err(context: impl Into<String>, error: &io::Error) -> CasError {
    CasError::Io {
        context: context.into(),
        message: error.to_string(),
    }
}

fn io_path(op: &str, path: &Path, error: &io::Error) -> CasError {
    io_err(format!("{op} {}", path.display()), error)
}

trait IoCtx<T> {
    fn io(self, op: &str, path: &Path) -> Result<T, CasError>;
}

impl<T> IoCtx<T> for io::Result<T> {
    fn io(self, op: &str, path: &Path) -> Result<T, CasError> {
        self.map_err(|e| io_path(op, path, &e))
    }
}

fn parse_key_digest<'a>(key: &'a str, prefix: &str) -> Result<&'a str, CasError> {
    let digest = key
        .strip_prefix(prefix)
        .ok_or_else(|| CasError::invalid_key(key, format!("expected prefix {prefix}")))?;
    ensure!(
        digest.len() == 64
            && digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        CasError::invalid_key(key, "digest must be 64 lowercase hex characters")
    );
    Ok(digest)
}

fn sha256_len_prefixed(domain: &[u8], bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(domain);
    hasher.update(u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_be_bytes());
    hasher.update(bytes);
    super::hex(&hasher.finalize())
}

fn sha256_domain(domain: &[u8], bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(domain);
    hasher.update(bytes);
    super::hex(&hasher.finalize())
}

pub(crate) fn blob_key(raw_bytes: &[u8]) -> String {
    format!(
        "{PREFIX_BLOB}{}",
        sha256_len_prefixed(DOMAIN_BLOB, raw_bytes)
    )
}

pub(crate) fn chunk_key(chunk_bytes: &[u8]) -> String {
    format!(
        "{PREFIX_CHUNK}{}",
        sha256_len_prefixed(DOMAIN_CHUNK, chunk_bytes)
    )
}

pub(crate) fn symlink_blob_key(target: &str) -> String {
    format!(
        "{PREFIX_SYMLINK}{}",
        sha256_len_prefixed(DOMAIN_SYMLINK, target.as_bytes())
    )
}

pub(crate) fn canonicalize_posix_path(raw: &str) -> Result<String, CasError> {
    ensure!(
        !raw.is_empty(),
        CasError::invalid_path(raw, "path must not be empty")
    );
    ensure!(
        !raw.contains('\0'),
        CasError::invalid_path(raw, "path must not contain NUL bytes")
    );
    ensure!(
        !raw.starts_with('/') && !raw.ends_with('/'),
        CasError::invalid_path(raw, "path must be relative with no leading or trailing '/'")
    );
    let mut segments = Vec::new();
    for part in raw.split('/') {
        ensure!(
            !part.is_empty() && part != "." && part != "..",
            CasError::invalid_path(raw, format!("disallowed path component {part:?}"))
        );
        ensure!(
            part != ".git",
            CasError::invalid_path(raw, "disallowed '.git' path component")
        );
        segments.push(part);
    }
    Ok(segments.join("/"))
}

pub(crate) fn logical_file_id(canonical_posix_path: &str) -> Result<String, CasError> {
    let canonical = canonicalize_posix_path(canonical_posix_path)?;
    Ok(format!(
        "{PREFIX_LOGICAL}{}",
        sha256_domain(DOMAIN_LOGICAL, canonical.as_bytes())
    ))
}

pub(crate) fn canonical_json_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>, CasError> {
    let raw =
        serde_json::to_value(value).map_err(|e| CasError::json("convert to json value", &e))?;
    let mut buf = Vec::new();
    write_canonical_value(&raw, &mut buf)?;
    Ok(buf)
}

fn write_canonical_value(value: &Value, out: &mut Vec<u8>) -> Result<(), CasError> {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(flag) => out.extend_from_slice(if *flag { b"true" } else { b"false" }),
        Value::Number(num) => out.extend_from_slice(num.to_string().as_bytes()),
        Value::String(text) => {
            serde_json::to_writer(&mut *out, text)
                .map_err(|e| CasError::json("encode json string", &e))?;
        }
        Value::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_canonical_value(item, out)?;
            }
            out.push(b']');
        }
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            out.push(b'{');
            for (i, (k, v)) in sorted.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                serde_json::to_writer(&mut *out, k)
                    .map_err(|e| CasError::json("encode json object key", &e))?;
                out.push(b':');
                write_canonical_value(v, out)?;
            }
            out.push(b'}');
        }
    }
    Ok(())
}

fn sort_dedup<T: Ord>(items: &mut Vec<T>) {
    items.sort();
    items.dedup();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EntryKind {
    Regular,
    Directory,
    Symlink,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChunkRef {
    pub(crate) index: u32,
    pub(crate) offset: u64,
    pub(crate) length: u64,
    pub(crate) chunk_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SnapshotEntry {
    pub(crate) path: String,
    pub(crate) logical_file_id: String,
    pub(crate) kind: EntryKind,
    pub(crate) mode: u32,
    pub(crate) mtime_ns: i128,
    pub(crate) size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) blob_key: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) chunks: Vec<ChunkRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) symlink_blob_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) symlink_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) renamed_from: Option<String>,
    #[serde(default)]
    pub(crate) feature_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SkippedSpecial {
    pub(crate) path: String,
    pub(crate) kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UnsupportedSemantics {
    pub(crate) posix_acls: String,
    pub(crate) extended_attributes: String,
    pub(crate) hardlink_inodes: String,
    pub(crate) special_files: String,
    pub(crate) uid_gid_ownership: String,
    pub(crate) ctime_and_birthtime: String,
}

impl UnsupportedSemantics {
    pub(crate) fn v1_defaults() -> Self {
        Self {
            posix_acls: "not_preserved".to_string(),
            extended_attributes: "not_preserved".to_string(),
            hardlink_inodes: "restored_as_independent_files_sharing_blob_key".to_string(),
            special_files: "skipped_and_recorded_in_skipped_specials".to_string(),
            uid_gid_ownership: "not_preserved_non_root_restore".to_string(),
            ctime_and_birthtime: "not_preserved".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompatibilityMetadata {
    pub(crate) namespace: String,
    pub(crate) legacy_areas_untouched: Vec<String>,
}

impl CompatibilityMetadata {
    pub(crate) fn v1_defaults() -> Self {
        Self {
            namespace: SCHEMA_VERSION.to_string(),
            legacy_areas_untouched: [
                ".backup-sync-manifest.json",
                "bundles/",
                "postgres/",
                "sessions/",
                "transcripts/",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        }
    }
}

fn default_schema_version() -> String {
    SCHEMA_VERSION.to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FileAssocStatus {
    Present,
    External,
    Missing,
}

fn default_file_assoc_status() -> FileAssocStatus {
    FileAssocStatus::Present
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FmFileAssoc {
    pub(crate) path: String,
    #[serde(default = "default_file_assoc_status")]
    pub(crate) status: FileAssocStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RelationKind {
    ParentOf,
    DependsOn,
    Implements,
    Verifies,
    RelatedTo,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FmRelation {
    pub(crate) from: String,
    pub(crate) to: String,
    pub(crate) kind: RelationKind,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FmBoundaries {
    #[serde(default)]
    pub(crate) include_roots: Vec<String>,
    #[serde(default)]
    pub(crate) exclude_globs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FmProvenanceRef {
    pub(crate) kind: String,
    pub(crate) reference: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FmFeature {
    pub(crate) id: String,
    pub(crate) title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parent_id: Option<String>,
    #[serde(default)]
    pub(crate) files: Vec<FmFileAssoc>,
    #[serde(default)]
    pub(crate) provenance: Vec<FmProvenanceRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FmGraphSnapshot {
    #[serde(default = "default_schema_version")]
    pub(crate) schema_version: String,
    pub(crate) features: Vec<FmFeature>,
    #[serde(default)]
    pub(crate) relations: Vec<FmRelation>,
    #[serde(default)]
    pub(crate) boundaries: FmBoundaries,
}

fn validate_non_present_assoc_path(path: &str) -> Result<(), CasError> {
    ensure!(
        !path.is_empty() && !path.contains('\0'),
        CasError::invalid_path(
            path,
            "file association path must not be empty or contain NUL"
        )
    );
    Ok(())
}

impl FmGraphSnapshot {
    fn check_schema(&self) -> Result<(), CasError> {
        ensure!(
            self.schema_version == SCHEMA_VERSION,
            CasError::fm_consistency(format!(
                "unsupported fm-graph schema_version {:?} (expected {SCHEMA_VERSION:?})",
                self.schema_version
            ))
        );
        Ok(())
    }

    pub(crate) fn canonicalized(&self) -> Result<Self, CasError> {
        let mut graph = self.clone();
        graph.check_schema()?;
        for feature in &mut graph.features {
            for assoc in &mut feature.files {
                match assoc.status {
                    FileAssocStatus::Present => assoc.path = canonicalize_posix_path(&assoc.path)?,
                    FileAssocStatus::External | FileAssocStatus::Missing => {
                        validate_non_present_assoc_path(&assoc.path)?;
                    }
                }
            }
            sort_dedup(&mut feature.files);
            sort_dedup(&mut feature.provenance);
        }
        graph.features.sort_by(|a, b| a.id.cmp(&b.id));
        sort_dedup(&mut graph.relations);
        sort_dedup(&mut graph.boundaries.include_roots);
        sort_dedup(&mut graph.boundaries.exclude_globs);
        Ok(graph)
    }

    pub(crate) fn validate_structure(&self) -> Result<(), CasError> {
        self.check_schema()?;
        let mut feature_ids = BTreeSet::new();
        for f in &self.features {
            ensure!(
                !f.id.trim().is_empty(),
                CasError::fm_consistency("feature id must not be empty")
            );
            ensure!(
                feature_ids.insert(f.id.clone()),
                CasError::fm_consistency(format!("duplicate feature id {:?}", f.id))
            );
            validate_feature_files(f)?;
        }

        let (mut parent_edges, mut depends_edges): (EdgeMap<'_>, EdgeMap<'_>) = Default::default();
        for f in &self.features {
            if let Some(parent) = &f.parent_id {
                ensure!(
                    parent != &f.id,
                    CasError::fm_consistency(format!(
                        "feature {:?} cannot be its own parent",
                        f.id
                    ))
                );
                ensure!(
                    feature_ids.contains(parent),
                    CasError::fm_consistency(format!(
                        "feature {:?} references missing parent {:?}",
                        f.id, parent
                    ))
                );
                parent_edges
                    .entry(parent.as_str())
                    .or_default()
                    .insert(f.id.as_str());
            }
        }
        for r in &self.relations {
            ensure!(
                feature_ids.contains(&r.from),
                CasError::fm_consistency(format!(
                    "dangling relation source {:?} (target {:?})",
                    r.from, r.to
                ))
            );
            ensure!(
                feature_ids.contains(&r.to),
                CasError::fm_consistency(format!(
                    "dangling relation target {:?} (source {:?})",
                    r.to, r.from
                ))
            );
            ensure!(
                r.from != r.to,
                CasError::fm_consistency(format!(
                    "self-loop relation on feature {:?} ({:?})",
                    r.from, r.kind
                ))
            );
            match r.kind {
                RelationKind::ParentOf => {
                    parent_edges
                        .entry(r.from.as_str())
                        .or_default()
                        .insert(r.to.as_str());
                }
                RelationKind::DependsOn => {
                    depends_edges
                        .entry(r.from.as_str())
                        .or_default()
                        .insert(r.to.as_str());
                }
                RelationKind::Implements | RelationKind::Verifies | RelationKind::RelatedTo => {}
            }
        }
        check_acyclic("parent", &feature_ids, &parent_edges)?;
        check_acyclic("depends_on", &feature_ids, &depends_edges)
    }
}

type EdgeMap<'a> = BTreeMap<&'a str, BTreeSet<&'a str>>;

fn validate_feature_files(feature: &FmFeature) -> Result<(), CasError> {
    let mut seen: BTreeMap<&str, FileAssocStatus> = BTreeMap::new();
    for assoc in &feature.files {
        match assoc.status {
            FileAssocStatus::Present => ensure!(
                canonicalize_posix_path(&assoc.path)? == assoc.path,
                CasError::fm_consistency(format!(
                    "feature {:?} has non-canonical present path {:?}",
                    feature.id, assoc.path
                ))
            ),
            FileAssocStatus::External | FileAssocStatus::Missing => {
                validate_non_present_assoc_path(&assoc.path)?;
            }
        }
        if let Some(prev) = seen.insert(assoc.path.as_str(), assoc.status) {
            ensure!(
                prev == assoc.status,
                CasError::fm_consistency(format!(
                    "feature {:?} lists path {:?} with conflicting statuses ({prev:?} vs {:?})",
                    feature.id, assoc.path, assoc.status
                ))
            );
        }
    }
    Ok(())
}

fn check_acyclic(
    label: &str,
    nodes: &BTreeSet<String>,
    edges: &EdgeMap<'_>,
) -> Result<(), CasError> {
    let mut state: BTreeMap<&str, u8> = BTreeMap::new();
    for node in nodes {
        if state.get(node.as_str()).copied().unwrap_or(0) == 0 {
            dfs_cycle(label, node.as_str(), edges, &mut state)?;
        }
    }
    Ok(())
}

fn dfs_cycle<'a>(
    label: &str,
    node: &'a str,
    edges: &EdgeMap<'a>,
    state: &mut BTreeMap<&'a str, u8>,
) -> Result<(), CasError> {
    state.insert(node, 1);
    for &next in edges.get(node).into_iter().flatten() {
        match state.get(next).copied().unwrap_or(0) {
            1 => {
                return Err(CasError::fm_consistency(format!(
                    "cycle detected in {label} edges involving {node:?} -> {next:?}"
                )));
            }
            0 => dfs_cycle(label, next, edges, state)?,
            _ => {}
        }
    }
    state.insert(node, 2);
    Ok(())
}

pub(crate) fn fm_graph_key(graph: &FmGraphSnapshot) -> Result<String, CasError> {
    let bytes = canonical_json_bytes(&graph.canonicalized()?)?;
    Ok(format!(
        "{PREFIX_FM_GRAPH}{}",
        sha256_domain(DOMAIN_FM_GRAPH, &bytes)
    ))
}

macro_rules! define_manifest_struct {
    ($name:ident $(, $extra:ident : $ety:ty )?) => {
        #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(deny_unknown_fields)]
        pub(crate) struct $name {
            $( pub(crate) $extra: $ety, )?
            pub(crate) schema_version: String,
            pub(crate) chunk_size: u64,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub(crate) parent_snapshot_key: Option<String>,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub(crate) fm_graph_key: Option<String>,
            pub(crate) entries: Vec<SnapshotEntry>,
            #[serde(default)]
            pub(crate) skipped_specials: Vec<SkippedSpecial>,
            pub(crate) unsupported_semantics: UnsupportedSemantics,
            pub(crate) compatibility: CompatibilityMetadata,
        }
    };
}

define_manifest_struct!(SnapshotManifestBody);
define_manifest_struct!(SnapshotManifest, snapshot_key: String);

impl SnapshotManifestBody {
    pub(crate) fn canonicalized(&self) -> Self {
        let mut body = self.clone();
        for entry in &mut body.entries {
            sort_dedup(&mut entry.feature_ids);
        }
        body.entries.sort_by(|a, b| a.path.cmp(&b.path));
        sort_dedup(&mut body.skipped_specials);
        sort_dedup(&mut body.compatibility.legacy_areas_untouched);
        body
    }
}

pub(crate) fn snapshot_key(body: &SnapshotManifestBody) -> Result<String, CasError> {
    let bytes = canonical_json_bytes(&body.canonicalized())?;
    Ok(format!(
        "{PREFIX_SNAPSHOT}{}",
        sha256_domain(DOMAIN_SNAPSHOT, &bytes)
    ))
}

impl SnapshotManifest {
    pub(crate) fn from_body(snapshot_key: String, b: SnapshotManifestBody) -> Self {
        Self {
            snapshot_key,
            schema_version: b.schema_version,
            chunk_size: b.chunk_size,
            parent_snapshot_key: b.parent_snapshot_key,
            fm_graph_key: b.fm_graph_key,
            entries: b.entries,
            skipped_specials: b.skipped_specials,
            unsupported_semantics: b.unsupported_semantics,
            compatibility: b.compatibility,
        }
    }

    pub(crate) fn body(&self) -> SnapshotManifestBody {
        SnapshotManifestBody {
            schema_version: self.schema_version.clone(),
            chunk_size: self.chunk_size,
            parent_snapshot_key: self.parent_snapshot_key.clone(),
            fm_graph_key: self.fm_graph_key.clone(),
            entries: self.entries.clone(),
            skipped_specials: self.skipped_specials.clone(),
            unsupported_semantics: self.unsupported_semantics.clone(),
            compatibility: self.compatibility.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SnapshotIndexEntry {
    pub(crate) snapshot_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parent_snapshot_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) fm_graph_key: Option<String>,
    pub(crate) entry_count: usize,
    pub(crate) total_bytes: u64,
    pub(crate) recorded_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SnapshotIndex {
    pub(crate) schema_version: String,
    pub(crate) snapshots: Vec<SnapshotIndexEntry>,
}

impl Default for SnapshotIndex {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION.to_string(),
            snapshots: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SnapshotSummary {
    pub(crate) schema_version: String,
    pub(crate) snapshot_key: String,
    pub(crate) parent_snapshot_key: Option<String>,
    pub(crate) fm_graph_key: Option<String>,
    pub(crate) entry_count: usize,
    pub(crate) total_bytes: u64,
    pub(crate) blobs_written: usize,
    pub(crate) blobs_deduplicated: usize,
    pub(crate) chunks_written: usize,
    pub(crate) chunks_deduplicated: usize,
    pub(crate) renamed_count: usize,
    pub(crate) skipped_specials: Vec<SkippedSpecial>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VerifySummary {
    pub(crate) schema_version: String,
    pub(crate) snapshot_key: String,
    pub(crate) fm_graph_key: Option<String>,
    pub(crate) entries_verified: usize,
    pub(crate) blobs_verified: usize,
    pub(crate) chunks_verified: usize,
    pub(crate) symlinks_verified: usize,
    pub(crate) features_verified: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RestoreSummary {
    pub(crate) schema_version: String,
    pub(crate) snapshot_key: String,
    pub(crate) fm_graph_key: Option<String>,
    pub(crate) into: String,
    pub(crate) entries_restored: usize,
    pub(crate) fm_graph_restored_to: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct KeyOfReport {
    pub(crate) schema_version: String,
    pub(crate) kind: EntryKind,
    pub(crate) size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) blob_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) symlink_blob_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) symlink_target: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) chunks: Vec<ChunkRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) logical_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) logical_file_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteOutcome {
    Written,
    Deduplicated,
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

struct CasLock(File);

impl CasLock {
    fn acquire(cas_root: &Path) -> Result<Self, CasError> {
        let p = cas_root.join(".cas.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&p)
            .io("open", &p)?;
        file.lock().io("lock", &p)?;
        Ok(Self(file))
    }
}

impl Drop for CasLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[derive(Clone, Copy)]
enum ObjKind {
    Blob,
    Chunk,
    Symlink,
    FmGraph,
    Snapshot,
}

impl ObjKind {
    const fn meta(self) -> (&'static str, &'static [u8], &'static str, bool) {
        match self {
            Self::Blob => (PREFIX_BLOB, DOMAIN_BLOB, "blobs", false),
            Self::Chunk => (PREFIX_CHUNK, DOMAIN_CHUNK, "chunks", false),
            Self::Symlink => (PREFIX_SYMLINK, DOMAIN_SYMLINK, "blobs/sym", false),
            Self::FmGraph => (PREFIX_FM_GRAPH, DOMAIN_FM_GRAPH, "graphs", true),
            Self::Snapshot => (PREFIX_SNAPSHOT, DOMAIN_SNAPSHOT, "snapshots", true),
        }
    }

    const fn prefix(self) -> &'static str {
        self.meta().0
    }

    const fn domain(self) -> &'static [u8] {
        self.meta().1
    }

    fn path(self, cas_root: &Path, key: &str) -> Result<PathBuf, CasError> {
        let (prefix, _, sub, is_json) = self.meta();
        let digest = parse_key_digest(key, prefix)?;
        let leaf = if is_json {
            format!("{digest}.json")
        } else {
            digest.to_string()
        };
        Ok(cas_root.join(sub).join(&digest[..2]).join(leaf))
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CasStore {
    cas_root: PathBuf,
    chunk_size: usize,
}

impl CasStore {
    pub(crate) fn open(store_root: &Path) -> Result<Self, CasError> {
        Self::open_with_chunk_size(store_root, DEFAULT_CHUNK_SIZE)
    }

    pub(crate) fn open_read_only(store_root: &Path) -> Self {
        Self {
            cas_root: store_root.join("fm-cas").join("v1"),
            chunk_size: DEFAULT_CHUNK_SIZE,
        }
    }

    pub(crate) fn open_with_chunk_size(
        store_root: &Path,
        chunk_size: usize,
    ) -> Result<Self, CasError> {
        ensure!(
            chunk_size > 0,
            CasError::invalid_key("chunk_size", "chunk_size must be greater than zero")
        );
        let cas_root = store_root.join("fm-cas").join("v1");
        for sub in ["blobs", "chunks", "graphs", "snapshots", "staging"] {
            let dir = cas_root.join(sub);
            fs::create_dir_all(&dir).io("create", &dir)?;
        }
        Ok(Self {
            cas_root,
            chunk_size,
        })
    }

    #[cfg(test)]
    pub(crate) fn blob_path(&self, key: &str) -> Result<PathBuf, CasError> {
        ObjKind::Blob.path(&self.cas_root, key)
    }

    #[cfg(test)]
    pub(crate) fn chunk_path(&self, key: &str) -> Result<PathBuf, CasError> {
        ObjKind::Chunk.path(&self.cas_root, key)
    }

    pub(crate) fn fm_graph_path(&self, key: &str) -> Result<PathBuf, CasError> {
        ObjKind::FmGraph.path(&self.cas_root, key)
    }

    pub(crate) fn snapshot_path(&self, key: &str) -> Result<PathBuf, CasError> {
        ObjKind::Snapshot.path(&self.cas_root, key)
    }

    pub(crate) fn index_path(&self) -> PathBuf {
        self.cas_root.join("snapshots.json")
    }

    pub(crate) fn staging_dir(&self) -> PathBuf {
        self.cas_root.join("staging")
    }

    pub(crate) fn sweep_staging(&self) -> Result<usize, CasError> {
        let staging = self.staging_dir();
        match fs::symlink_metadata(&staging) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Ok(0),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(io_path("lstat", &staging, &e)),
        }
        let mut removed = 0usize;
        for entry in fs::read_dir(&staging).io("read_dir", &staging)? {
            let entry = entry.io("dir entry", &staging)?;
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io_path("file_type", &entry.path(), &e)),
            };
            let name = entry.file_name();
            let Some(rest) = ft
                .is_file()
                .then(|| name.to_string_lossy())
                .and_then(|s| s.strip_prefix(".tmp-").map(str::to_string))
            else {
                continue;
            };
            if rest
                .split_once('-')
                .and_then(|(p, _)| p.parse::<u32>().ok())
                .is_some_and(sys::is_process_alive)
            {
                continue;
            }
            match fs::remove_file(entry.path()) {
                Ok(()) => removed += 1,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_path("remove", &entry.path(), &e)),
            }
        }
        Ok(removed)
    }

    pub(crate) fn create_snapshot(
        &self,
        source_dir: &Path,
        fm_graph: Option<&FmGraphSnapshot>,
        parent_snapshot_key: Option<&str>,
    ) -> Result<SnapshotSummary, CasError> {
        ensure!(
            fs::symlink_metadata(source_dir)
                .io("stat", source_dir)?
                .is_dir(),
            CasError::invalid_path(
                source_dir.display().to_string(),
                "source must be a directory"
            )
        );
        let parent_manifest = parent_snapshot_key
            .map(|k| self.load_and_verify_manifest(k))
            .transpose()?;
        let canonical_graph = fm_graph
            .map(|g| {
                let c = g.canonicalized()?;
                c.validate_structure()?;
                Ok::<_, CasError>(c)
            })
            .transpose()?;
        let file_to_features = build_file_to_features(canonical_graph.as_ref());
        let (mut entries, mut skipped_specials, mut stats) =
            (Vec::new(), Vec::new(), SnapshotWriteStats::default());
        self.walk_source(
            source_dir,
            source_dir,
            &file_to_features,
            &mut entries,
            &mut skipped_specials,
            &mut stats,
        )?;
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        sort_dedup(&mut skipped_specials);

        let renamed_count = parent_manifest
            .as_ref()
            .map_or(0, |p| apply_rename_detection(&p.entries, &mut entries));
        if let Some(graph) = &canonical_graph {
            validate_fm_graph_against_entries(graph, &entries)?;
        }
        let stored_fm_graph_key = canonical_graph
            .as_ref()
            .map(|g| self.write_fm_graph(g))
            .transpose()?;

        let body = SnapshotManifestBody {
            schema_version: SCHEMA_VERSION.to_string(),
            chunk_size: u64::try_from(self.chunk_size).unwrap_or(u64::MAX),
            parent_snapshot_key: parent_snapshot_key.map(str::to_string),
            fm_graph_key: stored_fm_graph_key.clone(),
            entries,
            skipped_specials: skipped_specials.clone(),
            unsupported_semantics: UnsupportedSemantics::v1_defaults(),
            compatibility: CompatibilityMetadata::v1_defaults(),
        }
        .canonicalized();
        let (key, manifest, total_bytes) = self.write_manifest_and_index(body)?;

        Ok(SnapshotSummary {
            schema_version: SCHEMA_VERSION.to_string(),
            snapshot_key: key,
            parent_snapshot_key: manifest.parent_snapshot_key,
            fm_graph_key: stored_fm_graph_key,
            entry_count: manifest.entries.len(),
            total_bytes,
            blobs_written: stats.blobs_written,
            blobs_deduplicated: stats.blobs_deduplicated,
            chunks_written: stats.chunks_written,
            chunks_deduplicated: stats.chunks_deduplicated,
            renamed_count,
            skipped_specials,
        })
    }

    fn write_fm_graph(&self, graph: &FmGraphSnapshot) -> Result<String, CasError> {
        let (key, bytes) = (fm_graph_key(graph)?, canonical_json_bytes(graph)?);
        let (dest, digest) = (
            self.fm_graph_path(&key)?,
            parse_key_digest(&key, PREFIX_FM_GRAPH)?,
        );
        self.write_object_once(&dest, &bytes, &key, digest, |b| {
            sha256_domain(DOMAIN_FM_GRAPH, b)
        })?;
        Ok(key)
    }

    fn write_manifest_and_index(
        &self,
        body: SnapshotManifestBody,
    ) -> Result<(String, SnapshotManifest, u64), CasError> {
        let key = snapshot_key(&body)?;
        let manifest = SnapshotManifest::from_body(key.clone(), body);
        let bytes = canonical_json_bytes(&manifest)?;
        let dest = self.snapshot_path(&key)?;
        let digest = sha256_domain(DOMAIN_SNAPSHOT, &bytes);
        self.write_object_once(&dest, &bytes, &key, &digest, |b| {
            sha256_domain(DOMAIN_SNAPSHOT, b)
        })?;
        let total_bytes: u64 = manifest
            .entries
            .iter()
            .filter(|e| e.kind == EntryKind::Regular)
            .map(|e| e.size)
            .sum();
        self.record_snapshot_index(&SnapshotIndexEntry {
            snapshot_key: key.clone(),
            parent_snapshot_key: manifest.parent_snapshot_key.clone(),
            fm_graph_key: manifest.fm_graph_key.clone(),
            entry_count: manifest.entries.len(),
            total_bytes,
            recorded_at_ms: now_unix_ms(),
        })?;
        Ok((key, manifest, total_bytes))
    }

    pub(crate) fn verify_snapshot(&self, snap_key: &str) -> Result<VerifySummary, CasError> {
        Ok(self.verify_snapshot_internal(snap_key)?.2)
    }

    pub(crate) fn restore_snapshot(
        &self,
        snap_key: &str,
        into_dir: &Path,
        restore_fm_path: Option<&Path>,
    ) -> Result<RestoreSummary, CasError> {
        let (manifest, fm_graph, _) = self.verify_snapshot_internal(snap_key)?;
        for entry in &manifest.entries {
            let _ = canonicalize_posix_path(&entry.path)?;
        }
        validate_all_symlink_targets(&manifest.entries)?;
        if let Some(fm_out) = restore_fm_path {
            preflight_restore_fm(snap_key, into_dir, fm_out, fm_graph.is_some())?;
        }
        let created_root = prepare_empty_restore_dir(into_dir)?;
        let mut rollback = RestoreRollbackGuard::new(into_dir.to_path_buf(), created_root);

        let mut dirs: Vec<&SnapshotEntry> = manifest
            .entries
            .iter()
            .filter(|e| e.kind == EntryKind::Directory)
            .collect();
        dirs.sort_by(|a, b| dir_depth_key(a).cmp(&dir_depth_key(b)));
        for d in &dirs {
            let dest = safe_join(into_dir, &d.path)?;
            fs::create_dir_all(&dest).io("mkdir", &dest)?;
        }
        for e in manifest
            .entries
            .iter()
            .filter(|e| e.kind == EntryKind::Regular)
        {
            self.restore_regular_entry(snap_key, into_dir, e)?;
        }
        for e in manifest
            .entries
            .iter()
            .filter(|e| e.kind == EntryKind::Symlink)
        {
            let dest = prepare_restore_parent(into_dir, &e.path)?;
            let target = e.symlink_target.as_deref().ok_or_else(|| {
                CasError::manifest(
                    snap_key,
                    format!("symlink entry {:?} missing target", e.path),
                )
            })?;
            create_symlink(target, &dest)?;
            set_path_mtime_nofollow(&dest, e.mtime_ns)?;
        }
        for d in dirs.iter().rev() {
            let dest = safe_join(into_dir, &d.path)?;
            set_path_mtime_nofollow(&dest, d.mtime_ns)?;
            set_file_mode(&dest, d.mode)?;
        }
        let fm_graph_restored_to = restore_fm_path
            .map(|fm_out| write_restored_fm(snap_key, fm_out, fm_graph.as_ref(), &mut rollback))
            .transpose()?;
        rollback.disarm();
        Ok(RestoreSummary {
            schema_version: SCHEMA_VERSION.to_string(),
            snapshot_key: manifest.snapshot_key,
            fm_graph_key: manifest.fm_graph_key,
            into: into_dir.display().to_string(),
            entries_restored: manifest.entries.len(),
            fm_graph_restored_to,
        })
    }

    fn restore_regular_entry(
        &self,
        snap_key: &str,
        into_dir: &Path,
        entry: &SnapshotEntry,
    ) -> Result<(), CasError> {
        let dest = prepare_restore_parent(into_dir, &entry.path)?;
        let mut out_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .io("create", &dest)?;
        let whole_key = entry.blob_key.as_deref().ok_or_else(|| {
            let label = if entry.chunks.is_empty() {
                "regular"
            } else {
                "chunked"
            };
            CasError::manifest(
                snap_key,
                format!("{label} entry {:?} missing blob_key", entry.path),
            )
        })?;
        let affected = std::slice::from_ref(&entry.path);
        if entry.chunks.is_empty() {
            let bytes = self.read_verified(ObjKind::Blob, whole_key, entry.size, affected)?;
            out_file.write_all(&bytes).io("write", &dest)?;
        } else {
            self.stream_verified_chunks(snap_key, entry, whole_key, affected, None, |_, bytes| {
                out_file.write_all(bytes).io("write", &dest)
            })?;
        }
        out_file.sync_all().io("sync", &dest)?;
        set_file_mtime(&out_file, entry.mtime_ns, &dest)?;
        set_file_mode(&dest, entry.mode)
    }

    pub(crate) fn read_index(&self) -> Result<SnapshotIndex, CasError> {
        let path = self.index_path();
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_file() => {}
            Ok(_) => {
                return Err(CasError::manifest(
                    "snapshots.json",
                    format!("index path {} is not a regular file", path.display()),
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(SnapshotIndex::default()),
            Err(e) => return Err(io_path("lstat", &path, &e)),
        }
        let bytes = fs::read(&path).io("read", &path)?;
        let index: SnapshotIndex = serde_json::from_slice(&bytes)
            .map_err(|e| CasError::json(format!("parse {}", path.display()), &e))?;
        ensure!(
            index.schema_version == SCHEMA_VERSION,
            CasError::manifest(
                "snapshots.json",
                format!(
                    "unexpected index schema_version {:?} (expected {SCHEMA_VERSION:?})",
                    index.schema_version
                )
            )
        );
        Ok(index)
    }

    pub(crate) fn load_and_verify_manifest(
        &self,
        snap_key: &str,
    ) -> Result<SnapshotManifest, CasError> {
        let expected_digest = parse_key_digest(snap_key, PREFIX_SNAPSHOT)?;
        let path = self.snapshot_path(snap_key)?;
        let bytes = read_regular_object(&path, snap_key, |p| {
            CasError::manifest(
                snap_key,
                format!("manifest path {} is not a regular file", p.display()),
            )
        })?;
        let manifest: SnapshotManifest = serde_json::from_slice(&bytes)
            .map_err(|e| CasError::manifest(snap_key, format!("invalid manifest json: {e}")))?;
        ensure!(
            manifest.schema_version == SCHEMA_VERSION,
            CasError::manifest(
                snap_key,
                format!("unexpected schema_version {:?}", manifest.schema_version)
            )
        );
        ensure!(
            manifest.chunk_size > 0,
            CasError::manifest(snap_key, "manifest chunk_size must be greater than zero")
        );
        ensure!(
            manifest.snapshot_key == snap_key,
            CasError::manifest(
                snap_key,
                format!(
                    "manifest snapshot_key field {:?} does not match requested key",
                    manifest.snapshot_key
                )
            )
        );
        let canonical_body = manifest.body().canonicalized();
        let recomputed = snapshot_key(&canonical_body)?;
        let actual_digest = parse_key_digest(&recomputed, PREFIX_SNAPSHOT)?;
        ensure!(
            actual_digest == expected_digest,
            CasError::corrupted(snap_key, expected_digest, actual_digest, &[])
        );
        let expected_bytes = canonical_json_bytes(&SnapshotManifest::from_body(
            snap_key.to_string(),
            canonical_body,
        ))?;
        ensure!(
            bytes == expected_bytes,
            CasError::manifest(
                snap_key,
                "manifest bytes on disk are not canonical (tampered formatting, unsorted collections, or duplicate entries)"
            )
        );
        Ok(manifest)
    }

    pub(crate) fn load_and_verify_fm_graph(
        &self,
        graph_key: &str,
    ) -> Result<FmGraphSnapshot, CasError> {
        let expected_digest = parse_key_digest(graph_key, PREFIX_FM_GRAPH)?;
        let path = self.fm_graph_path(graph_key)?;
        let bytes = read_regular_object(&path, graph_key, |p| {
            CasError::fm_graph(
                graph_key,
                format!("fm-graph path {} is not a regular file", p.display()),
            )
        })?;
        let raw_digest = sha256_domain(DOMAIN_FM_GRAPH, &bytes);
        ensure!(
            raw_digest == expected_digest,
            CasError::corrupted(graph_key, expected_digest, raw_digest, &[])
        );
        let graph: FmGraphSnapshot = serde_json::from_slice(&bytes)
            .map_err(|e| CasError::fm_graph(graph_key, format!("invalid fm-graph json: {e}")))?;
        let canonical = graph.canonicalized()?;
        ensure!(
            bytes == canonical_json_bytes(&canonical)?,
            CasError::fm_graph(graph_key, "fm-graph bytes on disk are not canonical")
        );
        let recomputed = fm_graph_key(&canonical)?;
        ensure!(
            recomputed == graph_key,
            CasError::fm_graph(
                graph_key,
                format!("recomputed canonical key {recomputed} differs from {graph_key}")
            )
        );
        canonical.validate_structure()?;
        Ok(canonical)
    }

    fn verify_snapshot_internal(
        &self,
        snap_key: &str,
    ) -> Result<(SnapshotManifest, Option<FmGraphSnapshot>, VerifySummary), CasError> {
        let manifest = self.load_and_verify_manifest(snap_key)?;
        if let Some(parent_key) = &manifest.parent_snapshot_key {
            let _ = parse_key_digest(parent_key, PREFIX_SNAPSHOT)?;
            ensure!(
                parent_key != snap_key,
                CasError::manifest(
                    snap_key,
                    "snapshot cannot declare itself as parent_snapshot_key"
                )
            );
        }
        let fm_graph = manifest
            .fm_graph_key
            .as_deref()
            .map(|k| self.load_and_verify_fm_graph(k))
            .transpose()?;
        if let Some(graph) = &fm_graph {
            validate_fm_graph_against_entries(graph, &manifest.entries)?;
        } else if let Some(e) = manifest.entries.iter().find(|e| !e.feature_ids.is_empty()) {
            return Err(CasError::fm_consistency(format!(
                "entry {:?} references feature_ids {:?} without an fm_graph_key",
                e.path, e.feature_ids
            )));
        }
        let (blob_paths, chunk_paths) = validate_manifest_entries(snap_key, &manifest.entries)?;
        let mut ctx = VerifyState {
            snap_key,
            chunk_size: manifest.chunk_size,
            blob_paths,
            chunk_paths,
            verified_blobs: BTreeMap::new(),
            verified_chunks: BTreeSet::new(),
            symlinks_verified: 0,
        };
        for entry in &manifest.entries {
            self.verify_manifest_entry(entry, &mut ctx)?;
        }
        let summary = VerifySummary {
            schema_version: SCHEMA_VERSION.to_string(),
            snapshot_key: manifest.snapshot_key.clone(),
            fm_graph_key: manifest.fm_graph_key.clone(),
            entries_verified: manifest.entries.len(),
            blobs_verified: ctx.verified_blobs.len(),
            chunks_verified: ctx.verified_chunks.len(),
            symlinks_verified: ctx.symlinks_verified,
            features_verified: fm_graph.as_ref().map_or(0, |g| g.features.len()),
        };
        Ok((manifest, fm_graph, summary))
    }

    fn verify_manifest_entry(
        &self,
        entry: &SnapshotEntry,
        ctx: &mut VerifyState<'_>,
    ) -> Result<(), CasError> {
        match entry.kind {
            EntryKind::Directory => {
                ensure!(
                    entry.size == 0
                        && entry.blob_key.is_none()
                        && entry.chunks.is_empty()
                        && entry.symlink_blob_key.is_none()
                        && entry.symlink_target.is_none(),
                    CasError::manifest(
                        ctx.snap_key,
                        format!(
                            "directory entry {:?} has unexpected payload fields",
                            entry.path
                        )
                    )
                );
                Ok(())
            }
            EntryKind::Symlink => self.verify_symlink_entry(entry, ctx),
            EntryKind::Regular => self.verify_regular_entry(entry, ctx),
        }
    }

    fn verify_symlink_entry(
        &self,
        entry: &SnapshotEntry,
        ctx: &mut VerifyState<'_>,
    ) -> Result<(), CasError> {
        let sk = ctx.snap_key;
        ensure!(
            entry.blob_key.is_none() && entry.chunks.is_empty(),
            CasError::manifest(
                sk,
                format!(
                    "symlink entry {:?} must not carry blob_key or chunks",
                    entry.path
                )
            )
        );
        let sym_key = entry.symlink_blob_key.as_deref().ok_or_else(|| {
            CasError::manifest(
                sk,
                format!("symlink entry {:?} missing symlink_blob_key", entry.path),
            )
        })?;
        let target = entry.symlink_target.as_deref().ok_or_else(|| {
            CasError::manifest(
                sk,
                format!("symlink entry {:?} missing symlink_target", entry.path),
            )
        })?;
        let target_len = u64::try_from(target.len()).unwrap_or(u64::MAX);
        let affected = std::slice::from_ref(&entry.path);
        ensure!(
            entry.size == target_len,
            CasError::size_mismatch(sym_key, entry.size, target_len, affected)
        );
        let raw = self.read_verified(ObjKind::Symlink, sym_key, entry.size, affected)?;
        let disk_target = String::from_utf8(raw).map_err(|_| {
            CasError::manifest(sk, format!("symlink blob {sym_key} is not valid UTF-8"))
        })?;
        ensure!(
            disk_target == target,
            CasError::manifest(
                sk,
                format!(
                    "symlink target mismatch for {:?}: manifest has {target:?}, blob has {disk_target:?}",
                    entry.path
                )
            )
        );
        ctx.symlinks_verified += 1;
        Ok(())
    }

    fn verify_regular_entry(
        &self,
        entry: &SnapshotEntry,
        ctx: &mut VerifyState<'_>,
    ) -> Result<(), CasError> {
        let sk = ctx.snap_key;
        ensure!(
            entry.symlink_blob_key.is_none() && entry.symlink_target.is_none(),
            CasError::manifest(
                sk,
                format!(
                    "regular entry {:?} must not carry symlink fields",
                    entry.path
                )
            )
        );
        let whole_key = entry.blob_key.as_deref().ok_or_else(|| {
            CasError::manifest(
                sk,
                format!("regular entry {:?} missing blob_key", entry.path),
            )
        })?;
        let fallback = [entry.path.clone()];
        let affected = ctx
            .blob_paths
            .get(whole_key)
            .map_or(&fallback[..], Vec::as_slice);
        if entry.chunks.is_empty() {
            ensure!(
                entry.size <= ctx.chunk_size,
                CasError::manifest(
                    sk,
                    format!(
                        "regular entry {:?} exceeds manifest chunk_size ({}) without chunks",
                        entry.path, ctx.chunk_size
                    )
                )
            );
            if let Some(&verified_size) = ctx.verified_blobs.get(whole_key) {
                ensure!(
                    verified_size == entry.size,
                    CasError::size_mismatch(whole_key, entry.size, verified_size, affected)
                );
            } else {
                let _ = self.read_verified(ObjKind::Blob, whole_key, entry.size, affected)?;
                ctx.verified_blobs.insert(whole_key.to_string(), entry.size);
            }
        } else {
            ensure!(
                entry.size > 0,
                CasError::manifest(
                    sk,
                    format!("zero-byte entry {:?} must not carry chunks", entry.path)
                )
            );
            self.stream_verified_chunks(
                sk,
                entry,
                whole_key,
                affected,
                Some((ctx.chunk_size, &ctx.chunk_paths)),
                |chunk, _| {
                    ctx.verified_chunks.insert(chunk.chunk_key.clone());
                    Ok(())
                },
            )?;
        }
        Ok(())
    }

    fn stream_verified_chunks<F>(
        &self,
        snap_key: &str,
        entry: &SnapshotEntry,
        whole_key: &str,
        affected: &[String],
        verify_meta: Option<(u64, &PathIndex)>,
        mut on_chunk: F,
    ) -> Result<(), CasError>
    where
        F: FnMut(&ChunkRef, &[u8]) -> Result<(), CasError>,
    {
        let expected_whole_digest = parse_key_digest(whole_key, PREFIX_BLOB)?;
        let mut whole_hasher = Sha256::new();
        whole_hasher.update(DOMAIN_BLOB);
        whole_hasher.update(entry.size.to_be_bytes());
        let mut offset = 0u64;
        let single_path = std::slice::from_ref(&entry.path);
        for (idx, chunk) in entry.chunks.iter().enumerate() {
            let chunk_affected = if let Some((chunk_size, chunk_paths)) = verify_meta {
                ensure!(
                    chunk.index == u32::try_from(idx).unwrap_or(u32::MAX) && chunk.offset == offset,
                    CasError::manifest(
                        snap_key,
                        format!(
                            "non-contiguous chunk sequence for {:?} at index {}",
                            entry.path, chunk.index
                        )
                    )
                );
                ensure!(
                    chunk.length > 0 && chunk.length <= chunk_size,
                    CasError::manifest(
                        snap_key,
                        format!(
                            "invalid chunk length {} for {:?} at index {} (chunk_size {chunk_size})",
                            chunk.length, entry.path, chunk.index
                        )
                    )
                );
                chunk_paths
                    .get(&chunk.chunk_key)
                    .map_or(single_path, Vec::as_slice)
            } else {
                single_path
            };
            let bytes = self.read_verified(
                ObjKind::Chunk,
                &chunk.chunk_key,
                chunk.length,
                chunk_affected,
            )?;
            whole_hasher.update(&bytes);
            on_chunk(chunk, &bytes)?;
            offset = offset.saturating_add(chunk.length);
        }
        ensure!(
            offset == entry.size,
            CasError::size_mismatch(whole_key, entry.size, offset, affected)
        );
        let actual_digest = super::hex(&whole_hasher.finalize());
        ensure!(
            actual_digest == expected_whole_digest,
            CasError::corrupted(whole_key, expected_whole_digest, actual_digest, affected)
        );
        Ok(())
    }

    fn walk_source(
        &self,
        root: &Path,
        dir: &Path,
        file_to_features: &PathIndex,
        entries: &mut Vec<SnapshotEntry>,
        skipped_specials: &mut Vec<SkippedSpecial>,
        stats: &mut SnapshotWriteStats,
    ) -> Result<(), CasError> {
        let mut children: Vec<PathBuf> = fs::read_dir(dir)
            .io("read_dir", dir)?
            .collect::<Result<Vec<_>, _>>()
            .io("dir entry", dir)?
            .into_iter()
            .map(|e| e.path())
            .collect();
        children.sort();
        for child in children {
            let rel = child.strip_prefix(root).map_err(|_| {
                CasError::invalid_path(
                    child.display().to_string(),
                    "failed to compute relative path",
                )
            })?;
            if rel.components().any(|c| c.as_os_str() == ".git") {
                continue;
            }
            let rel_posix = path_to_canonical_posix(rel)?;
            let meta = fs::symlink_metadata(&child).io("lstat", &child)?;
            let ft = meta.file_type();
            if let Some(kind) = sys::detect_special_file(ft) {
                skipped_specials.push(SkippedSpecial {
                    path: rel_posix,
                    kind: kind.to_string(),
                });
                continue;
            }
            let mut entry = SnapshotEntry {
                logical_file_id: logical_file_id(&rel_posix)?,
                feature_ids: file_to_features
                    .get(&rel_posix)
                    .cloned()
                    .unwrap_or_default(),
                path: rel_posix,
                kind: EntryKind::Directory,
                mode: extract_mode(&meta),
                mtime_ns: extract_mtime_ns(&meta)?,
                size: 0,
                blob_key: None,
                chunks: Vec::new(),
                symlink_blob_key: None,
                symlink_target: None,
                renamed_from: None,
            };
            if ft.is_symlink() {
                let target = read_symlink_utf8(&child, &entry.path)?;
                let sym_key = symlink_blob_key(&target);
                stats.record(
                    true,
                    self.write_len_prefixed_object(ObjKind::Symlink, &sym_key, target.as_bytes())?,
                );
                entry.kind = EntryKind::Symlink;
                entry.size = u64::try_from(target.len()).unwrap_or(u64::MAX);
                entry.symlink_blob_key = Some(sym_key);
                entry.symlink_target = Some(target);
                entries.push(entry);
            } else if ft.is_dir() {
                entries.push(entry);
                self.walk_source(
                    root,
                    &child,
                    file_to_features,
                    entries,
                    skipped_specials,
                    stats,
                )?;
            } else if ft.is_file() {
                let stored = self.store_regular_file(&child, stats)?;
                (entry.kind, entry.mode, entry.mtime_ns, entry.size) = (
                    EntryKind::Regular,
                    stored.mode,
                    stored.mtime_ns,
                    stored.size,
                );
                (entry.blob_key, entry.chunks) = (Some(stored.whole_key), stored.chunks);
                entries.push(entry);
            } else {
                skipped_specials.push(SkippedSpecial {
                    path: entry.path,
                    kind: "other".to_string(),
                });
            }
        }
        Ok(())
    }

    fn store_regular_file(
        &self,
        path: &Path,
        stats: &mut SnapshotWriteStats,
    ) -> Result<HashedRegularFile, CasError> {
        hash_regular_file(
            path,
            self.chunk_size,
            "path changed to non-regular file during snapshot",
            |kind, key, bytes| {
                let outcome = self.write_len_prefixed_object(kind, key, bytes)?;
                stats.record(matches!(kind, ObjKind::Blob | ObjKind::Symlink), outcome);
                Ok(())
            },
        )
    }

    fn write_len_prefixed_object(
        &self,
        kind: ObjKind,
        key: &str,
        bytes: &[u8],
    ) -> Result<WriteOutcome, CasError> {
        let (digest, dest) = (
            parse_key_digest(key, kind.prefix())?,
            kind.path(&self.cas_root, key)?,
        );
        self.write_object_once(&dest, bytes, key, digest, |b| {
            sha256_len_prefixed(kind.domain(), b)
        })
    }

    fn read_verified(
        &self,
        kind: ObjKind,
        key: &str,
        expected_size: u64,
        affected: &[String],
    ) -> Result<Vec<u8>, CasError> {
        let (expected_digest, path) = (
            parse_key_digest(key, kind.prefix())?,
            kind.path(&self.cas_root, key)?,
        );
        let bytes = read_regular_object(&path, key, |_| {
            CasError::corrupted(key, expected_digest, "<non-regular-file>", affected)
        })
        .map_err(|e| match e {
            CasError::MissingObject { key, .. } => CasError::missing(key, affected),
            other => other,
        })?;
        let actual_size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        ensure!(
            actual_size == expected_size,
            CasError::size_mismatch(key, expected_size, actual_size, affected)
        );
        let actual_digest = sha256_len_prefixed(kind.domain(), &bytes);
        ensure!(
            actual_digest == expected_digest,
            CasError::corrupted(key, expected_digest, actual_digest, affected)
        );
        Ok(bytes)
    }

    fn write_object_once<F>(
        &self,
        dest: &Path,
        bytes: &[u8],
        object_key: &str,
        expected_digest: &str,
        digest_fn: F,
    ) -> Result<WriteOutcome, CasError>
    where
        F: Fn(&[u8]) -> String,
    {
        match fs::symlink_metadata(dest) {
            Ok(meta) if meta.file_type().is_file() => {
                verify_existing_on_disk(dest, object_key, expected_digest, &digest_fn)?;
                return Ok(WriteOutcome::Deduplicated);
            }
            Ok(_) => {
                return Err(CasError::corrupted(
                    object_key,
                    expected_digest,
                    "<non-regular-file>",
                    &[],
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_path("lstat", dest, &e)),
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).io("create", parent)?;
        }
        let (tmp_path, mut guard) = self.stage_bytes(bytes)?;
        match fs::hard_link(&tmp_path, dest) {
            Ok(()) => {
                sys::sync_parent_dir(dest)?;
                Ok(WriteOutcome::Written)
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                verify_existing_on_disk(dest, object_key, expected_digest, &digest_fn)?;
                Ok(WriteOutcome::Deduplicated)
            }
            Err(e) if sys::is_hardlink_unsupported(&e) => {
                if let Ok(meta) = fs::symlink_metadata(dest) {
                    ensure!(
                        meta.file_type().is_file(),
                        CasError::corrupted(object_key, expected_digest, "<non-regular-file>", &[])
                    );
                    verify_existing_on_disk(dest, object_key, expected_digest, &digest_fn)?;
                    return Ok(WriteOutcome::Deduplicated);
                }
                fs::rename(&tmp_path, dest).map_err(|re| {
                    io_err(
                        format!("rename {} -> {}", tmp_path.display(), dest.display()),
                        &re,
                    )
                })?;
                guard.armed = false;
                sys::sync_parent_dir(dest)?;
                Ok(WriteOutcome::Written)
            }
            Err(e) => Err(io_err(
                format!("hard_link {} -> {}", tmp_path.display(), dest.display()),
                &e,
            )),
        }
    }

    fn stage_bytes(&self, bytes: &[u8]) -> Result<(PathBuf, TempFileGuard), CasError> {
        let staging = self.staging_dir();
        fs::create_dir_all(&staging).io("create", &staging)?;
        let pid = std::process::id();
        let (tmp_path, mut tmp_file) = (0..64)
            .find_map(|_| {
                let p = staging.join(format!(
                    ".tmp-{pid}-{}",
                    TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
                ));
                match OpenOptions::new().write(true).create_new(true).open(&p) {
                    Ok(f) => Some(Ok((p, f))),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
                    Err(e) => Some(Err(io_path("create staging", &p, &e))),
                }
            })
            .transpose()?
            .ok_or_else(|| CasError::Io {
                context: "create staging file".to_string(),
                message: "exhausted unique staging file attempts".to_string(),
            })?;
        let guard = TempFileGuard {
            path: tmp_path.clone(),
            armed: true,
        };
        tmp_file.write_all(bytes).io("write", &tmp_path)?;
        tmp_file.sync_all().io("sync", &tmp_path)?;
        Ok((tmp_path, guard))
    }

    fn record_snapshot_index(&self, entry: &SnapshotIndexEntry) -> Result<(), CasError> {
        let _lock = CasLock::acquire(&self.cas_root)?;
        let mut index = self.read_index()?;
        if !index
            .snapshots
            .iter()
            .any(|e| e.snapshot_key == entry.snapshot_key)
        {
            index.snapshots.push(entry.clone());
        }
        let (tmp_path, mut guard) = self.stage_bytes(&canonical_json_bytes(&index)?)?;
        let dest = self.index_path();
        fs::rename(&tmp_path, &dest).map_err(|e| {
            io_err(
                format!("rename {} -> {}", tmp_path.display(), dest.display()),
                &e,
            )
        })?;
        guard.armed = false;
        sys::sync_parent_dir(&dest)
    }
}

struct VerifyState<'a> {
    snap_key: &'a str,
    chunk_size: u64,
    blob_paths: PathIndex,
    chunk_paths: PathIndex,
    verified_blobs: BTreeMap<String, u64>,
    verified_chunks: BTreeSet<String>,
    symlinks_verified: usize,
}

struct HashedRegularFile {
    whole_key: String,
    size: u64,
    mode: u32,
    mtime_ns: i128,
    chunks: Vec<ChunkRef>,
}

#[derive(Default)]
struct SnapshotWriteStats {
    blobs_written: usize,
    blobs_deduplicated: usize,
    chunks_written: usize,
    chunks_deduplicated: usize,
}

impl SnapshotWriteStats {
    fn record(&mut self, is_blob: bool, outcome: WriteOutcome) {
        let slot = match (is_blob, outcome) {
            (true, WriteOutcome::Written) => &mut self.blobs_written,
            (true, WriteOutcome::Deduplicated) => &mut self.blobs_deduplicated,
            (false, WriteOutcome::Written) => &mut self.chunks_written,
            (false, WriteOutcome::Deduplicated) => &mut self.chunks_deduplicated,
        };
        *slot += 1;
    }
}

fn dir_depth_key(entry: &SnapshotEntry) -> (usize, &str) {
    (entry.path.matches('/').count(), entry.path.as_str())
}

fn read_symlink_utf8(path: &Path, err_path: &str) -> Result<String, CasError> {
    fs::read_link(path)
        .io("read_link", path)?
        .to_str()
        .map(str::to_string)
        .ok_or_else(|| CasError::invalid_path(err_path, "symlink target is not valid UTF-8"))
}

fn read_regular_object(
    path: &Path,
    key: &str,
    non_regular_err: impl FnOnce(&Path) -> CasError,
) -> Result<Vec<u8>, CasError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => return Err(non_regular_err(path)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(CasError::missing(key, &[])),
        Err(e) => return Err(io_path("lstat", path, &e)),
    }
    fs::read(path).io("read", path)
}

fn build_file_to_features(graph: Option<&FmGraphSnapshot>) -> PathIndex {
    let mut map: PathIndex = BTreeMap::new();
    for f in graph.into_iter().flat_map(|g| &g.features) {
        for a in f
            .files
            .iter()
            .filter(|a| a.status == FileAssocStatus::Present)
        {
            map.entry(a.path.clone()).or_default().push(f.id.clone());
        }
    }
    map.values_mut().for_each(sort_dedup);
    map
}

fn preflight_restore_fm(
    snap_key: &str,
    into_dir: &Path,
    fm_out: &Path,
    has_graph: bool,
) -> Result<(), CasError> {
    ensure!(
        has_graph,
        CasError::fm_consistency(format!(
            "--restore-fm requested ({}) but snapshot {snap_key} has no fm_graph_key",
            fm_out.display()
        ))
    );
    match fs::symlink_metadata(fm_out) {
        Ok(_) => {
            return Err(CasError::unsafe_target(
                fm_out.display().to_string(),
                "refusing to overwrite existing FM graph output file",
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_path("lstat", fm_out, &e)),
    }
    ensure!(
        !paths_overlap(into_dir, fm_out),
        CasError::unsafe_target(
            fm_out.display().to_string(),
            "refusing to place --restore-fm output inside --into restore directory"
        )
    );
    Ok(())
}

fn prepare_restore_parent(into_dir: &Path, rel: &str) -> Result<PathBuf, CasError> {
    let dest = safe_join(into_dir, rel)?;
    if let Some(parent) = dest.parent() {
        ensure_no_symlink_components(into_dir, parent)?;
        fs::create_dir_all(parent).io("mkdir", parent)?;
    }
    Ok(dest)
}

fn write_restored_fm(
    snap_key: &str,
    fm_out: &Path,
    fm_graph: Option<&FmGraphSnapshot>,
    rollback: &mut RestoreRollbackGuard,
) -> Result<String, CasError> {
    let graph = fm_graph.ok_or_else(|| {
        CasError::fm_consistency(format!(
            "--restore-fm requested ({}) but snapshot {snap_key} has no fm_graph_key",
            fm_out.display()
        ))
    })?;
    if let Some(parent) = fm_out.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).io("mkdir", parent)?;
    }
    let bytes = canonical_json_bytes(graph)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(fm_out)
        .io("create", fm_out)?;
    rollback.fm_file = Some(fm_out.to_path_buf());
    file.write_all(&bytes).io("write", fm_out)?;
    file.sync_all().io("sync", fm_out)?;
    Ok(fm_out.display().to_string())
}

type PathIndex = BTreeMap<String, Vec<String>>;

fn validate_manifest_entries(
    snap_key: &str,
    entries: &[SnapshotEntry],
) -> Result<(PathIndex, PathIndex), CasError> {
    let (mut blob_paths, mut chunk_paths): (PathIndex, PathIndex) = Default::default();
    let mut entry_kinds: BTreeMap<&str, EntryKind> = BTreeMap::new();
    for entry in entries {
        ensure!(
            canonicalize_posix_path(&entry.path)? == entry.path,
            CasError::manifest(snap_key, format!("non-canonical path {:?}", entry.path))
        );
        ensure!(
            entry_kinds
                .insert(entry.path.as_str(), entry.kind)
                .is_none(),
            CasError::manifest(snap_key, format!("duplicate entry path {:?}", entry.path))
        );
        ensure!(
            entry.mode & !0o777 == 0,
            CasError::manifest(
                snap_key,
                format!(
                    "entry {:?} has mode {:#o} outside allowed 0o777 mask",
                    entry.path, entry.mode
                )
            )
        );
        let expected_logical = logical_file_id(&entry.path)?;
        ensure!(
            entry.logical_file_id == expected_logical,
            CasError::manifest(
                snap_key,
                format!(
                    "logical_file_id mismatch for {:?}: expected {expected_logical}, found {}",
                    entry.path, entry.logical_file_id
                )
            )
        );
        if let Some(rf) = &entry.renamed_from {
            ensure!(
                entry.kind != EntryKind::Directory,
                CasError::manifest(
                    snap_key,
                    format!(
                        "directory entry {:?} must not carry renamed_from",
                        entry.path
                    )
                )
            );
            ensure!(
                canonicalize_posix_path(rf)? == *rf && rf != &entry.path,
                CasError::manifest(
                    snap_key,
                    format!("invalid renamed_from {rf:?} for entry {:?}", entry.path)
                )
            );
        }
        if entry.kind == EntryKind::Regular {
            if let Some(key) = &entry.blob_key {
                blob_paths
                    .entry(key.clone())
                    .or_default()
                    .push(entry.path.clone());
            }
            for chunk in &entry.chunks {
                chunk_paths
                    .entry(chunk.chunk_key.clone())
                    .or_default()
                    .push(entry.path.clone());
            }
        }
    }
    for entry in entries {
        let mut prefix_end = 0usize;
        while let Some(rel_slash) = entry.path[prefix_end..].find('/') {
            let slash_idx = prefix_end + rel_slash;
            let ancestor = &entry.path[..slash_idx];
            if let Some(kind) = entry_kinds.get(ancestor) {
                ensure!(
                    *kind == EntryKind::Directory,
                    CasError::manifest(
                        snap_key,
                        format!(
                            "path hierarchy conflict: {:?} has non-directory ancestor {ancestor:?} ({kind:?})",
                            entry.path
                        )
                    )
                );
            }
            prefix_end = slash_idx + 1;
        }
    }
    Ok((blob_paths, chunk_paths))
}

fn hash_regular_file(
    path: &Path,
    chunk_size: usize,
    non_regular_reason: &str,
    mut on_obj: impl FnMut(ObjKind, &str, &[u8]) -> Result<(), CasError>,
) -> Result<HashedRegularFile, CasError> {
    let mut file = sys::open_regular_nofollow(path)?;
    let meta = file.metadata().io("fstat", path)?;
    let path_str = path.display().to_string();
    ensure!(
        meta.file_type().is_file(),
        CasError::invalid_path(&path_str, non_regular_reason)
    );
    let (expected_size, mode, mtime_ns) =
        (meta.len(), extract_mode(&meta), extract_mtime_ns(&meta)?);
    if expected_size <= u64::try_from(chunk_size).unwrap_or(u64::MAX) {
        let mut bytes = Vec::with_capacity(usize::try_from(expected_size).unwrap_or(0));
        file.read_to_end(&mut bytes).io("read", path)?;
        let actual_size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        ensure!(
            actual_size == expected_size,
            CasError::size_mismatch(
                &path_str,
                expected_size,
                actual_size,
                std::slice::from_ref(&path_str)
            )
        );
        let key = blob_key(&bytes);
        on_obj(ObjKind::Blob, &key, &bytes)?;
        return Ok(HashedRegularFile {
            whole_key: key,
            size: actual_size,
            mode,
            mtime_ns,
            chunks: Vec::new(),
        });
    }
    let mut whole_hasher = Sha256::new();
    whole_hasher.update(DOMAIN_BLOB);
    whole_hasher.update(expected_size.to_be_bytes());
    let (mut chunks, mut offset, mut index, mut buf) =
        (Vec::new(), 0u64, 0u32, vec![0u8; chunk_size]);
    loop {
        let n = read_full_chunk(&mut file, &mut buf, path)?;
        if n == 0 {
            break;
        }
        let slice = &buf[..n];
        whole_hasher.update(slice);
        let c_key = chunk_key(slice);
        on_obj(ObjKind::Chunk, &c_key, slice)?;
        let len_u64 = u64::try_from(n).unwrap_or(u64::MAX);
        chunks.push(ChunkRef {
            index,
            offset,
            length: len_u64,
            chunk_key: c_key,
        });
        offset = offset.saturating_add(len_u64);
        index = index.saturating_add(1);
    }
    ensure!(
        offset == expected_size,
        CasError::size_mismatch(
            &path_str,
            expected_size,
            offset,
            std::slice::from_ref(&path_str)
        )
    );
    Ok(HashedRegularFile {
        whole_key: format!("{PREFIX_BLOB}{}", super::hex(&whole_hasher.finalize())),
        size: offset,
        mode,
        mtime_ns,
        chunks,
    })
}

fn verify_existing_on_disk<F>(
    path: &Path,
    object_key: &str,
    expected_digest: &str,
    digest_fn: &F,
) -> Result<(), CasError>
where
    F: Fn(&[u8]) -> String,
{
    let actual_digest = digest_fn(&fs::read(path).io("read", path)?);
    ensure!(
        actual_digest == expected_digest,
        CasError::corrupted(object_key, expected_digest, actual_digest, &[])
    );
    Ok(())
}

fn read_full_chunk(file: &mut File, buf: &mut [u8], path: &Path) -> Result<usize, CasError> {
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..]).io("read", path)?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

fn apply_rename_detection(
    parent_entries: &[SnapshotEntry],
    current_entries: &mut [SnapshotEntry],
) -> usize {
    let parent_ids: BTreeSet<&str> = parent_entries
        .iter()
        .map(|e| e.logical_file_id.as_str())
        .collect();
    let current_ids: BTreeSet<String> = current_entries
        .iter()
        .map(|e| e.logical_file_id.clone())
        .collect();
    let mut disappeared: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for entry in parent_entries {
        if !current_ids.contains(&entry.logical_file_id)
            && let Some(key) = entry
                .blob_key
                .as_deref()
                .or(entry.symlink_blob_key.as_deref())
        {
            disappeared
                .entry(key)
                .or_default()
                .push(entry.path.as_str());
        }
    }
    for paths in disappeared.values_mut() {
        paths.sort_unstable();
        paths.reverse();
    }
    let mut renamed = 0usize;
    for entry in current_entries.iter_mut() {
        if !parent_ids.contains(entry.logical_file_id.as_str())
            && let Some(key) = entry
                .blob_key
                .as_deref()
                .or(entry.symlink_blob_key.as_deref())
            && let Some(old_path) = disappeared.get_mut(key).and_then(Vec::pop)
        {
            entry.renamed_from = Some(old_path.to_string());
            renamed += 1;
        }
    }
    renamed
}

fn validate_fm_graph_against_entries(
    graph: &FmGraphSnapshot,
    entries: &[SnapshotEntry],
) -> Result<(), CasError> {
    graph.validate_structure()?;
    let entry_map: BTreeMap<&str, &SnapshotEntry> =
        entries.iter().map(|e| (e.path.as_str(), e)).collect();
    let mut feature_files: EdgeMap<'_> = BTreeMap::new();
    for f in &graph.features {
        let files_set = feature_files.entry(f.id.as_str()).or_default();
        for a in f
            .files
            .iter()
            .filter(|a| a.status == FileAssocStatus::Present)
        {
            let entry = entry_map.get(a.path.as_str()).ok_or_else(|| {
                CasError::fm_consistency(format!(
                    "feature {:?} references missing file {:?} (not marked external or missing)",
                    f.id, a.path
                ))
            })?;
            ensure!(
                entry.feature_ids.iter().any(|id| id == &f.id),
                CasError::fm_consistency(format!(
                    "bidirectional mismatch: feature {:?} references {:?}, but entry does not list feature",
                    f.id, a.path
                ))
            );
            files_set.insert(a.path.as_str());
        }
    }
    for entry in entries {
        for fid in &entry.feature_ids {
            let files_set = feature_files.get(fid.as_str()).ok_or_else(|| {
                CasError::fm_consistency(format!(
                    "entry {:?} references unknown feature {fid:?}",
                    entry.path
                ))
            })?;
            ensure!(
                files_set.contains(entry.path.as_str()),
                CasError::fm_consistency(format!(
                    "bidirectional mismatch: entry {:?} lists feature {fid:?}, but feature does not reference path",
                    entry.path
                ))
            );
        }
    }
    Ok(())
}

fn path_to_canonical_posix(rel: &Path) -> Result<String, CasError> {
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(seg) => parts.push(seg.to_str().ok_or_else(|| {
                CasError::invalid_path(rel.display().to_string(), "non-UTF-8 path component")
            })?),
            _ => {
                return Err(CasError::invalid_path(
                    rel.display().to_string(),
                    "non-normal path component in relative path",
                ));
            }
        }
    }
    canonicalize_posix_path(&parts.join("/"))
}

fn safe_join(root: &Path, canonical_rel: &str) -> Result<PathBuf, CasError> {
    Ok(canonicalize_posix_path(canonical_rel)?
        .split('/')
        .fold(root.to_path_buf(), |mut acc, s| {
            acc.push(s);
            acc
        }))
}

const MAX_SYMLINK_HOPS: usize = 40;

fn validate_symlink_target(entry_path: &str, target: &str) -> Result<(), CasError> {
    ensure!(
        !target.is_empty(),
        CasError::unsafe_target(entry_path, "symlink target must not be empty")
    );
    ensure!(
        !target.contains('\0'),
        CasError::unsafe_target(entry_path, "symlink target contains NUL byte")
    );
    ensure!(
        !target.starts_with('/'),
        CasError::unsafe_target(
            entry_path,
            format!("absolute symlink target {target:?} is refused on restore")
        )
    );
    let mut depth = i64::try_from(entry_path.split('/').count().saturating_sub(1)).unwrap_or(0);
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                depth -= 1;
                ensure!(
                    depth >= 0,
                    CasError::unsafe_target(
                        entry_path,
                        format!("symlink target {target:?} escapes restore root via '..'")
                    )
                );
            }
            ".git" => {
                return Err(CasError::unsafe_target(
                    entry_path,
                    format!("symlink target {target:?} references '.git'"),
                ));
            }
            _ => depth += 1,
        }
    }
    Ok(())
}

fn push_target_segments(queue: &mut Vec<String>, target: &str) {
    let parts: Vec<String> = target
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .map(str::to_string)
        .collect();
    queue.extend(parts.into_iter().rev());
}

fn validate_all_symlink_targets(entries: &[SnapshotEntry]) -> Result<(), CasError> {
    let mut symlinks: BTreeMap<&str, &str> = BTreeMap::new();
    for entry in entries.iter().filter(|e| e.kind == EntryKind::Symlink) {
        let target = entry
            .symlink_target
            .as_deref()
            .ok_or_else(|| CasError::unsafe_target(&entry.path, "symlink entry missing target"))?;
        validate_symlink_target(&entry.path, target)?;
        symlinks.insert(entry.path.as_str(), target);
    }
    for (&sym_path, &target) in &symlinks {
        let mut cwd: Vec<String> = sym_path.split('/').map(str::to_string).collect();
        let _ = cwd.pop();
        let (mut queue, mut hops) = (Vec::new(), 0usize);
        push_target_segments(&mut queue, target);
        while let Some(part) = queue.pop() {
            if part == ".." {
                ensure!(
                    cwd.pop().is_some(),
                    CasError::unsafe_target(
                        sym_path,
                        format!("symlink chain from {target:?} escapes restore root via '..'")
                    )
                );
                continue;
            }
            ensure!(
                part != ".git",
                CasError::unsafe_target(
                    sym_path,
                    format!("symlink chain from {target:?} references '.git'")
                )
            );
            cwd.push(part);
            if let Some(&next_target) = symlinks.get(cwd.join("/").as_str()) {
                hops += 1;
                ensure!(
                    hops <= MAX_SYMLINK_HOPS,
                    CasError::unsafe_target(
                        sym_path,
                        format!(
                            "symlink chain from {target:?} exceeds maximum hop depth ({MAX_SYMLINK_HOPS}; possible symlink loop)"
                        )
                    )
                );
                let _ = cwd.pop();
                push_target_segments(&mut queue, next_target);
            }
        }
    }
    Ok(())
}

fn paths_overlap(root: &Path, candidate: &Path) -> bool {
    let (norm_root, norm_cand) = (
        normalize_lexical_path(root),
        normalize_lexical_path(candidate),
    );
    if norm_cand == norm_root || norm_cand.starts_with(&norm_root) {
        return true;
    }
    if let (Ok(can_root), Some(cand_parent)) = (fs::canonicalize(root), candidate.parent())
        && let Ok(can_parent) = fs::canonicalize(cand_parent)
    {
        let can_cand = candidate
            .file_name()
            .map_or(can_parent.clone(), |name| can_parent.join(name));
        return can_cand == can_root || can_cand.starts_with(&can_root);
    }
    false
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn prepare_empty_restore_dir(into_dir: &Path) -> Result<bool, CasError> {
    match fs::symlink_metadata(into_dir) {
        Ok(meta) => {
            ensure!(
                meta.file_type().is_dir(),
                CasError::unsafe_target(
                    into_dir.display().to_string(),
                    "restore destination exists and is not a directory"
                )
            );
            ensure!(
                fs::read_dir(into_dir)
                    .io("read_dir", into_dir)?
                    .next()
                    .is_none(),
                CasError::unsafe_target(
                    into_dir.display().to_string(),
                    "refusing to restore into non-empty directory"
                )
            );
            Ok(false)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(into_dir).io("create", into_dir)?;
            Ok(true)
        }
        Err(e) => Err(io_path("lstat", into_dir, &e)),
    }
}

struct RestoreRollbackGuard {
    into_dir: PathBuf,
    created_root: bool,
    fm_file: Option<PathBuf>,
    armed: bool,
}

impl RestoreRollbackGuard {
    fn new(into_dir: PathBuf, created_root: bool) -> Self {
        Self {
            into_dir,
            created_root,
            fm_file: None,
            armed: true,
        }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RestoreRollbackGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(fm) = &self.fm_file {
            let _ = fs::remove_file(fm);
        }
        make_tree_writable_best_effort(&self.into_dir);
        if self.created_root {
            let _ = fs::remove_dir_all(&self.into_dir);
        } else if let Ok(entries) = fs::read_dir(&self.into_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    let _ = fs::remove_dir_all(&p);
                } else {
                    let _ = fs::remove_file(&p);
                }
            }
        }
    }
}

fn ensure_no_symlink_components(root: &Path, candidate: &Path) -> Result<(), CasError> {
    let rel = candidate.strip_prefix(root).map_err(|_| {
        CasError::unsafe_target(
            candidate.display().to_string(),
            "path escapes restore destination root",
        )
    })?;
    let mut current = root.to_path_buf();
    for component in rel.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(CasError::unsafe_target(
                    current.display().to_string(),
                    "refusing to traverse symlink component inside restore target",
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(io_path("lstat", &current, &e)),
        }
    }
    Ok(())
}

#[cfg(unix)]
mod sys {
    use super::{CasError, File, IoCtx, Path, fs, io, io_err, io_path};
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

    pub(super) fn make_tree_writable(dir: &Path) {
        if fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_dir()) {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    make_tree_writable(&entry.path());
                }
            }
        }
    }
    pub(super) fn open_regular_nofollow(path: &Path) -> Result<File, CasError> {
        use rustix::fs::{Mode, OFlags};
        rustix::fs::open(path, OFlags::RDONLY | OFlags::NOFOLLOW, Mode::empty())
            .map(File::from)
            .map_err(|errno| io_path("open(O_NOFOLLOW)", path, &errno.into()))
    }
    pub(super) fn sync_parent_dir(path: &Path) -> Result<(), CasError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            File::open(parent)
                .io("open dir", parent)?
                .sync_all()
                .io("sync dir", parent)?;
        }
        Ok(())
    }
    pub(super) fn is_hardlink_unsupported(error: &io::Error) -> bool {
        matches!(
            error.kind(),
            io::ErrorKind::Unsupported | io::ErrorKind::CrossesDevices
        ) || error.raw_os_error().is_some_and(|code| {
            matches!(
                rustix::io::Errno::from_raw_os_error(code),
                rustix::io::Errno::OPNOTSUPP
                    | rustix::io::Errno::NOSYS
                    | rustix::io::Errno::XDEV
                    | rustix::io::Errno::PERM
            )
        })
    }
    pub(super) fn is_process_alive(pid: u32) -> bool {
        i32::try_from(pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
            .is_some_and(|p| {
                matches!(
                    rustix::process::test_kill_process(p),
                    Ok(()) | Err(rustix::io::Errno::PERM)
                )
            })
    }
    pub(super) fn detect_special_file(ft: fs::FileType) -> Option<&'static str> {
        if ft.is_fifo() {
            Some("fifo")
        } else if ft.is_socket() {
            Some("socket")
        } else if ft.is_block_device() {
            Some("block_device")
        } else if ft.is_char_device() {
            Some("char_device")
        } else {
            None
        }
    }
    pub(super) fn extract_mode(meta: &fs::Metadata) -> u32 {
        meta.permissions().mode() & 0o777
    }
    pub(super) fn set_file_mode(path: &Path, mode: u32) -> Result<(), CasError> {
        let masked = mode & 0o777;
        fs::set_permissions(path, fs::Permissions::from_mode(masked))
            .map_err(|e| io_err(format!("chmod {masked:o} {}", path.display()), &e))
    }
    pub(super) fn create_symlink(target: &str, dest: &Path) -> Result<(), CasError> {
        std::os::unix::fs::symlink(target, dest)
            .map_err(|e| io_err(format!("symlink {} -> {target}", dest.display()), &e))
    }
    pub(super) fn set_path_mtime_nofollow(path: &Path, mtime_ns: i128) -> Result<(), CasError> {
        use rustix::fs::{AtFlags, CWD, Nsecs, Secs, Timespec, Timestamps, UTIME_OMIT, utimensat};
        let secs = Secs::try_from(mtime_ns.div_euclid(1_000_000_000)).map_err(|_| {
            CasError::invalid_key(
                mtime_ns.to_string(),
                "mtime seconds out of POSIX timespec range",
            )
        })?;
        let nsecs = Nsecs::try_from(mtime_ns.rem_euclid(1_000_000_000)).map_err(|_| {
            CasError::invalid_key(
                mtime_ns.to_string(),
                "mtime nanoseconds out of POSIX timespec range",
            )
        })?;
        let times = Timestamps {
            last_access: Timespec {
                tv_sec: 0,
                tv_nsec: UTIME_OMIT,
            },
            last_modification: Timespec {
                tv_sec: secs,
                tv_nsec: nsecs,
            },
        };
        utimensat(CWD, path, &times, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|errno| io_path("utimensat", path, &errno.into()))
    }
    pub(super) fn owned_by_me(meta: &fs::Metadata) -> bool {
        meta.uid() == rustix::process::geteuid().as_raw()
    }
}

#[cfg(not(unix))]
mod sys {
    use super::{CasError, File, IoCtx, Path, fs, io};
    pub(super) fn make_tree_writable(_: &Path) {}
    pub(super) fn open_regular_nofollow(path: &Path) -> Result<File, CasError> {
        File::open(path).io("open", path)
    }
    pub(super) fn sync_parent_dir(_: &Path) -> Result<(), CasError> {
        Ok(())
    }
    pub(super) fn is_hardlink_unsupported(e: &io::Error) -> bool {
        matches!(
            e.kind(),
            io::ErrorKind::Unsupported | io::ErrorKind::CrossesDevices
        )
    }
    pub(super) fn is_process_alive(_: u32) -> bool {
        false
    }
    pub(super) fn detect_special_file(_: fs::FileType) -> Option<&'static str> {
        None
    }
    pub(super) fn extract_mode(_: &fs::Metadata) -> u32 {
        0o644
    }
    pub(super) fn set_file_mode(_: &Path, _: u32) -> Result<(), CasError> {
        Ok(())
    }
    pub(super) fn create_symlink(_: &str, dest: &Path) -> Result<(), CasError> {
        Err(CasError::unsafe_target(
            dest.display().to_string(),
            "symlinks are not supported on this platform",
        ))
    }
    pub(super) fn set_path_mtime_nofollow(_: &Path, _: i128) -> Result<(), CasError> {
        Ok(())
    }
    pub(super) fn owned_by_me(_: &fs::Metadata) -> bool {
        false
    }
}

use sys::{
    create_symlink, extract_mode, make_tree_writable as make_tree_writable_best_effort,
    set_file_mode, set_path_mtime_nofollow,
};

fn extract_mtime_ns(meta: &fs::Metadata) -> Result<i128, CasError> {
    let modified = meta.modified().map_err(|e| io_err("read mtime", &e))?;
    let to_ns =
        |d: Duration| i128::from(d.as_secs()) * 1_000_000_000 + i128::from(d.subsec_nanos());
    Ok(match modified.duration_since(UNIX_EPOCH) {
        Ok(d) => to_ns(d),
        Err(err) => -to_ns(err.duration()),
    })
}

fn set_file_mtime(file: &File, mtime_ns: i128, path: &Path) -> Result<(), CasError> {
    let abs = mtime_ns.unsigned_abs();
    let secs = u64::try_from(abs / 1_000_000_000)
        .map_err(|_| CasError::invalid_key(mtime_ns.to_string(), "mtime seconds out of range"))?;
    let dur = Duration::new(secs, u32::try_from(abs % 1_000_000_000).unwrap_or(0));
    let time = if mtime_ns >= 0 {
        UNIX_EPOCH.checked_add(dur)
    } else {
        UNIX_EPOCH.checked_sub(dur)
    }
    .ok_or_else(|| CasError::invalid_key(mtime_ns.to_string(), "mtime out of SystemTime range"))?;
    file.set_modified(time).io("set_modified", path)
}

fn now_unix_ms() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    i64::try_from(millis).unwrap_or(i64::MAX)
}

pub(crate) fn inspect_key_of(
    path: &Path,
    logical_path: Option<&str>,
    chunk_size: usize,
) -> Result<KeyOfReport, CasError> {
    ensure!(
        chunk_size > 0,
        CasError::invalid_key("chunk_size", "chunk_size must be greater than zero")
    );
    let meta = fs::symlink_metadata(path).io("lstat", path)?;
    let (logical_path, logical_file_id) = match logical_path {
        Some(rel) => {
            let c = canonicalize_posix_path(rel)?;
            let id = logical_file_id(&c)?;
            (Some(c), Some(id))
        }
        None => (None, None),
    };
    let base = KeyOfReport {
        schema_version: SCHEMA_VERSION.to_string(),
        kind: EntryKind::Regular,
        size: 0,
        blob_key: None,
        symlink_blob_key: None,
        symlink_target: None,
        chunks: Vec::new(),
        logical_path,
        logical_file_id,
    };
    if meta.file_type().is_symlink() {
        let target = read_symlink_utf8(path, &path.display().to_string())?;
        return Ok(KeyOfReport {
            kind: EntryKind::Symlink,
            size: u64::try_from(target.len()).unwrap_or(u64::MAX),
            symlink_blob_key: Some(symlink_blob_key(&target)),
            symlink_target: Some(target),
            ..base
        });
    }
    ensure!(
        meta.file_type().is_file(),
        CasError::invalid_path(
            path.display().to_string(),
            "key-of requires a regular file or symlink"
        )
    );
    let hashed = hash_regular_file(
        path,
        chunk_size,
        "key-of requires a regular file or symlink",
        |_, _, _| Ok(()),
    )?;
    Ok(KeyOfReport {
        size: hashed.size,
        blob_key: Some(hashed.whole_key),
        chunks: hashed.chunks,
        ..base
    })
}

pub(crate) fn command(arguments: &[String]) -> Result<i32, String> {
    let Some(subcommand) = arguments.first() else {
        return Err(CAS_USAGE.to_string());
    };
    let flags = Flags::parse_with_switches(&arguments[1..], &["json"])
        .map_err(|e| format!("{e}\n{CAS_USAGE}"))?;
    match subcommand.as_str() {
        "snapshot" => cmd_snapshot(&flags),
        "restore" => cmd_restore(&flags),
        "verify" => cmd_verify(&flags),
        "key-of" => cmd_key_of(&flags),
        other => Err(format!("unknown backup cas command {other}\n{CAS_USAGE}")),
    }
}

fn reject_unknown_flags(flags: &Flags, allowed: &[&str]) -> Result<(), String> {
    if let Some(name) = flags.names().into_iter().find(|n| !allowed.contains(n)) {
        return Err(format!("unknown flag --{name}\n{CAS_USAGE}"));
    }
    Ok(())
}

fn print_pretty_json(value: &impl Serialize) -> Result<i32, String> {
    println!(
        "{}",
        serde_json::to_string_pretty(value).map_err(|e| e.to_string())?
    );
    Ok(0)
}

fn cmd_snapshot(flags: &Flags) -> Result<i32, String> {
    reject_unknown_flags(flags, &["source", "store", "fm-graph", "parent"])?;
    let (source, store_root) = (
        PathBuf::from(flags.required("source")?),
        PathBuf::from(flags.required("store")?),
    );
    let fm_graph_opt = flags
        .get("fm-graph")
        .map(|p| {
            let bytes = fs::read(&p).map_err(|e| format!("read {p}: {e}"))?;
            serde_json::from_slice::<FmGraphSnapshot>(&bytes)
                .map_err(|e| format!("parse fm-graph {p}: {e}"))
        })
        .transpose()?;
    let store = CasStore::open(&store_root).map_err(|e| e.to_string())?;
    if let Err(e) = store.sweep_staging() {
        eprintln!("spawn backup cas: staging sweep: {e}");
    }
    let s = store
        .create_snapshot(
            &source,
            fm_graph_opt.as_ref(),
            flags.get("parent").as_deref(),
        )
        .map_err(|e| e.to_string())?;
    if flags.switch("json") {
        return print_pretty_json(&s);
    }
    println!("snapshot_key: {}", s.snapshot_key);
    if let Some(fg) = &s.fm_graph_key {
        println!("fm_graph_key: {fg}");
    }
    println!(
        "entries: {} bytes: {} blobs: +{} ({} dedup) chunks: +{} ({} dedup) renamed: {}",
        s.entry_count,
        s.total_bytes,
        s.blobs_written,
        s.blobs_deduplicated,
        s.chunks_written,
        s.chunks_deduplicated,
        s.renamed_count
    );
    Ok(0)
}

fn cmd_restore(flags: &Flags) -> Result<i32, String> {
    reject_unknown_flags(flags, &["store", "snapshot", "into", "restore-fm"])?;
    let store = CasStore::open_read_only(Path::new(&flags.required("store")?));
    let restore_fm = flags.get("restore-fm").map(PathBuf::from);
    let s = store
        .restore_snapshot(
            &flags.required("snapshot")?,
            Path::new(&flags.required("into")?),
            restore_fm.as_deref(),
        )
        .map_err(|e| e.to_string())?;
    if flags.switch("json") {
        return print_pretty_json(&s);
    }
    println!(
        "restored {} ({} entries) into {}",
        s.snapshot_key, s.entries_restored, s.into
    );
    if let Some(fm) = &s.fm_graph_restored_to {
        println!("fm_graph_restored_to: {fm}");
    }
    Ok(0)
}

#[derive(Serialize)]
struct VerifyJson<'a> {
    verified: bool,
    #[serde(flatten)]
    summary: &'a VerifySummary,
}

fn cmd_verify(flags: &Flags) -> Result<i32, String> {
    reject_unknown_flags(flags, &["store", "snapshot"])?;
    let store = CasStore::open_read_only(Path::new(&flags.required("store")?));
    let s = store
        .verify_snapshot(&flags.required("snapshot")?)
        .map_err(|e| e.to_string())?;
    if flags.switch("json") {
        return print_pretty_json(&VerifyJson {
            verified: true,
            summary: &s,
        });
    }
    println!(
        "verified {} (entries: {}, blobs: {}, chunks: {}, symlinks: {}, features: {})",
        s.snapshot_key,
        s.entries_verified,
        s.blobs_verified,
        s.chunks_verified,
        s.symlinks_verified,
        s.features_verified
    );
    Ok(0)
}

fn cmd_key_of(flags: &Flags) -> Result<i32, String> {
    reject_unknown_flags(flags, &["file", "logical-path"])?;
    let r = inspect_key_of(
        Path::new(&flags.required("file")?),
        flags.get("logical-path").as_deref(),
        DEFAULT_CHUNK_SIZE,
    )
    .map_err(|e| e.to_string())?;
    if flags.switch("json") {
        return print_pretty_json(&r);
    }
    for (label, val) in [
        ("blob_key", &r.blob_key),
        ("symlink_blob_key", &r.symlink_blob_key),
        ("logical_file_id", &r.logical_file_id),
    ] {
        if let Some(v) = val {
            println!("{label}: {v}");
        }
    }
    println!("size: {}", r.size);
    Ok(0)
}

const EXPORT_LOCK: &str = ".spawn-export.lock";

struct TempExportDir {
    path: PathBuf,
    _lock: File,
}

impl TempExportDir {
    fn create(parent: Option<&Path>, label: &str) -> Result<Self, String> {
        let base = parent.map_or_else(std::env::temp_dir, Path::to_path_buf);
        let reclaim = reclaim_stale_exports(&base, label);
        if reclaim.removed > 0 {
            eprintln!(
                "spawn backup: reclaimed {} stale D6 export dir(s) under {}",
                reclaim.removed,
                base.display()
            );
        }
        for error in &reclaim.errors {
            eprintln!("spawn backup: stale D6 export dir: {error}");
        }
        let path = base.join(format!(
            "spawn-{label}-{}-{}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path)
            .map_err(|e| format!("create temporary D6 export dir {}: {e}", path.display()))?;
        let lock_path = path.join(EXPORT_LOCK);
        let lock = File::create(&lock_path)
            .and_then(|f| f.lock().map(|()| f))
            .map_err(|e| format!("lock {}: {e}", lock_path.display()))?;
        Ok(Self { path, _lock: lock })
    }
}

impl Drop for TempExportDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Reclaimed {
    removed: usize,
    errors: Vec<String>,
}

fn reclaim_stale_exports(base: &Path, label: &str) -> Reclaimed {
    let mut reclaimed = Reclaimed::default();
    let Ok(entries) = (cfg!(unix))
        .then(|| fs::read_dir(base))
        .transpose()
        .ok()
        .flatten()
        .ok_or(())
    else {
        return reclaimed;
    };
    let prefix = format!("spawn-{label}-");
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.strip_prefix(&prefix))
            .and_then(|r| r.split_once('-'))
            .filter(|(_, seq)| !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|(pid, _)| pid.parse::<u32>().ok())
        else {
            continue;
        };
        if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir() && sys::owned_by_me(&m))
            || sys::is_process_alive(pid)
            || File::open(path.join(EXPORT_LOCK)).is_ok_and(|f| f.try_lock().is_err())
        {
            continue;
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => reclaimed.removed += 1,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => reclaimed
                .errors
                .push(format!("remove {}: {e}", path.display())),
        }
    }
    reclaimed
}

/// Read-only view over [`crate::sources::BorrowedPgRefLedger`] for backup export.
struct BorrowedPgRefLedger<'a>(&'a spawn_postgres::PostgresStore);

impl BorrowedPgRefLedger<'_> {
    fn inner(&self) -> crate::sources::BorrowedPgRefLedger<'_> {
        crate::sources::BorrowedPgRefLedger::new(self.0)
    }
    fn ro<T>() -> Result<T, spawn_host::D6StoreError> {
        Err(spawn_host::D6StoreError::Ledger(
            "backup export ledger is read-only".into(),
        ))
    }
}

macro_rules! ro_ledger_methods {
    (
        ro: [ $( $rfn:ident ( $($rty:ty),* ) -> $rret:ty ),* $(,)? ]
        fwd: [ $( $ffn:ident ( $($farg:ident : $fty:ty),* ) -> $fret:ty ),* $(,)? ]
    ) => {
        impl spawn_host::RefLedger for BorrowedPgRefLedger<'_> {
            $( fn $rfn(&self, $(_: $rty),*) -> Result<$rret, spawn_host::D6StoreError> { Self::ro() } )*
            $( fn $ffn(&self, $($farg: $fty),*) -> Result<$fret, spawn_host::D6StoreError> { self.inner().$ffn($($farg),*) } )*
        }
    };
}

ro_ledger_methods! {
    ro: [
        record_snapshot(&spawn_cas::Digest, &spawn_cas::GitOid, &spawn_cas::Digest, &[spawn_cas::Digest], &str, i64) -> spawn_cas::Digest,
        record_snapshots(&[spawn_host::SnapshotRecord]) -> Vec<spawn_cas::Digest>,
        cas_ref(&str, &str, spawn_host::D6RefKind, Option<&spawn_cas::Digest>, &spawn_cas::Digest, &str) -> u64,
        land_main_ref(&str, &str, Option<&spawn_cas::Digest>, &spawn_cas::Digest, Option<i64>, &str) -> u64,
        retire_project_refs(&str, &str) -> usize,
    ]
    fwd: [
        get_snapshot(id: &spawn_cas::Digest) -> Option<spawn_host::LedgerSnapshot>,
        get_snapshot_by_oid(git_oid: &spawn_cas::GitOid) -> Option<spawn_host::LedgerSnapshot>,
        recorded_snapshots(git_oids: &[spawn_cas::GitOid]) -> std::collections::HashMap<spawn_cas::GitOid, spawn_host::LedgerSnapshot>,
        snapshots_by_ids(ids: &[spawn_cas::Digest]) -> std::collections::HashMap<spawn_cas::Digest, spawn_host::LedgerSnapshot>,
        snapshot_reaches(roots: &[spawn_cas::Digest], target: &spawn_cas::Digest) -> bool,
        reachable_snapshots(roots: &[spawn_cas::Digest]) -> std::collections::HashSet<spawn_cas::Digest>,
        reachable_snapshot_rows(roots: &[spawn_cas::Digest]) -> std::collections::HashMap<spawn_cas::Digest, spawn_host::LedgerSnapshot>,
        list_refs(project: Option<&str>) -> Vec<spawn_host::LedgerRef>,
        list_projects() -> Vec<String>,
    ]
}

pub(super) struct PreparedBundleSource {
    git_dir: String,
    d6_exported: bool,
    _scratch: Option<TempExportDir>,
}

impl PreparedBundleSource {
    pub(super) fn git_dir(&self) -> &str {
        &self.git_dir
    }
    pub(super) const fn is_d6(&self) -> bool {
        self.d6_exported
    }
}

fn push_unique(candidates: &mut Vec<String>, value: &str) {
    if !value.is_empty() && !candidates.iter().any(|existing| existing == value) {
        candidates.push(value.to_string());
    }
}

fn push_path_candidates(candidates: &mut Vec<String>, path: &Path) {
    push_unique(candidates, &path.to_string_lossy());
    if let Ok(canonical) = fs::canonicalize(path) {
        push_unique(candidates, &canonical.to_string_lossy());
    }
}

fn d6_source_project_candidates(root: &Path, source: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    push_unique(&mut candidates, source);
    push_unique(&mut candidates, source.trim_end_matches('/'));
    if source.starts_with('/') && !source.contains("://") {
        let src_path = Path::new(source);
        push_path_candidates(&mut candidates, src_path);
        let dot_git = src_path.join(".git");
        if dot_git.is_dir() {
            push_path_candidates(&mut candidates, &dot_git);
        }
    }
    if let Ok(mirror) = crate::sources::mirror_path(root, Some(source)) {
        push_path_candidates(&mut candidates, &mirror);
    }
    candidates
}

fn find_live_non_wip_d6_project(
    store: &spawn_postgres::PostgresStore,
    root: &Path,
    source: &str,
) -> Result<Option<(String, usize)>, String> {
    for project in d6_source_project_candidates(root, source) {
        let rows = store
            .list_refs(Some(&project))
            .map_err(|e| format!("list D6 refs for {project}: {e}"))?;
        let live = rows
            .iter()
            .filter(|r| !matches!(r.kind, spawn_postgres::RefKind::Wip))
            .count();
        if live > 0 {
            return Ok(Some((project, live)));
        }
    }
    Ok(None)
}

fn prepare_source_for_bundle_with_cas(
    store: &spawn_postgres::PostgresStore,
    root: &Path,
    source: &str,
    cas_dir_override: Option<&Path>,
    export_parent: Option<&Path>,
) -> Result<PreparedBundleSource, String> {
    let Some((project, live_count)) = find_live_non_wip_d6_project(store, root, source)? else {
        return Ok(PreparedBundleSource {
            git_dir: source.to_string(),
            d6_exported: false,
            _scratch: None,
        });
    };
    let cas_dir = match cas_dir_override {
        Some(dir) => dir.to_path_buf(),
        None => crate::config::D6RuntimeConfig::from_env()?.effective_cas_dir(root),
    };
    if !cas_dir.is_dir() || !cas_dir.join(spawn_cas::CAS_MARKER).is_file() {
        return Err(format!(
            "D6 CAS store missing or uninitialized at {} while project {project} has {live_count} live non-WIP ref(s) in Postgres",
            cas_dir.display()
        ));
    }
    let cas = spawn_host::CasMerkleStore::open(&cas_dir)
        .map_err(|e| format!("open D6 CAS store at {}: {e}", cas_dir.display()))?;
    let scratch = TempExportDir::create(export_parent, "backup-d6-export")?;
    let export_dir = scratch.path.join("repo.git");
    let ledger = BorrowedPgRefLedger(store);
    spawn_host::GitBorderAdapter::new()
        .export_project(&cas, &ledger, &project, &export_dir)
        .map_err(|e| {
            format!(
                "export D6 project {project} from CAS at {} via Git border adapter: {e}",
                cas_dir.display()
            )
        })?;
    Ok(PreparedBundleSource {
        git_dir: export_dir.to_string_lossy().into_owned(),
        d6_exported: true,
        _scratch: Some(scratch),
    })
}

pub(super) fn prepare_source_for_bundle(
    store: &spawn_postgres::PostgresStore,
    root: &Path,
    source: &str,
) -> Result<PreparedBundleSource, String> {
    prepare_source_for_bundle_with_cas(store, root, source, None, None)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::*;
    use std::sync::Arc;
    use std::thread;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            use std::os::unix::fs::DirBuilderExt;
            let root = if Path::new("/tmp").is_dir() {
                fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"))
            } else {
                std::env::temp_dir()
            };
            for _ in 0..32 {
                let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let cand = root.join(format!("sp-cas-{label}-{}-{seq}", std::process::id()));
                match fs::DirBuilder::new().mode(0o700).create(&cand) {
                    Ok(()) => return Self { path: cand },
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(e) => panic!("create temp dir {}: {e}", cand.display()),
                }
            }
            panic!("could not allocate temp dir");
        }
        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            make_tree_writable_best_effort(&self.path);
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_meta(path: &Path, data: &[u8], mode: u32, mtime_ns: i128) {
        if let Some(p) = path.parent() {
            fs::create_dir_all(p).unwrap();
        }
        let mut f = File::create(path).unwrap();
        f.write_all(data).unwrap();
        f.sync_all().unwrap();
        set_file_mode(path, mode).unwrap();
        set_file_mtime(&f, mtime_ns, path).unwrap();
    }

    fn sample_fm_graph() -> FmGraphSnapshot {
        FmGraphSnapshot {
            schema_version: SCHEMA_VERSION.into(),
            features: vec![
                FmFeature {
                    id: "storage-core".into(),
                    title: "Recoverable CAS Core".into(),
                    summary: Some("Deterministic keys and blobs".into()),
                    parent_id: None,
                    files: vec![
                        FmFileAssoc {
                            path: "src/lib.rs".into(),
                            status: FileAssocStatus::Present,
                        },
                        FmFileAssoc {
                            path: "docs/external.md".into(),
                            status: FileAssocStatus::External,
                        },
                    ],
                    provenance: vec![FmProvenanceRef {
                        kind: "objective".into(),
                        reference: "objective:4/559".into(),
                        title: Some("Recoverable storage keys".into()),
                        url: None,
                    }],
                },
                FmFeature {
                    id: "cli-layer".into(),
                    title: "CLI Subcommand".into(),
                    summary: None,
                    parent_id: Some("storage-core".into()),
                    files: vec![FmFileAssoc {
                        path: "bin/run.sh".into(),
                        status: FileAssocStatus::Present,
                    }],
                    provenance: Vec::new(),
                },
            ],
            relations: vec![FmRelation {
                from: "cli-layer".into(),
                to: "storage-core".into(),
                kind: RelationKind::DependsOn,
            }],
            boundaries: FmBoundaries {
                include_roots: vec!["src".into(), "bin".into()],
                exclude_globs: vec!["target/**".into()],
            },
        }
    }

    #[test]
    fn cas_determinism_identity_chunking_and_round_trip_contract() {
        // Domain-separated keys & logical IDs
        let data = b"hello recoverable storage";
        let (bk, ck, sk) = (
            blob_key(data),
            chunk_key(data),
            symlink_blob_key("hello recoverable storage"),
        );
        assert!(
            bk.starts_with(PREFIX_BLOB)
                && ck.starts_with(PREFIX_CHUNK)
                && sk.starts_with(PREFIX_SYMLINK)
        );
        assert_ne!(bk.strip_prefix(PREFIX_BLOB), ck.strip_prefix(PREFIX_CHUNK));
        assert_ne!(
            bk.strip_prefix(PREFIX_BLOB),
            sk.strip_prefix(PREFIX_SYMLINK)
        );
        let id1 = logical_file_id("src/lib.rs").unwrap();
        assert!(
            id1.starts_with(PREFIX_LOGICAL)
                && id1 == logical_file_id("src/lib.rs").unwrap()
                && id1 != logical_file_id("src/other.rs").unwrap()
        );
    }

    #[test]
    fn cas_cross_store_determinism_and_round_trip_contract() {
        // Cross-store determinism + FM graph permutation invariance
        let (src, st_a, st_b, out_dir, fm_dir) = (
            TempDir::new("rt-src"),
            TempDir::new("rt-a"),
            TempDir::new("rt-b"),
            TempDir::new("rt-out"),
            TempDir::new("rt-fm"),
        );
        let (file_mt, pre_mt, sym_mt, dir_mt) = (
            1_750_000_111_222_333_444_i128,
            -86_400_500_000_000_i128,
            1_750_000_222_111_000_999_i128,
            1_750_000_333_444_555_666_i128,
        );
        let all_bytes: Vec<u8> = (0u8..=255).collect();
        let large: Vec<u8> = (0..3500).map(|i| u8::try_from(i % 251).unwrap()).collect();
        write_meta(&src.path().join("empty.bin"), b"", 0o644, file_mt);
        write_meta(&src.path().join("src/lib.rs"), &all_bytes, 0o644, file_mt);
        write_meta(&src.path().join("bin/run.sh"), &large, 0o755, pre_mt);
        write_meta(
            &src.path().join("ro_dir/secret.txt"),
            b"readonly",
            0o444,
            file_mt,
        );
        fs::create_dir_all(src.path().join("empty/deep")).unwrap();
        create_symlink("../src/lib.rs", &src.path().join("bin/lib_link")).unwrap();
        set_path_mtime_nofollow(&src.path().join("bin/lib_link"), sym_mt).unwrap();
        for rel in ["empty/deep", "empty", "src", "bin", "ro_dir"] {
            set_path_mtime_nofollow(&src.path().join(rel), dir_mt).unwrap();
        }
        set_file_mode(&src.path().join("ro_dir"), 0o555).unwrap();

        let graph = sample_fm_graph();
        let mut perm = graph.clone();
        perm.features.reverse();
        perm.features[1].files.reverse();
        assert_eq!(fm_graph_key(&graph).unwrap(), fm_graph_key(&perm).unwrap());

        let cas_a = CasStore::open_with_chunk_size(st_a.path(), 1024).unwrap();
        let cas_b = CasStore::open_with_chunk_size(st_b.path(), 1024).unwrap();
        let snap_a = cas_a
            .create_snapshot(src.path(), Some(&graph), None)
            .unwrap();
        let snap_b = cas_b
            .create_snapshot(src.path(), Some(&graph), None)
            .unwrap();
        set_file_mode(&src.path().join("ro_dir"), 0o755).unwrap();
        assert_eq!(
            (
                &snap_a.snapshot_key,
                &snap_a.fm_graph_key,
                snap_a.chunks_written
            ),
            (&snap_b.snapshot_key, &snap_b.fm_graph_key, 4)
        );
        let verified = cas_a.verify_snapshot(&snap_a.snapshot_key).unwrap();
        assert_eq!(
            (
                verified.chunks_verified,
                verified.symlinks_verified,
                verified.features_verified
            ),
            (4, 1, 2)
        );

        let restored_tree = out_dir.path().join("tree");
        let restored_fm = fm_dir.path().join("fm.json");
        let restored = cas_a
            .restore_snapshot(&snap_a.snapshot_key, &restored_tree, Some(&restored_fm))
            .unwrap();
        assert_eq!(restored.entries_restored, snap_a.entry_count);
        verify_restored_tree_metadata(
            &restored_tree,
            &restored_fm,
            (&all_bytes, &large),
            [pre_mt, sym_mt, dir_mt],
            snap_a.fm_graph_key.as_deref(),
        );
        let snap_rt = cas_b
            .create_snapshot(&restored_tree, Some(&graph), None)
            .unwrap();
        set_file_mode(&restored_tree.join("ro_dir"), 0o755).unwrap();
        assert_eq!(snap_a.snapshot_key, snap_rt.snapshot_key);
    }

    fn verify_restored_tree_metadata(
        restored_tree: &Path,
        restored_fm: &Path,
        (all_bytes, large): (&[u8], &[u8]),
        [pre_mt, sym_mt, dir_mt]: [i128; 3],
        expected_fm_key: Option<&str>,
    ) {
        assert_eq!(fs::read(restored_tree.join("empty.bin")).unwrap(), b"");
        assert_eq!(
            fs::read(restored_tree.join("src/lib.rs")).unwrap(),
            all_bytes
        );
        assert_eq!(fs::read(restored_tree.join("bin/run.sh")).unwrap(), large);
        assert_eq!(
            fs::read_link(restored_tree.join("bin/lib_link")).unwrap(),
            PathBuf::from("../src/lib.rs")
        );
        assert_eq!(
            extract_mode(&fs::symlink_metadata(restored_tree.join("ro_dir")).unwrap()),
            0o555
        );
        assert_eq!(
            extract_mode(&fs::symlink_metadata(restored_tree.join("ro_dir/secret.txt")).unwrap()),
            0o444
        );
        assert_eq!(
            extract_mtime_ns(&fs::symlink_metadata(restored_tree.join("bin/run.sh")).unwrap())
                .unwrap(),
            pre_mt
        );
        assert_eq!(
            extract_mtime_ns(&fs::symlink_metadata(restored_tree.join("bin/lib_link")).unwrap())
                .unwrap(),
            sym_mt
        );
        for rel in ["empty/deep", "empty", "src", "bin", "ro_dir"] {
            assert_eq!(
                extract_mtime_ns(&fs::symlink_metadata(restored_tree.join(rel)).unwrap()).unwrap(),
                dir_mt
            );
        }
        let r_graph: FmGraphSnapshot =
            serde_json::from_slice(&fs::read(restored_fm).unwrap()).unwrap();
        assert_eq!(fm_graph_key(&r_graph).unwrap(), expected_fm_key.unwrap());
    }

    #[test]
    fn cas_dedup_renames_delta_and_rollback_contract() {
        let file_mt = 1_750_000_111_222_333_444_i128;
        let out_dir = TempDir::new("dup-out");
        // Duplicates, renames, unix socket skipping, parentless delta restore, rollback guard, read-only open
        let (dsrc, ds1, ds2) = (
            TempDir::new("dup-src"),
            TempDir::new("dup-s1"),
            TempDir::new("dup-s2"),
        );
        let (c1, c2) = (
            CasStore::open(ds1.path()).unwrap(),
            CasStore::open(ds2.path()).unwrap(),
        );
        write_meta(&dsrc.path().join("dup_a.txt"), b"same", 0o644, file_mt);
        write_meta(&dsrc.path().join("dup_b.txt"), b"same", 0o644, file_mt);
        write_meta(
            &dsrc.path().join("orig.txt"),
            b"moved payload",
            0o644,
            file_mt,
        );
        #[cfg(unix)]
        let _sock = std::os::unix::net::UnixListener::bind(dsrc.path().join("ctrl.sock")).unwrap();
        let s1 = c1.create_snapshot(dsrc.path(), None, None).unwrap();
        assert_eq!((s1.blobs_written, s1.blobs_deduplicated), (2, 1));
        #[cfg(unix)]
        assert_eq!(
            s1.skipped_specials,
            vec![SkippedSpecial {
                path: "ctrl.sock".into(),
                kind: "socket".into()
            }]
        );
        let m1 = c1.load_and_verify_manifest(&s1.snapshot_key).unwrap();
        let (ea, eb) = (
            m1.entries.iter().find(|e| e.path == "dup_a.txt").unwrap(),
            m1.entries.iter().find(|e| e.path == "dup_b.txt").unwrap(),
        );
        assert!(ea.blob_key == eb.blob_key && ea.logical_file_id != eb.logical_file_id);

        fs::create_dir_all(dsrc.path().join("moved")).unwrap();
        fs::rename(
            dsrc.path().join("orig.txt"),
            dsrc.path().join("moved/renamed.txt"),
        )
        .unwrap();
        let s2 = c1
            .create_snapshot(dsrc.path(), None, Some(&s1.snapshot_key))
            .unwrap();
        assert_eq!((s2.renamed_count, s2.blobs_written), (1, 0));
        let m2 = c1.load_and_verify_manifest(&s2.snapshot_key).unwrap();
        assert_eq!(
            m2.entries
                .iter()
                .find(|e| e.path == "moved/renamed.txt")
                .unwrap()
                .renamed_from
                .as_deref(),
            Some("orig.txt")
        );

        // Delta-replicate only s2 + its blobs into c2 (without s1) and verify/restore
        let dst_m = c2.snapshot_path(&s2.snapshot_key).unwrap();
        fs::create_dir_all(dst_m.parent().unwrap()).unwrap();
        fs::copy(c1.snapshot_path(&s2.snapshot_key).unwrap(), &dst_m).unwrap();
        for e in &m2.entries {
            if let Some(bk) = &e.blob_key {
                let dst_b = c2.blob_path(bk).unwrap();
                fs::create_dir_all(dst_b.parent().unwrap()).unwrap();
                fs::copy(c1.blob_path(bk).unwrap(), &dst_b).unwrap();
            }
        }
        c2.verify_snapshot(&s2.snapshot_key).unwrap();
        let delta_out = out_dir.path().join("delta");
        c2.restore_snapshot(&s2.snapshot_key, &delta_out, None)
            .unwrap();
        assert_eq!(
            fs::read(delta_out.join("moved/renamed.txt")).unwrap(),
            b"moved payload"
        );
        assert!(!delta_out.join("ctrl.sock").exists());
        assert!(matches!(
            inspect_key_of(&dsrc.path().join("dup_a.txt"), None, 0),
            Err(CasError::InvalidKey { .. })
        ));
    }

    #[test]
    fn cas_rollback_guard_and_read_only_open_contract() {
        let out_dir = TempDir::new("rb-out");
        // Rollback guard & read-only open
        for created_root in [true, false] {
            let p = out_dir
                .path()
                .join(if created_root { "rb_c" } else { "rb_e" });
            fs::create_dir_all(p.join("ro")).unwrap();
            fs::write(p.join("ro/part.txt"), b"x").unwrap();
            set_file_mode(&p.join("ro"), 0o555).unwrap();
            {
                let _g = RestoreRollbackGuard::new(p.clone(), created_root);
            }
            if created_root {
                assert!(!p.exists());
            } else {
                assert!(p.is_dir() && fs::read_dir(&p).unwrap().next().is_none());
            }
        }
        let untouched = TempDir::new("ro-empty");
        assert!(matches!(
            CasStore::open_read_only(untouched.path())
                .verify_snapshot(&format!("{PREFIX_SNAPSHOT}{}", "0".repeat(64))),
            Err(CasError::MissingObject { .. })
        ));
        assert!(!untouched.path().join("fm-cas").exists());
    }

    #[test]
    fn cas_integrity_tampering_security_and_fm_graph_contract() {
        let (src, st) = (TempDir::new("corrupt-src"), TempDir::new("corrupt-store"));
        let cas = CasStore::open_with_chunk_size(st.path(), 512).unwrap();
        let mt = 1_750_000_300_000_000_000_i128;
        write_meta(&src.path().join("small.txt"), b"integrity test", 0o644, mt);
        write_meta(&src.path().join("big.bin"), &vec![0x5Au8; 1200], 0o644, mt);
        let snap = cas.create_snapshot(src.path(), None, None).unwrap();
        let manifest = cas.load_and_verify_manifest(&snap.snapshot_key).unwrap();
        let small_key = manifest
            .entries
            .iter()
            .find(|e| e.path == "small.txt")
            .unwrap()
            .blob_key
            .clone()
            .unwrap();
        let chunk0_key = manifest
            .entries
            .iter()
            .find(|e| e.path == "big.bin")
            .unwrap()
            .chunks[0]
            .chunk_key
            .clone();

        // Bit-flip chunk, bit-flip blob (verify + write-once), missing blob
        let cp = cas.chunk_path(&chunk0_key).unwrap();
        let orig_c = fs::read(&cp).unwrap();
        let mut bad_c = orig_c.clone();
        bad_c[17] ^= 0x01;
        fs::write(&cp, &bad_c).unwrap();
        assert!(
            matches!(cas.verify_snapshot(&snap.snapshot_key), Err(CasError::CorruptedObject { ref key, ref affected_paths, .. }) if key == &chunk0_key && affected_paths.contains(&"big.bin".into()))
        );
        fs::write(&cp, &orig_c).unwrap();

        let bp = cas.blob_path(&small_key).unwrap();
        let orig_b = fs::read(&bp).unwrap();
        let mut bad_b = orig_b.clone();
        bad_b[0] ^= 0x80;
        fs::write(&bp, &bad_b).unwrap();
        assert!(
            matches!(cas.verify_snapshot(&snap.snapshot_key), Err(CasError::CorruptedObject { ref key, .. }) if key == &small_key)
        );
        assert!(matches!(
            cas.create_snapshot(src.path(), None, None),
            Err(CasError::CorruptedObject { .. })
        ));
        fs::remove_file(&bp).unwrap();
        assert!(
            matches!(cas.verify_snapshot(&snap.snapshot_key), Err(CasError::MissingObject { ref key, .. }) if key == &small_key)
        );
        fs::write(&bp, &orig_b).unwrap();

        // Manifest tampering: trailing ws, unknown field, reordered entries
        let mp = cas.snapshot_path(&snap.snapshot_key).unwrap();
        let orig_m = fs::read(&mp).unwrap();
        let mut ws = orig_m.clone();
        ws.push(b'\n');
        fs::write(&mp, &ws).unwrap();
        assert!(matches!(
            cas.verify_snapshot(&snap.snapshot_key),
            Err(CasError::ManifestIntegrity { .. })
        ));
        assert!(matches!(
            cas.create_snapshot(src.path(), None, None),
            Err(CasError::CorruptedObject { .. })
        ));
        let mut val: Value = serde_json::from_slice(&orig_m).unwrap();
        val.as_object_mut()
            .unwrap()
            .insert("injected".into(), json!("evil"));
        fs::write(&mp, serde_json::to_vec(&val).unwrap()).unwrap();
        assert!(matches!(
            cas.verify_snapshot(&snap.snapshot_key),
            Err(CasError::ManifestIntegrity { .. })
        ));
        let mut reord: Value = serde_json::from_slice(&orig_m).unwrap();
        reord["entries"].as_array_mut().unwrap().reverse();
        fs::write(&mp, serde_json::to_vec(&reord).unwrap()).unwrap();
        assert!(matches!(
            cas.verify_snapshot(&snap.snapshot_key),
            Err(CasError::ManifestIntegrity { .. })
        ));
        fs::write(&mp, &orig_m).unwrap();
        cas.verify_snapshot(&snap.snapshot_key).unwrap();
    }

    #[test]
    fn cas_crafted_manifest_and_fm_graph_validation_contract() {
        let (src, st) = (TempDir::new("craft-src"), TempDir::new("craft-store"));
        let cas = CasStore::open_with_chunk_size(st.path(), 512).unwrap();
        let mt = 1_750_000_300_000_000_000_i128;
        write_meta(&src.path().join("small.txt"), b"integrity test", 0o644, mt);
        // Crafted manifests: hierarchy collision, dup size lie, bad parent, conflicting FM statuses, bad index schema
        let hello = b"hello";
        let hk = blob_key(hello);
        let hd = parse_key_digest(&hk, PREFIX_BLOB).unwrap();
        cas.write_object_once(&cas.blob_path(&hk).unwrap(), hello, &hk, hd, |b| {
            sha256_len_prefixed(DOMAIN_BLOB, b)
        })
        .unwrap();
        let write_m = |parent: Option<String>, entries: Vec<SnapshotEntry>| -> String {
            let body = SnapshotManifestBody {
                schema_version: SCHEMA_VERSION.into(),
                chunk_size: DEFAULT_CHUNK_SIZE as u64,
                parent_snapshot_key: parent,
                fm_graph_key: None,
                entries,
                skipped_specials: Vec::new(),
                unsupported_semantics: UnsupportedSemantics::v1_defaults(),
                compatibility: CompatibilityMetadata::v1_defaults(),
            }
            .canonicalized();
            let k = snapshot_key(&body).unwrap();
            let dest = cas.snapshot_path(&k).unwrap();
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            fs::write(
                &dest,
                canonical_json_bytes(&SnapshotManifest::from_body(k.clone(), body)).unwrap(),
            )
            .unwrap();
            k
        };
        let reg = |p: &str, sz: u64| SnapshotEntry {
            path: p.into(),
            logical_file_id: logical_file_id(p).unwrap(),
            kind: EntryKind::Regular,
            mode: 0o644,
            mtime_ns: mt,
            size: sz,
            blob_key: Some(hk.clone()),
            chunks: Vec::new(),
            symlink_blob_key: None,
            symlink_target: None,
            renamed_from: None,
            feature_ids: Vec::new(),
        };
        assert!(
            matches!(cas.verify_snapshot(&write_m(None, vec![reg("a", 5), reg("a/b", 5)])), Err(CasError::ManifestIntegrity { ref reason, .. }) if reason.contains("hierarchy conflict"))
        );
        assert!(matches!(
            cas.verify_snapshot(&write_m(None, vec![reg("f1.txt", 5), reg("f2.txt", 999)])),
            Err(CasError::SizeMismatch {
                expected: 999,
                actual: 5,
                ..
            })
        ));
        assert!(matches!(
            cas.verify_snapshot(&write_m(
                Some("not-a-snapshot-key".into()),
                vec![reg("ok.txt", 5)]
            )),
            Err(CasError::InvalidKey { .. })
        ));
        fs::write(
            cas.index_path(),
            br#"{"schema_version":"fm-cas/v99","snapshots":[]}"#,
        )
        .unwrap();
        assert!(matches!(
            cas.read_index(),
            Err(CasError::ManifestIntegrity { .. })
        ));
    }

    #[test]
    fn cas_fm_graph_validation_contract() {
        let (src, st) = (TempDir::new("fmv-src"), TempDir::new("fmv-store"));
        let cas = CasStore::open_with_chunk_size(st.path(), 512).unwrap();
        let mt = 1_750_000_300_000_000_000_i128;
        write_meta(&src.path().join("small.txt"), b"integrity test", 0o644, mt);
        // FM graph validation: dangling relation, cycle, missing file, conflicting statuses
        let fm_feat = |id: &str, files: Vec<(&str, FileAssocStatus)>| FmFeature {
            id: id.into(),
            title: id.into(),
            summary: None,
            parent_id: None,
            files: files
                .into_iter()
                .map(|(p, s)| FmFileAssoc {
                    path: p.into(),
                    status: s,
                })
                .collect(),
            provenance: Vec::new(),
        };
        for bad_fm in [
            FmGraphSnapshot {
                schema_version: SCHEMA_VERSION.into(),
                features: vec![fm_feat("f1", vec![("small.txt", FileAssocStatus::Present)])],
                relations: vec![FmRelation {
                    from: "f1".into(),
                    to: "ghost".into(),
                    kind: RelationKind::DependsOn,
                }],
                boundaries: FmBoundaries::default(),
            },
            FmGraphSnapshot {
                schema_version: SCHEMA_VERSION.into(),
                features: vec![fm_feat("f1", vec![]), fm_feat("f2", vec![])],
                relations: vec![
                    FmRelation {
                        from: "f1".into(),
                        to: "f2".into(),
                        kind: RelationKind::DependsOn,
                    },
                    FmRelation {
                        from: "f2".into(),
                        to: "f1".into(),
                        kind: RelationKind::DependsOn,
                    },
                ],
                boundaries: FmBoundaries::default(),
            },
            FmGraphSnapshot {
                schema_version: SCHEMA_VERSION.into(),
                features: vec![fm_feat(
                    "f1",
                    vec![("missing.rs", FileAssocStatus::Present)],
                )],
                relations: vec![],
                boundaries: FmBoundaries::default(),
            },
        ] {
            assert!(matches!(
                cas.create_snapshot(src.path(), Some(&bad_fm), None),
                Err(CasError::FmGraphConsistency { .. })
            ));
        }
        let conflict = FmGraphSnapshot {
            schema_version: SCHEMA_VERSION.into(),
            features: vec![fm_feat(
                "f1",
                vec![
                    ("ok.txt", FileAssocStatus::Present),
                    ("ok.txt", FileAssocStatus::Missing),
                ],
            )],
            relations: vec![],
            boundaries: FmBoundaries::default(),
        };
        assert!(
            matches!(conflict.validate_structure(), Err(CasError::FmGraphConsistency { ref reason }) if reason.contains("conflicting statuses"))
        );
    }

    #[test]
    fn cas_symlink_security_and_preflight_restore_contract() {
        let st = TempDir::new("sec-store");
        let cas = CasStore::open_with_chunk_size(st.path(), 512).unwrap();
        let mt = 1_750_000_300_000_000_000_i128;
        // Path & symlink security + symlink chain escape / loop + preflight restore-fm / dangling checks
        for p in ["../escape", "/etc/passwd", "a/.git/config", "a//b", "a/./b"] {
            assert!(canonicalize_posix_path(p).is_err());
        }
        assert!(validate_symlink_target("bin/link", "../src/lib.rs").is_ok());
        for t in ["../../escape", "/etc/passwd", "../.git/HEAD"] {
            assert!(validate_symlink_target("bin/link", t).is_err());
        }

        let (sym_src, loop_src, pf_out) = (
            TempDir::new("sym"),
            TempDir::new("loop"),
            TempDir::new("pf"),
        );
        fs::create_dir_all(sym_src.path().join("a/b")).unwrap();
        create_symlink("../..", &sym_src.path().join("a/b/jump")).unwrap();
        create_symlink("jump/../../etc/passwd", &sym_src.path().join("a/b/escape")).unwrap();
        let sym_s = cas.create_snapshot(sym_src.path(), None, None).unwrap();
        let t_sym = pf_out.path().join("t_sym");
        assert!(
            matches!(
                cas.restore_snapshot(&sym_s.snapshot_key, &t_sym, None),
                Err(CasError::UnsafeRestoreTarget { .. })
            ) && !t_sym.exists()
        );

        fs::create_dir_all(loop_src.path().join("loop")).unwrap();
        create_symlink("y", &loop_src.path().join("loop/x")).unwrap();
        create_symlink("x", &loop_src.path().join("loop/y")).unwrap();
        let loop_s = cas.create_snapshot(loop_src.path(), None, None).unwrap();
        let t_loop = pf_out.path().join("t_loop");
        assert!(
            matches!(
                cas.restore_snapshot(&loop_s.snapshot_key, &t_loop, None),
                Err(CasError::UnsafeRestoreTarget { .. })
            ) && !t_loop.exists()
        );

        // Preflight --restore-fm & dangling symlink targets leave no output
        let fm_src = TempDir::new("pf-fm-src");
        write_meta(&fm_src.path().join("src/lib.rs"), b"fn x() {}", 0o644, mt);
        write_meta(&fm_src.path().join("bin/run.sh"), b"#!/bin/sh\n", 0o755, mt);
        let s_no_fm = cas.create_snapshot(fm_src.path(), None, None).unwrap();
        let s_with_fm = cas
            .create_snapshot(fm_src.path(), Some(&sample_fm_graph()), None)
            .unwrap();
        let t1 = pf_out.path().join("t1");
        assert!(
            matches!(
                cas.restore_snapshot(
                    &s_no_fm.snapshot_key,
                    &t1,
                    Some(&pf_out.path().join("fm1.json"))
                ),
                Err(CasError::FmGraphConsistency { .. })
            ) && !t1.exists()
        );
        let dangling_fm = pf_out.path().join("dangling_fm.json");
        create_symlink("does-not-exist", &dangling_fm).unwrap();
        let t2 = pf_out.path().join("t2");
        assert!(
            matches!(
                cas.restore_snapshot(&s_with_fm.snapshot_key, &t2, Some(&dangling_fm)),
                Err(CasError::UnsafeRestoreTarget { .. })
            ) && !t2.exists()
        );
        let t3 = pf_out.path().join("t3");
        assert!(
            matches!(
                cas.restore_snapshot(&s_with_fm.snapshot_key, &t3, Some(&t3.join("fm.json"))),
                Err(CasError::UnsafeRestoreTarget { .. })
            ) && !t3.exists()
        );
        let dangling_into = pf_out.path().join("dangling_into");
        create_symlink("nowhere", &dangling_into).unwrap();
        assert!(matches!(
            cas.restore_snapshot(&s_no_fm.snapshot_key, &dangling_into, None),
            Err(CasError::UnsafeRestoreTarget { .. })
        ));
    }

    #[test]
    fn cas_concurrency_staging_and_export_reclaim_contract() {
        let store_dir = TempDir::new("conc-store");
        let cas = Arc::new(CasStore::open(store_dir.path()).unwrap());
        let dead_tmp = cas.staging_dir().join(".tmp-999999-42");
        let live_tmp = cas
            .staging_dir()
            .join(format!(".tmp-{}-9999", std::process::id()));
        let sym_tmp = cas.staging_dir().join(".tmp-999999-sym");
        fs::write(&dead_tmp, b"partial").unwrap();
        fs::write(&live_tmp, b"active").unwrap();
        create_symlink("hello", &sym_tmp).unwrap();

        let keys: Vec<String> = (0..6u32)
            .map(|w| {
                let c = Arc::clone(&cas);
                thread::spawn(move || {
                    let src = TempDir::new(&format!("conc-src-{w}"));
                    write_meta(
                        &src.path().join("shared.txt"),
                        b"shared",
                        0o644,
                        1_750_000_500_000_000_000,
                    );
                    write_meta(
                        &src.path().join(format!("w_{w}.txt")),
                        format!("w {w}").as_bytes(),
                        0o644,
                        1_750_000_500_000_000_000,
                    );
                    let snap = c.create_snapshot(src.path(), None, None).unwrap();
                    c.verify_snapshot(&snap.snapshot_key).unwrap();
                    snap.snapshot_key
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect();
        let idx = cas.read_index().unwrap();
        for k in &keys {
            assert!(idx.snapshots.iter().any(|e| &e.snapshot_key == k));
        }
        assert_eq!(cas.sweep_staging().unwrap(), 1);
        assert!(!dead_tmp.exists() && live_tmp.exists() && fs::symlink_metadata(&sym_tmp).is_ok());

        // `cas snapshot` CLI sweeps stale staging even when snapshot fails
        let stray2 = cas.staging_dir().join(".tmp-999999-7");
        fs::write(&stray2, b"stray").unwrap();
        let args: Vec<String> = [
            "snapshot",
            "--source",
            store_dir.path().join("missing").to_str().unwrap(),
            "--store",
            store_dir.path().to_str().unwrap(),
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert!(command(&args).is_err() && !stray2.exists() && live_tmp.exists());
    }

    #[test]
    #[cfg(unix)]
    fn export_reclaim_and_temp_export_lock_contract() {
        // Stale export reclaim & TempExportDir locking
        let (base, outside) = (TempDir::new("reclaim-base"), TempDir::new("reclaim-out"));
        fs::write(outside.path().join("keep.txt"), b"keep").unwrap();
        let label = "backup-d6-export";
        let mk = |n: &str| {
            let p = base.path().join(n);
            fs::create_dir_all(p.join("repo.git")).unwrap();
            p
        };
        let dead = mk(&format!("spawn-{label}-999999-1"));
        let live = mk(&format!("spawn-{label}-{}-2", std::process::id()));
        let locked = mk(&format!("spawn-{label}-999999-3"));
        let held = File::create(locked.join(EXPORT_LOCK)).unwrap();
        held.lock().unwrap();
        let link = base.path().join(format!("spawn-{label}-999999-4"));
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        let plain = base.path().join(format!("spawn-{label}-999999-5"));
        fs::write(&plain, b"f").unwrap();
        let other = mk("spawn-other-999999-6");
        let bad = mk(&format!("spawn-{label}-999999-x"));

        assert_eq!(
            reclaim_stale_exports(base.path(), label),
            Reclaimed {
                removed: 1,
                errors: Vec::new()
            }
        );
        assert!(
            !dead.exists()
                && outside.path().join("keep.txt").exists()
                && fs::symlink_metadata(&link).is_ok()
        );
        for kept in [&live, &locked, &plain, &other, &bad] {
            assert!(kept.exists());
        }
        held.unlock().unwrap();
        drop(held);
        assert_eq!(reclaim_stale_exports(base.path(), label).removed, 1);
        assert!(!locked.exists() && live.exists());

        let stale = mk(&format!("spawn-{label}-999999-9"));
        File::create(stale.join(EXPORT_LOCK)).unwrap();
        let export = TempExportDir::create(Some(base.path()), label).unwrap();
        assert!(!stale.exists() && export.path.is_dir());
        assert!(
            File::open(export.path.join(EXPORT_LOCK))
                .unwrap()
                .try_lock()
                .is_err()
        );
        assert_eq!(reclaim_stale_exports(base.path(), label).removed, 0);
        let ep = export.path.clone();
        drop(export);
        assert!(!ep.exists());
    }

    fn put_state_tree(cas: &spawn_host::CasMerkleStore, bytes: &[u8]) -> spawn_cas::Digest {
        use spawn_cas::{Tree, TreeEntry, TreeEntryKind};
        let (b, len) = cas.put_bytes_blob(bytes).unwrap();
        cas.put_tree_cached(
            &Tree::from_entries(vec![TreeEntry {
                kind: TreeEntryKind::File,
                name: b"state.txt".to_vec(),
                id: b.as_bytes(),
                size: len,
            }])
            .unwrap(),
        )
        .unwrap()
    }

    fn publish_d6_test_ref(
        cas: &spawn_host::CasMerkleStore,
        ledger: &crate::sources::PostgresRefLedger,
        (project, ref_name, msg): (&str, &str, &str),
        kind: spawn_host::D6RefKind,
        tree: &spawn_cas::Digest,
        parents: &[spawn_cas::Digest],
        ts: i64,
    ) -> spawn_host::PublishedSnapshot {
        let body = spawn_host::format_commit_body(
            "Backup Test <backup@spawn.local> 1700001000 +0000",
            "Backup Test <backup@spawn.local> 1700001000 +0000",
            msg,
        );
        cas.publish_snapshot(
            ledger,
            &spawn_host::PublishRequest {
                project,
                ref_name,
                kind,
                expected_ref: None,
                tree,
                parents,
                commit_body: &body,
                created_at_ms: ts,
                reason: ref_name,
                landing_task_id: None,
            },
        )
        .unwrap()
    }

    #[test]
    fn d6_backup_source_preparation_full_incremental_and_fail_closed_contract() {
        use spawn_host::{CasMerkleStore, D6RefKind};

        let url =
            std::env::var("SPAWN_TEST_DATABASE_URL").expect("SPAWN_TEST_DATABASE_URL required");
        let schema = spawn_postgres::testing::TestSchema::new("backup_d6_export");
        let store = Arc::new(
            spawn_postgres::PostgresStore::connect_in_schema_with_options(
                &url,
                &schema,
                &spawn_postgres::testing::test_connect_options(),
            )
            .unwrap(),
        );
        let ledger = crate::sources::PostgresRefLedger::new(Arc::clone(&store));
        let temp = TempDir::new("d6-backup-bundle");
        let root = temp.path().join("ws-root");
        fs::create_dir_all(&root).unwrap();
        let cas_dir = root.join(".cas");
        let cas = CasMerkleStore::open(&cas_dir).unwrap();
        let project = temp
            .path()
            .join("pure-d6-mission.git")
            .to_string_lossy()
            .into_owned();

        let t1 = put_state_tree(&cas, b"day1 content\n");
        let p1 = publish_d6_test_ref(
            &cas,
            &ledger,
            (&project, "main", "day 1\n"),
            D6RefKind::Main,
            &t1,
            &[],
            1_700_001_000_000,
        );

        let full_prep = super::prepare_source_for_bundle_with_cas(
            &store,
            &root,
            &project,
            Some(&cas_dir),
            Some(temp.path()),
        )
        .unwrap();
        assert!(full_prep.is_d6());
        assert_eq!(
            super::super::heads_of(full_prep.git_dir())
                .unwrap()
                .get("refs/heads/main")
                .map(String::as_str),
            Some(p1.git_oid.to_hex().as_str())
        );
        let full_bundle = temp.path().join("full.bundle");
        super::super::git_bundle(full_prep.git_dir(), &full_bundle, &[]).unwrap();
        drop(full_prep);

        let t2 = put_state_tree(&cas, b"day2 increment\n");
        let p2 = publish_d6_test_ref(
            &cas,
            &ledger,
            (&project, "feat/d6-inc", "day 2\n"),
            D6RefKind::Branch,
            &t2,
            std::slice::from_ref(&p1.snapshot),
            1_700_002_000_000,
        );

        let incr_prep = super::prepare_source_for_bundle_with_cas(
            &store,
            &root,
            &project,
            Some(&cas_dir),
            Some(temp.path()),
        )
        .unwrap();
        let heads2 = super::super::heads_of(incr_prep.git_dir()).unwrap();
        assert_eq!(
            heads2.get("refs/heads/feat/d6-inc").map(String::as_str),
            Some(p2.git_oid.to_hex().as_str())
        );
        let not = vec![p1.git_oid.to_hex()];
        assert!(
            super::super::holds(incr_prep.git_dir(), &not[0])
                && super::super::bundle_would_write(incr_prep.git_dir(), &not).unwrap()
        );
        let incr_bundle = temp.path().join("incr.bundle");
        super::super::git_bundle(incr_prep.git_dir(), &incr_bundle, &not).unwrap();
        drop(incr_prep);

        verify_d6_bundle_restore_and_fail_closed(
            &store,
            &cas,
            &ledger,
            &root,
            temp.path(),
            (&project, &t1, &heads2),
        );
    }

    fn verify_d6_bundle_restore_and_fail_closed(
        store: &spawn_postgres::PostgresStore,
        cas: &spawn_host::CasMerkleStore,
        ledger: &crate::sources::PostgresRefLedger,
        root: &Path,
        temp: &Path,
        (project, t1, heads2): (
            &str,
            &spawn_cas::Digest,
            &std::collections::BTreeMap<String, String>,
        ),
    ) {
        use spawn_host::{D6RefKind, PublishRequest, RefLedger as _, format_commit_body};

        let (full_bundle, incr_bundle) = (temp.join("full.bundle"), temp.join("incr.bundle"));
        let restored = temp.join("restored.git");
        assert!(
            crate::sources::controller_git()
                .args(["clone", "--mirror"])
                .arg(&full_bundle)
                .arg(&restored)
                .output()
                .unwrap()
                .status
                .success()
        );
        assert!(
            crate::sources::controller_git()
                .arg("-C")
                .arg(&restored)
                .arg("fetch")
                .arg(&incr_bundle)
                .arg("refs/heads/*:refs/heads/*")
                .output()
                .unwrap()
                .status
                .success()
        );
        assert_eq!(
            super::super::heads_of(&restored.to_string_lossy()).unwrap(),
            *heads2
        );

        let missing_cas = temp.join("missing-cas");
        assert!(
            super::prepare_source_for_bundle_with_cas(
                store,
                root,
                project,
                Some(&missing_cas),
                Some(temp)
            )
            .err()
            .unwrap()
            .contains("D6 CAS store missing")
        );
        assert!(!missing_cas.join(spawn_cas::CAS_MARKER).exists());

        let wip_proj = temp.join("wip-only.git").to_string_lossy().into_owned();
        let wip_c = format_commit_body(
            "Backup Test <backup@spawn.local> 1700003000 +0000",
            "Backup Test <backup@spawn.local> 1700003000 +0000",
            "wip\n",
        );
        cas.publish_snapshot(
            ledger,
            &PublishRequest {
                project: &wip_proj,
                ref_name: "wip/scratch",
                kind: D6RefKind::Wip,
                expected_ref: None,
                tree: t1,
                parents: &[],
                commit_body: &wip_c,
                created_at_ms: 1_700_003_000_000,
                reason: "wip",
                landing_task_id: None,
            },
        )
        .unwrap();
        let git_pass = super::prepare_source_for_bundle_with_cas(
            store,
            root,
            &wip_proj,
            Some(&missing_cas),
            Some(temp),
        )
        .unwrap();
        assert!(!git_pass.is_d6() && git_pass.git_dir() == wip_proj);
        assert!(
            super::BorrowedPgRefLedger(store)
                .retire_project_refs(project, "ro")
                .unwrap_err()
                .to_string()
                .contains("read-only")
        );
        assert!(!store.list_refs(Some(project)).unwrap().is_empty());
    }
}
