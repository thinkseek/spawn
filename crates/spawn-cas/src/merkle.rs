//! Canonical Merkle `Tree` (`spawn-tree-v1`), `Snapshot` (`spawn-snapshot-v1`),
//! and persistent `O(|diff| + depth)` tree editor.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use crate::chunker::CHUNK_MAX;
use crate::{CasError, Digest, NS_TREE, OnDamage, Store, WriteBarrier, sha256_of};

pub(crate) const TREE_MAGIC: &[u8] = b"spawn-tree-v1\n";
pub(crate) const SNAPSHOT_MAGIC: &[u8] = b"spawn-snapshot-v1\n";
const MAX_SNAPSHOT_PARENTS: usize = 1_024;
/// Canonical maximum nesting depth for recursive Merkle tree walkers and mutation paths.
pub const MAX_TREE_DEPTH: usize = 128;

fn validate_snapshot_parents(parents: &[Digest]) -> Result<(), CasError> {
    if parents.len() > MAX_SNAPSHOT_PARENTS {
        return Err(CasError::BadFormat("too many snapshot parents"));
    }
    let mut seen = BTreeSet::new();
    if parents.iter().any(|parent| !seen.insert(parent)) {
        return Err(CasError::BadFormat("duplicate parent digest in snapshot"));
    }
    Ok(())
}
const GIT_OID_SHA1_LEN: u64 = 20;
const GIT_OID_SHA256_LEN: u64 = 32;

pub(crate) fn read_fixed<const N: usize>(
    bytes: &[u8],
    pos: &mut usize,
    err: &'static str,
) -> Result<[u8; N], CasError> {
    let slice = bytes.get(*pos..*pos + N).ok_or(CasError::BadFormat(err))?;
    *pos += N;
    slice.try_into().map_err(|_| CasError::BadFormat(err))
}

pub(crate) fn parse_strict_usize(bytes: &[u8]) -> Option<usize> {
    if bytes == b"0" {
        return Some(0);
    }
    if bytes.is_empty() || !matches!(bytes[0], b'1'..=b'9') || !bytes.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse::<usize>().ok()
}

pub(crate) fn read_line<'a>(
    bytes: &'a [u8],
    pos: &mut usize,
    err: &'static str,
) -> Result<&'a [u8], CasError> {
    let rest = bytes.get(*pos..).unwrap_or(&[]);
    let end = rest
        .iter()
        .position(|&b| b == b'\n')
        .ok_or(CasError::BadFormat(err))?;
    *pos += end + 1;
    Ok(&rest[..end])
}

/// Entry kind inside a canonical `spawn-tree-v1` node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum TreeEntryKind {
    /// Regular non-executable file (`f`, Git mode `100644`).
    File,
    /// Regular executable file (`x`, Git mode `100755`).
    Executable,
    /// Symbolic link (`l`, Git mode `120000`).
    Symlink,
    /// Non-empty subdirectory (`d`, Git mode `40000`).
    Dir,
    /// Submodule gitlink (`g`, Git mode `160000`).
    Gitlink,
}

impl TreeEntryKind {
    /// Wire byte code in `spawn-tree-v1`.
    pub const fn code(self) -> u8 {
        match self {
            Self::File => b'f',
            Self::Executable => b'x',
            Self::Symlink => b'l',
            Self::Dir => b'd',
            Self::Gitlink => b'g',
        }
    }

    /// Decode from wire byte code.
    pub const fn from_code(byte: u8) -> Option<Self> {
        match byte {
            b'f' => Some(Self::File),
            b'x' => Some(Self::Executable),
            b'l' => Some(Self::Symlink),
            b'd' => Some(Self::Dir),
            b'g' => Some(Self::Gitlink),
            _ => None,
        }
    }
}

/// One entry in a canonical `spawn-tree-v1` object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    /// Kind tag (`f`, `x`, `l`, `d`, `g`).
    pub kind: TreeEntryKind,
    /// Single path component (no `/`, NUL, `.`, `..`, or case-insensitive `.git`).
    pub name: Vec<u8>,
    /// Content SHA-256 bytes (or zero-padded commit OID for `Gitlink`).
    pub id: [u8; 32],
    /// Byte size (`0` for `Dir`, OID byte length `20`/`32` for `Gitlink`).
    pub size: u64,
}

