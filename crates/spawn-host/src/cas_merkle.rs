//! `CasMerkleStore` — fail-closed workspace tracked-set scanner, cached Merkle updates,
//! 4-step atomic durability publishing (`sync_store` -> `RefLedger` -> `refs.journal`),
//! Layer 0 materialization without `0444` CAS hard-links, journal reconciliation, and GC.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::{self, BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use spawn_cas::{
    CasError, CommitActor, CommitIntent, CommitObject, CommitV2, Digest, ExtraGcRoots,
    GIT_POINTER_THRESHOLD, GcFenceBinding, GitOid, GitOidCache, GitOidMemo, JournalEntry,
    MAX_TREE_DEPTH, NS_BLOB, OnDamage, PersistentGcReport, Snapshot, Store, Tree, TreeEntry,
    TreeEntryKind, TreeMutation, WriteBarrier, empty_tree_digest, git_commit_oid_of_tree_oid,
    is_valid_entry_name, project_blob_oid, project_tree_oid_with_io, sha256_reader,
};

use crate::canonical_root;
use crate::git_border::{GitBorderAdapter, git_status_err};
use crate::tree_path::TreePath;
use crate::workspace_rules::{ENGINE_RUNTIME_FILES, LARGE_FILE_TRAILER};

/// One changed leaf: `(path, old entry, new entry)` (`None` on the deleted/added side).
pub type DiffTreeEntry = (TreePath, Option<TreeEntry>, Option<TreeEntry>);

/// Root-level build directories excluded from D6 workspace checkpoints
/// unless tracked in both `base_tree` and `main_tree`.
pub const BUILD_OUTPUT: [&str; 2] = ["target", ".spawn"];

/// Exclusive OS-level `flock` guard serializing PostgreSQL `RefLedger` ref writes
/// alongside `<cas_root>/refs.journal` appends and reconciliation across threads and processes.
pub struct RefsJournalLock {
    _inner: spawn_cas::RefsJournalLock,
}

/// Errors returned by [`CasMerkleStore`] and [`crate::GitBorderAdapter`].
#[derive(Debug)]
pub enum D6StoreError {
    /// Content-addressed store failure.
    Cas(CasError),
    /// Filesystem or OS I/O failure.
    Io(io::Error),
    /// Persistent metadata ledger failure (PostgreSQL or in-memory ledger).
    Ledger(String),
    /// Invalid input, symlinked control file, malformed ignore syntax, or disallowed path.
    InvalidInput(String),
    /// Fail-closed detection of an untracked ignored/sensitive file inside a tree snapshot.
    IgnoredLeak {
        /// Repository-relative path that triggered the guard.
        path: String,
        /// Rule source/pattern that matched.
        rule: String,
    },
    /// Border OID projection disagreed with native Git OID computation.
    OidMismatch {
        /// Object kind (`tree`, `commit`, `ref`).
        what: &'static str,
        /// Expected deterministic 40-hex OID.
        expected: String,
        /// Actual OID returned by Git.
        actual: String,
    },
    /// External Git boundary adapter command failed.
    GitBorder {
        /// Command summary.
        command: String,
        /// Captured stderr or diagnostic.
        detail: String,
    },
    /// An object of a recorded snapshot's content is absent from this CAS.
    MissingSnapshotObject {
        /// Project whose import or use needs the object.
        project: String,
        /// Git ref or revision that names (or reaches) the commit.
        reference: String,
        /// Deterministic 40-hex Git commit OID.
        git_oid: String,
        /// Recorded `sha256:<64 hex>` snapshot digest.
        snapshot: String,
        /// The absent object digest.
        missing: String,
    },
}

impl fmt::Display for D6StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cas(err) => write!(f, "CAS error: {err}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Ledger(msg) => write!(f, "ledger error: {msg}"),
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::IgnoredLeak { path, rule } => {
                write!(f, "ignored untracked file {path:?} matched {rule:?}")
            }
            Self::OidMismatch {
                what,
                expected,
                actual,
            } => write!(
                f,
                "Git OID mismatch for {what}: expected {expected}, got {actual}"
            ),
            Self::GitBorder { command, detail } => {
                write!(f, "git border {command} failed: {detail}")
            }
            Self::MissingSnapshotObject {
                project,
                reference,
                git_oid,
                snapshot,
                missing,
            } => {
                let what = if missing == snapshot {
                    "has no CAS object".to_string()
                } else {
                    format!("lacks CAS object {missing} of its content")
                };
                write!(
                    f,
                    "{project}'s snapshot {snapshot} (Git commit {git_oid}, reached by \
                     {reference}) {what}; the original object must be recovered before that \
                     history can be used"
                )
            }
        }
    }
}

impl Error for D6StoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Cas(err) => Some(err),
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<CasError> for D6StoreError {
    fn from(err: CasError) -> Self {
        Self::Cas(err)
    }
}

impl From<io::Error> for D6StoreError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// Classification of a ref recorded in [`RefLedger`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum D6RefKind {
    /// Protected project main branch (advances strictly via landing gate / bootstrap).
    Main,
    /// Task or feature branch.
    Branch,
    /// Volatile background WIP flush ref.
    Wip,
    /// Immutable tag ref.
    Tag,
}

impl D6RefKind {
    /// Wire/database lowercase representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Branch => "branch",
            Self::Wip => "wip",
            Self::Tag => "tag",
        }
    }
}

/// Recorded snapshot metadata stored in [`RefLedger`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerSnapshot {
    /// Canonical `sha256:<64 hex>` snapshot digest.
    pub id: Digest,
    /// Deterministic 40-hex projected Git commit OID.
    pub git_oid: GitOid,
    /// Canonical `spawn-tree-v1` root digest.
    pub tree: Digest,
    /// Parent snapshot digests in Git first-parent order.
    pub parents: Vec<Digest>,
    /// Project whose import recorded this content.
    pub project: String,
    /// Creation timestamp in Unix epoch milliseconds.
    pub created_at_ms: i64,
}

/// One snapshot row for [`RefLedger::record_snapshots`].
pub type SnapshotRecord = LedgerSnapshot;

/// Recorded ref row in [`RefLedger`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerRef {
    /// Project name.
    pub project: String,
    /// Ref name (`main`, `feat/x`, `tags/v1`, `wip/...`).
    pub name: String,
    /// Classification.
    pub kind: D6RefKind,
    /// Target `spawn-snapshot-v1` digest.
    pub snapshot: Digest,
    /// Update timestamp in Unix epoch milliseconds.
    pub updated_at_ms: i64,
}

fn bfs_ledger_graph<F>(
    roots: &[Digest],
    stop_at: Option<&Digest>,
    mut fetch: F,
    mut collect_rows: Option<&mut HashMap<Digest, LedgerSnapshot>>,
) -> Result<(bool, HashSet<Digest>), D6StoreError>
where
    F: FnMut(&Digest) -> Result<Option<LedgerSnapshot>, D6StoreError>,
{
    let mut seen = HashSet::new();
    let mut queue = VecDeque::new();
    for root in roots {
        if stop_at == Some(root) {
            return Ok((true, seen));
        }
        if seen.insert(root.clone()) {
            queue.push_back(root.clone());
        }
    }
    while let Some(id) = queue.pop_front() {
        if stop_at == Some(&id) {
            return Ok((true, seen));
        }
        if let Some(row) = fetch(&id)? {
            for parent in &row.parents {
                if seen.insert(parent.clone()) {
                    queue.push_back(parent.clone());
                }
            }
            if let Some(map) = collect_rows.as_deref_mut() {
                map.insert(id, row);
            }
        }
    }
    Ok((false, seen))
}

/// Hexagonal transactional ref & snapshot ledger abstraction.
pub trait RefLedger {
    /// Idempotently record a snapshot row and return the canonical snapshot id.
    fn record_snapshot(
        &self,
        id: &Digest,
        git_oid: &GitOid,
        tree: &Digest,
        parents: &[Digest],
        project: &str,
        created_at_ms: i64,
    ) -> Result<Digest, D6StoreError>;

    /// Idempotently record `rows`, returning the canonical id of each row in input order.
    fn record_snapshots(&self, rows: &[SnapshotRecord]) -> Result<Vec<Digest>, D6StoreError> {
        let in_batch: HashSet<&Digest> = rows.iter().map(|r| &r.id).collect();
        let mut seen: HashSet<&Digest> = HashSet::with_capacity(rows.len());
        for row in rows {
            if let Some(parent) = row
                .parents
                .iter()
                .find(|&p| *p == row.id || (in_batch.contains(p) && !seen.contains(p)))
            {
                return Err(D6StoreError::InvalidInput(format!(
                    "snapshot {} (git_oid {}) names parent {parent}, which is itself or a later \
                     row of the batch: record parents before their children",
                    row.id, row.git_oid
                )));
            }
            seen.insert(&row.id);
        }
        let mut remapped: HashMap<&Digest, Digest> = HashMap::new();
        let mut ids = Vec::with_capacity(rows.len());
        for row in rows {
            if let Some((parent, canonical)) = row
                .parents
                .iter()
                .find_map(|p| remapped.get(p).map(|c| (p, c)))
            {
                return Err(remapped_parent_error(row, parent, canonical));
            }
            let id = self.record_snapshot(
                &row.id,
                &row.git_oid,
                &row.tree,
                &row.parents,
                &row.project,
                row.created_at_ms,
            )?;
            if id != row.id {
                remapped.insert(&row.id, id.clone());
            }
            ids.push(id);
        }
        Ok(ids)
    }

    /// Look up snapshot metadata by its canonical `sha256:` digest.
    fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError>;

    /// Look up snapshot metadata by its projected 40-hex Git OID.
    fn get_snapshot_by_oid(&self, git_oid: &GitOid)
    -> Result<Option<LedgerSnapshot>, D6StoreError>;

    /// Atomically compare-and-swap a non-main ref (`branch`, `wip`, `tag`), returning log `seq`.
    fn cas_ref(
        &self,
        project: &str,
        name: &str,
        kind: D6RefKind,
        expected: Option<&Digest>,
        new_snapshot: &Digest,
        reason: &str,
    ) -> Result<u64, D6StoreError>;

    /// Atomically advance or bootstrap a `kind = 'main'` ref, returning log `seq`.
    fn land_main_ref(
        &self,
        project: &str,
        name: &str,
        expected_base: Option<&Digest>,
        new_snapshot: &Digest,
        task_id: Option<i64>,
        reason: &str,
    ) -> Result<u64, D6StoreError>;

    /// List live refs, optionally scoped to `project`.
    fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError>;

    /// List every project with a live ref or a recorded snapshot.
    fn list_projects(&self) -> Result<Vec<String>, D6StoreError> {
        let projects: BTreeSet<String> = self
            .list_refs(None)?
            .into_iter()
            .map(|r| r.project)
            .collect();
        Ok(projects.into_iter().collect())
    }

    /// Extra content roots pinned by ledger-specific durable records.
    fn list_extra_gc_roots(&self) -> Result<Vec<Digest>, D6StoreError> {
        Ok(Vec::new())
    }

    /// Typed extra GC roots classified as snapshots / trees / blobs.
    fn list_extra_gc_roots_typed(&self) -> Result<ExtraGcRoots, D6StoreError> {
        Ok(ExtraGcRoots::default())
    }

    /// Retire all live refs for `project` when rolling back from D6 back to Git.
    fn retire_project_refs(&self, _project: &str, _reason: &str) -> Result<usize, D6StoreError> {
        Ok(0)
    }

    /// Snapshots among `git_oids` already recorded, keyed by Git OID.
    fn recorded_snapshots(
        &self,
        git_oids: &[GitOid],
    ) -> Result<HashMap<GitOid, LedgerSnapshot>, D6StoreError> {
        let mut recorded = HashMap::with_capacity(git_oids.len());
        for oid in git_oids {
            if let Some(row) = self.get_snapshot_by_oid(oid)? {
                recorded.insert(*oid, row);
            }
        }
        Ok(recorded)
    }

    /// Fetch the snapshot rows for `ids` in one logical batch.
    fn snapshots_by_ids(
        &self,
        ids: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        let mut rows = HashMap::with_capacity(ids.len());
        for id in ids {
            if !rows.contains_key(id)
                && let Some(row) = self.get_snapshot(id)?
            {
                rows.insert(id.clone(), row);
            }
        }
        Ok(rows)
    }

    /// Whether `target` is a root or reachable from any root by following snapshot parents.
    fn snapshot_reaches(&self, roots: &[Digest], target: &Digest) -> Result<bool, D6StoreError> {
        Ok(bfs_ledger_graph(roots, Some(target), |id| self.get_snapshot(id), None)?.0)
    }

    /// Every digest in the transitive parent closure of `roots`.
    fn reachable_snapshots(&self, roots: &[Digest]) -> Result<HashSet<Digest>, D6StoreError> {
        Ok(bfs_ledger_graph(roots, None, |id| self.get_snapshot(id), None)?.1)
    }

    /// Snapshot rows present in the ledger for the transitive parent closure of `roots`.
    fn reachable_snapshot_rows(
        &self,
        roots: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        let mut rows = HashMap::new();
        bfs_ledger_graph(roots, None, |id| self.get_snapshot(id), Some(&mut rows))?;
        Ok(rows)
    }
}

