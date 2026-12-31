//! Ed25519 attestation key/trust-policy loading, strict read-only D6 CAS
//! opening, and base-to-result D6 Merkle diffing for `coord_store` callers.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use serde::Deserialize;
use spawn_cas::{CAS_MARKER, Digest, MAX_TREE_DEPTH, OnDamage, TreeEntry, TreeEntryKind};
use spawn_core::coord::{
    FileMode, MerkleFileChange, ProductionSource, RepoPath, Sha256, TrustPolicy,
    is_documentation_path, is_pure_binary_asset,
};
use spawn_host::CasMerkleStore;
use spawn_node_proto::{PublicKey, SigningKey};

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

pub(crate) fn load_signing_key(path: &Path) -> Result<SigningKey, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("read signing key {}: {e}", path.display()))?;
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
    SigningKey::from_seed(&seed).map_err(|e| format!("invalid signing key {}: {e}", path.display()))
}

fn decode_hex_32(raw: &str) -> Result<[u8; 32], String> {
    let nibble = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let mut out = [0u8; 32];
    for (idx, chunk) in raw.as_bytes().chunks_exact(2).enumerate() {
        let hi = nibble(chunk[0]).ok_or("invalid hex character in signing key")?;
        let lo = nibble(chunk[1]).ok_or("invalid hex character in signing key")?;
        out[idx] = (hi << 4) | lo;
    }
    Ok(out)
}

fn insert_keys(
    entries: &BTreeMap<String, String>,
    role: &str,
    mut insert: impl FnMut(&str, [u8; 32]),
) -> Result<(), String> {
    for (id, b64) in entries {
        let pk = PublicKey::from_b64u(b64.trim())
            .map_err(|_| format!("trust anchors: invalid {role} key for {id:?}"))?;
        insert(id, pk.0);
    }
    Ok(())
}

pub(crate) fn load_trust_policy(path: &Path) -> Result<TrustPolicy, String> {
    let bytes = std::fs::read(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => {
            format!("trust anchors file {} does not exist ({e})", path.display())
        }
        std::io::ErrorKind::PermissionDenied => {
            format!("trust anchors file {} is unreadable ({e})", path.display())
        }
        _ => format!("read trust anchors {}: {e}", path.display()),
    })?;
    let wire: TrustPolicyFile = serde_json::from_slice(&bytes)
        .map_err(|e| format!("trust anchors {} is malformed JSON: {e}", path.display()))?;
    if wire.gate.is_empty() && wire.review.is_empty() {
        return Err(format!(
            "trust anchors {} must configure at least one gate_keys or review_keys entry",
            path.display()
        ));
    }
    let mut policy = TrustPolicy::default();
    insert_keys(&wire.gate, "gate", |id, k| policy.insert_gate_key(id, k))?;
    for (id, digests) in &wire.gate_verifier_digests {
        if digests.is_empty() {
            return Err(format!(
                "trust anchors: gate_verifier_digests list for {id:?} cannot be empty"
            ));
        }
        for raw in digests {
            let parsed: Sha256 = raw.trim().parse().map_err(|e| {
                format!("trust anchors: invalid gate_verifier_digests entry for {id:?}: {e}")
            })?;
            policy.insert_gate_verifier_digest(id, parsed);
        }
    }
    if let Some(gate_id) = policy.gate_keys.keys().find(|id| {
        policy
            .gate_verifier_digests
            .get(*id)
            .is_none_or(std::collections::BTreeSet::is_empty)
    }) {
        return Err(format!(
            "trust anchors {} gate verifier {gate_id:?} lacks required gate_verifier_digests",
            path.display()
        ));
    }
    insert_keys(&wire.review, "review", |id, k| {
        policy.insert_review_key(id, k);
    })?;
    insert_keys(&wire.producer, "producer", |id, k| {
        policy.insert_producer_key(id, k);
    })?;
    Ok(policy)
}

pub(crate) fn verify_ed25519_raw(pubkey: &[u8; 32], message: &[u8], signature: &[u8]) -> bool {
    PublicKey(*pubkey).verify(message, signature).is_ok()
}

