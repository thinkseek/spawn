//! Deterministic 40-hex Git OID projection over `spawn-cas` snapshots, trees, and blobs.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;
use std::io::{self, Write};
use std::str::FromStr;
use std::sync::Arc;

use sha1::{Digest as _, Sha1};

use crate::merkle::{MAX_TREE_DEPTH, Snapshot, Tree, TreeEntry, TreeEntryKind};
use crate::{CasError, Digest, Store};

/// Threshold above which Git blob projection uses a deterministic pointer blob (`100 MiB`).
pub const GIT_POINTER_THRESHOLD: u64 = 100 * 1024 * 1024;

/// A 20-byte (40 lowercase hex) SHA-1 Git object identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GitOid([u8; 20]);

impl GitOid {
    /// Construct from raw 20 bytes.
    pub const fn from_bytes(bytes: [u8; 20]) -> Self {
        Self(bytes)
    }

    /// Raw 20-byte OID.
    pub const fn as_bytes(&self) -> &[u8; 20] {
        &self.0
    }

    /// Parse exact 40 lowercase hex digits.
    pub fn parse_hex(text: &str) -> Result<Self, CasError> {
        if text.len() != 40 {
            return Err(CasError::BadGitOid("want 40 lowercase hex digits"));
        }
        crate::digest::decode_hex_exact::<20>(text)
            .map(Self)
            .ok_or(CasError::BadGitOid("invalid hex digit"))
    }

    /// Lowercase 40-hex formatting.
    pub fn to_hex(&self) -> String {
        crate::digest::to_hex(&self.0)
    }
}

impl fmt::Display for GitOid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for GitOid {
    type Err = CasError;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse_hex(text)
    }
}