macro_rules! delegate_ref_ledger {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl<T: RefLedger + ?Sized> RefLedger for $ty {
                fn record_snapshot(&self, id: &Digest, git_oid: &GitOid, tree: &Digest, parents: &[Digest], project: &str, created_at_ms: i64) -> Result<Digest, D6StoreError> {
                    (**self).record_snapshot(id, git_oid, tree, parents, project, created_at_ms)
                }
                fn record_snapshots(&self, rows: &[SnapshotRecord]) -> Result<Vec<Digest>, D6StoreError> { (**self).record_snapshots(rows) }
                fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> { (**self).get_snapshot(id) }
                fn get_snapshot_by_oid(&self, git_oid: &GitOid) -> Result<Option<LedgerSnapshot>, D6StoreError> { (**self).get_snapshot_by_oid(git_oid) }
                fn recorded_snapshots(&self, git_oids: &[GitOid]) -> Result<HashMap<GitOid, LedgerSnapshot>, D6StoreError> { (**self).recorded_snapshots(git_oids) }
                fn snapshots_by_ids(&self, ids: &[Digest]) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> { (**self).snapshots_by_ids(ids) }
                fn snapshot_reaches(&self, roots: &[Digest], target: &Digest) -> Result<bool, D6StoreError> { (**self).snapshot_reaches(roots, target) }
                fn reachable_snapshots(&self, roots: &[Digest]) -> Result<HashSet<Digest>, D6StoreError> { (**self).reachable_snapshots(roots) }
                fn reachable_snapshot_rows(&self, roots: &[Digest]) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> { (**self).reachable_snapshot_rows(roots) }
                fn cas_ref(&self, project: &str, name: &str, kind: D6RefKind, expected: Option<&Digest>, new_snapshot: &Digest, reason: &str) -> Result<u64, D6StoreError> {
                    (**self).cas_ref(project, name, kind, expected, new_snapshot, reason)
                }
                fn land_main_ref(&self, project: &str, name: &str, expected_base: Option<&Digest>, new_snapshot: &Digest, task_id: Option<i64>, reason: &str) -> Result<u64, D6StoreError> {
                    (**self).land_main_ref(project, name, expected_base, new_snapshot, task_id, reason)
                }
                fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> { (**self).list_refs(project) }
                fn list_projects(&self) -> Result<Vec<String>, D6StoreError> { (**self).list_projects() }
                fn list_extra_gc_roots(&self) -> Result<Vec<Digest>, D6StoreError> { (**self).list_extra_gc_roots() }
                fn list_extra_gc_roots_typed(&self) -> Result<ExtraGcRoots, D6StoreError> { (**self).list_extra_gc_roots_typed() }
                fn retire_project_refs(&self, project: &str, reason: &str) -> Result<usize, D6StoreError> { (**self).retire_project_refs(project, reason) }
            }
        )+
    };
}

delegate_ref_ledger!(Arc<T>, &T);

fn bad_input(msg: impl Into<String>) -> D6StoreError {
    D6StoreError::InvalidInput(msg.into())
}

fn ledger_err(msg: impl Into<String>) -> D6StoreError {
    D6StoreError::Ledger(msg.into())
}

fn remapped_parent_error(
    row: &SnapshotRecord,
    parent: &Digest,
    canonical: &Digest,
) -> D6StoreError {
    ledger_err(format!(
        "snapshot {} (git_oid {}) names parent {parent}, which the ledger records as {canonical}",
        row.id, row.git_oid
    ))
}

fn refuse_remapped_parents(rows: &[SnapshotRecord], ids: &[Digest]) -> Result<(), D6StoreError> {
    let remapped: HashMap<&Digest, &Digest> = rows
        .iter()
        .zip(ids)
        .filter(|(row, id)| row.id != **id)
        .map(|(row, id)| (&row.id, id))
        .collect();
    if remapped.is_empty() {
        return Ok(());
    }
    for row in rows {
        if let Some((parent, canonical)) = row
            .parents
            .iter()
            .find_map(|p| remapped.get(p).map(|c| (p, *c)))
        {
            return Err(remapped_parent_error(row, parent, canonical));
        }
    }
    Ok(())
}

#[derive(Default)]
struct InMemoryState {
    snapshots: HashMap<Digest, LedgerSnapshot>,
    by_oid: HashMap<GitOid, Digest>,
    refs: BTreeMap<(String, String), LedgerRef>,
    next_seq: u64,
}

impl InMemoryState {
    fn snapshot<'a>(&'a self, staged: &'a Self, id: &Digest) -> Option<&'a LedgerSnapshot> {
        staged.snapshots.get(id).or_else(|| self.snapshots.get(id))
    }

    fn recorded_id(
        &self,
        staged: &Self,
        row: &SnapshotRecord,
    ) -> Result<Option<Digest>, D6StoreError> {
        if let Some(existing) = self.snapshot(staged, &row.id) {
            if existing.git_oid == row.git_oid
                && existing.tree == row.tree
                && existing.parents == row.parents
            {
                return Ok(Some(existing.id.clone()));
            }
            return Err(ledger_err(format!(
                "snapshot {} already recorded with different metadata",
                row.id
            )));
        }
        let Some(other) = staged
            .by_oid
            .get(&row.git_oid)
            .or_else(|| self.by_oid.get(&row.git_oid))
        else {
            return Ok(None);
        };
        match self.snapshot(staged, other) {
            Some(existing) if existing.tree == row.tree && existing.parents == row.parents => {
                Ok(Some(existing.id.clone()))
            }
            _ => Err(ledger_err(format!(
                "git_oid {} already mapped to snapshot {other}",
                row.git_oid
            ))),
        }
    }

    fn require_ref_write(
        &self,
        project: &str,
        name: &str,
        new_snapshot: &Digest,
    ) -> Result<(String, String), D6StoreError> {
        if project.trim().is_empty() || name.trim().is_empty() {
            return Err(ledger_err("project and name must be non-empty"));
        }
        if !self.snapshots.contains_key(new_snapshot) {
            return Err(ledger_err(format!(
                "snapshot {new_snapshot} does not exist"
            )));
        }
        Ok((project.to_string(), name.to_string()))
    }

    fn insert_ref(&mut self, project: &str, name: &str, kind: D6RefKind, snap: &Digest) -> u64 {
        self.next_seq += 1;
        let seq = self.next_seq;
        self.refs.insert(
            (project.to_string(), name.to_string()),
            LedgerRef {
                project: project.to_string(),
                name: name.to_string(),
                kind,
                snapshot: snap.clone(),
                updated_at_ms: i64::try_from(seq).unwrap_or(i64::MAX),
            },
        );
        seq
    }
}

/// Pure in-memory [`RefLedger`] mirroring SQL CAS/idempotency/main-protection semantics.
#[derive(Default)]
pub struct InMemoryRefLedger {
    state: Mutex<InMemoryState>,
}

impl InMemoryRefLedger {
    /// Construct an empty in-memory ref ledger.
    pub fn new() -> Self {
        Self::default()
    }
}

impl RefLedger for InMemoryRefLedger {
    fn record_snapshot(
        &self,
        id: &Digest,
        git_oid: &GitOid,
        tree: &Digest,
        parents: &[Digest],
        project: &str,
        created_at_ms: i64,
    ) -> Result<Digest, D6StoreError> {
        let row = SnapshotRecord {
            id: id.clone(),
            git_oid: *git_oid,
            tree: tree.clone(),
            parents: parents.to_vec(),
            project: project.to_string(),
            created_at_ms,
        };
        self.record_snapshots(std::slice::from_ref(&row))?
            .pop()
            .ok_or_else(|| ledger_err(format!("no id recorded for snapshot {id}")))
    }

    fn record_snapshots(&self, rows: &[SnapshotRecord]) -> Result<Vec<Digest>, D6StoreError> {
        if rows.iter().any(|r| r.project.trim().is_empty()) {
            return Err(ledger_err("project must be non-empty"));
        }
        let mut guard = lock_unpoison(&self.state);
        let mut staged = InMemoryState::default();
        let mut ids = Vec::with_capacity(rows.len());
        for row in rows {
            let id = if let Some(id) = guard.recorded_id(&staged, row)? {
                id
            } else {
                staged.by_oid.insert(row.git_oid, row.id.clone());
                staged.snapshots.insert(row.id.clone(), row.clone());
                row.id.clone()
            };
            ids.push(id);
        }
        refuse_remapped_parents(rows, &ids)?;
        guard.by_oid.extend(staged.by_oid);
        guard.snapshots.extend(staged.snapshots);
        Ok(ids)
    }

    fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        Ok(lock_unpoison(&self.state).snapshots.get(id).cloned())
    }

    fn get_snapshot_by_oid(
        &self,
        git_oid: &GitOid,
    ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        let guard = lock_unpoison(&self.state);
        Ok(guard
            .by_oid
            .get(git_oid)
            .and_then(|id| guard.snapshots.get(id))
            .cloned())
    }

    fn snapshots_by_ids(
        &self,
        ids: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        let guard = lock_unpoison(&self.state);
        Ok(ids
            .iter()
            .filter_map(|id| guard.snapshots.get(id).map(|r| (id.clone(), r.clone())))
            .collect())
    }

    fn snapshot_reaches(&self, roots: &[Digest], target: &Digest) -> Result<bool, D6StoreError> {
        let guard = lock_unpoison(&self.state);
        Ok(bfs_ledger_graph(
            roots,
            Some(target),
            |id| Ok(guard.snapshots.get(id).cloned()),
            None,
        )?
        .0)
    }

    fn reachable_snapshots(&self, roots: &[Digest]) -> Result<HashSet<Digest>, D6StoreError> {
        let guard = lock_unpoison(&self.state);
        Ok(bfs_ledger_graph(roots, None, |id| Ok(guard.snapshots.get(id).cloned()), None)?.1)
    }

    fn reachable_snapshot_rows(
        &self,
        roots: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        let guard = lock_unpoison(&self.state);
        let mut rows = HashMap::new();
        bfs_ledger_graph(
            roots,
            None,
            |id| Ok(guard.snapshots.get(id).cloned()),
            Some(&mut rows),
        )?;
        Ok(rows)
    }

    fn cas_ref(
        &self,
        project: &str,
        name: &str,
        kind: D6RefKind,
        expected: Option<&Digest>,
        new_snapshot: &Digest,
        _reason: &str,
    ) -> Result<u64, D6StoreError> {
        if kind == D6RefKind::Main {
            return Err(ledger_err("main refs must advance via land_main_ref"));
        }
        let mut guard = lock_unpoison(&self.state);
        let key = guard.require_ref_write(project, name, new_snapshot)?;
        if let Some(existing) = guard.refs.get(&key) {
            if existing.kind == D6RefKind::Main {
                return Err(ledger_err("existing main ref cannot move via cas_ref"));
            }
            if existing.kind != kind {
                return Err(ledger_err(format!(
                    "ref kind mismatch: existing {:?}, requested {:?}",
                    existing.kind, kind
                )));
            }
            if expected != Some(&existing.snapshot) {
                return Err(ledger_err(format!(
                    "ref CAS mismatch on ({project}, {name})"
                )));
            }
        } else if expected.is_some() {
            return Err(ledger_err(format!(
                "ref ({project}, {name}) does not exist"
            )));
        }
        Ok(guard.insert_ref(project, name, kind, new_snapshot))
    }

    fn land_main_ref(
        &self,
        project: &str,
        name: &str,
        expected_base: Option<&Digest>,
        new_snapshot: &Digest,
        task_id: Option<i64>,
        _reason: &str,
    ) -> Result<u64, D6StoreError> {
        let mut guard = lock_unpoison(&self.state);
        let key = guard.require_ref_write(project, name, new_snapshot)?;
        match expected_base {
            None => {
                if task_id.is_some() {
                    return Err(ledger_err("bootstrapping main ref requires task_id = None"));
                }
                if guard.refs.contains_key(&key) {
                    return Err(ledger_err(format!(
                        "main ref ({project}, {name}) already exists"
                    )));
                }
            }
            Some(base) => {
                if task_id.is_none() {
                    return Err(ledger_err("advancing main ref requires accepted task_id"));
                }
                if !guard.snapshots.contains_key(base) {
                    return Err(ledger_err(format!(
                        "expected base snapshot {base} does not exist"
                    )));
                }
                let existing = guard.refs.get(&key).ok_or_else(|| {
                    ledger_err(format!("main ref ({project}, {name}) does not exist"))
                })?;
                if existing.kind != D6RefKind::Main {
                    return Err(ledger_err("ref kind is not main"));
                }
                if &existing.snapshot != base {
                    return Err(ledger_err(format!(
                        "main ref CAS mismatch on ({project}, {name})"
                    )));
                }
            }
        }
        Ok(guard.insert_ref(project, name, D6RefKind::Main, new_snapshot))
    }

    fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
        Ok(lock_unpoison(&self.state)
            .refs
            .values()
            .filter(|r| project.is_none_or(|p| r.project == p))
            .cloned()
            .collect())
    }

    fn list_projects(&self) -> Result<Vec<String>, D6StoreError> {
        let guard = lock_unpoison(&self.state);
        let projects: BTreeSet<String> = guard
            .refs
            .values()
            .map(|r| r.project.clone())
            .chain(guard.snapshots.values().map(|s| s.project.clone()))
            .collect();
        Ok(projects.into_iter().collect())
    }

    fn retire_project_refs(&self, project: &str, _reason: &str) -> Result<usize, D6StoreError> {
        if project.trim().is_empty() {
            return Err(ledger_err("project must be non-empty"));
        }
        let mut guard = lock_unpoison(&self.state);
        let before = guard.refs.len();
        guard.refs.retain(|(p, _), _| p != project);
        let retired = before - guard.refs.len();
        guard.next_seq += u64::try_from(retired).unwrap_or(0);
        Ok(retired)
    }
}

/// Request parameters for [`CasMerkleStore::publish_snapshot`].
#[derive(Debug, Clone)]
pub struct PublishRequest<'a> {
    /// Target project identifier.
    pub project: &'a str,
    /// Target ref name (e.g. `main`, `feat/x`, `wip/feat/x`, `tags/v1`).
    pub ref_name: &'a str,
    /// Ref classification.
    pub kind: D6RefKind,
    /// Expected prior snapshot on this ref (`None` when creating or bootstrapping).
    pub expected_ref: Option<&'a Digest>,
    /// Canonical `spawn-tree-v1` root digest.
    pub tree: &'a Digest,
    /// Parent snapshot digests in Git first-parent order.
    pub parents: &'a [Digest],
    /// Verbatim raw Git commit body.
    pub commit_body: &'a [u8],
    /// Transition timestamp in Unix epoch milliseconds.
    pub created_at_ms: i64,
    /// Transition log reason stored in `spawn_ref_log`.
    pub reason: &'a str,
    /// Landing task ID required when advancing an existing `main` ref.
    pub landing_task_id: Option<i64>,
}

/// Strongly-typed request parameters for [`CasMerkleStore::publish_commit_v2`].
#[derive(Debug, Clone)]
pub struct PublishCommitV2Request<'a> {
    /// Target project identifier.
    pub project: &'a str,
    /// Target ref name (e.g. `main`, `feat/x`, `wip/feat/x`, `tags/v1`).
    pub ref_name: &'a str,
    /// Ref classification.
    pub kind: D6RefKind,
    /// Expected prior commit/snapshot on this ref.
    pub expected_ref: Option<&'a Digest>,
    /// Canonical `spawn-tree-v1` root digest.
    pub tree: &'a Digest,
    /// Parent commit digests in first-parent order.
    pub parents: &'a [Digest],
    /// Transition timestamp in Unix epoch milliseconds.
    pub created_at_ms: i64,
    /// Closed actor identity and optional agent execution provenance.
    pub actor: &'a CommitActor,
    /// Closed origin, optional task/transcript linkage, and commit message.
    pub intent: &'a CommitIntent,
    /// Optional edge Git compatibility body (`None` for native Spawn objects).
    pub git_compat_body: Option<&'a [u8]>,
    /// Transition log reason stored in `spawn_ref_log`.
    pub reason: &'a str,
    /// Landing task ID required when advancing an existing `main` ref.
    pub landing_task_id: Option<i64>,
}