impl TreeEntry {
    fn from_digest(
        kind: TreeEntryKind,
        name: impl Into<Vec<u8>>,
        digest: &Digest,
        size: u64,
    ) -> Self {
        Self {
            kind,
            name: name.into(),
            id: digest.as_bytes(),
            size,
        }
    }

    /// Construct a regular file entry (`100644`).
    pub fn file(name: impl Into<Vec<u8>>, digest: &Digest, size: u64) -> Self {
        Self::from_digest(TreeEntryKind::File, name, digest, size)
    }

    /// Construct an executable file entry (`100755`).
    pub fn executable(name: impl Into<Vec<u8>>, digest: &Digest, size: u64) -> Self {
        Self::from_digest(TreeEntryKind::Executable, name, digest, size)
    }

    /// Construct a symlink entry (`120000`).
    pub fn symlink(name: impl Into<Vec<u8>>, target_digest: &Digest, target_len: u64) -> Self {
        Self::from_digest(TreeEntryKind::Symlink, name, target_digest, target_len)
    }

    /// Construct a non-empty directory entry (`40000`, `size = 0`).
    pub fn dir(name: impl Into<Vec<u8>>, tree_digest: &Digest) -> Self {
        Self::from_digest(TreeEntryKind::Dir, name, tree_digest, 0)
    }

    /// Construct a gitlink submodule entry (`160000`, 20-byte or 32-byte raw OID).
    pub fn gitlink(name: impl Into<Vec<u8>>, oid: &[u8]) -> Result<Self, CasError> {
        if oid.len() != 20 && oid.len() != 32 {
            return Err(CasError::BadFormat("gitlink oid must be 20 or 32 bytes"));
        }
        let mut id = [0_u8; 32];
        id[..oid.len()].copy_from_slice(oid);
        Ok(Self {
            kind: TreeEntryKind::Gitlink,
            name: name.into(),
            id,
            size: u64::try_from(oid.len()).expect("20 or 32 fits in u64"),
        })
    }

    /// Return the SHA-256 CAS digest for non-gitlink entries.
    pub fn digest(&self) -> Option<Digest> {
        (self.kind != TreeEntryKind::Gitlink).then(|| Digest::from_raw_sha256(self.id))
    }

    /// Return raw commit OID slice for a `Gitlink` entry.
    pub fn gitlink_oid(&self) -> Option<&[u8]> {
        (self.kind == TreeEntryKind::Gitlink)
            .then(|| {
                usize::try_from(self.size)
                    .ok()
                    .and_then(|n| self.id.get(..n))
            })
            .flatten()
    }
}

/// Validate a single `spawn-tree-v1` entry component name.
pub fn is_valid_entry_name(name: &[u8]) -> bool {
    if name.is_empty()
        || name.len() > usize::from(u16::MAX)
        || name.contains(&b'/')
        || name.contains(&0)
        || name == b"."
        || name == b".."
    {
        return false;
    }
    let trimmed_len = name
        .iter()
        .rposition(|&b| b != b'.' && b != b' ')
        .map_or(0, |last| last + 1);
    !name[..trimmed_len].eq_ignore_ascii_case(b".git")
}

/// SHA-256 digest of the canonical empty `spawn-tree-v1` node (`count = 0`).
pub fn empty_tree_digest() -> Digest {
    static EMPTY: OnceLock<Digest> = OnceLock::new();
    EMPTY
        .get_or_init(|| {
            let mut bytes = Vec::with_capacity(TREE_MAGIC.len() + 4);
            bytes.extend_from_slice(TREE_MAGIC);
            bytes.extend_from_slice(&0_u32.to_be_bytes());
            sha256_of(&bytes)
        })
        .clone()
}

fn validate_entry(entry: &TreeEntry, empty_tree_raw: &[u8; 32]) -> Result<(), CasError> {
    if !is_valid_entry_name(&entry.name) {
        return Err(CasError::BadFormat("invalid tree entry name"));
    }
    match entry.kind {
        TreeEntryKind::Dir => {
            if entry.size != 0 {
                return Err(CasError::BadFormat("directory tree entry size must be 0"));
            }
            if &entry.id == empty_tree_raw {
                return Err(CasError::BadFormat("empty subdirectory entry is forbidden"));
            }
        }
        TreeEntryKind::Gitlink => {
            if entry.size != GIT_OID_SHA1_LEN && entry.size != GIT_OID_SHA256_LEN {
                return Err(CasError::BadFormat("gitlink size must be 20 or 32 bytes"));
            }
            let oid_len = usize::try_from(entry.size).expect("20 or 32 fits in usize");
            if entry.id[oid_len..].iter().any(|&b| b != 0) {
                return Err(CasError::BadFormat("gitlink zero padding corrupted"));
            }
        }
        TreeEntryKind::File | TreeEntryKind::Executable | TreeEntryKind::Symlink => {}
    }
    Ok(())
}

