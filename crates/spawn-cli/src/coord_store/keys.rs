//! Ed25519 attestation key/trust-policy loading, strict read-only D6 CAS
//! opening, and base-to-result D6 Merkle diffing for `coord_store` callers
//! (`integrate`, `missions`, and `coord_cli`).

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use serde::Deserialize;
use spawn_cas::{CAS_MARKER, Digest, OnDamage, TreeEntry, TreeEntryKind};
use spawn_core::coord::{
    MerkleFileChange, ProductionSource, RepoPath, Sha256, TrustPolicy, is_documentation_path,
};
use spawn_host::CasMerkleStore;
use spawn_node_proto::{PublicKey, SigningKey};

/// Maximum blob size read from D6 into `ProductionSource` snapshots (4 MiB).
pub(crate) const MAX_SOURCE_BLOB_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrustPolicyFile {
    #[serde(default, rename = "gate_keys")]
    gate: BTreeMap<String, String>,
    #[serde(default, rename = "review_keys")]
    review: BTreeMap<String, String>,
    #[serde(default, rename = "producer_keys")]
    producer: BTreeMap<String, String>,
}

/// Load a 32-byte Ed25519 signing seed from `path` (accepts either unpadded
/// base64url or 64-character hex encoding, trimmed of trailing newlines).
pub(crate) fn load_signing_key(path: &Path) -> Result<SigningKey, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|error| format!("read signing key {}: {error}", path.display()))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("signing key {} is empty", path.display()));
    }
    let seed = if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        decode_hex_32(trimmed)?
    } else {
        PublicKey::from_b64u(trimmed).map(|pk| pk.0).map_err(|_| {
            format!(
                "signing key {} must hold 32 bytes in unpadded base64url or 64-hex",
                path.display()
            )
        })?
    };
    SigningKey::from_seed(&seed)
        .map_err(|error| format!("invalid signing key {}: {error}", path.display()))
}