/// Summary returned by [`CasMerkleStore::publish_snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedSnapshot {
    /// Canonical `spawn-snapshot-v1` SHA-256 digest.
    pub snapshot: Digest,
    /// Root `spawn-tree-v1` SHA-256 digest.
    pub tree: Digest,
    /// Deterministic 40-hex projected commit OID.
    pub git_oid: GitOid,
    /// Deterministic 40-hex projected root tree OID.
    pub tree_git_oid: GitOid,
    /// Monotonic `spawn_ref_log.seq` written to both PG and `refs.journal`.
    pub ref_seq: u64,
}

/// Workspace tracking & ignore policy enforcing fail-closed tracked set semantics.
#[derive(Debug, Clone, Default)]
pub struct TrackedSetPolicy<'a> {
    /// Base snapshot tree (paths tracked here survive `.gitignore` unless excluded).
    pub base_tree: Option<&'a Digest>,
    /// Mainline tree (required alongside `base_tree` to retain `ENGINE_RUNTIME_FILES` / `BUILD_OUTPUT`).
    pub main_tree: Option<&'a Digest>,
    /// Optional additional ignore files evaluated alongside `.git/info/exclude`.
    pub extra_exclude_files: Vec<PathBuf>,
}

/// Classification of a scanned file system entry in a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScannedKind {
    /// Regular non-executable file (`0644`).
    File,
    /// Regular executable file (`0755`).
    Executable,
    /// Symbolic link (`120000`).
    Symlink,
    /// Preserved submodule gitlink (`160000`) carried forward from `base_tree`.
    Gitlink {
        /// 20-byte (or 32-byte) commit OID.
        oid: Vec<u8>,
    },
}

/// One workspace entry admitted by [`CasMerkleStore::scan_workspace_tree`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedEntry {
    /// Tree-relative path.
    pub path: TreePath,
    /// Entry classification.
    pub kind: ScannedKind,
}

/// Summary returned by [`CasMerkleStore::materialize_tree`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaterializeReport {
    /// Regular and executable files streamed fresh from CAS objects.
    pub files_written: usize,
    /// Unchanged files hard-linked from an existing non-CAS layer directory.
    pub hardlinked_from_prev: usize,
    /// Symbolic links created.
    pub symlinks_written: usize,
    /// Non-root directories created.
    pub dirs_created: usize,
    /// Gitlink entries materialized as empty submodule mount directories.
    pub gitlinks_skipped: usize,
}

/// Format standard raw Git commit body bytes (`author` + `committer` + `\n\n` + message).
pub fn format_commit_body(author_line: &str, committer_line: &str, message: &str) -> Vec<u8> {
    format!("author {author_line}\ncommitter {committer_line}\n\n{message}").into_bytes()
}

fn sanitize_git_display_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>') {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() { "spawn" } else { trimmed }.to_string()
}

fn sanitize_git_email_local(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '+') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(['.', '_']);
    if trimmed.is_empty() { "actor" } else { trimmed }.to_string()
}

/// Deterministically synthesize edge Git commit body bytes from any [`CommitObject`].
pub fn project_commit_git_body(commit: &CommitObject) -> Vec<u8> {
    match commit {
        CommitObject::V1(snapshot) => snapshot.commit_body.clone(),
        CommitObject::V2(v2) => {
            if let Some(compat) = v2.git_compat_body.as_ref() {
                return compat.clone();
            }
            let secs = v2.at_ms.div_euclid(1_000).max(0);
            let name = sanitize_git_display_name(v2.actor.id());
            let email_local = sanitize_git_email_local(v2.actor.id());
            let ident = format!(
                "{name} <{}.{email_local}@spawn.local> {secs} +0000",
                v2.actor.kind_str()
            );
            format_commit_body(&ident, &ident, &v2.intent.message)
        }
    }
}

const CAS_FLATTEN_CACHE_CAP: usize = 32;
const CAS_TREE_CACHE_CAP: usize = 4096;
const CAS_OID_CACHE_CAP: usize = 8192;

pub(crate) fn lock_unpoison<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn bounded_insert<V>(map: &mut HashMap<Digest, V>, cap: usize, key: Digest, val: V) {
    if map.len() >= cap
        && !map.contains_key(&key)
        && let Some(evict) = map.keys().next().cloned()
    {
        map.remove(&evict);
    }
    map.insert(key, val);
}

struct MutexOidMemo<'a>(&'a Mutex<GitOidCache>);

impl GitOidMemo for MutexOidMemo<'_> {
    fn get_tree(&self, digest: &Digest) -> Option<GitOid> {
        lock_unpoison(self.0).trees.get(digest).copied()
    }
    fn get_blob(&self, digest: &Digest) -> Option<GitOid> {
        lock_unpoison(self.0).blobs.get(digest).copied()
    }
    fn put_tree(&mut self, digest: &Digest, oid: GitOid) {
        bounded_insert(
            &mut lock_unpoison(self.0).trees,
            CAS_OID_CACHE_CAP,
            digest.clone(),
            oid,
        );
    }
    fn put_blob(&mut self, digest: &Digest, oid: GitOid) {
        bounded_insert(
            &mut lock_unpoison(self.0).blobs,
            CAS_OID_CACHE_CAP,
            digest.clone(),
            oid,
        );
    }
}

type FlatTreeMap = Arc<BTreeMap<Vec<u8>, TreeEntry>>;
type FlattenCacheEntry = (Digest, FlatTreeMap);

/// In-memory Merkle tree cache + `CasMerkleStore` facade over [`spawn_cas::Store`].
pub struct CasMerkleStore {
    cas: Store,
    oid_cache: Mutex<GitOidCache>,
    tree_cache: Mutex<HashMap<Digest, Arc<Tree>>>,
    flatten_cache: Mutex<VecDeque<FlattenCacheEntry>>,
}

struct RefAdvanceMeta<'a> {
    project: &'a str,
    ref_name: &'a str,
    kind: D6RefKind,
    expected_ref: Option<&'a Digest>,
    tree: &'a Digest,
    parents: &'a [Digest],
    created_at_ms: i64,
    reason: &'a str,
    landing_task_id: Option<i64>,
}

/// Trees and blobs already verified during a sequence of content checks.
#[derive(Debug, Default)]
pub struct VerifiedCasObjects {
    trees: HashSet<Digest>,
    blobs: HashSet<Digest>,
}

fn is_recoverable_damage(error: &CasError) -> bool {
    error.is_not_found()
        || error.is_mismatch()
        || matches!(
            error,
            CasError::CorruptIndex { .. } | CasError::BadFormat(_) | CasError::TooLarge { .. }
        )
}

impl CasMerkleStore {
    /// Open or initialize a `CasMerkleStore` at `cas_root`.
    pub fn open(cas_root: impl Into<PathBuf>) -> Result<Self, D6StoreError> {
        Ok(Self::from_store(Store::open(cas_root)?))
    }

    /// Wrap an existing [`spawn_cas::Store`].
    pub fn from_store(cas: Store) -> Self {
        Self {
            cas,
            oid_cache: Mutex::new(GitOidCache::new()),
            tree_cache: Mutex::new(HashMap::new()),
            flatten_cache: Mutex::new(VecDeque::new()),
        }
    }

    /// Borrow the underlying content-addressed store.
    pub const fn cas(&self) -> &Store {
        &self.cas
    }

    /// Path to the unified outer refs-journal lock at `<cas_root>/refs.journal.lock`.
    pub fn refs_journal_lock_path(&self) -> PathBuf {
        self.cas.refs_journal_lock_path()
    }

    /// Acquire an exclusive OS-level `flock` covering CAS chunk-index install, PG ref writes,
    /// and `refs.journal` appends/reconciliation.
    pub fn lock_refs_journal(&self) -> Result<RefsJournalLock, D6StoreError> {
        Ok(RefsJournalLock {
            _inner: self.cas.lock_refs_journal()?,
        })
    }

    /// Store a byte slice into `NS_BLOB`, transparently FastCDC-chunking payloads `> 4 MiB`.
    pub fn put_bytes_blob(&self, bytes: &[u8]) -> Result<(Digest, u64), D6StoreError> {
        if bytes.len() <= spawn_cas::CHUNK_MAX {
            return self.put_small_hashed_bytes(&spawn_cas::HashedBytes::sha256(bytes));
        }
        let mut cursor = bytes;
        let stored = self.cas.put_blob(NS_BLOB, &mut cursor)?;
        Ok((stored.digest, stored.size))
    }

    pub(crate) fn put_small_hashed_bytes(
        &self,
        hashed: &spawn_cas::HashedBytes<'_>,
    ) -> Result<(Digest, u64), D6StoreError> {
        Ok(self.cas.put_small_hashed_bytes(NS_BLOB, hashed)?)
    }

    pub(crate) fn put_small_hashed_bytes_deferred(
        &self,
        hashed: &spawn_cas::HashedBytes<'_>,
    ) -> Result<(Digest, u64), D6StoreError> {
        Ok(self.cas.put_small_hashed_bytes_with_barrier(
            NS_BLOB,
            hashed,
            WriteBarrier::DeferredToSyncStore,
        )?)
    }

    pub(crate) fn put_file_blob(&self, path: &Path) -> Result<(Digest, u64), D6StoreError> {
        let mut reader = BufReader::new(open_regular_nofollow(path)?);
        let stored = self.cas.put_blob(NS_BLOB, &mut reader)?;
        Ok((stored.digest, stored.size))
    }

    /// Return the first missing or damaged object of a snapshot's content closure, if any.
    pub fn missing_object(
        &self,
        snapshot: &Digest,
        tree: &Digest,
        complete: &mut VerifiedCasObjects,
    ) -> Result<Option<Digest>, D6StoreError> {
        match self.cas.get_commit_object(snapshot) {
            Ok(_) => self.missing_in_tree(tree, complete, 0),
            Err(e) if is_recoverable_damage(&e) => Ok(Some(snapshot.clone())),
            Err(e) => Err(e.into()),
        }
    }

    fn missing_in_tree(
        &self,
        tree: &Digest,
        complete: &mut VerifiedCasObjects,
        depth: usize,
    ) -> Result<Option<Digest>, D6StoreError> {
        if depth > MAX_TREE_DEPTH {
            return Err(D6StoreError::InvalidInput(format!(
                "tree depth exceeds maximum {MAX_TREE_DEPTH}"
            )));
        }
        if complete.trees.contains(tree) || *tree == empty_tree_digest() {
            return Ok(None);
        }
        let node = match self
            .cas
            .open_object(tree)
            .and_then(|_| self.cas.read_tree(tree))
        {
            Ok(node) => node,
            Err(e) if is_recoverable_damage(&e) => return Ok(Some(tree.clone())),
            Err(e) => return Err(e.into()),
        };
        for entry in &node.entries {
            let Some(digest) = entry.digest() else {
                continue;
            };
            let missing = if entry.kind == TreeEntryKind::Dir {
                self.missing_in_tree(&digest, complete, depth + 1)?
            } else {
                self.missing_blob(&digest, complete)?
            };
            if missing.is_some() {
                return Ok(missing);
            }
        }
        complete.trees.insert(tree.clone());
        Ok(None)
    }

    fn missing_blob(
        &self,
        blob: &Digest,
        complete: &mut VerifiedCasObjects,
    ) -> Result<Option<Digest>, D6StoreError> {
        if complete.blobs.contains(blob) {
            return Ok(None);
        }
        match self.cas.open_object(blob) {
            Ok(_) => {}
            Err(e) if e.is_not_found() => {
                let index = match self.cas.read_chunk_index(blob) {
                    Ok(idx) => idx,
                    Err(err) if is_recoverable_damage(&err) => return Ok(Some(blob.clone())),
                    Err(err) => return Err(err.into()),
                };
                let declared_sum = index
                    .chunks
                    .iter()
                    .try_fold(0_u64, |sum, c| sum.checked_add(u64::from(c.len)));
                if index.file_size > spawn_cas::MAX_VERIFIED_CHUNKED_FILE_BYTES
                    || declared_sum != Some(index.file_size)
                {
                    return Ok(Some(blob.clone()));
                }
            }
            Err(e) if e.is_mismatch() => return Ok(Some(blob.clone())),
            Err(e) => return Err(e.into()),
        }
        match self.cas.stream_blob(blob, &mut io::sink()) {
            Ok(_) => {
                complete.blobs.insert(blob.clone());
                Ok(None)
            }
            Err(e) if is_recoverable_damage(&e) => Ok(Some(blob.clone())),
            Err(e) => Err(e.into()),
        }
    }

    /// Read and decode a canonical `spawn-tree-v1` object through the immutable in-memory cache.
    pub fn read_tree_cached(&self, digest: &Digest) -> Result<Tree, D6StoreError> {
        self.read_tree_cached_with(digest, OnDamage::Remove)
    }

    /// [`read_tree_cached`](Self::read_tree_cached) with caller-selected damage handling.
    pub fn read_tree_cached_with(
        &self,
        digest: &Digest,
        on_damage: OnDamage,
    ) -> Result<Tree, D6StoreError> {
        self.read_tree_arc_with(digest, on_damage)
            .map(|arc| (*arc).clone())
    }

    pub(crate) fn read_tree_arc(&self, digest: &Digest) -> Result<Arc<Tree>, D6StoreError> {
        self.read_tree_arc_with(digest, OnDamage::Remove)
    }

    pub(crate) fn read_tree_arc_with(
        &self,
        digest: &Digest,
        on_damage: OnDamage,
    ) -> Result<Arc<Tree>, D6StoreError> {
        if let Some(cached) = lock_unpoison(&self.tree_cache).get(digest).cloned() {
            return Ok(cached);
        }
        let tree = if *digest == empty_tree_digest() && !self.cas.has(digest) {
            Tree::default()
        } else {
            self.cas.read_tree_with(digest, on_damage)?
        };
        let arc = Arc::new(tree);
        bounded_insert(
            &mut lock_unpoison(&self.tree_cache),
            CAS_TREE_CACHE_CAP,
            digest.clone(),
            Arc::clone(&arc),
        );
        Ok(arc)
    }