/// Canonical `spawn-tree-v1` directory node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tree {
    /// Sorted unique directory entries (`name` bytewise ascending).
    pub entries: Vec<TreeEntry>,
}

impl Tree {
    /// Validate entries, sort ascending by `name`, and reject duplicates.
    pub fn from_entries(mut entries: Vec<TreeEntry>) -> Result<Self, CasError> {
        entries.sort_by(|l, r| l.name.cmp(&r.name));
        let empty = empty_tree_digest().as_bytes();
        for (i, entry) in entries.iter().enumerate() {
            validate_entry(entry, &empty)?;
            if i > 0 && entries[i - 1].name == entry.name {
                return Err(CasError::BadFormat("duplicate tree entry name"));
            }
        }
        Ok(Self { entries })
    }

    /// Encode this tree in canonical `spawn-tree-v1` byte order.
    pub fn encode(&self) -> Result<Vec<u8>, CasError> {
        let count = u32::try_from(self.entries.len())
            .map_err(|_| CasError::BadFormat("too many entries"))?;
        let empty = empty_tree_digest().as_bytes();
        let mut total = TREE_MAGIC.len() + 4;
        for (i, entry) in self.entries.iter().enumerate() {
            validate_entry(entry, &empty)?;
            if i > 0 && self.entries[i - 1].name >= entry.name {
                return Err(CasError::BadFormat("tree entries must be strictly sorted"));
            }
            total = total
                .checked_add(1 + 2 + entry.name.len() + 32 + 8)
                .ok_or(CasError::BadFormat("tree size overflow"))?;
        }
        if total > CHUNK_MAX {
            return Err(CasError::TooLarge {
                kind: "tree",
                size: total,
                max: CHUNK_MAX,
            });
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(TREE_MAGIC);
        out.extend_from_slice(&count.to_be_bytes());
        for entry in &self.entries {
            out.push(entry.kind.code());
            let name_len = u16::try_from(entry.name.len())
                .map_err(|_| CasError::BadFormat("tree entry name too long"))?;
            out.extend_from_slice(&name_len.to_be_bytes());
            out.extend_from_slice(&entry.name);
            out.extend_from_slice(&entry.id);
            out.extend_from_slice(&entry.size.to_be_bytes());
        }
        Ok(out)
    }

    /// Strictly decode canonical `spawn-tree-v1` bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, CasError> {
        if bytes.len() < TREE_MAGIC.len() + 4 || !bytes.starts_with(TREE_MAGIC) {
            return Err(CasError::BadFormat("missing spawn-tree-v1 header"));
        }
        let mut pos = TREE_MAGIC.len();
        let count = usize::try_from(u32::from_be_bytes(read_fixed::<4>(
            bytes,
            &mut pos,
            "truncated tree entry count",
        )?))
        .map_err(|_| CasError::BadFormat("tree entry count overflow"))?;
        let empty = empty_tree_digest().as_bytes();
        let mut entries: Vec<TreeEntry> = Vec::with_capacity(count.min(4096));
        for i in 0..count {
            let kind = TreeEntryKind::from_code(
                read_fixed::<1>(bytes, &mut pos, "truncated tree entry kind")?[0],
            )
            .ok_or(CasError::BadFormat("unknown tree entry kind"))?;
            let name_len = usize::from(u16::from_be_bytes(read_fixed::<2>(
                bytes,
                &mut pos,
                "truncated entry name length",
            )?));
            let name = bytes
                .get(pos..pos + name_len)
                .ok_or(CasError::BadFormat("truncated entry name"))?
                .to_vec();
            pos += name_len;
            let id = read_fixed::<32>(bytes, &mut pos, "truncated entry id")?;
            let size =
                u64::from_be_bytes(read_fixed::<8>(bytes, &mut pos, "truncated entry size")?);
            let entry = TreeEntry {
                kind,
                name,
                id,
                size,
            };
            validate_entry(&entry, &empty)?;
            if i > 0 && entries[i - 1].name >= entry.name {
                return Err(CasError::BadFormat(
                    "tree entries are unsorted or duplicate",
                ));
            }
            entries.push(entry);
        }
        (pos == bytes.len())
            .then_some(Self { entries })
            .ok_or(CasError::BadFormat("trailing bytes in tree object"))
    }
}

