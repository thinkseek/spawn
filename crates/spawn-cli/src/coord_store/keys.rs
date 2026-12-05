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
    FileMode, MerkleFileChange, ProductionSource, RepoPath, Sha256, TrustPolicy,
    is_documentation_path, is_pure_binary_asset,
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
    #[serde(default, rename = "gate_verifier_digests")]
    gate_verifier_digests: BTreeMap<String, Vec<String>>,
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
/// `gate_verifier_digests`, `review_keys`, and optional `producer_keys` mapped
/// to unpadded base64url 32-byte verifying keys and `sha256:...` digests).
/// Refuses empty, malformed, or digest-unbound gate verifier policies.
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
    for (id, digests) in &wire.gate_verifier_digests {
        if digests.is_empty() {
            return Err(format!(
                "trust anchors: gate_verifier_digests list for {id:?} cannot be empty"
            ));
        }
        for raw in digests {
            let parsed: Sha256 = raw.trim().parse().map_err(|error| {
                format!("trust anchors: invalid gate_verifier_digests entry for {id:?}: {error}")
            })?;
            policy.insert_gate_verifier_digest(id, parsed);
        }
    }
    for gate_id in policy.gate_keys.keys() {
        let bound = policy
            .gate_verifier_digests
            .get(gate_id)
            .is_some_and(|set| !set.is_empty());
        if !bound {
            return Err(format!(
                "trust anchors {} gate verifier {gate_id:?} lacks required gate_verifier_digests",
                path.display()
            ));
        }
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

fn entry_file_mode(kind: TreeEntryKind) -> Option<FileMode> {
    match kind {
        TreeEntryKind::File => Some(FileMode::Regular),
        TreeEntryKind::Executable => Some(FileMode::Executable),
        TreeEntryKind::Dir | TreeEntryKind::Symlink | TreeEntryKind::Gitlink => None,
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
            } else if let (Some(base_mode), Some(result_mode)) =
                (entry_file_mode(base.kind), entry_file_mode(res.kind))
                && base_mode != result_mode
            {
                out.push(MerkleFileChange::ModeChanged {
                    path,
                    blob: result_blob,
                    base_mode,
                    result_mode,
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

struct CappedBlobWriter {
    buf: Vec<u8>,
    cap: usize,
}

impl Write for CappedBlobWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.buf.len().saturating_add(buf.len()) > self.cap {
            return Err(std::io::Error::other("blob exceeds max read size"));
        }
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn lookup_d6_blob_id(
    cas: &CasMerkleStore,
    tree_raw: &str,
    path: &RepoPath,
    max_bytes: usize,
) -> Result<Option<Digest>, String> {
    let mut tree =
        Digest::parse(tree_raw).map_err(|error| format!("parse D6 tree {tree_raw}: {error}"))?;
    let components: Vec<&str> = path.as_str().split('/').collect();
    for (idx, name) in components.iter().enumerate() {
        let listing = cas
            .read_tree_cached_with(&tree, OnDamage::Keep)
            .map_err(|error| format!("read D6 tree {tree} for {path}: {error}"))?;
        let Ok(found) = listing
            .entries
            .binary_search_by(|entry| entry.name.as_slice().cmp(name.as_bytes()))
        else {
            return Ok(None);
        };
        let entry = &listing.entries[found];
        let is_last = idx + 1 == components.len();
        match (entry.kind, is_last) {
            (TreeEntryKind::File | TreeEntryKind::Executable, true) => {
                let sz = usize::try_from(entry.size)
                    .map_err(|_| format!("{path} size {} overflows usize", entry.size))?;
                if sz > max_bytes {
                    return Err(format!(
                        "{path} is {sz} bytes, exceeding the {max_bytes}-byte read limit"
                    ));
                }
                return Ok(Some(Digest::from_raw_sha256(entry.id)));
            }
            (TreeEntryKind::Dir, false) => tree = Digest::from_raw_sha256(entry.id),
            (other, _) => {
                return Err(format!(
                    "D6 tree {tree_raw} has unexpected {other:?} at {path}"
                ));
            }
        }
    }
    Ok(None)
}

fn stream_d6_utf8_blob(
    cas: &CasMerkleStore,
    blob_id: &Digest,
    max_bytes: usize,
    label: &str,
) -> Result<String, String> {
    let mut sink = CappedBlobWriter {
        buf: Vec::new(),
        cap: max_bytes,
    };
    cas.cas()
        .stream_blob_with(blob_id, &mut sink, OnDamage::Keep)
        .map_err(|error| format!("{label} read blob {blob_id}: {error}"))?;
    String::from_utf8(sink.buf).map_err(|_| format!("{label} ({blob_id}) is not valid UTF-8 text"))
}

/// Read an optional UTF-8 regular file from a D6 candidate `tree_raw` under
/// `OnDamage::Keep`, returning `Ok(None)` when absent and failing closed on
/// symlinks, directories, oversized blobs (> `max_bytes`), or invalid UTF-8.
pub(crate) fn read_d6_tree_text_file(
    cas: &CasMerkleStore,
    tree_raw: &str,
    path: &RepoPath,
    max_bytes: usize,
) -> Result<Option<String>, String> {
    let Some(blob_id) = lookup_d6_blob_id(cas, tree_raw, path, max_bytes)? else {
        return Ok(None);
    };
    stream_d6_utf8_blob(cas, &blob_id, max_bytes, path.as_str()).map(Some)
}

/// Strictly read every non-documentation `Added`, `Modified`, or `ModeChanged`
/// source file from `result_tree` via `OnDamage::Keep`, verifying blob hash
/// agreement, size cap, and UTF-8 text validity.
pub(crate) fn read_d6_production_sources(
    cas: &CasMerkleStore,
    task: i64,
    result_tree: &str,
    merkle_changes: &[MerkleFileChange],
) -> Result<Vec<ProductionSource>, String> {
    let mut sources = Vec::new();
    for change in merkle_changes {
        let (path, result_blob) = match change {
            MerkleFileChange::Added { path, result_blob }
            | MerkleFileChange::Modified {
                path, result_blob, ..
            }
            | MerkleFileChange::ModeChanged {
                path,
                blob: result_blob,
                ..
            } => (path, result_blob),
            MerkleFileChange::Deleted { .. } => continue,
        };
        if is_documentation_path(path) || is_pure_binary_asset(path) {
            continue;
        }
        let blob_id = lookup_d6_blob_id(cas, result_tree, path, MAX_SOURCE_BLOB_BYTES)
            .map_err(|error| format!("task {task} source {path}: {error}"))?
            .ok_or_else(|| {
                format!("task {task} source {path}: missing from result tree {result_tree}")
            })?;
        if blob_id.to_string() != result_blob.to_string() {
            return Err(format!(
                "task {task} source {path}: tree entry {blob_id} disagrees with merkle {result_blob}"
            ));
        }
        let content = stream_d6_utf8_blob(
            cas,
            &blob_id,
            MAX_SOURCE_BLOB_BYTES,
            &format!("task {task} source {path}"),
        )?;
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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use spawn_cas::{Tree, TreeEntry, TreeEntryKind};
    use spawn_core::coord::{FileMode, MerkleFileChange, RepoPath, Sha256};
    use spawn_node_proto::SigningKey;

    use super::{
        compute_d6_merkle_changes, load_trust_policy, read_d6_production_sources,
        read_d6_tree_text_file,
    };

    static SEQ: AtomicU64 = AtomicU64::new(1);

    struct Scratch(std::path::PathBuf);
    impl Scratch {
        fn new(tag: &str) -> Self {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("spawn-keys-{tag}-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create scratch");
            Self(dir)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn load_trust_policy_requires_gate_verifier_digests_for_each_gate_key() {
        let dir = Scratch::new("trust");
        let key = SigningKey::from_seed(&[7u8; 32]).expect("key");
        let missing_path = dir.0.join("missing.json");
        std::fs::write(
            &missing_path,
            serde_json::to_vec(&serde_json::json!({
                "gate_keys": { "gate-n252": key.public_key().to_b64u() },
                "review_keys": {},
                "producer_keys": {}
            }))
            .expect("json"),
        )
        .expect("write");
        let err =
            load_trust_policy(&missing_path).expect_err("missing gate_verifier_digests must fail");
        assert!(err.contains("gate_verifier_digests"), "{err}");

        let ok_digest = Sha256::of(b"approved-scenarios");
        let ok_path = dir.0.join("ok.json");
        std::fs::write(
            &ok_path,
            serde_json::to_vec(&serde_json::json!({
                "gate_keys": { "gate-n252": key.public_key().to_b64u() },
                "gate_verifier_digests": { "gate-n252": [ok_digest.to_string()] },
                "review_keys": {},
                "producer_keys": {}
            }))
            .expect("json"),
        )
        .expect("write");
        let policy = load_trust_policy(&ok_path).expect("valid policy");
        assert!(
            policy
                .gate_verifier_digests
                .get("gate-n252")
                .is_some_and(|set| set.contains(&ok_digest))
        );
    }

    #[test]
    fn d6_mode_changed_and_tree_text_reader() {
        let dir = Scratch::new("d6");
        let cas = spawn_host::CasMerkleStore::open(dir.0.join("cas")).expect("open cas");
        let body = b"#!/bin/sh\necho ok\n";
        let (blob, len) = cas.put_bytes_blob(body).expect("put blob");
        let put_file_tree = |kind: TreeEntryKind| {
            let src = cas
                .put_tree_cached(
                    &Tree::from_entries(vec![TreeEntry {
                        kind,
                        name: b"run.sh".to_vec(),
                        id: blob.as_bytes(),
                        size: len,
                    }])
                    .expect("sub"),
                )
                .expect("put sub");
            cas.put_tree_cached(
                &Tree::from_entries(vec![TreeEntry {
                    kind: TreeEntryKind::Dir,
                    name: b"scripts".to_vec(),
                    id: src.as_bytes(),
                    size: 0,
                }])
                .expect("root"),
            )
            .expect("put root")
        };
        let t_base = put_file_tree(TreeEntryKind::File);
        let t_exec = put_file_tree(TreeEntryKind::Executable);
        let changes = compute_d6_merkle_changes(&cas, &t_base.to_string(), &t_exec.to_string())
            .expect("diff");
        let expected_blob = Sha256::of(body);
        assert_eq!(
            changes,
            vec![MerkleFileChange::ModeChanged {
                path: RepoPath::new("scripts/run.sh").expect("path"),
                blob: expected_blob,
                base_mode: FileMode::Regular,
                result_mode: FileMode::Executable,
            }]
        );
        let sources =
            read_d6_production_sources(&cas, 1, &t_exec.to_string(), &changes).expect("sources");
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].content, "#!/bin/sh\necho ok\n");

        let found = read_d6_tree_text_file(
            &cas,
            &t_exec.to_string(),
            &RepoPath::new("scripts/run.sh").expect("path"),
            1024,
        )
        .expect("read");
        assert_eq!(found.as_deref(), Some("#!/bin/sh\necho ok\n"));
        assert_eq!(
            read_d6_tree_text_file(
                &cas,
                &t_exec.to_string(),
                &RepoPath::new("scripts/missing.sh").expect("path"),
                1024,
            )
            .expect("missing"),
            None
        );
        assert!(
            read_d6_tree_text_file(
                &cas,
                &t_exec.to_string(),
                &RepoPath::new("scripts/run.sh").expect("path"),
                4,
            )
            .is_err()
        );
    }
}