    /// Put a canonical `spawn-tree-v1` node into `NS_TREE` and populate the tree cache.
    pub fn put_tree_cached(&self, tree: &Tree) -> Result<Digest, D6StoreError> {
        self.put_tree_cached_with_barrier(tree, WriteBarrier::Immediate)
    }

    fn put_tree_cached_with_barrier(
        &self,
        tree: &Tree,
        barrier: WriteBarrier,
    ) -> Result<Digest, D6StoreError> {
        let digest = self.cas.put_tree_with_barrier(tree, barrier)?;
        bounded_insert(
            &mut lock_unpoison(&self.tree_cache),
            CAS_TREE_CACHE_CAP,
            digest.clone(),
            Arc::new(tree.clone()),
        );
        Ok(digest)
    }

    pub(crate) fn cache_blob_git_oid(&self, blob: &Digest, oid: GitOid) {
        MutexOidMemo(&self.oid_cache).put_blob(blob, oid);
    }

    /// Project a tree digest to its deterministic 40-hex Git tree OID.
    pub fn project_tree_oid(&self, tree: &Digest) -> Result<GitOid, D6StoreError> {
        let mut memo = MutexOidMemo(&self.oid_cache);
        let mut read_tree = |d: &Digest| self.read_tree_arc(d);
        let mut compute_blob = |d: &Digest, sz: u64| Ok(project_blob_oid(&self.cas, d, sz)?);
        project_tree_oid_with_io(tree, &mut memo, &mut read_tree, &mut compute_blob)
    }

    /// Project a snapshot and parent digests to its deterministic 40-hex Git commit OID.
    pub fn project_snapshot_oid(
        &self,
        snapshot: &Snapshot,
        parent_oids: &[GitOid],
    ) -> Result<GitOid, D6StoreError> {
        Ok(git_commit_oid_of_tree_oid(
            self.project_tree_oid(&snapshot.tree)?,
            snapshot,
            parent_oids,
        )?)
    }

    /// Project any [`CommitObject`] (`V1` or `V2`) and ordered parent Git OIDs to its commit OID.
    pub fn project_commit_object_oid(
        &self,
        commit: &CommitObject,
        parent_oids: &[GitOid],
    ) -> Result<GitOid, D6StoreError> {
        match commit {
            CommitObject::V1(snapshot) => self.project_snapshot_oid(snapshot, parent_oids),
            CommitObject::V2(v2) => {
                let projected = Snapshot {
                    tree: v2.tree.clone(),
                    parents: v2.parents.clone(),
                    commit_body: project_commit_git_body(commit),
                };
                self.project_snapshot_oid(&projected, parent_oids)
            }
        }
    }

    /// Flatten a canonical `spawn-tree-v1` root into sorted `(path_bytes, TreeEntry)` leaf entries.
    pub fn flatten_tree(
        &self,
        root: &Digest,
    ) -> Result<BTreeMap<Vec<u8>, TreeEntry>, D6StoreError> {
        Ok((*self.flatten_tree_arc(root)?).clone())
    }

    pub(crate) fn flatten_tree_arc(
        &self,
        root: &Digest,
    ) -> Result<Arc<BTreeMap<Vec<u8>, TreeEntry>>, D6StoreError> {
        {
            let mut guard = lock_unpoison(&self.flatten_cache);
            if let Some(pos) = guard.iter().position(|(d, _)| d == root) {
                let entry = guard.remove(pos).expect("flatten cache position");
                let flat = Arc::clone(&entry.1);
                guard.push_back(entry);
                return Ok(flat);
            }
        }
        let mut out = BTreeMap::new();
        self.flatten_recursive(root, &[], &mut out, 0)?;
        let flat = Arc::new(out);
        let mut guard = lock_unpoison(&self.flatten_cache);
        if !guard.iter().any(|(d, _)| d == root) {
            if guard.len() >= CAS_FLATTEN_CACHE_CAP {
                guard.pop_front();
            }
            guard.push_back((root.clone(), Arc::clone(&flat)));
        }
        Ok(flat)
    }

    fn flatten_recursive(
        &self,
        tree_digest: &Digest,
        prefix: &[u8],
        out: &mut BTreeMap<Vec<u8>, TreeEntry>,
        depth: usize,
    ) -> Result<(), D6StoreError> {
        if depth > MAX_TREE_DEPTH {
            return Err(D6StoreError::InvalidInput(format!(
                "tree depth exceeds maximum {MAX_TREE_DEPTH}"
            )));
        }
        let tree = self.read_tree_arc(tree_digest)?;
        for entry in &tree.entries {
            let path = join_rel(prefix, &entry.name);
            if entry.kind == TreeEntryKind::Dir {
                let sub = entry
                    .digest()
                    .ok_or_else(|| D6StoreError::InvalidInput("dir without digest".to_string()))?;
                self.flatten_recursive(&sub, &path, out, depth + 1)?;
            } else {
                out.insert(path, entry.clone());
            }
        }
        Ok(())
    }

    /// Apply leaf mutations in `O(|diff| + depth)` over persistent CAS trees.
    pub fn apply_mutations(
        &self,
        base_tree: &Digest,
        mutations: &[TreeMutation],
    ) -> Result<Digest, D6StoreError> {
        self.apply_mutations_with_barrier(base_tree, mutations, WriteBarrier::Immediate)
    }

    pub(crate) fn apply_mutations_deferred(
        &self,
        base_tree: &Digest,
        mutations: &[TreeMutation],
    ) -> Result<Digest, D6StoreError> {
        self.apply_mutations_with_barrier(base_tree, mutations, WriteBarrier::DeferredToSyncStore)
    }

    fn apply_mutations_with_barrier(
        &self,
        base_tree: &Digest,
        mutations: &[TreeMutation],
        barrier: WriteBarrier,
    ) -> Result<Digest, D6StoreError> {
        let mut read_tree = |d: &Digest| self.read_tree_arc(d);
        let mut put_tree = |t: &Tree| self.put_tree_cached_with_barrier(t, barrier);
        self.cas
            .apply_tree_mutations_with_io(base_tree, mutations, &mut read_tree, &mut put_tree)
    }

    /// Leaf paths whose entry differs between `left` and `right`, skipping equal subtrees.
    pub fn changed_paths(
        &self,
        left: &Digest,
        right: &Digest,
    ) -> Result<BTreeSet<TreePath>, D6StoreError> {
        let mut changed = BTreeSet::new();
        self.walk_diff_subtrees(
            &[],
            Some(left),
            Some(right),
            &mut |path, _, _| {
                changed.insert(TreePath::from_bytes(path));
                Ok(())
            },
            0,
        )?;
        Ok(changed)
    }

    /// Return only the `(path, old, new)` leaves that differ between `left` and `right`.
    pub fn diff_tree_entries(
        &self,
        left: &Digest,
        right: &Digest,
    ) -> Result<Vec<DiffTreeEntry>, D6StoreError> {
        let mut diffs = Vec::new();
        self.walk_diff_subtrees(
            &[],
            Some(left),
            Some(right),
            &mut |path, l, r| {
                diffs.push((TreePath::from_bytes(path), l.cloned(), r.cloned()));
                Ok(())
            },
            0,
        )?;
        diffs.sort_by(|(a, _, _), (b, _, _)| a.as_bytes().cmp(b.as_bytes()));
        Ok(diffs)
    }

    fn walk_diff_subtrees(
        &self,
        prefix: &[u8],
        left: Option<&Digest>,
        right: Option<&Digest>,
        on_diff: &mut impl FnMut(
            Vec<u8>,
            Option<&TreeEntry>,
            Option<&TreeEntry>,
        ) -> Result<(), D6StoreError>,
        depth: usize,
    ) -> Result<(), D6StoreError> {
        if depth > MAX_TREE_DEPTH {
            return Err(D6StoreError::InvalidInput(format!(
                "tree depth exceeds maximum {MAX_TREE_DEPTH}"
            )));
        }
        if left == right {
            return Ok(());
        }
        let read = |d: Option<&Digest>| {
            d.map_or_else(
                || Ok(Arc::new(Tree::default())),
                |d| self.read_tree_arc_with(d, OnDamage::Keep),
            )
        };
        let (lt, rt) = (read(left)?, read(right)?);
        let (mut ls, mut rs) = (lt.entries.iter().peekable(), rt.entries.iter().peekable());
        while ls.peek().is_some() || rs.peek().is_some() {
            let (name, le, re) = match (ls.peek(), rs.peek()) {
                (Some(l), Some(r)) if l.name == r.name => (&l.name, ls.next(), rs.next()),
                (Some(l), Some(r)) if l.name < r.name => (&l.name, ls.next(), None),
                (Some(l), None) => (&l.name, ls.next(), None),
                (_, Some(r)) => (&r.name, None, rs.next()),
                (None, None) => break,
            };
            if le == re {
                continue;
            }
            let path = join_rel(prefix, name);
            let sub = |e: Option<&TreeEntry>| {
                e.filter(|x| x.kind == TreeEntryKind::Dir)
                    .map(|x| x.digest().ok_or_else(|| bad_input("dir without digest")))
                    .transpose()
            };
            let (ld, rd) = (sub(le)?, sub(re)?);
            if ld.is_some() || rd.is_some() {
                self.walk_diff_subtrees(&path, ld.as_ref(), rd.as_ref(), on_diff, depth + 1)?;
            }
            let (ll, rl) = (
                le.filter(|x| x.kind != TreeEntryKind::Dir),
                re.filter(|x| x.kind != TreeEntryKind::Dir),
            );
            if ll != rl {
                on_diff(path, ll, rl)?;
            }
        }
        Ok(())
    }

    fn flatten_opt_tree(&self, tree: Option<&Digest>) -> Result<FlatTreeMap, D6StoreError> {
        match tree {
            Some(tree) => self.flatten_tree_arc(tree),
            None => Ok(Arc::new(BTreeMap::new())),
        }
    }

    fn flatten_each(&self, trees: &[&Digest]) -> Result<Vec<FlatTreeMap>, D6StoreError> {
        trees.iter().map(|t| self.flatten_tree_arc(t)).collect()
    }

    /// Scan `workspace_dir` under `policy`, failing closed on malformed ignore files or special files.
    pub fn scan_workspace_tree(
        &self,
        workspace_dir: &Path,
        policy: &TrackedSetPolicy<'_>,
    ) -> Result<Vec<ScannedEntry>, D6StoreError> {
        Ok(self
            .scan_workspace_tree_tracking_with_meta(workspace_dir, policy, &[], false)?
            .into_iter()
            .map(|(entry, _)| entry)
            .collect())
    }

    pub(crate) fn scan_workspace_tree_tracking_with_meta(
        &self,
        workspace_dir: &Path,
        policy: &TrackedSetPolicy<'_>,
        tracked: &[&Digest],
        recovery: bool,
    ) -> Result<Vec<(ScannedEntry, Option<fs::Metadata>)>, D6StoreError> {
        let base_map = self.flatten_opt_tree(policy.base_tree)?;
        let pending_maps = self.flatten_each(tracked)?;
        let main_map = self.flatten_opt_tree(policy.main_tree)?;
        let matcher = IgnoreMatcher::for_workspace(workspace_dir, &policy.extra_exclude_files)?;
        let mut scanner = WorkspaceScanner {
            base_map: &base_map,
            pending_maps: &pending_maps,
            main_map: &main_map,
            recovery,
            matcher,
            entries: Vec::new(),
        };
        scanner.walk_dir(workspace_dir, b"", false, 0)?;
        scanner
            .entries
            .sort_by(|a, b| a.0.path.as_bytes().cmp(b.0.path.as_bytes()));
        Ok(scanner.entries)
    }

    pub(crate) fn verify_no_ignored_untracked_leaks_tracking(
        &self,
        workspace_dir: &Path,
        candidate_tree: &Digest,
        policy: &TrackedSetPolicy<'_>,
        tracked: &[&Digest],
        recovery: bool,
    ) -> Result<(), D6StoreError> {
        let base_map = self.flatten_opt_tree(policy.base_tree)?;
        let pending_maps = self.flatten_each(tracked)?;
        let pending_has = |rel: &[u8]| pending_maps.iter().any(|m| m.contains_key(rel));
        let main_map = self.flatten_opt_tree(policy.main_tree)?;
        let matcher = IgnoreMatcher::for_workspace(workspace_dir, &policy.extra_exclude_files)?;
        for rel_bytes in self.flatten_tree_arc(candidate_tree)?.keys() {
            if rel_bytes
                .split(|&b| b == b'/')
                .any(|c| !is_valid_entry_name(c))
            {
                return Err(D6StoreError::IgnoredLeak {
                    path: String::from_utf8_lossy(rel_bytes).into_owned(),
                    rule: ".git internal component".into(),
                });
            }
            if base_map.contains_key(rel_bytes) || pending_has(rel_bytes) {
                // A tracked path is never an untracked leak; only an excluded name promoted out
                // of the main tree must still fail closed.
                if !(main_map.contains_key(rel_bytes) || recovery && pending_has(rel_bytes))
                    && let Some(rule) = excluded_rule_name(rel_bytes)
                {
                    return Err(D6StoreError::IgnoredLeak {
                        path: String::from_utf8_lossy(rel_bytes).into_owned(),
                        rule: rule.into(),
                    });
                }
                continue;
            }
            if let Some(rule) = excluded_rule_name(rel_bytes) {
                return Err(D6StoreError::IgnoredLeak {
                    path: String::from_utf8_lossy(rel_bytes).into_owned(),
                    rule: rule.into(),
                });
            }
            if let Some(rule) = matcher.check_with_ancestors_on_disk(
                workspace_dir,
                rel_bytes,
                &base_map,
                &pending_maps,
            )? {
                return Err(D6StoreError::IgnoredLeak {
                    path: String::from_utf8_lossy(rel_bytes).into_owned(),
                    rule,
                });
            }
        }
        Ok(())
    }