/// Canonical `spawn-snapshot-v1` commit envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// Root `spawn-tree-v1` SHA-256 digest.
    pub tree: Digest,
    /// Parent snapshot digests in Git first-parent order.
    pub parents: Vec<Digest>,
    /// Verbatim raw Git commit body (everything after `tree`/`parent` header lines).
    pub commit_body: Vec<u8>,
}

impl Snapshot {
    /// Encode into canonical `spawn-snapshot-v1` bytes.
    pub fn encode(&self) -> Result<Vec<u8>, CasError> {
        use std::fmt::Write as _;
        validate_snapshot_parents(&self.parents)?;
        let mut header = String::with_capacity(96 + self.parents.len() * 80);
        let _ = writeln!(header, "spawn-snapshot-v1\ntree {}", self.tree);
        for p in &self.parents {
            let _ = writeln!(header, "parent {p}");
        }
        let _ = writeln!(header, "commit {}", self.commit_body.len());
        let total = header.len().saturating_add(self.commit_body.len());
        if total > CHUNK_MAX {
            return Err(CasError::TooLarge {
                kind: "snapshot",
                size: total,
                max: CHUNK_MAX,
            });
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(&self.commit_body);
        Ok(out)
    }

    /// Decode and strictly validate `spawn-snapshot-v1` bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, CasError> {
        if !bytes.starts_with(SNAPSHOT_MAGIC) {
            return Err(CasError::BadFormat("missing spawn-snapshot-v1 header"));
        }
        let mut pos = SNAPSHOT_MAGIC.len();
        let tree_raw = read_line(bytes, &mut pos, "unterminated snapshot header line")?
            .strip_prefix(b"tree ")
            .ok_or(CasError::BadFormat("expected tree line in snapshot"))?;
        let tree = Digest::parse(
            std::str::from_utf8(tree_raw).map_err(|_| CasError::BadFormat("non-utf8 tree line"))?,
        )?;
        let mut parents = Vec::new();
        let mut seen = BTreeSet::new();
        let commit_len = loop {
            let line = read_line(bytes, &mut pos, "unterminated snapshot header line")?;
            if let Some(raw) = line.strip_prefix(b"parent ") {
                if parents.len() >= MAX_SNAPSHOT_PARENTS {
                    return Err(CasError::BadFormat("too many snapshot parents"));
                }
                let s = std::str::from_utf8(raw)
                    .map_err(|_| CasError::BadFormat("non-utf8 parent line"))?;
                let parent = Digest::parse(s)?;
                if !seen.insert(parent.clone()) {
                    return Err(CasError::BadFormat("duplicate parent digest in snapshot"));
                }
                parents.push(parent);
            } else if let Some(raw) = line.strip_prefix(b"commit ") {
                break parse_strict_usize(raw)
                    .ok_or(CasError::BadFormat("invalid commit byte length"))?;
            } else {
                return Err(CasError::BadFormat("unexpected snapshot header line"));
            }
        };
        if bytes.len().saturating_sub(pos) != commit_len {
            return Err(CasError::BadFormat("snapshot commit body length mismatch"));
        }
        Ok(Self {
            tree,
            parents,
            commit_body: bytes[pos..].to_vec(),
        })
    }
}

/// Leaf mutation fed to [`Store::apply_tree_mutations`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeMutation {
    /// Insert or replace a non-directory entry at `path` (creates parent dirs).
    Upsert {
        /// Non-empty path segments relative to the tree root.
        path: Vec<Vec<u8>>,
        /// Must be `File`, `Executable`, `Symlink`, or `Gitlink` (never `Dir`).
        kind: TreeEntryKind,
        /// Blob digest bytes (or padded gitlink OID).
        id: [u8; 32],
        /// Entry size (`oid.len()` for gitlink).
        size: u64,
    },
    /// Remove an entry or subtree at `path` (prunes emptied parents).
    Remove {
        /// Non-empty path segments relative to the tree root.
        path: Vec<Vec<u8>>,
    },
}

type TreePayload = (TreeEntryKind, [u8; 32], u64);
type MutationOp<'a> = (&'a [Vec<u8>], Option<TreePayload>);
type GroupedOps<'a> = (bool, Option<TreePayload>, Vec<MutationOp<'a>>);