pub(crate) fn open_existing_d6_cas(dir: &Path) -> Result<CasMerkleStore, String> {
    if !dir.join(CAS_MARKER).is_file() {
        return Err(format!("{} is not an existing D6 store", dir.display()));
    }
    CasMerkleStore::open(dir).map_err(|e| format!("open D6 store at {}: {e}", dir.display()))
}

pub(crate) fn compute_d6_merkle_changes(
    cas: &CasMerkleStore,
    base_tree: &str,
    result_tree: &str,
) -> Result<Vec<MerkleFileChange>, String> {
    let base_digest =
        Digest::parse(base_tree).map_err(|e| format!("invalid base tree {base_tree}: {e}"))?;
    let result_digest = Digest::parse(result_tree)
        .map_err(|e| format!("invalid result tree {result_tree}: {e}"))?;
    let mut out = Vec::new();
    if base_digest == result_digest {
        cas.read_tree_cached_with(&base_digest, OnDamage::Keep)
            .map_err(|e| format!("read D6 tree {base_digest}: {e}"))?;
        return Ok(out);
    }
    diff_trees(
        cas,
        "",
        Some(&base_digest),
        Some(&result_digest),
        &mut out,
        0,
    )?;
    out.sort_by(|l, r| l.path().cmp(r.path()));
    Ok(out)
}

fn entry_blob_sha256(entry: &TreeEntry) -> Result<Sha256, String> {
    Digest::from_raw_sha256(entry.id)
        .to_string()
        .parse()
        .map_err(|e| format!("blob digest: {e}"))
}

fn join_repo_path(prefix: &str, name: &[u8]) -> Result<RepoPath, String> {
    let seg = std::str::from_utf8(name)
        .map_err(|_| format!("non-UTF-8 path component under {prefix:?}"))?;
    let joined = if prefix.is_empty() {
        seg.to_string()
    } else {
        format!("{prefix}/{seg}")
    };
    RepoPath::new(&joined).map_err(|e| format!("invalid D6 path {joined:?}: {e}"))
}