    /// Execute the 4-step atomic D6 publish sequence for a `spawn-snapshot-v1` object.
    pub fn publish_snapshot(
        &self,
        ledger: &dyn RefLedger,
        req: &PublishRequest<'_>,
    ) -> Result<PublishedSnapshot, D6StoreError> {
        if has_tombstoned_large_trailer(req.commit_body) {
            return Err(bad_input(format!(
                "tombstoned {LARGE_FILE_TRAILER} commit trailer is forbidden in D6 snapshots"
            )));
        }
        let parent_oids = self.resolve_parent_oids(ledger, req.parents)?;
        let snapshot = Snapshot {
            tree: req.tree.clone(),
            parents: req.parents.to_vec(),
            commit_body: req.commit_body.to_vec(),
        };
        let snapshot_id = self
            .cas
            .put_merkle_snapshot_with_barrier(&snapshot, WriteBarrier::DeferredToSyncStore)?;
        let git_oid = self.project_snapshot_oid(&snapshot, &parent_oids)?;
        self.finish_publish(
            ledger,
            &RefAdvanceMeta {
                project: req.project,
                ref_name: req.ref_name,
                kind: req.kind,
                expected_ref: req.expected_ref,
                tree: req.tree,
                parents: req.parents,
                created_at_ms: req.created_at_ms,
                reason: req.reason,
                landing_task_id: req.landing_task_id,
            },
            &snapshot_id,
            git_oid,
        )
    }

    /// Execute the atomic 4-step D6 publish sequence for a `spawn-commit-v2` object.
    pub fn publish_commit_v2(
        &self,
        ledger: &dyn RefLedger,
        req: &PublishCommitV2Request<'_>,
    ) -> Result<PublishedSnapshot, D6StoreError> {
        if has_tombstoned_large_trailer(req.intent.message.as_bytes())
            || req
                .git_compat_body
                .is_some_and(has_tombstoned_large_trailer)
        {
            return Err(bad_input(format!(
                "tombstoned {LARGE_FILE_TRAILER} commit trailer is forbidden in D6 commits"
            )));
        }
        let parent_oids = self.resolve_parent_oids(ledger, req.parents)?;
        let commit = CommitV2 {
            tree: req.tree.clone(),
            parents: req.parents.to_vec(),
            at_ms: req.created_at_ms,
            actor: req.actor.clone(),
            intent: req.intent.clone(),
            git_compat_body: req.git_compat_body.map(<[u8]>::to_vec),
        };
        let commit_id = self
            .cas
            .put_commit_v2_with_barrier(&commit, WriteBarrier::DeferredToSyncStore)?;
        let git_oid = self.project_commit_object_oid(&CommitObject::V2(commit), &parent_oids)?;
        self.finish_publish(
            ledger,
            &RefAdvanceMeta {
                project: req.project,
                ref_name: req.ref_name,
                kind: req.kind,
                expected_ref: req.expected_ref,
                tree: req.tree,
                parents: req.parents,
                created_at_ms: req.created_at_ms,
                reason: req.reason,
                landing_task_id: req.landing_task_id,
            },
            &commit_id,
            git_oid,
        )
    }

    fn finish_publish(
        &self,
        ledger: &dyn RefLedger,
        meta: &RefAdvanceMeta<'_>,
        snapshot_id: &Digest,
        git_oid: GitOid,
    ) -> Result<PublishedSnapshot, D6StoreError> {
        let tree_git_oid = self.project_tree_oid(meta.tree)?;
        self.cas.sync_store()?;
        let canonical = ledger.record_snapshot(
            snapshot_id,
            &git_oid,
            meta.tree,
            meta.parents,
            meta.project,
            meta.created_at_ms,
        )?;
        let _journal_lock = self.lock_refs_journal()?;
        let ref_seq = match meta.kind {
            D6RefKind::Main => ledger.land_main_ref(
                meta.project,
                meta.ref_name,
                meta.expected_ref,
                &canonical,
                meta.landing_task_id,
                meta.reason,
            )?,
            D6RefKind::Branch | D6RefKind::Wip | D6RefKind::Tag => ledger.cas_ref(
                meta.project,
                meta.ref_name,
                meta.kind,
                meta.expected_ref,
                &canonical,
                meta.reason,
            )?,
        };
        self.cas.append_ref_journal(&JournalEntry {
            seq: ref_seq,
            project: meta.project.to_string(),
            name: meta.ref_name.to_string(),
            kind: meta.kind.as_str().to_string(),
            old_snapshot: meta.expected_ref.cloned(),
            new_snapshot: canonical.clone(),
            git_oid,
            at_ms: meta.created_at_ms,
        })?;
        Ok(PublishedSnapshot {
            snapshot: canonical,
            tree: meta.tree.clone(),
            git_oid,
            tree_git_oid,
            ref_seq,
        })
    }

    /// Resolve Git commit OIDs for an ordered parent slice using the ledger first,
    /// falling back iteratively to [`Store::get_commit_object`].
    pub fn resolve_parent_oids(
        &self,
        ledger: &dyn RefLedger,
        parents: &[Digest],
    ) -> Result<Vec<GitOid>, D6StoreError> {
        let mut cache = HashMap::new();
        parents
            .iter()
            .map(|p| self.resolve_snapshot_oid_cached(Some(ledger), p, &mut cache))
            .collect()
    }

    pub(crate) fn resolve_snapshot_oid_cached(
        &self,
        ledger: Option<&dyn RefLedger>,
        id: &Digest,
        seen: &mut HashMap<Digest, GitOid>,
    ) -> Result<GitOid, D6StoreError> {
        walk_ancestry(
            self,
            id,
            seen,
            false,
            |cur| match ledger {
                Some(l) => Ok(l.get_snapshot(cur)?.map(|row| row.git_oid)),
                None => Ok(None),
            },
            |_, _, _| Ok(()),
            "missing resolved parent snapshot",
        )?;
        seen.get(id).copied().ok_or_else(|| {
            D6StoreError::InvalidInput(format!("failed to resolve snapshot oid for {id}"))
        })
    }

    /// Materialize a canonical `spawn-tree-v1` root into `dest_dir` with `0644`/`0755` permissions
    /// and optional non-CAS `prev_layer` hard-link reuse.
    pub fn materialize_tree(
        &self,
        tree_digest: &Digest,
        dest_dir: &Path,
        prev_layer: Option<&Path>,
        prev_tree: Option<&Digest>,
    ) -> Result<MaterializeReport, D6StoreError> {
        let cas_canon = canonical_root(self.cas.root());
        let validated_prev = match prev_layer {
            Some(prev) => {
                if !fs::symlink_metadata(prev)?.is_dir() {
                    return Err(D6StoreError::InvalidInput(
                        "prev_layer must be a real directory".to_string(),
                    ));
                }
                let prev_canon = canonical_root(prev);
                if prev_canon == cas_canon || prev_canon.starts_with(&cas_canon) {
                    return Err(D6StoreError::InvalidInput(
                        "prev_layer must not reside inside CAS root".to_string(),
                    ));
                }
                Some(prev_canon)
            }
            None => None,
        };
        if let Ok(m) = fs::symlink_metadata(dest_dir)
            && m.file_type().is_symlink()
        {
            return Err(D6StoreError::InvalidInput(
                "destination directory cannot be a symlink".to_string(),
            ));
        }
        fs::create_dir_all(dest_dir)?;
        let dest_canon = canonical_root(dest_dir);
        if dest_canon == cas_canon || dest_canon.starts_with(&cas_canon) {
            return Err(D6StoreError::InvalidInput(
                "destination directory must not reside inside CAS root".to_string(),
            ));
        }
        let prev_entries = prev_tree.map(|d| self.flatten_tree(d)).transpose()?;
        let prev = validated_prev.as_deref().map(|root| PrevLayer {
            root,
            entries: prev_entries.as_ref(),
        });
        let mut report = MaterializeReport::default();
        self.materialize_recursive(tree_digest, &dest_canon, b"", prev, &mut report, 0)?;
        Ok(report)
    }

    fn materialize_recursive(
        &self,
        tree_digest: &Digest,
        dest_root: &Path,
        prefix: &[u8],
        prev: Option<PrevLayer<'_>>,
        report: &mut MaterializeReport,
        depth: usize,
    ) -> Result<(), D6StoreError> {
        if depth > MAX_TREE_DEPTH {
            return Err(D6StoreError::InvalidInput(format!(
                "tree depth exceeds maximum {MAX_TREE_DEPTH}"
            )));
        }
        let tree = self.read_tree_arc(tree_digest)?;
        for entry in &tree.entries {
            if !is_valid_entry_name(&entry.name) {
                return Err(D6StoreError::InvalidInput(
                    "invalid tree entry name during materialization".to_string(),
                ));
            }
            let rel_bytes = join_rel(prefix, &entry.name);
            let target_path = dest_root.join(Path::new(OsStr::from_bytes(&rel_bytes)));
            match entry.kind {
                TreeEntryKind::Dir => {
                    ensure_dir_0755(&target_path)?;
                    report.dirs_created += 1;
                    let sub_digest = entry.digest().ok_or_else(|| {
                        D6StoreError::InvalidInput("dir entry missing digest".to_string())
                    })?;
                    self.materialize_recursive(
                        &sub_digest,
                        dest_root,
                        &rel_bytes,
                        prev,
                        report,
                        depth + 1,
                    )?;
                }
                TreeEntryKind::File | TreeEntryKind::Executable => {
                    let mode = if entry.kind == TreeEntryKind::Executable {
                        0o755
                    } else {
                        0o644
                    };
                    let blob_digest = entry.digest().ok_or_else(|| {
                        D6StoreError::InvalidInput("file entry missing digest".to_string())
                    })?;
                    if prev.is_some_and(|p| {
                        try_hardlink_from_prev(
                            &self.cas,
                            p,
                            &rel_bytes,
                            &target_path,
                            entry,
                            &blob_digest,
                            mode,
                        )
                        .unwrap_or(false)
                    }) {
                        report.hardlinked_from_prev += 1;
                    } else {
                        self.write_fresh_blob_file(&target_path, &blob_digest, entry.size, mode)?;
                        report.files_written += 1;
                    }
                }
                TreeEntryKind::Symlink => {
                    let blob_digest = entry.digest().ok_or_else(|| {
                        D6StoreError::InvalidInput("symlink entry missing digest".to_string())
                    })?;
                    let target_bytes = self.cas.read_blob(&blob_digest)?;
                    if u64::try_from(target_bytes.len()).ok() != Some(entry.size) {
                        return Err(D6StoreError::InvalidInput(
                            "symlink target length mismatches entry size".to_string(),
                        ));
                    }
                    remove_existing_entry(&target_path)?;
                    symlink(OsStr::from_bytes(&target_bytes), &target_path)?;
                    report.symlinks_written += 1;
                }
                TreeEntryKind::Gitlink => {
                    ensure_dir_0755(&target_path)?;
                    report.gitlinks_skipped += 1;
                }
            }
        }
        Ok(())
    }

    fn write_fresh_blob_file(
        &self,
        target_path: &Path,
        blob_digest: &Digest,
        expected_size: u64,
        mode: u32,
    ) -> Result<(), D6StoreError> {
        remove_existing_entry(target_path)?;
        let mut out = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(target_path)?;
        match self.cas.stream_blob(blob_digest, &mut out) {
            Ok(written) if written == expected_size => {
                out.set_permissions(fs::Permissions::from_mode(mode))?;
                Ok(())
            }
            Ok(written) => {
                drop(out);
                let _ = fs::remove_file(target_path);
                Err(D6StoreError::InvalidInput(format!(
                    "blob {blob_digest} wrote {written} bytes, expected {expected_size}"
                )))
            }
            Err(err) => {
                drop(out);
                let _ = fs::remove_file(target_path);
                Err(err.into())
            }
        }
    }
}