fn validate_mutations(mutations: &[TreeMutation]) -> Result<(), CasError> {
    let (mut leaf_upserts, mut exact_paths) = (BTreeSet::new(), BTreeSet::new());
    for m in mutations {
        let (path, is_upsert) = match m {
            TreeMutation::Upsert {
                path,
                kind,
                id,
                size,
            } => {
                if *kind == TreeEntryKind::Dir {
                    return Err(CasError::BadFormat("Upsert leaf kind cannot be Dir"));
                }
                let dummy = TreeEntry {
                    kind: *kind,
                    name: b"ok".to_vec(),
                    id: *id,
                    size: *size,
                };
                validate_entry(&dummy, &[0_u8; 32])?;
                (path.as_slice(), true)
            }
            TreeMutation::Remove { path } => (path.as_slice(), false),
        };
        if path.len() > MAX_TREE_DEPTH + 1 {
            return Err(CasError::BadFormat(
                "mutation path exceeds maximum tree depth",
            ));
        }
        if path.is_empty() || path.iter().any(|seg| !is_valid_entry_name(seg)) {
            return Err(CasError::BadFormat("invalid mutation path segment"));
        }
        if !exact_paths.insert((path, is_upsert)) {
            return Err(CasError::BadFormat("duplicate mutation for same path"));
        }
        if is_upsert {
            leaf_upserts.insert(path);
        }
    }
    for &(path, is_upsert) in &exact_paths {
        if (1..path.len()).any(|cut| leaf_upserts.contains(&path[..cut])) {
            return Err(CasError::BadFormat("conflicting file and child mutations"));
        }
        if !is_upsert && leaf_upserts.contains(path) {
            return Err(CasError::BadFormat(
                "conflicting upsert and remove for exact path",
            ));
        }
    }
    Ok(())
}

impl Store {
    pub(crate) fn put_encoded_tree_obj(
        &self,
        bytes: &[u8],
        barrier: WriteBarrier,
    ) -> Result<Digest, CasError> {
        let digest = sha256_of(bytes);
        self.put_or_repair_hashed_bytes_with_barrier(NS_TREE, bytes, &digest, barrier)?;
        Ok(digest)
    }

    /// Store a canonical `spawn-tree-v1` node in [`NS_TREE`].
    pub fn put_tree(&self, tree: &Tree) -> Result<Digest, CasError> {
        self.put_tree_with_barrier(tree, WriteBarrier::Immediate)
    }

    /// [`Self::put_tree`] with caller-selected durability barrier.
    pub fn put_tree_with_barrier(
        &self,
        tree: &Tree,
        barrier: WriteBarrier,
    ) -> Result<Digest, CasError> {
        self.put_encoded_tree_obj(&tree.encode()?, barrier)
    }

    /// Read, verify, and decode a canonical `spawn-tree-v1` node.
    pub fn read_tree(&self, digest: &Digest) -> Result<Tree, CasError> {
        self.read_tree_with(digest, OnDamage::Remove)
    }

    /// [`Self::read_tree`] with caller-selected damage handling.
    pub fn read_tree_with(&self, digest: &Digest, on_damage: OnDamage) -> Result<Tree, CasError> {
        Tree::decode(&self.read_with_bounded(digest, on_damage, CHUNK_MAX as u64)?)
    }

    /// Store a canonical `spawn-snapshot-v1` commit envelope in [`NS_TREE`].
    pub fn put_merkle_snapshot(&self, snapshot: &Snapshot) -> Result<Digest, CasError> {
        self.put_merkle_snapshot_with_barrier(snapshot, WriteBarrier::Immediate)
    }

    /// [`Self::put_merkle_snapshot`] with caller-selected durability barrier.
    pub fn put_merkle_snapshot_with_barrier(
        &self,
        snapshot: &Snapshot,
        barrier: WriteBarrier,
    ) -> Result<Digest, CasError> {
        self.put_encoded_tree_obj(&snapshot.encode()?, barrier)
    }

    /// Read, verify, and decode a canonical `spawn-snapshot-v1` commit envelope.
    pub fn read_merkle_snapshot(&self, digest: &Digest) -> Result<Snapshot, CasError> {
        Snapshot::decode(&self.read_with_bounded(digest, OnDamage::Remove, CHUNK_MAX as u64)?)
    }