fn emit_subtree_leaf_or_dir(
    cas: &CasMerkleStore,
    prefix: &str,
    entry: &TreeEntry,
    is_added: bool,
    out: &mut Vec<MerkleFileChange>,
    depth: usize,
) -> Result<(), String> {
    let path = join_repo_path(prefix, &entry.name)?;
    match entry.kind {
        TreeEntryKind::Dir => {
            let sub = Digest::from_raw_sha256(entry.id);
            let (b, r) = if is_added {
                (None, Some(&sub))
            } else {
                (Some(&sub), None)
            };
            diff_trees(cas, path.as_str(), b, r, out, depth + 1)
        }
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
        TreeEntryKind::Symlink | TreeEntryKind::Gitlink => Err(format!(
            "unsupported non-regular Merkle change ({:?}) at {}",
            entry.kind, path
        )),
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
    depth: usize,
) -> Result<(), String> {
    let path = join_repo_path(prefix, &base.name)?;
    match (base.kind, res.kind) {
        (TreeEntryKind::Dir, TreeEntryKind::Dir) if base.id == res.id => Ok(()),
        (TreeEntryKind::Dir, TreeEntryKind::Dir) => diff_trees(
            cas,
            path.as_str(),
            Some(&Digest::from_raw_sha256(base.id)),
            Some(&Digest::from_raw_sha256(res.id)),
            out,
            depth + 1,
        ),
        (
            TreeEntryKind::File | TreeEntryKind::Executable,
            TreeEntryKind::File | TreeEntryKind::Executable,
        ) => {
            let (base_blob, result_blob) = (entry_blob_sha256(base)?, entry_blob_sha256(res)?);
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
            emit_subtree_leaf_or_dir(cas, prefix, base, false, out, depth)?;
            emit_subtree_leaf_or_dir(cas, prefix, res, true, out, depth)
        }
        _ if base.kind == res.kind && base.id == res.id && base.size == res.size => Ok(()),
        _ => Err(format!(
            "unsupported non-regular Merkle modification ({:?} -> {:?}) at {path}",
            base.kind, res.kind
        )),
    }
}

fn read_entries(
    cas: &CasMerkleStore,
    label: &str,
    digest: Option<&Digest>,
) -> Result<Vec<TreeEntry>, String> {
    match digest {
        Some(d) => Ok(cas
            .read_tree_cached_with(d, OnDamage::Keep)
            .map_err(|e| format!("read D6 {label} tree {d}: {e}"))?
            .entries),
        None => Ok(Vec::new()),
    }
}

fn diff_trees(
    cas: &CasMerkleStore,
    prefix: &str,
    base: Option<&Digest>,
    result: Option<&Digest>,
    out: &mut Vec<MerkleFileChange>,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_TREE_DEPTH {
        return Err(format!(
            "D6 Merkle diff exceeds maximum tree depth {MAX_TREE_DEPTH}"
        ));
    }
    let base_entries = read_entries(cas, "base", base)?;
    let result_entries = read_entries(cas, "result", result)?;
    let mut bi = 0usize;
    let mut ri = 0usize;
    while bi < base_entries.len() && ri < result_entries.len() {
        match base_entries[bi].name.cmp(&result_entries[ri].name) {
            Ordering::Less => {
                emit_subtree_leaf_or_dir(cas, prefix, &base_entries[bi], false, out, depth)?;
                bi += 1;
            }
            Ordering::Greater => {
                emit_subtree_leaf_or_dir(cas, prefix, &result_entries[ri], true, out, depth)?;
                ri += 1;
            }
            Ordering::Equal => {
                diff_matching_entries(
                    cas,
                    prefix,
                    &base_entries[bi],
                    &result_entries[ri],
                    out,
                    depth,
                )?;
                bi += 1;
                ri += 1;
            }
        }
    }
    for b in &base_entries[bi..] {
        emit_subtree_leaf_or_dir(cas, prefix, b, false, out, depth)?;
    }
    for r in &result_entries[ri..] {
        emit_subtree_leaf_or_dir(cas, prefix, r, true, out, depth)?;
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
    let mut tree = Digest::parse(tree_raw).map_err(|e| format!("parse D6 tree {tree_raw}: {e}"))?;
    let components: Vec<&str> = path.as_str().split('/').collect();
    for (idx, name) in components.iter().enumerate() {
        let listing = cas
            .read_tree_cached_with(&tree, OnDamage::Keep)
            .map_err(|e| format!("read D6 tree {tree} for {path}: {e}"))?;
        let Ok(found) = listing
            .entries
            .binary_search_by(|e| e.name.as_slice().cmp(name.as_bytes()))
        else {
            return Ok(None);
        };
        let entry = &listing.entries[found];
        match (entry.kind, idx + 1 == components.len()) {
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
        .map_err(|e| format!("{label} read blob {blob_id}: {e}"))?;
    String::from_utf8(sink.buf).map_err(|_| format!("{label} ({blob_id}) is not valid UTF-8 text"))
}

pub(crate) fn read_d6_tree_text_file(
    cas: &CasMerkleStore,
    tree_raw: &str,
    path: &RepoPath,
    max_bytes: usize,
) -> Result<Option<String>, String> {
    lookup_d6_blob_id(cas, tree_raw, path, max_bytes)?
        .map(|id| stream_d6_utf8_blob(cas, &id, max_bytes, path.as_str()))
        .transpose()
}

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
            .map_err(|e| format!("task {task} source {path}: {e}"))?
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
#[path = "keys_tests.rs"]
mod audit_tests;

#[cfg(test)]
mod tests {
    use spawn_cas::{Tree, TreeEntry, TreeEntryKind};
    use spawn_core::coord::{FileMode, MerkleFileChange, RepoPath, Sha256};
    use spawn_node_proto::SigningKey;

    use super::{
        compute_d6_merkle_changes, load_trust_policy, read_d6_production_sources,
        read_d6_tree_text_file,
    };
    use crate::test_scratch::TestScratch;

    #[test]
    fn load_trust_policy_and_d6_merkle_tree_readers_contract() {
        let dir = TestScratch::new("keys", "keys");
        let key = SigningKey::from_seed(&[7u8; 32]).unwrap();
        let pk = key.public_key().to_b64u();
        let bad_p = dir.0.join("missing.json");
        std::fs::write(
            &bad_p,
            serde_json::to_vec(&serde_json::json!({"gate_keys": {"gate-n252": pk}})).unwrap(),
        )
        .unwrap();
        assert!(
            load_trust_policy(&bad_p)
                .unwrap_err()
                .contains("gate_verifier_digests")
        );

        let ok_digest = Sha256::of(b"approved-scenarios");
        let ok_p = dir.0.join("ok.json");
        std::fs::write(&ok_p, serde_json::to_vec(&serde_json::json!({"gate_keys": {"gate-n252": pk}, "gate_verifier_digests": {"gate-n252": [ok_digest.to_string()]}})).unwrap()).unwrap();
        assert!(
            load_trust_policy(&ok_p)
                .unwrap()
                .gate_verifier_digests
                .get("gate-n252")
                .is_some_and(|s| s.contains(&ok_digest))
        );
        let absent_p = dir.0.join("absent.json");
        assert!(
            load_trust_policy(&absent_p)
                .unwrap_err()
                .contains("does not exist")
        );
        let malformed_p = dir.0.join("malformed.json");
        std::fs::write(&malformed_p, b"{not-json").unwrap();
        assert!(
            load_trust_policy(&malformed_p)
                .unwrap_err()
                .contains("malformed JSON")
        );

        let cas = spawn_host::CasMerkleStore::open(dir.0.join("cas")).unwrap();
        let body = b"#!/bin/sh\necho ok\n";
        let (blob, len) = cas.put_bytes_blob(body).unwrap();
        let put_tree = |kind| {
            let sub = cas
                .put_tree_cached(
                    &Tree::from_entries(vec![TreeEntry {
                        kind,
                        name: b"run.sh".to_vec(),
                        id: blob.as_bytes(),
                        size: len,
                    }])
                    .unwrap(),
                )
                .unwrap();
            cas.put_tree_cached(
                &Tree::from_entries(vec![TreeEntry {
                    kind: TreeEntryKind::Dir,
                    name: b"scripts".to_vec(),
                    id: sub.as_bytes(),
                    size: 0,
                }])
                .unwrap(),
            )
            .unwrap()
        };
        let (t_base, t_exec) = (
            put_tree(TreeEntryKind::File),
            put_tree(TreeEntryKind::Executable),
        );
        let changes =
            compute_d6_merkle_changes(&cas, &t_base.to_string(), &t_exec.to_string()).unwrap();
        let rp = RepoPath::new("scripts/run.sh").unwrap();
        assert_eq!(
            changes,
            vec![MerkleFileChange::ModeChanged {
                path: rp.clone(),
                blob: Sha256::of(body),
                base_mode: FileMode::Regular,
                result_mode: FileMode::Executable
            }]
        );
        let sources = read_d6_production_sources(&cas, 1, &t_exec.to_string(), &changes).unwrap();
        assert!(sources.len() == 1 && sources[0].content == "#!/bin/sh\necho ok\n");
        assert_eq!(
            read_d6_tree_text_file(&cas, &t_exec.to_string(), &rp, 1024)
                .unwrap()
                .as_deref(),
            Some("#!/bin/sh\necho ok\n")
        );
        assert_eq!(
            read_d6_tree_text_file(
                &cas,
                &t_exec.to_string(),
                &RepoPath::new("scripts/missing.sh").unwrap(),
                1024
            )
            .unwrap(),
            None
        );
        assert!(read_d6_tree_text_file(&cas, &t_exec.to_string(), &rp, 4).is_err());
    }
}