fn ensure_dir_0755(target_path: &Path) -> Result<(), D6StoreError> {
    if let Ok(m) = fs::symlink_metadata(target_path)
        && (m.file_type().is_symlink() || !m.is_dir())
    {
        remove_existing_entry(target_path)?;
    }
    fs::create_dir_all(target_path)?;
    fs::set_permissions(target_path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[derive(Clone, Copy)]
struct PrevLayer<'a> {
    root: &'a Path,
    entries: Option<&'a BTreeMap<Vec<u8>, TreeEntry>>,
}

fn try_hardlink_from_prev(
    cas: &Store,
    prev: PrevLayer<'_>,
    rel_bytes: &[u8],
    target_path: &Path,
    entry: &TreeEntry,
    blob_digest: &Digest,
    want_mode: u32,
) -> Result<bool, D6StoreError> {
    if prev
        .entries
        .is_some_and(|m| m.get(rel_bytes) != Some(entry))
    {
        return Ok(false);
    }
    let prev_file = prev.root.join(Path::new(OsStr::from_bytes(rel_bytes)));
    let Some(parent) = prev_file.parent() else {
        return Ok(false);
    };
    if !canonical_root(parent).starts_with(prev.root) {
        return Ok(false);
    }
    let Ok(meta) = fs::symlink_metadata(&prev_file) else {
        return Ok(false);
    };
    if !meta.file_type().is_file()
        || meta.len() != entry.size
        || meta.permissions().mode() & 0o777 != want_mode
    {
        return Ok(false);
    }
    if let Ok(cas_meta) = fs::symlink_metadata(cas.object_path(blob_digest))
        && cas_meta.dev() == meta.dev()
        && cas_meta.ino() == meta.ino()
    {
        return Ok(false);
    }
    let Ok(mut handle) = open_regular_nofollow(&prev_file) else {
        return Ok(false);
    };
    if sha256_reader(&mut handle)? != *blob_digest {
        return Ok(false);
    }
    drop(handle);
    remove_existing_entry(target_path)?;
    match fs::hard_link(&prev_file, target_path) {
        Ok(()) => Ok(true),
        Err(err)
            if matches!(
                err.raw_os_error(),
                Some(code) if code == libc::EXDEV || code == libc::EMLINK
            ) =>
        {
            Ok(false)
        }
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn has_tombstoned_large_trailer(commit_body: &[u8]) -> bool {
    let prefix = format!("{LARGE_FILE_TRAILER}:");
    let pb = prefix.as_bytes();
    String::from_utf8_lossy(commit_body).lines().any(|line| {
        let t = line.trim_start().as_bytes();
        t.get(..pb.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(pb))
    })
}

pub(crate) fn open_regular_nofollow(path: &Path) -> Result<fs::File, D6StoreError> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|err| {
            if err.raw_os_error() == Some(libc::ELOOP) {
                D6StoreError::InvalidInput(format!("{} is a symlink", path.display()))
            } else {
                D6StoreError::Io(err)
            }
        })?;
    if !file.metadata()?.is_file() {
        return Err(D6StoreError::InvalidInput(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    Ok(file)
}

pub(crate) fn remove_existing_entry(path: &Path) -> Result<(), D6StoreError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            Ok(fs::remove_dir_all(path)?)
        }
        Ok(_) => Ok(fs::remove_file(path)?),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

pub(crate) fn join_rel(prefix: &[u8], name: &[u8]) -> Vec<u8> {
    if prefix.is_empty() {
        name.to_vec()
    } else {
        [prefix, b"/", name].concat()
    }
}

pub(crate) fn split_path(rel_path: &[u8]) -> Vec<Vec<u8>> {
    rel_path.split(|&b| b == b'/').map(<[u8]>::to_vec).collect()
}

fn excluded_rule_name(rel_bytes: &[u8]) -> Option<&'static str> {
    let matches_prefix =
        |s: &[u8], pat: &[u8]| s == pat || (s.starts_with(pat) && s.get(pat.len()) == Some(&b'/'));
    if ENGINE_RUNTIME_FILES.iter().any(|entry| {
        let pat = entry.strip_suffix('/').unwrap_or(entry).as_bytes();
        if matches_prefix(rel_bytes, pat) {
            return true;
        }
        let mut off = 0;
        while let Some(pos) = rel_bytes[off..].iter().position(|&b| b == b'/') {
            if matches_prefix(&rel_bytes[off + pos + 1..], pat) {
                return true;
            }
            off += pos + 1;
        }
        false
    }) {
        Some("ENGINE_RUNTIME_FILES")
    } else if BUILD_OUTPUT
        .iter()
        .any(|d| matches_prefix(rel_bytes, d.as_bytes()))
    {
        Some("BUILD_OUTPUT")
    } else {
        None
    }
}

struct WorkspaceScanner<'a> {
    base_map: &'a BTreeMap<Vec<u8>, TreeEntry>,
    pending_maps: &'a [Arc<BTreeMap<Vec<u8>, TreeEntry>>],
    main_map: &'a BTreeMap<Vec<u8>, TreeEntry>,
    recovery: bool,
    matcher: IgnoreMatcher,
    entries: Vec<(ScannedEntry, Option<fs::Metadata>)>,
}

impl WorkspaceScanner<'_> {
    fn walk_dir(
        &mut self,
        dir: &Path,
        rel_dir: &[u8],
        parent_ignored: bool,
        depth: usize,
    ) -> Result<(), D6StoreError> {
        if depth > MAX_TREE_DEPTH {
            return Err(D6StoreError::InvalidInput(format!(
                "workspace directory depth exceeds maximum {MAX_TREE_DEPTH}"
            )));
        }
        let pushed = !parent_ignored
            && self
                .matcher
                .push_dir_gitignore(dir, rel_dir, self.base_map, self.pending_maps)?;
        let mut dir_entries: Vec<fs::DirEntry> = fs::read_dir(dir)?.collect::<io::Result<_>>()?;
        dir_entries.sort_by_key(fs::DirEntry::file_name);

        for entry in dir_entries {
            let name_os = entry.file_name();
            let name = name_os.as_bytes();
            if !is_valid_entry_name(name) {
                continue;
            }
            let rel_path = join_rel(rel_dir, name);
            let meta = fs::symlink_metadata(entry.path())?;
            let ftype = meta.file_type();
            if ftype.is_dir() {
                if let Some(oid) = self.gitlink_at(&rel_path, &entry.path())? {
                    self.entries.push((
                        ScannedEntry {
                            path: TreePath::from_bytes(rel_path),
                            kind: ScannedKind::Gitlink { oid },
                        },
                        None,
                    ));
                    continue;
                }
                let pending_below = self.pending_below(&rel_path);
                let has_base_or_pending = has_descendant(self.base_map, &rel_path) || pending_below;
                let in_both = (has_base_or_pending && has_descendant(self.main_map, &rel_path))
                    || (self.recovery && pending_below);
                if excluded_rule_name(&rel_path).is_some() && !in_both {
                    continue;
                }
                let dir_ignored =
                    parent_ignored || self.matcher.is_ignored(&rel_path, true).is_some();
                if !dir_ignored || has_base_or_pending {
                    self.walk_dir(&entry.path(), &rel_path, dir_ignored, depth + 1)?;
                }
            } else if ftype.is_symlink() || ftype.is_file() {
                let in_base = self.base_map.contains_key(&rel_path) || self.pending_has(&rel_path);
                let in_both = (in_base && self.main_map.contains_key(&rel_path))
                    || (self.recovery && self.pending_has(&rel_path));
                if (excluded_rule_name(&rel_path).is_some() && !in_both)
                    || (!in_base
                        && (parent_ignored || self.matcher.is_ignored(&rel_path, false).is_some()))
                {
                    continue;
                }
                let (kind, opt_meta) = if ftype.is_symlink() {
                    (ScannedKind::Symlink, None)
                } else if meta.permissions().mode() & 0o111 != 0 {
                    (ScannedKind::Executable, Some(meta))
                } else {
                    (ScannedKind::File, Some(meta))
                };
                self.entries.push((
                    ScannedEntry {
                        path: TreePath::from_bytes(rel_path),
                        kind,
                    },
                    opt_meta,
                ));
            } else {
                return Err(D6StoreError::InvalidInput(format!(
                    "unexpected non-regular filesystem object at {}",
                    entry.path().display()
                )));
            }
        }
        if pushed {
            self.matcher.pop();
        }
        Ok(())
    }

    fn gitlink_at(&self, rel_path: &[u8], path: &Path) -> Result<Option<Vec<u8>>, D6StoreError> {
        let holds_any = || -> io::Result<bool> { Ok(fs::read_dir(path)?.next().is_some()) };
        if let Some(oid) = self.base_map.get(rel_path).and_then(TreeEntry::gitlink_oid) {
            let converted = self.recovery && self.pending_below(rel_path) && holds_any()?;
            return Ok((!converted).then(|| oid.to_vec()));
        }
        if !self.recovery {
            return Ok(None);
        }
        let Some(oid) = self
            .pending_maps
            .iter()
            .find_map(|m| m.get(rel_path).and_then(TreeEntry::gitlink_oid))
        else {
            return Ok(None);
        };
        Ok((!holds_any()?).then(|| oid.to_vec()))
    }

    fn pending_has(&self, rel_path: &[u8]) -> bool {
        self.pending_maps.iter().any(|m| m.contains_key(rel_path))
    }

    fn pending_below(&self, rel_path: &[u8]) -> bool {
        self.pending_maps
            .iter()
            .any(|m| has_descendant(m, rel_path))
    }
}

pub(crate) fn has_descendant(map: &BTreeMap<Vec<u8>, TreeEntry>, rel_dir: &[u8]) -> bool {
    use std::ops::Bound;
    map.range::<[u8], _>((Bound::Included(rel_dir), Bound::Unbounded))
        .take_while(|(k, _)| k.starts_with(rel_dir))
        .any(|(k, _)| k.len() > rel_dir.len() && k[rel_dir.len()] == b'/')
}

const MAX_IGNORE_FILE_BYTES: u64 = 1 << 20;
const RULE_NEGATED: u8 = 1 << 0;
const RULE_DIR_ONLY: u8 = 1 << 1;
const RULE_ANCHORED: u8 = 1 << 2;

#[derive(Debug, Clone)]
struct IgnoreLayer {
    base_dir: Vec<u8>,
    source_name: String,
    rules: Vec<IgnoreRule>,
}

#[derive(Debug, Clone)]
struct IgnoreRule {
    raw: String,
    flags: u8,
    segments: Vec<Vec<u8>>,
}

struct IgnoreMatcher {
    layers: Vec<IgnoreLayer>,
}

impl IgnoreMatcher {
    fn for_workspace(
        workspace_dir: &Path,
        extra_excludes: &[PathBuf],
    ) -> Result<Self, D6StoreError> {
        let mut layers = Vec::new();
        for extra in extra_excludes {
            if let Some(layer) = load_optional_ignore_file(extra, b"")? {
                layers.push(layer);
            }
        }
        let dot_git = workspace_dir.join(".git");
        match fs::symlink_metadata(&dot_git) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(D6StoreError::InvalidInput(format!(
                    "{} cannot be a symlink",
                    dot_git.display()
                )));
            }
            Ok(meta) if meta.is_dir() => {
                if let Some(layer) = load_optional_ignore_file(&dot_git.join("info/exclude"), b"")?
                {
                    layers.push(layer);
                }
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        Ok(Self { layers })
    }

    fn push_dir_gitignore(
        &mut self,
        dir: &Path,
        rel_dir: &[u8],
        base: &BTreeMap<Vec<u8>, TreeEntry>,
        pending: &[Arc<BTreeMap<Vec<u8>, TreeEntry>>],
    ) -> Result<bool, D6StoreError> {
        let path = dir.join(".gitignore");
        let rel = join_rel(rel_dir, b".gitignore");
        let tracked_link = std::iter::once(base)
            .chain(pending.iter().map(Arc::as_ref))
            .any(|m| {
                m.get(&rel)
                    .is_some_and(|e| e.kind == TreeEntryKind::Symlink)
            });
        if tracked_link && fs::symlink_metadata(&path).is_ok_and(|m| m.is_symlink()) {
            return Ok(false);
        }
        if let Some(layer) = load_optional_ignore_file(&path, rel_dir)? {
            self.layers.push(layer);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn pop(&mut self) {
        let _ = self.layers.pop();
    }

    fn is_ignored(&self, rel_path: &[u8], is_dir: bool) -> Option<String> {
        let mut matched: Option<(bool, &IgnoreLayer, &IgnoreRule)> = None;
        for layer in &self.layers {
            let scoped = if layer.base_dir.is_empty() {
                rel_path
            } else if let Some(rest) = rel_path
                .strip_prefix(layer.base_dir.as_slice())
                .and_then(|after| after.strip_prefix(b"/"))
            {
                rest
            } else {
                continue;
            };
            for rule in &layer.rules {
                if rule.matches(scoped, is_dir) {
                    matched = Some((rule.flags & RULE_NEGATED == 0, layer, rule));
                }
            }
        }
        matched.and_then(|(ignored, layer, rule)| {
            ignored.then(|| format!("{}:{}", layer.source_name, rule.raw))
        })
    }

    fn check_with_ancestors_on_disk(
        &self,
        workspace_dir: &Path,
        rel_path: &[u8],
        base: &BTreeMap<Vec<u8>, TreeEntry>,
        pending: &[Arc<BTreeMap<Vec<u8>, TreeEntry>>],
    ) -> Result<Option<String>, D6StoreError> {
        let components = split_path(rel_path);
        let mut local = Self {
            layers: self.layers.clone(),
        };
        let mut cur_dir = workspace_dir.to_path_buf();
        let mut cur_rel = Vec::new();
        local.push_dir_gitignore(&cur_dir, b"", base, pending)?;
        for (idx, comp) in components.iter().enumerate() {
            let prefix = join_rel(&cur_rel, comp);
            if idx + 1 < components.len() {
                if let Some(rule) = local.is_ignored(&prefix, true) {
                    return Ok(Some(rule));
                }
                cur_dir = cur_dir.join(OsStr::from_bytes(comp));
                cur_rel = prefix;
                if fs::symlink_metadata(&cur_dir).is_ok_and(|m| m.is_dir()) {
                    local.push_dir_gitignore(&cur_dir, &cur_rel, base, pending)?;
                }
            } else if let Some(rule) = local.is_ignored(&prefix, false) {
                return Ok(Some(rule));
            }
        }
        Ok(None)
    }
}

fn load_optional_ignore_file(
    path: &Path,
    base_dir: &[u8],
) -> Result<Option<IgnoreLayer>, D6StoreError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(D6StoreError::InvalidInput(format!(
                "ignore file {} must be a plain non-symlink file",
                path.display()
            )));
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let mut bytes = Vec::new();
    let file = open_regular_nofollow(path)?;
    if file.metadata()?.len() > MAX_IGNORE_FILE_BYTES {
        return Err(D6StoreError::InvalidInput(format!(
            "ignore file {} exceeds {MAX_IGNORE_FILE_BYTES} bytes",
            path.display()
        )));
    }
    file.take(MAX_IGNORE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_IGNORE_FILE_BYTES {
        return Err(D6StoreError::InvalidInput(format!(
            "ignore file {} exceeds {MAX_IGNORE_FILE_BYTES} bytes",
            path.display()
        )));
    }
    let mut rules = Vec::new();
    for raw_line in bytes.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if let Some(rule) = parse_ignore_line(line, path)? {
            rules.push(rule);
        }
    }
    Ok(Some(IgnoreLayer {
        base_dir: base_dir.to_vec(),
        source_name: path.display().to_string(),
        rules,
    }))
}

fn parse_ignore_line(raw: &[u8], source: &Path) -> Result<Option<IgnoreRule>, D6StoreError> {
    if raw.is_empty() || raw[0] == b'#' {
        return Ok(None);
    }
    let raw_str = String::from_utf8_lossy(raw).into_owned();
    let trimmed = strip_unescaped_trailing_spaces(raw);
    if trimmed.is_empty() {
        return Ok(None);
    }
    let (negated, mut pat) = match trimmed.strip_prefix(b"!") {
        Some(rest) => (true, rest.to_vec()),
        None => (false, trimmed),
    };
    let dir_only = pat.ends_with(b"/");
    if dir_only {
        pat.pop();
    }
    let anchored = match pat.strip_prefix(b"/") {
        Some(stripped) => {
            pat = stripped.to_vec();
            true
        }
        None => pat.contains(&b'/'),
    };
    if pat.is_empty() {
        return Ok(None);
    }
    let mut segments = Vec::new();
    for seg in pat.split(|&b| b == b'/') {
        validate_glob_segment(seg, source)?;
        segments.push(seg.to_vec());
    }
    let flags = (u8::from(negated) * RULE_NEGATED)
        | (u8::from(dir_only) * RULE_DIR_ONLY)
        | (u8::from(anchored) * RULE_ANCHORED);
    Ok(Some(IgnoreRule {
        raw: raw_str,
        flags,
        segments,
    }))
}

fn strip_unescaped_trailing_spaces(line: &[u8]) -> Vec<u8> {
    let mut end = line.len();
    while end > 0 && line[end - 1] == b' ' && !(end >= 2 && line[end - 2] == b'\\') {
        end -= 1;
    }
    let slice = &line[..end];
    if slice.iter().all(|&b| b == b' ') {
        Vec::new()
    } else {
        slice.to_vec()
    }
}

fn validate_glob_segment(seg: &[u8], source: &Path) -> Result<(), D6StoreError> {
    let mut i = 0;
    while i < seg.len() {
        match seg[i] {
            b'\\' if i + 1 >= seg.len() => {
                return Err(D6StoreError::InvalidInput(format!(
                    "dangling escape in {}",
                    source.display()
                )));
            }
            b'\\' => i += 2,
            b'[' => {
                let mut j = i + 1;
                if j < seg.len() && matches!(seg[j], b'!' | b'^') {
                    j += 1;
                }
                if j < seg.len() && seg[j] == b']' {
                    j += 1;
                }
                let mut closed = false;
                while j < seg.len() {
                    if seg[j] == b'[' && seg.get(j + 1) == Some(&b':') {
                        return Err(D6StoreError::InvalidInput(format!(
                            "unsupported POSIX character class in {}",
                            source.display()
                        )));
                    }
                    if seg[j] == b']' {
                        closed = true;
                        i = j + 1;
                        break;
                    }
                    j += 1;
                }
                if !closed {
                    return Err(D6StoreError::InvalidInput(format!(
                        "unclosed character class in {}",
                        source.display()
                    )));
                }
            }
            _ => i += 1,
        }
    }
    Ok(())
}

impl IgnoreRule {
    fn matches(&self, scoped_rel: &[u8], is_dir: bool) -> bool {
        if self.flags & RULE_DIR_ONLY != 0 && !is_dir {
            return false;
        }
        if self.flags & RULE_ANCHORED == 0 && self.segments.len() == 1 {
            let basename = scoped_rel
                .rsplit(|&b| b == b'/')
                .next()
                .unwrap_or(scoped_rel);
            return crate::merkle_merge::match_glob_segment(&self.segments[0], basename);
        }
        crate::merkle_merge::match_glob_segments(&self.segments, scoped_rel.split(|&b| b == b'/'))
    }
}

pub(crate) fn is_pointer_sized(entry: &TreeEntry) -> bool {
    matches!(entry.kind, TreeEntryKind::File | TreeEntryKind::Executable)
        && entry.size > GIT_POINTER_THRESHOLD
}

/// Telemetry from [`reconcile_refs_journal`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    /// Journal entries with `seq > pg_latest_ref_seq` inspected.
    pub entries_considered: usize,
    /// Journal entries applied to `ledger` during replay.
    pub entries_replayed: usize,
    /// Journal entries whose ref target already matched `ledger` (idempotent no-ops).
    pub already_applied: usize,
    /// Highest committed `seq` present in `<cas>/refs.journal` (`0` if empty).
    pub last_journal_seq: u64,
    /// Highest `RefLedger` log `seq` observed/committed at end of reconciliation.
    pub last_ledger_seq: u64,
}