impl serde::Serialize for GitOid {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for GitOid {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse_hex(&String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

/// Deterministic boundary pointer content for files larger than [`GIT_POINTER_THRESHOLD`].
pub fn git_pointer_bytes(digest: &Digest, size: u64) -> Vec<u8> {
    format!("spawn-pointer-v1\n{digest}\nsize {size}\n").into_bytes()
}

fn sha1_git_object(kind: &str, body: &[u8]) -> GitOid {
    let mut hasher = Sha1::new();
    hasher.update(format!("{kind} {}\0", body.len()).as_bytes());
    hasher.update(body);
    GitOid(hasher.finalize().into())
}

/// Git blob OID of an exact byte slice (`sha1("blob <len>\0" || bytes)`).
pub fn git_blob_oid_of_bytes(bytes: &[u8]) -> GitOid {
    sha1_git_object("blob", bytes)
}

struct Sha1Writer {
    hasher: Sha1,
    written: u64,
}

impl Write for Sha1Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.hasher.update(buf);
        self.written = self
            .written
            .checked_add(u64::try_from(buf.len()).map_err(|_| io::Error::other("overflow"))?)
            .ok_or_else(|| io::Error::other("byte count overflow"))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Compute the deterministic Git blob OID for a CAS blob (`digest`, `size`).
pub fn project_blob_oid(store: &Store, digest: &Digest, size: u64) -> Result<GitOid, CasError> {
    if size > GIT_POINTER_THRESHOLD {
        return Ok(git_blob_oid_of_bytes(&git_pointer_bytes(digest, size)));
    }
    let mut sink = Sha1Writer {
        hasher: Sha1::new(),
        written: 0,
    };
    sink.hasher.update(format!("blob {size}\0").as_bytes());
    let streamed = store.stream_blob(digest, &mut sink)?;
    if streamed != size || sink.written != size {
        return Err(CasError::CorruptIndex {
            want: digest.clone(),
            reason: "blob byte size mismatches tree entry size",
        });
    }
    Ok(GitOid(sink.hasher.finalize().into()))
}

fn git_tree_entry_cmp(left: &TreeEntry, right: &TreeEntry) -> Ordering {
    let tail = |e: &TreeEntry| (e.kind == TreeEntryKind::Dir).then_some(b'/');
    left.name
        .iter()
        .copied()
        .chain(tail(left))
        .cmp(right.name.iter().copied().chain(tail(right)))
}

const fn git_mode_str(kind: TreeEntryKind) -> &'static [u8] {
    match kind {
        TreeEntryKind::File => b"100644",
        TreeEntryKind::Executable => b"100755",
        TreeEntryKind::Symlink => b"120000",
        TreeEntryKind::Dir => b"40000",
        TreeEntryKind::Gitlink => b"160000",
    }
}

/// Domain-separated memoization cache for Git OID projection.
#[derive(Debug, Default, Clone)]
pub struct GitOidCache {
    /// Cached `spawn-tree-v1` digest -> Git tree OID.
    pub trees: HashMap<Digest, GitOid>,
    /// Cached CAS blob digest (`<= GIT_POINTER_THRESHOLD`) -> Git blob OID.
    pub blobs: HashMap<Digest, GitOid>,
    blob_sizes: HashMap<Digest, u64>,
}

impl GitOidCache {
    /// Create an empty domain-separated Git OID cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Callback abstraction for memoizing projected Git tree and blob OIDs.
pub trait GitOidMemo {
    /// Lookup cached Git tree OID for `spawn-tree-v1` `digest`.
    fn get_tree(&self, digest: &Digest) -> Option<GitOid>;
    /// Lookup cached Git blob OID for CAS blob `digest`.
    fn get_blob(&self, digest: &Digest) -> Option<GitOid>;
    /// Lookup a cached Git blob OID only when recorded for `(digest, size)`.
    ///
    /// Implementations that cannot prove the size must return `None` so the
    /// caller recomputes and validates the blob size.
    fn get_blob_sized(&self, digest: &Digest, size: u64) -> Option<GitOid> {
        let _ = (digest, size);
        None
    }
    /// Store projected Git tree OID for `spawn-tree-v1` `digest`.
    fn put_tree(&mut self, digest: &Digest, oid: GitOid);
    /// Store projected Git blob OID for CAS blob `digest`.
    fn put_blob(&mut self, digest: &Digest, oid: GitOid);
    /// Store projected Git blob OID for CAS blob `(digest, size)`.
    fn put_blob_sized(&mut self, digest: &Digest, size: u64, oid: GitOid) {
        let _ = size;
        self.put_blob(digest, oid);
    }
}

impl GitOidMemo for GitOidCache {
    fn get_tree(&self, digest: &Digest) -> Option<GitOid> {
        self.trees.get(digest).copied()
    }
    fn get_blob(&self, digest: &Digest) -> Option<GitOid> {
        self.blobs.get(digest).copied()
    }
    fn get_blob_sized(&self, digest: &Digest, size: u64) -> Option<GitOid> {
        if self.blob_sizes.get(digest) == Some(&size) {
            self.blobs.get(digest).copied()
        } else {
            None
        }
    }
    fn put_tree(&mut self, digest: &Digest, oid: GitOid) {
        self.trees.insert(digest.clone(), oid);
    }
    fn put_blob(&mut self, digest: &Digest, oid: GitOid) {
        self.blobs.insert(digest.clone(), oid);
        self.blob_sizes.remove(digest);
    }
    fn put_blob_sized(&mut self, digest: &Digest, size: u64, oid: GitOid) {
        self.blobs.insert(digest.clone(), oid);
        self.blob_sizes.insert(digest.clone(), size);
    }
}

/// Project a canonical `spawn-tree-v1` DAG to its exact Git tree 40-hex OID.
pub fn project_tree_oid(
    store: &Store,
    tree_digest: &Digest,
    cache: &mut GitOidCache,
) -> Result<GitOid, CasError> {
    project_tree_oid_with_io(
        tree_digest,
        cache,
        &mut |d| store.read_tree(d).map(Arc::new),
        &mut |d, size| project_blob_oid(store, d, size),
    )
}

/// Project a `spawn-tree-v1` DAG to its Git tree OID using caller-provided callbacks.
pub fn project_tree_oid_with_io<E: From<CasError>>(
    tree_digest: &Digest,
    cache: &mut impl GitOidMemo,
    read_tree: &mut impl FnMut(&Digest) -> Result<Arc<Tree>, E>,
    compute_blob: &mut impl FnMut(&Digest, u64) -> Result<GitOid, E>,
) -> Result<GitOid, E> {
    project_tree_oid_at(tree_digest, cache, read_tree, compute_blob, 0)
}

fn project_tree_oid_at<E: From<CasError>>(
    tree_digest: &Digest,
    cache: &mut impl GitOidMemo,
    read_tree: &mut impl FnMut(&Digest) -> Result<Arc<Tree>, E>,
    compute_blob: &mut impl FnMut(&Digest, u64) -> Result<GitOid, E>,
    depth: usize,
) -> Result<GitOid, E> {
    if depth > MAX_TREE_DEPTH {
        return Err(E::from(CasError::BadFormat("tree depth exceeds maximum")));
    }
    if let Some(cached) = cache.get_tree(tree_digest) {
        return Ok(cached);
    }
    let tree = read_tree(tree_digest)?;
    let mut entries: Vec<&TreeEntry> = tree.entries.iter().collect();
    entries.sort_by(|left, right| git_tree_entry_cmp(left, right));

    let mut body = Vec::new();
    for entry in entries {
        let oid = match entry.kind {
            TreeEntryKind::Dir => project_tree_oid_at(
                &Digest::from_raw_sha256(entry.id),
                cache,
                read_tree,
                compute_blob,
                depth + 1,
            )?,
            TreeEntryKind::File | TreeEntryKind::Executable | TreeEntryKind::Symlink => {
                let blob = Digest::from_raw_sha256(entry.id);
                if entry.size <= GIT_POINTER_THRESHOLD {
                    if let Some(cached) = cache.get_blob_sized(&blob, entry.size) {
                        cached
                    } else {
                        let computed = compute_blob(&blob, entry.size)?;
                        cache.put_blob_sized(&blob, entry.size, computed);
                        computed
                    }
                } else {
                    compute_blob(&blob, entry.size)?
                }
            }
            TreeEntryKind::Gitlink => {
                if entry.size != 20 {
                    return Err(E::from(CasError::BadGitOid(
                        "cannot project 32-byte gitlink into 20-byte SHA-1 Git tree",
                    )));
                }
                let raw: [u8; 20] = entry.id[..20]
                    .try_into()
                    .map_err(|_| E::from(CasError::BadGitOid("invalid 20-byte gitlink")))?;
                GitOid::from_bytes(raw)
            }
        };
        body.extend_from_slice(git_mode_str(entry.kind));
        body.push(b' ');
        body.extend_from_slice(&entry.name);
        body.push(0);
        body.extend_from_slice(oid.as_bytes());
    }

    let oid = sha1_git_object("tree", &body);
    cache.put_tree(tree_digest, oid);
    Ok(oid)
}

/// Compute the deterministic Git commit OID of `snapshot` given `tree_oid` and `parent_oids`.
pub fn git_commit_oid_of_tree_oid(
    tree_oid: GitOid,
    snapshot: &Snapshot,
    parent_oids: &[GitOid],
) -> Result<GitOid, CasError> {
    if parent_oids.len() != snapshot.parents.len() {
        return Err(CasError::BadFormat(
            "parent_oids count must match snapshot parents count",
        ));
    }
    let mut payload = Vec::with_capacity(64 + parent_oids.len() * 48 + snapshot.commit_body.len());
    payload.extend_from_slice(format!("tree {tree_oid}\n").as_bytes());
    for parent in parent_oids {
        payload.extend_from_slice(format!("parent {parent}\n").as_bytes());
    }
    payload.extend_from_slice(&snapshot.commit_body);
    Ok(sha1_git_object("commit", &payload))
}

/// Project a canonical `spawn-snapshot-v1` commit envelope into its Git commit OID.
pub fn project_snapshot_oid(
    store: &Store,
    snapshot: &Snapshot,
    parent_oids: &[GitOid],
    cache: &mut GitOidCache,
) -> Result<GitOid, CasError> {
    if parent_oids.len() != snapshot.parents.len() {
        return Err(CasError::BadFormat(
            "parent_oids count must match snapshot parents count",
        ));
    }
    let tree_oid = project_tree_oid(store, &snapshot.tree, cache)?;
    git_commit_oid_of_tree_oid(tree_oid, snapshot, parent_oids)
}