    /// Ensure the canonical empty tree node exists in [`NS_TREE`].
    pub fn put_empty_tree(&self) -> Result<Digest, CasError> {
        self.put_tree(&Tree::default())
    }

    /// Apply path-level mutations to `base_tree` in `O(|diff| + depth)`.
    pub fn apply_tree_mutations(
        &self,
        base_tree: &Digest,
        mutations: &[TreeMutation],
    ) -> Result<Digest, CasError> {
        self.apply_tree_mutations_with_io(
            base_tree,
            mutations,
            &mut |d| self.read_tree(d).map(Arc::new),
            &mut |t| self.put_tree(t),
        )
    }

    /// Apply path-level mutations using caller-provided tree read/put callbacks.
    pub fn apply_tree_mutations_with_io<E: From<CasError>>(
        &self,
        base_tree: &Digest,
        mutations: &[TreeMutation],
        read_tree: &mut impl FnMut(&Digest) -> Result<Arc<Tree>, E>,
        put_tree: &mut impl FnMut(&Tree) -> Result<Digest, E>,
    ) -> Result<Digest, E> {
        validate_mutations(mutations)?;
        if mutations.is_empty() {
            if *base_tree == empty_tree_digest() && !self.has(base_tree) {
                return put_tree(&Tree::default());
            }
            return Ok(base_tree.clone());
        }
        let initial = (*base_tree != empty_tree_digest()).then(|| base_tree.clone());
        let items: Vec<MutationOp<'_>> = mutations
            .iter()
            .map(|m| match m {
                TreeMutation::Upsert {
                    path,
                    kind,
                    id,
                    size,
                } => (path.as_slice(), Some((*kind, *id, *size))),
                TreeMutation::Remove { path } => (path.as_slice(), None),
            })
            .collect();
        match Self::mutate_subtree_with_io(initial.as_ref(), &items, read_tree, put_tree)? {
            Some(digest) => Ok(digest),
            None => put_tree(&Tree::default()),
        }
    }

    fn mutate_subtree_with_io<E: From<CasError>>(
        current_digest: Option<&Digest>,
        ops: &[MutationOp<'_>],
        read_tree: &mut impl FnMut(&Digest) -> Result<Arc<Tree>, E>,
        put_tree: &mut impl FnMut(&Tree) -> Result<Digest, E>,
    ) -> Result<Option<Digest>, E> {
        let mut entries: BTreeMap<Vec<u8>, TreeEntry> = match current_digest {
            Some(d) => read_tree(d)?
                .entries
                .iter()
                .map(|e| (e.name.clone(), e.clone()))
                .collect(),
            None => BTreeMap::new(),
        };
        let mut grouped: BTreeMap<&[u8], GroupedOps<'_>> = BTreeMap::new();
        for &(path, payload) in ops {
            let slot = grouped.entry(path[0].as_slice()).or_default();
            if path.len() == 1 {
                match payload {
                    Some(p) => slot.1 = Some(p),
                    None => slot.0 = true,
                }
            } else {
                slot.2.push((&path[1..], payload));
            }
        }
        for (name, (has_leaf_remove, leaf_upsert, child_ops)) in grouped {
            if has_leaf_remove {
                entries.remove(name);
            }
            if !child_ops.is_empty() {
                let has_insert = child_ops.iter().any(|(_, p)| p.is_some());
                let child_base = match entries.get(name) {
                    Some(e) if e.kind == TreeEntryKind::Dir => Some(Digest::from_raw_sha256(e.id)),
                    Some(_) if has_insert => {
                        return Err(E::from(CasError::BadFormat(
                            "cannot descend into non-directory entry without removing it",
                        )));
                    }
                    _ => None,
                };
                if child_base.is_some() || has_insert {
                    match Self::mutate_subtree_with_io(
                        child_base.as_ref(),
                        &child_ops,
                        read_tree,
                        put_tree,
                    )? {
                        Some(new_child) => {
                            entries.insert(name.to_vec(), TreeEntry::dir(name, &new_child));
                        }
                        None => {
                            entries.remove(name);
                        }
                    }
                }
            }
            if let Some((kind, id, size)) = leaf_upsert {
                entries.insert(
                    name.to_vec(),
                    TreeEntry {
                        kind,
                        name: name.to_vec(),
                        id,
                        size,
                    },
                );
            }
        }
        if entries.is_empty() {
            return Ok(None);
        }
        Ok(Some(put_tree(&Tree {
            entries: entries.into_values().collect(),
        })?))
    }
}