/// Replay `refs.journal` entries with `seq > pg_latest_ref_seq` into `ledger` cleanly using
/// fast-forward validation without re-appending to `refs.journal`.
pub fn reconcile_refs_journal<L: RefLedger + ?Sized>(
    store: &CasMerkleStore,
    ledger: &L,
    pg_latest_ref_seq: u64,
    reason_prefix: &str,
) -> Result<ReconcileReport, D6StoreError> {
    let _journal_lock = store.lock_refs_journal()?;
    // One journal read: derive the tail, the latest seq and the at_ms map from the same parse.
    let all_entries = store.cas().read_ref_journal()?;
    let mut last_journal_seq = 0u64;
    let mut prev_seq: Option<u64> = None;
    let mut journal_ts: HashMap<Digest, i64> = HashMap::new();
    let mut latest_per_ref: HashMap<(&str, &str), &Digest> = HashMap::new();
    let mut suffix: Vec<JournalEntry> = Vec::new();
    for entry in &all_entries {
        if prev_seq.is_some_and(|prev| entry.seq <= prev) {
            return Err(CasError::BadFormat("non-monotonic seq in refs.journal").into());
        }
        prev_seq = Some(entry.seq);
        last_journal_seq = last_journal_seq.max(entry.seq);
        journal_ts.insert(entry.new_snapshot.clone(), entry.at_ms);
        if entry.seq > pg_latest_ref_seq {
            if let Some(prev) = latest_per_ref.insert(
                (entry.project.as_str(), entry.name.as_str()),
                &entry.new_snapshot,
            ) && entry.old_snapshot.as_ref() != Some(prev)
            {
                return Err(
                    CasError::BadFormat("broken fast-forward ref chain in refs.journal").into(),
                );
            }
            suffix.push(entry.clone());
        }
    }
    if suffix.is_empty() {
        return Ok(ReconcileReport {
            last_journal_seq,
            last_ledger_seq: pg_latest_ref_seq,
            ..Default::default()
        });
    }
    let mut current_refs: HashMap<(String, String), Digest> = ledger
        .list_refs(None)?
        .into_iter()
        .map(|r| ((r.project, r.name), r.snapshot))
        .collect();
    let mut oid_cache = HashMap::new();
    let mut remapped: HashMap<Digest, Digest> = HashMap::new();
    let mut last_ledger_seq = pg_latest_ref_seq;
    let (mut entries_replayed, mut already_applied) = (0_usize, 0_usize);

    for entry in &suffix {
        let kind = parse_ledger_ref_kind(&entry.kind)?;
        let commit = store.cas().get_commit_object(&entry.new_snapshot)?;
        let (canonical_snapshot, expected_oid) = ensure_snapshot_recorded_in_ledger(
            store,
            ledger,
            &entry.project,
            &entry.new_snapshot,
            Some(entry.at_ms),
            &journal_ts,
            &mut oid_cache,
        )?;
        if expected_oid != entry.git_oid {
            return Err(D6StoreError::OidMismatch {
                what: "refs.journal entry",
                expected: entry.git_oid.to_hex(),
                actual: expected_oid.to_hex(),
            });
        }
        if canonical_snapshot != entry.new_snapshot {
            remapped.insert(entry.new_snapshot.clone(), canonical_snapshot.clone());
        }
        let prior_snapshot =
            canonical_prior_snapshot(ledger, &remapped, entry.old_snapshot.as_ref());
        let key = (entry.project.clone(), entry.name.clone());
        let existing = current_refs.get(&key).cloned();
        if existing.as_ref() == Some(&canonical_snapshot) {
            already_applied += 1;
            continue;
        }
        if existing != prior_snapshot {
            return Err(D6StoreError::Ledger(format!(
                "non-fast-forward refs.journal replay on ({}, {}) seq {}: expected old={:?}, found={:?}",
                entry.project, entry.name, entry.seq, prior_snapshot, existing
            )));
        }
        let applied_seq = replay_reconcile_entry(
            ledger,
            entry,
            prior_snapshot.as_ref(),
            &canonical_snapshot,
            kind,
            &commit,
            reason_prefix,
        )?;
        current_refs.insert(key, canonical_snapshot);
        last_ledger_seq = last_ledger_seq.max(applied_seq);
        entries_replayed += 1;
    }
    Ok(ReconcileReport {
        entries_considered: suffix.len(),
        entries_replayed,
        already_applied,
        last_journal_seq,
        last_ledger_seq,
    })
}

fn canonical_prior_snapshot<L: RefLedger + ?Sized>(
    ledger: &L,
    remapped: &HashMap<Digest, Digest>,
    old: Option<&Digest>,
) -> Option<Digest> {
    old.map(|id| {
        remapped
            .get(id)
            .cloned()
            .or_else(|| ledger.get_snapshot(id).ok().flatten().map(|row| row.id))
            .unwrap_or_else(|| id.clone())
    })
}

fn replay_reconcile_entry<L: RefLedger + ?Sized>(
    ledger: &L,
    entry: &JournalEntry,
    old_snapshot: Option<&Digest>,
    new_snapshot: &Digest,
    kind: D6RefKind,
    commit: &CommitObject,
    reason_prefix: &str,
) -> Result<u64, D6StoreError> {
    let reason = format!("{reason_prefix}:seq={}", entry.seq);
    match kind {
        D6RefKind::Main => {
            let task_id = if old_snapshot.is_some() {
                Some(match commit {
                    CommitObject::V2(v2) => v2.intent.task_id.ok_or_else(|| {
                        D6StoreError::InvalidInput(format!(
                            "reconciling main advance seq={} CommitV2 missing intent.task_id",
                            entry.seq
                        ))
                    })?,
                    CommitObject::V1(snap) => extract_spawn_task_trailer(&snap.commit_body)
                        .ok_or_else(|| {
                            D6StoreError::InvalidInput(format!(
                                "reconciling main advance seq={} missing Spawn-Task trailer",
                                entry.seq
                            ))
                        })?,
                })
            } else {
                None
            };
            ledger.land_main_ref(
                &entry.project,
                &entry.name,
                old_snapshot,
                new_snapshot,
                task_id,
                &reason,
            )
        }
        D6RefKind::Branch | D6RefKind::Wip | D6RefKind::Tag => ledger.cas_ref(
            &entry.project,
            &entry.name,
            kind,
            old_snapshot,
            new_snapshot,
            &reason,
        ),
    }
}

enum AncestryStep {
    Enter(Digest),
    Exit(Digest, Box<CommitObject>),
}

/// Iteratively project `root` and its unrecorded ancestry in postorder. `lookup` returns a
/// ledger-known OID for a snapshot (skipping `root` itself when `skip_root_lookup`), and
/// `on_project` observes each resolved node (`Some(commit)` when newly projected, `None` when the
/// ledger supplied it) so callers can record rows without re-walking.
fn walk_ancestry(
    store: &CasMerkleStore,
    root: &Digest,
    seen: &mut HashMap<Digest, GitOid>,
    skip_root_lookup: bool,
    mut lookup: impl FnMut(&Digest) -> Result<Option<GitOid>, D6StoreError>,
    mut on_project: impl FnMut(&Digest, Option<&CommitObject>, GitOid) -> Result<(), D6StoreError>,
    parent_msg: &str,
) -> Result<(), D6StoreError> {
    let mut active: HashSet<Digest> = HashSet::new();
    let mut stack = vec![AncestryStep::Enter(root.clone())];
    while let Some(step) = stack.pop() {
        match step {
            AncestryStep::Enter(cur) => {
                if seen.contains_key(&cur) {
                    continue;
                }
                if !active.insert(cur.clone()) {
                    return Err(D6StoreError::InvalidInput(format!(
                        "cycle detected in snapshot ancestry at {cur}"
                    )));
                }
                if !(skip_root_lookup && &cur == root)
                    && let Some(oid) = lookup(&cur)?
                {
                    active.remove(&cur);
                    seen.insert(cur.clone(), oid);
                    on_project(&cur, None, oid)?;
                    continue;
                }
                let commit = store.cas().get_commit_object(&cur)?;
                let parents: Vec<Digest> = commit.parents().to_vec();
                stack.push(AncestryStep::Exit(cur, Box::new(commit)));
                for parent in parents.into_iter().rev() {
                    stack.push(AncestryStep::Enter(parent));
                }
            }
            AncestryStep::Exit(cur, commit) => {
                let parent_oids: Vec<GitOid> = commit
                    .parents()
                    .iter()
                    .map(|p| {
                        seen.get(p).copied().ok_or_else(|| {
                            D6StoreError::InvalidInput(format!("{parent_msg} {p} for {cur}"))
                        })
                    })
                    .collect::<Result<_, _>>()?;
                let oid = store.project_commit_object_oid(&commit, &parent_oids)?;
                on_project(&cur, Some(&commit), oid)?;
                active.remove(&cur);
                seen.insert(cur, oid);
            }
        }
    }
    Ok(())
}

fn ensure_snapshot_recorded_in_ledger<L: RefLedger + ?Sized>(
    store: &CasMerkleStore,
    ledger: &L,
    project: &str,
    snapshot_id: &Digest,
    override_at_ms: Option<i64>,
    journal_ts: &HashMap<Digest, i64>,
    oid_cache: &mut HashMap<Digest, GitOid>,
) -> Result<(Digest, GitOid), D6StoreError> {
    if let Some(row) = ledger.get_snapshot(snapshot_id)? {
        oid_cache.insert(snapshot_id.clone(), row.git_oid);
        return Ok((row.id, row.git_oid));
    }
    let mut recorded: HashMap<Digest, GitOid> = HashMap::new();
    let mut canonical_root: Option<Digest> = None;
    walk_ancestry(
        store,
        snapshot_id,
        &mut recorded,
        true,
        |cur| Ok(ledger.get_snapshot(cur)?.map(|row| row.git_oid)),
        |cur, commit, commit_oid| {
            let mut canonical = cur.clone();
            if let Some(commit) = commit {
                let at_ms = (cur == snapshot_id)
                    .then_some(override_at_ms)
                    .flatten()
                    .or_else(|| journal_ts.get(cur).copied())
                    .or_else(|| commit.created_at_ms())
                    .unwrap_or(0);
                canonical = ledger.record_snapshot(
                    cur,
                    &commit_oid,
                    commit.tree(),
                    commit.parents(),
                    project,
                    at_ms,
                )?;
            }
            if cur == snapshot_id {
                canonical_root = Some(canonical);
            }
            oid_cache.insert(cur.clone(), commit_oid);
            Ok(())
        },
        "missing recorded parent snapshot",
    )?;
    let git_oid = recorded.get(snapshot_id).copied().ok_or_else(|| {
        D6StoreError::InvalidInput(format!("failed to record snapshot {snapshot_id} in ledger"))
    })?;
    Ok((
        canonical_root.unwrap_or_else(|| snapshot_id.clone()),
        git_oid,
    ))
}

fn parse_ledger_ref_kind(raw: &str) -> Result<D6RefKind, D6StoreError> {
    match raw {
        "main" => Ok(D6RefKind::Main),
        "branch" => Ok(D6RefKind::Branch),
        "wip" => Ok(D6RefKind::Wip),
        "tag" => Ok(D6RefKind::Tag),
        other => Err(D6StoreError::InvalidInput(format!(
            "unknown refs.journal ref kind {other:?}"
        ))),
    }
}

fn extract_spawn_task_trailer(commit_body: &[u8]) -> Option<i64> {
    String::from_utf8_lossy(commit_body)
        .lines()
        .filter_map(|line| line.trim().strip_prefix("Spawn-Task:")?.trim().parse().ok())
        .next_back()
}