fn decode_hex_32(raw: &str) -> Result<[u8; 32], String> {
    let bytes = raw.as_bytes();
    if bytes.len() != 64 {
        return Err("expected 64 hex digits for 32-byte seed".to_string());
    }
    let mut out = [0u8; 32];
    for (idx, chunk) in bytes.chunks_exact(2).enumerate() {
        let hi = hex_nibble(chunk[0]).ok_or("invalid hex character in signing key")?;
        let lo = hex_nibble(chunk[1]).ok_or("invalid hex character in signing key")?;
        out[idx] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Load an out-of-bundle Ed25519 [`TrustPolicy`] JSON file (`gate_keys`,
/// `review_keys`, and optional `producer_keys` mapped to unpadded base64url
/// 32-byte verifying keys). Refuses empty or malformed policies.
pub(crate) fn load_trust_policy(path: &Path) -> Result<TrustPolicy, String> {
    let bytes = std::fs::read(path)
        .map_err(|error| format!("read trust anchors {}: {error}", path.display()))?;
    let wire: TrustPolicyFile = serde_json::from_slice(&bytes)
        .map_err(|error| format!("trust anchors {} refused: {error}", path.display()))?;
    if wire.gate.is_empty() && wire.review.is_empty() {
        return Err(format!(
            "trust anchors {} must configure at least one gate_keys or review_keys entry",
            path.display()
        ));
    }
    let mut policy = TrustPolicy::default();
    for (id, b64) in &wire.gate {
        let pk = PublicKey::from_b64u(b64.trim())
            .map_err(|_| format!("trust anchors: invalid gate key for {id:?}"))?;
        policy.insert_gate_key(id, pk.0);
    }
    for (id, b64) in &wire.review {
        let pk = PublicKey::from_b64u(b64.trim())
            .map_err(|_| format!("trust anchors: invalid review key for {id:?}"))?;
        policy.insert_review_key(id, pk.0);
    }
    for (id, b64) in &wire.producer {
        let pk = PublicKey::from_b64u(b64.trim())
            .map_err(|_| format!("trust anchors: invalid producer key for {id:?}"))?;
        policy.insert_producer_key(id, pk.0);
    }
    Ok(policy)
}

/// Real Ed25519 signature verifier adapter passed into `spawn_core::coord::verify_chain`.
pub(crate) fn verify_ed25519_raw(pubkey: &[u8; 32], message: &[u8], signature: &[u8]) -> bool {
    PublicKey(*pubkey).verify(message, signature).is_ok()
}

/// Open an existing initialized D6 CAS store without ever creating or initializing
/// a missing or unmarked directory.
pub(crate) fn open_existing_d6_cas(dir: &Path) -> Result<CasMerkleStore, String> {
    if !dir.join(CAS_MARKER).is_file() {
        return Err(format!("{} is not an existing D6 store", dir.display()));
    }
    CasMerkleStore::open(dir)
        .map_err(|error| format!("open D6 store at {}: {error}", dir.display()))
}

/// Compute canonical base-to-result [`MerkleFileChange`]s directly from two D6
/// root trees without mutating or quarantining damaged objects (`OnDamage::Keep`).
pub(crate) fn compute_d6_merkle_changes(
    cas: &CasMerkleStore,
    base_tree: &str,
    result_tree: &str,
) -> Result<Vec<MerkleFileChange>, String> {
    let base_digest = Digest::parse(base_tree)
        .map_err(|error| format!("invalid base tree {base_tree}: {error}"))?;
    let result_digest = Digest::parse(result_tree)
        .map_err(|error| format!("invalid result tree {result_tree}: {error}"))?;
    let mut out = Vec::new();
    if base_digest == result_digest {
        cas.read_tree_cached_with(&base_digest, OnDamage::Keep)
            .map_err(|error| format!("read D6 tree {base_digest}: {error}"))?;
        return Ok(out);
    }
    diff_trees(cas, "", Some(&base_digest), Some(&result_digest), &mut out)?;
    out.sort_by(|left, right| left.path().cmp(right.path()));
    Ok(out)
}

fn entry_blob_sha256(entry: &TreeEntry) -> Result<Sha256, String> {
    Digest::from_raw_sha256(entry.id)
        .to_string()
        .parse()
        .map_err(|error| format!("blob digest: {error}"))
}

fn join_repo_path(prefix: &str, name: &[u8]) -> Result<RepoPath, String> {
    let segment = std::str::from_utf8(name)
        .map_err(|_| format!("non-UTF-8 path component under {prefix:?}"))?;
    let joined = if prefix.is_empty() {
        segment.to_string()
    } else {
        format!("{prefix}/{segment}")
    };
    RepoPath::new(&joined).map_err(|error| format!("invalid D6 path {joined:?}: {error}"))
}

fn push_leaf_change(
    path: RepoPath,
    entry: &TreeEntry,
    is_added: bool,
    out: &mut Vec<MerkleFileChange>,
) -> Result<(), String> {
    match entry.kind {
        TreeEntryKind::File | TreeEntryKind::Executable => {
            let blob = entry_blob_sha256(entry)?;
            out.push(if is_added {
                MerkleFileChange::Added {
                    path,
                    result_blob: blob,
                }
            } else {
                MerkleFileChange::Deleted {
                    path,
                    base_blob: blob,
                }
            });
            Ok(())
        }
        TreeEntryKind::Dir => Err("internal error: directory passed as leaf entry".to_string()),
        TreeEntryKind::Symlink | TreeEntryKind::Gitlink => Err(format!(
            "unsupported non-regular Merkle change ({:?}) at {}",
            entry.kind, path
        )),
    }
}

fn emit_subtree_leaf_or_dir(
    cas: &CasMerkleStore,
    prefix: &str,
    entry: &TreeEntry,
    is_added: bool,
    out: &mut Vec<MerkleFileChange>,
) -> Result<(), String> {
    let path = join_repo_path(prefix, &entry.name)?;
    if entry.kind == TreeEntryKind::Dir {
        let sub = Digest::from_raw_sha256(entry.id);
        let (base_sub, res_sub) = if is_added {
            (None, Some(&sub))
        } else {
            (Some(&sub), None)
        };
        diff_trees(cas, path.as_str(), base_sub, res_sub, out)
    } else {
        push_leaf_change(path, entry, is_added, out)
    }
}

fn diff_matching_entries(
    cas: &CasMerkleStore,
    prefix: &str,
    base: &TreeEntry,
    res: &TreeEntry,
    out: &mut Vec<MerkleFileChange>,
) -> Result<(), String> {
    let path = join_repo_path(prefix, &base.name)?;
    match (base.kind, res.kind) {
        (TreeEntryKind::Dir, TreeEntryKind::Dir) => {
            if base.id == res.id {
                return Ok(());
            }
            let b_sub = Digest::from_raw_sha256(base.id);
            let r_sub = Digest::from_raw_sha256(res.id);
            diff_trees(cas, path.as_str(), Some(&b_sub), Some(&r_sub), out)
        }
        (
            TreeEntryKind::File | TreeEntryKind::Executable,
            TreeEntryKind::File | TreeEntryKind::Executable,
        ) => {
            let base_blob = entry_blob_sha256(base)?;
            let result_blob = entry_blob_sha256(res)?;
            if base_blob != result_blob {
                out.push(MerkleFileChange::Modified {
                    path,
                    base_blob,
                    result_blob,
                });
            }
            Ok(())
        }
        (TreeEntryKind::Dir, _) | (_, TreeEntryKind::Dir) => {
            emit_subtree_leaf_or_dir(cas, prefix, base, false, out)?;
            emit_subtree_leaf_or_dir(cas, prefix, res, true, out)
        }
        _ if base.kind == res.kind && base.id == res.id && base.size == res.size => Ok(()),
        _ => Err(format!(
            "unsupported non-regular Merkle modification ({:?} -> {:?}) at {path}",
            base.kind, res.kind
        )),
    }
}

fn diff_trees(
    cas: &CasMerkleStore,
    prefix: &str,
    base: Option<&Digest>,
    result: Option<&Digest>,
    out: &mut Vec<MerkleFileChange>,
) -> Result<(), String> {
    let base_entries = match base {
        Some(digest) => {
            cas.read_tree_cached_with(digest, OnDamage::Keep)
                .map_err(|error| format!("read D6 base tree {digest}: {error}"))?
                .entries
        }
        None => Vec::new(),
    };
    let result_entries = match result {
        Some(digest) => {
            cas.read_tree_cached_with(digest, OnDamage::Keep)
                .map_err(|error| format!("read D6 result tree {digest}: {error}"))?
                .entries
        }
        None => Vec::new(),
    };
    let (mut bi, mut ri) = (0usize, 0usize);
    while bi < base_entries.len() && ri < result_entries.len() {
        let b = &base_entries[bi];
        let r = &result_entries[ri];
        match b.name.cmp(&r.name) {
            Ordering::Less => {
                emit_subtree_leaf_or_dir(cas, prefix, b, false, out)?;
                bi += 1;
            }
            Ordering::Greater => {
                emit_subtree_leaf_or_dir(cas, prefix, r, true, out)?;
                ri += 1;
            }
            Ordering::Equal => {
                diff_matching_entries(cas, prefix, b, r, out)?;
                bi += 1;
                ri += 1;
            }
        }
    }
    for b in &base_entries[bi..] {
        emit_subtree_leaf_or_dir(cas, prefix, b, false, out)?;
    }
    for r in &result_entries[ri..] {
        emit_subtree_leaf_or_dir(cas, prefix, r, true, out)?;
    }
    Ok(())
}

struct CappedSourceWriter(Vec<u8>);

impl Write for CappedSourceWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.0.len().saturating_add(buf.len()) > MAX_SOURCE_BLOB_BYTES {
            return Err(std::io::Error::other("blob exceeds max source size"));
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn read_d6_blob_id(
    cas: &CasMerkleStore,
    tree_raw: &str,
    path: &RepoPath,
) -> Result<Digest, String> {
    let mut tree =
        Digest::parse(tree_raw).map_err(|error| format!("parse D6 tree {tree_raw}: {error}"))?;
    let components: Vec<&str> = path.as_str().split('/').collect();
    for (idx, name) in components.iter().enumerate() {
        let listing = cas
            .read_tree_cached_with(&tree, OnDamage::Keep)
            .map_err(|error| format!("read D6 tree {tree} for {path}: {error}"))?;
        let found = listing
            .entries
            .binary_search_by(|entry| entry.name.as_slice().cmp(name.as_bytes()))
            .map_err(|_| format!("result tree {tree_raw} missing {path}"))?;
        let entry = &listing.entries[found];
        let is_last = idx + 1 == components.len();
        match (entry.kind, is_last) {
            (TreeEntryKind::File | TreeEntryKind::Executable, true) => {
                let sz = usize::try_from(entry.size)
                    .map_err(|_| format!("{path} size {} overflows usize", entry.size))?;
                if sz > MAX_SOURCE_BLOB_BYTES {
                    return Err(format!(
                        "{path} is {sz} bytes, exceeding the {MAX_SOURCE_BLOB_BYTES}-byte export limit"
                    ));
                }
                return Ok(Digest::from_raw_sha256(entry.id));
            }
            (TreeEntryKind::Dir, false) => tree = Digest::from_raw_sha256(entry.id),
            (other, _) => {
                return Err(format!(
                    "result tree {tree_raw} has unexpected {other:?} at {path}"
                ));
            }
        }
    }
    Err(format!("empty path {path}"))
}

/// Strictly read every non-documentation `Added` or `Modified` source file from
/// `result_tree` via `OnDamage::Keep`, verifying blob hash agreement, size cap,
/// and UTF-8 text validity.
pub(crate) fn read_d6_production_sources(
    cas: &CasMerkleStore,
    task: i64,
    result_tree: &str,
    merkle_changes: &[MerkleFileChange],
) -> Result<Vec<ProductionSource>, String> {
    let mut sources = Vec::new();
    for change in merkle_changes {
        let (MerkleFileChange::Added { path, result_blob }
        | MerkleFileChange::Modified {
            path, result_blob, ..
        }) = change
        else {
            continue;
        };
        if is_documentation_path(path) {
            continue;
        }
        let blob_id = read_d6_blob_id(cas, result_tree, path)
            .map_err(|error| format!("task {task} source {path}: {error}"))?;
        if blob_id.to_string() != result_blob.to_string() {
            return Err(format!(
                "task {task} source {path}: tree entry {blob_id} disagrees with merkle {result_blob}"
            ));
        }
        let mut sink = CappedSourceWriter(Vec::new());
        cas.cas()
            .stream_blob_with(&blob_id, &mut sink, OnDamage::Keep)
            .map_err(|error| format!("task {task} read blob {blob_id} ({path}): {error}"))?;
        let content = String::from_utf8(sink.0).map_err(|_| {
            format!("task {task} source {path} ({blob_id}) is not valid UTF-8 text")
        })?;
        let actual = Sha256::of(content.as_bytes());
        if actual != *result_blob {
            return Err(format!(
                "task {task} source {path} digests as {actual}, not {result_blob}"
            ));
        }
        sources.push(ProductionSource {
            path: path.clone(),
            content,
        });
    }
    Ok(sources)
}