/// Validated GC Fence identity and log sequence alignment status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcFenceStatus {
    /// Active database identity verified against `<cas_root>/.gc-fence`.
    pub binding: GcFenceBinding,
    /// Live PostgreSQL `spawn_ref_log` sequence checked against journal.
    pub pg_latest_ref_seq: u64,
    /// Latest committed `seq` in `<cas_root>/refs.journal`.
    pub journal_latest_seq: u64,
}

/// Bind `store`'s CAS root to `binding` (`<cas_root>/.gc-fence`) idempotently.
pub fn bind_store_gc_fence(
    store: &CasMerkleStore,
    binding: &GcFenceBinding,
) -> Result<(), D6StoreError> {
    Ok(store.cas().bind_gc_fence(binding)?)
}

/// Verify `<cas_root>/.gc-fence` against `live_binding` and assert `pg_latest_ref_seq >= journal_latest_seq`.
pub fn check_gc_fence(
    store: &CasMerkleStore,
    live_binding: &GcFenceBinding,
    pg_latest_ref_seq: u64,
) -> Result<GcFenceStatus, D6StoreError> {
    check_gc_fence_with(store, live_binding, || {
        Ok::<u64, std::convert::Infallible>(pg_latest_ref_seq)
    })
}

/// Verify `<cas_root>/.gc-fence` against `live_binding` while holding `refs.journal.lock`,
/// querying `pg_latest_ref_seq` after acquiring the lock so concurrent writers cannot
/// advance `refs.journal` between the PostgreSQL query and the journal read.
pub fn check_gc_fence_with<F, E>(
    store: &CasMerkleStore,
    live_binding: &GcFenceBinding,
    fetch_pg_seq: F,
) -> Result<GcFenceStatus, D6StoreError>
where
    F: FnOnce() -> Result<u64, E>,
    E: std::fmt::Display,
{
    let _journal_lock = store.lock_refs_journal()?;
    let pg_latest_ref_seq = fetch_pg_seq().map_err(|e| D6StoreError::Ledger(e.to_string()))?;
    let journal_latest_seq = store.cas().latest_seq()?;
    store
        .cas()
        .verify_gc_fence(live_binding, pg_latest_ref_seq, journal_latest_seq)?;
    Ok(GcFenceStatus {
        binding: live_binding.clone(),
        pg_latest_ref_seq,
        journal_latest_seq,
    })
}

fn read_mirror_text(path: &Path) -> Result<Option<String>, D6StoreError> {
    let mut file = match open_regular_nofollow(path) {
        Ok(f) => f,
        Err(D6StoreError::Io(e)) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut text = String::new();
    match file.read_to_string(&mut text) {
        Ok(_) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn mirror_control_entry_metadata(path: &Path) -> Result<Option<fs::Metadata>, D6StoreError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

fn reject_mirror_ref_symlinks(dir: &Path) -> Result<(), D6StoreError> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            return Err(D6StoreError::InvalidInput(format!(
                "mirror ref {} cannot be a symlink",
                path.display()
            )));
        }
        if meta.is_dir() {
            reject_mirror_ref_symlinks(&path)?;
        } else if !meta.is_file() {
            return Err(D6StoreError::InvalidInput(format!(
                "mirror ref {} must be a regular file or directory",
                path.display()
            )));
        }
    }
    Ok(())
}

fn validate_mirror_ref_storage(mirror: &Path) -> Result<(), D6StoreError> {
    let refs = mirror.join("refs");
    if let Some(m) = mirror_control_entry_metadata(&refs)? {
        if m.file_type().is_symlink() || !m.is_dir() {
            return Err(bad_input(format!(
                "mirror refs {} must be a non-symlink directory",
                refs.display()
            )));
        }
        reject_mirror_ref_symlinks(&refs)?;
    }
    let packed = mirror.join("packed-refs");
    if let Some(m) = mirror_control_entry_metadata(&packed)? {
        if m.file_type().is_symlink() || !m.is_file() {
            return Err(bad_input(format!(
                "mirror packed-refs {} must be a non-symlink regular file",
                packed.display()
            )));
        }
        io::copy(&mut open_regular_nofollow(&packed)?, &mut io::sink())?;
    }
    Ok(())
}

fn mirror_root_is_git(mirror: &Path) -> Result<bool, D6StoreError> {
    let Some(m) = mirror_control_entry_metadata(mirror)? else {
        return Ok(false);
    };
    if m.file_type().is_symlink() {
        return Err(bad_input(format!(
            "mirror root {} cannot be a symlink",
            mirror.display()
        )));
    }
    if !m.is_dir() {
        return Ok(false);
    }
    let [head, objects, refs, packed_refs] = ["HEAD", "objects", "refs", "packed-refs"]
        .map(|n| mirror_control_entry_metadata(&mirror.join(n)));
    let (head, objects, refs, packed_refs) = (head?, objects?, refs?, packed_refs?);
    if [&head, &objects, &refs, &packed_refs]
        .into_iter()
        .all(Option::is_none)
    {
        return Ok(false);
    }
    if !head.as_ref().is_some_and(|m| m.file_type().is_file())
        || !objects.as_ref().is_some_and(|m| m.file_type().is_dir())
    {
        return Err(bad_input(format!(
            "damaged mirror {}: HEAD must be a non-symlink regular file and objects a non-symlink directory",
            mirror.display()
        )));
    }
    validate_mirror_ref_storage(mirror)?;
    Ok(true)
}

pub(crate) fn mirror_ref_oids(mirror: &Path) -> Result<HashSet<GitOid>, D6StoreError> {
    if !mirror_root_is_git(mirror)? {
        return Ok(HashSet::new());
    }
    let adapter = GitBorderAdapter::new();
    let mut oids = HashSet::new();
    for rec in adapter.for_each_ref_peeled(mirror, &[], None)? {
        if let Some(oid) = rec.commit_oid(&adapter, mirror, true)? {
            oids.insert(oid);
        }
    }
    if let Some(text) = read_mirror_text(&mirror.join("HEAD"))?
        && !text.trim().starts_with("ref:")
    {
        let output = adapter
            .git_bare(mirror)
            .args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
            .output()?;
        if !output.stderr.is_empty() {
            return Err(git_status_err("rev-parse HEAD^{commit}", &output));
        }
        match output.status.code() {
            Some(0) => {
                let oid = String::from_utf8(output.stdout).map_err(|e| {
                    D6StoreError::InvalidInput(format!("rev-parse returned non-UTF-8 OID: {e}"))
                })?;
                oids.insert(GitOid::parse_hex(oid.trim())?);
            }
            Some(1) => {}
            _ => return Err(git_status_err("rev-parse HEAD^{commit}", &output)),
        }
    }
    Ok(oids)
}

fn cas_has_object_checked(cas: &Store, id: &Digest) -> Result<bool, D6StoreError> {
    match cas.open_object(id) {
        Ok(_) => Ok(true),
        Err(e) if e.is_not_found() => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Collect live reachability roots across ALL projects in `ledger` and run one persistent GC pass
/// protected by `.gc-fence`.
pub fn run_persistent_gc_for_ledger<L: RefLedger + ?Sized>(
    store: &CasMerkleStore,
    ledger: &L,
    live_binding: &GcFenceBinding,
    pg_latest_ref_seq: u64,
    grace: Duration,
) -> Result<PersistentGcReport, D6StoreError> {
    let _journal_lock = store.lock_refs_journal()?;
    let all_refs = ledger.list_refs(None)?;
    let extra = ledger.list_extra_gc_roots_typed()?;
    let mut unique_roots = BTreeSet::new();
    let mut visited = HashSet::new();
    let mut project_names = BTreeSet::new();
    let mut walk_seeds = Vec::new();
    for r in &all_refs {
        unique_roots.insert(r.snapshot.clone());
        project_names.insert(r.project.clone());
        visited.insert(r.snapshot.clone());
        walk_seeds.push(r.snapshot.clone());
    }
    for snap in &extra.snapshots {
        visited.insert(snap.clone());
        walk_seeds.push(snap.clone());
    }
    project_names.extend(ledger.list_projects()?);
    for project in project_names {
        let oids: Vec<GitOid> = mirror_ref_oids(Path::new(&project))?.into_iter().collect();
        if oids.is_empty() {
            continue;
        }
        for row in ledger.recorded_snapshots(&oids)?.into_values() {
            if !visited.insert(row.id.clone()) {
                continue;
            }
            if cas_has_object_checked(store.cas(), &row.id)? {
                unique_roots.insert(row.id.clone());
            }
            walk_seeds.push(row.id);
        }
    }
    let mut closure_nodes: Vec<Digest> = ledger
        .reachable_snapshots(&walk_seeds)?
        .into_iter()
        .filter(|id| visited.insert(id.clone()))
        .collect();
    closure_nodes.sort();
    for ancestor in closure_nodes {
        if cas_has_object_checked(store.cas(), &ancestor)? {
            unique_roots.insert(ancestor);
        }
    }
    let roots: Vec<Digest> = unique_roots.into_iter().collect();
    Ok(store.cas().gc_persistent_with_extra_roots(
        &roots,
        &extra,
        live_binding,
        pg_latest_ref_seq,
        grace,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Scratch;
    use spawn_cas::{CommitOrigin, WorkBoundary, WorkChange};

    #[test]
    fn publish_commit_v2_returns_canonical_snapshot_on_projected_git_oid_collision() {
        let scratch = Scratch::new("cas-merkle-canonical-collision");
        let store = CasMerkleStore::open(scratch.join("cas")).expect("open cas");
        let empty_tree = store.cas().put_empty_tree().expect("put empty tree");
        let ledger = InMemoryRefLedger::new();
        let actor = CommitActor::System {
            id: "canonical-test".to_string(),
        };
        let publish = |ref_name: &str, at_ms: i64, task_id: i64| {
            let intent = CommitIntent {
                origin: CommitOrigin::Work {
                    change: WorkChange::Edit {},
                    boundary: WorkBoundary::Checkpoint {},
                },
                task_id: Some(task_id),
                transcript_ref: None,
                message: "same message".to_string(),
            };
            store
                .publish_commit_v2(
                    &ledger,
                    &PublishCommitV2Request {
                        project: "canonical-project",
                        ref_name,
                        kind: D6RefKind::Branch,
                        expected_ref: None,
                        tree: &empty_tree,
                        parents: &[],
                        actor: &actor,
                        intent: &intent,
                        git_compat_body: None,
                        created_at_ms: at_ms,
                        reason: "canonical.test",
                        landing_task_id: None,
                    },
                )
                .expect("publish commit v2")
        };

        let first = publish("branch-a", 1_000_000, 1);
        let second = publish("branch-b", 1_000_500, 2);
        assert_eq!(first.git_oid, second.git_oid);
        assert_eq!(first.snapshot, second.snapshot);

        let canonical_row = ledger
            .get_snapshot_by_oid(&second.git_oid)
            .expect("get snapshot by oid")
            .expect("canonical row exists");
        assert_eq!(second.snapshot, canonical_row.id);
        assert!(
            ledger
                .get_snapshot(&second.snapshot)
                .expect("get snapshot")
                .is_some()
        );
        assert!(
            ledger
                .cas_ref(
                    "canonical-project",
                    "branch-c",
                    D6RefKind::Branch,
                    None,
                    &second.snapshot,
                    "canonical.test",
                )
                .is_ok()
        );
    }

    #[test]
    fn iterative_snapshot_oid_and_ledger_recording_handle_deep_chain_on_2mib_stack() {
        let handle = std::thread::Builder::new()
            .name("test-cas-merkle-2mib".to_string())
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                const DEPTH: usize = 2_500;
                let scratch = Scratch::new("cas-merkle-deep");
                let store = CasMerkleStore::open(scratch.join("cas")).expect("open cas");
                let empty_tree = store.cas().put_empty_tree().expect("put empty tree");

                let mut chain = Vec::with_capacity(DEPTH);
                for i in 0..DEPTH {
                    let parents = chain.last().cloned().into_iter().collect();
                    let body = format_commit_body(
                        "Bot <bot@local> 1700000000 +0000",
                        "Bot <bot@local> 1700000000 +0000",
                        &format!("commit {i}\n"),
                    );
                    let digest = store
                        .cas()
                        .put_merkle_snapshot_with_barrier(
                            &Snapshot {
                                tree: empty_tree.clone(),
                                parents,
                                commit_body: body,
                            },
                            WriteBarrier::DeferredToSyncStore,
                        )
                        .expect("put snapshot");
                    chain.push(digest);
                }

                let tip = chain.last().expect("non-empty chain");
                let mut seen = HashMap::new();
                let resolved_tip = store
                    .resolve_snapshot_oid_cached(None, tip, &mut seen)
                    .expect("resolve_snapshot_oid_cached succeeds on 2,500-commit chain");
                assert_eq!(seen.len(), DEPTH);

                let ledger = InMemoryRefLedger::new();
                let mut journal_ts = HashMap::new();
                journal_ts.insert(chain[0].clone(), 1_700_000_000_123);
                let mut oid_cache = HashMap::new();
                let (_, recorded_tip) = ensure_snapshot_recorded_in_ledger(
                    &store,
                    &ledger,
                    "deep-test",
                    tip,
                    Some(1_700_000_999_999),
                    &journal_ts,
                    &mut oid_cache,
                )
                .expect("ensure_snapshot_recorded_in_ledger succeeds on 2,500-commit chain");

                assert_eq!(recorded_tip, resolved_tip);
                assert_eq!(oid_cache.len(), DEPTH);
                let root_row = ledger
                    .get_snapshot(&chain[0])
                    .expect("get root")
                    .expect("root recorded");
                assert_eq!(root_row.created_at_ms, 1_700_000_000_123);
                let mid_row = ledger
                    .get_snapshot(&chain[1])
                    .expect("get mid")
                    .expect("mid recorded");
                assert_eq!(mid_row.created_at_ms, 1_700_000_000_000);
                let tip_row = ledger
                    .get_snapshot(tip)
                    .expect("get tip")
                    .expect("tip recorded");
                assert_eq!(tip_row.created_at_ms, 1_700_000_999_999);
                assert_eq!(tip_row.git_oid, resolved_tip);
            })
            .expect("spawn 2 MiB test thread");
        handle.join().expect("2 MiB stack thread panicked");
    }
}

#[cfg(test)]
#[path = "cas_merkle_walk_tests.rs"]
mod walk_tests;
