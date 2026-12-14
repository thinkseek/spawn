//! D6 Phase 4 Step 2 (`#113` Fine Item 7.1–7.3 & Blind-Spot Safeguards #1, #2, #4, #5, #6):
//! `CasMerkleStore` — fail-closed workspace tracked-set scanner, in-memory cached
//! `O(|diff| + depth)` Merkle updates, 4-step atomic durability publishing
//! (`cas.sync_store` -> PG `spawn_snapshots`/`spawn_refs` -> `fsync` `refs.journal`),
//! and Layer 0 materialization without `0444` CAS hard-links.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::{self, BufReader, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use spawn_cas::{
    CasError, CommitActor, CommitIntent, CommitObject, CommitV2, Digest, ExtraGcRoots,
    GIT_POINTER_THRESHOLD, GcFenceBinding, GitOid, GitOidCache, GitOidMemo, JournalEntry, NS_BLOB,
    OnDamage, PersistentGcReport, Snapshot, Store, Tree, TreeEntry, TreeEntryKind, TreeMutation,
    WriteBarrier, empty_tree_digest, git_commit_oid_of_tree_oid, is_valid_entry_name,
    project_blob_oid, project_tree_oid_with_io, sha256_of, sha256_reader,
};

use crate::canonical_root;
use crate::tree_path::TreePath;
use crate::workspace_rules::{ENGINE_RUNTIME_FILES, LARGE_FILE_TRAILER};

mod changed;

/// Root-level build directories excluded from D6 workspace checkpoints
/// unless tracked in both `base_tree` and `main_tree`.
pub const BUILD_OUTPUT: [&str; 2] = ["target", ".spawn"];

/// Exclusive OS-level `flock` guard serializing PostgreSQL `RefLedger` ref writes
/// alongside `<cas_root>/refs.journal` appends and reconciliation across threads and processes.
///
/// PR#399 R3 F2c: the lock is unified onto spawn-cas's single outer lock at
/// `<cas_root>/refs.journal.lock` ([`spawn_cas::REFS_JOURNAL_LOCK`]); the
/// host's legacy `.refs-journal.lock` name is no longer opened. The inner
/// guard owns the `File` whose flock is held for the guard's lifetime.
pub struct RefsJournalLock {
    /// The spawn-cas guard owning the locked `File`; held only for its
    /// `Drop` (flock release), hence the underscore name.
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
    /// An object of a recorded snapshot's content is absent from this CAS
    /// (a fresh root sharing a ledger, a native `spawn-commit-v2` Git cannot
    /// rebuild, a tree or blob removed under a kept envelope).
    MissingSnapshotObject {
        /// Project whose import or use needs the object.
        project: String,
        /// Git ref or revision that names (or reaches) the commit.
        reference: String,
        /// Deterministic 40-hex Git commit OID.
        git_oid: String,
        /// Recorded `sha256:<64 hex>` snapshot digest.
        snapshot: String,
        /// The absent object: the snapshot's own envelope (`snapshot`), or a
        /// tree, subtree, blob or chunk of its content.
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
    /// The project whose import recorded this content. The row is shared
    /// storage: it grants nothing, and each caller is authorized against
    /// its own project (refs, source history, task binding).
    pub project: String,
    /// Creation timestamp in Unix epoch milliseconds.
    pub created_at_ms: i64,
}

/// One snapshot row for [`RefLedger::record_snapshots`]: the fields
/// [`RefLedger::record_snapshot`] takes, grouped so a whole import can be
/// recorded in one call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRecord {
    /// Canonical `sha256:<64 hex>` snapshot digest.
    pub id: Digest,
    /// Deterministic 40-hex projected Git commit OID.
    pub git_oid: GitOid,
    /// Canonical `spawn-tree-v1` root digest.
    pub tree: Digest,
    /// Parent snapshot digests in Git first-parent order.
    pub parents: Vec<Digest>,
    /// The project whose import records the row.
    pub project: String,
    /// Creation timestamp in Unix epoch milliseconds.
    pub created_at_ms: i64,
}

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

/// Hexagonal transactional ref & snapshot ledger abstraction (implemented over
/// `spawn-postgres` in callers/tests, keeping `spawn-host` decoupled from PG drivers).
pub trait RefLedger {
    /// Idempotently record a snapshot row (`spawn_snapshots`) and return the
    /// canonical snapshot id.
    ///
    /// The returned id may differ from `id` when a concurrent writer already
    /// recorded the same Git commit (`git_oid`, `tree`, `parents`) under
    /// another digest; callers must reference the returned id in subsequent
    /// ref moves so `spawn_refs.snapshot` foreign keys hold. A snapshot is
    /// its content: `project` (like `created_at_ms`) is first-writer
    /// metadata, and another project recording the same content gets the
    /// canonical id, never a refusal.
    fn record_snapshot(
        &self,
        id: &Digest,
        git_oid: &GitOid,
        tree: &Digest,
        parents: &[Digest],
        project: &str,
        created_at_ms: i64,
    ) -> Result<Digest, D6StoreError>;

    /// Idempotently record `rows`, returning the canonical id of each row in
    /// the input order.
    ///
    /// An id may differ from the row's when a concurrent writer already
    /// recorded the same Git commit under another digest, exactly as
    /// [`RefLedger::record_snapshot`] answers; callers check each returned id
    /// against the row they asked for. A ledger with a batched write overrides
    /// this, so recording a whole import never costs a round trip per commit.
    ///
    /// A row whose parent is another row of `rows` answered under another
    /// id is refused by the private `remapped_parent_error` helper: it would
    /// record a parent digest that is no row. A batched override refuses the
    /// whole batch, recording nothing; this default records the rows before
    /// it.
    ///
    /// This default records one row at a time, so it learns a parent's
    /// canonical id only once that parent is recorded: a parent within
    /// `rows` must come before its children (an import's history order).
    /// A row naming itself or a later row of `rows` as its parent is
    /// refused (`InvalidInput`) before any row is recorded.
    fn record_snapshots(&self, rows: &[SnapshotRecord]) -> Result<Vec<Digest>, D6StoreError> {
        let in_batch: HashSet<&Digest> = rows.iter().map(|row| &row.id).collect();
        let mut seen: HashSet<&Digest> = HashSet::with_capacity(rows.len());
        for row in rows {
            if let Some(parent) = row.parents.iter().find(|&parent| {
                *parent == row.id || (in_batch.contains(parent) && !seen.contains(parent))
            }) {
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
                .find_map(|parent| remapped.get(parent).map(|canonical| (parent, canonical)))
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
    ///
    /// GC must inspect mirror refs for snapshot-only projects as well as
    /// projects that currently own a D6 ref. Ledgers with a snapshot table
    /// override this to include those rows.
    fn list_projects(&self) -> Result<Vec<String>, D6StoreError> {
        let projects: BTreeSet<String> = self
            .list_refs(None)?
            .into_iter()
            .map(|reference| reference.project)
            .collect();
        Ok(projects.into_iter().collect())
    }

    /// Extra content roots pinned by ledger-specific durable records that are
    /// not themselves `spawn_refs` snapshots.
    ///
    /// PR#399 R2 P1 #2: remote checkpoint rows pin five digest columns
    /// (snapshot, tree, parent snapshot, context bundle, transcript tail);
    /// the PostgreSQL ledger overrides this to return them. Persistent GC
    /// expands each root like a tree File entry (standalone blob plus its
    /// chunk-index → chunks closure). The default is empty so in-memory and
    /// test ledgers keep the ref-root-only behavior.
    fn list_extra_gc_roots(&self) -> Result<Vec<Digest>, D6StoreError> {
        Ok(Vec::new())
    }

    /// Typed extra GC roots (PR#399 R3 F2a): the five remote-checkpoint
    /// digest columns classified as snapshots / trees / blobs so the
    /// reachability walk expands commit chains and nested tree entries
    /// instead of treating every column as a shallow standalone blob root.
    ///
    /// The default is empty; the PostgreSQL-backed ledgers override this
    /// with the classified `spawn_remote_checkpoints` columns. The flat
    /// [`RefLedger::list_extra_gc_roots`] remains for callers/tests that want
    /// the unclassified digest list.
    fn list_extra_gc_roots_typed(&self) -> Result<ExtraGcRoots, D6StoreError> {
        Ok(ExtraGcRoots::default())
    }

    /// Retire all live refs for `project` when rolling back from D6 back to Git.
    ///
    /// Preserves recorded snapshots and append-only history while releasing
    /// live ref ownership back to Git so Git may advance `main` (and add/delete
    /// branches or tags) and a later re-cutover can cleanly re-bootstrap refs
    /// without weakening runtime [`RefLedger::land_main_ref`] gate enforcement.
    ///
    /// Returns the number of retired live refs.
    fn retire_project_refs(&self, _project: &str, _reason: &str) -> Result<usize, D6StoreError> {
        Ok(0)
    }

    /// The snapshots among `git_oids` already recorded, by Git OID.
    ///
    /// A projected Git OID names the content, and a snapshot is recorded
    /// once however many projects' refs name it: the project a row was
    /// first recorded for does not keep another project from reusing it.
    /// An import asks this once for a whole repository; a ledger with a
    /// batched query overrides it, so the answer never costs a round trip
    /// per commit.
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

    /// Fetch the snapshot rows for `ids` in one logical batch, keyed by
    /// canonical snapshot digest. Duplicate ids are queried once; ids with no
    /// row are simply absent from the map.
    ///
    /// The default issues one [`RefLedger::get_snapshot`] per id; a ledger
    /// backed by a database overrides this with a single `id = ANY(...)`
    /// query so a level of the D6 graph never costs a round trip per node.
    fn snapshots_by_ids(
        &self,
        ids: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        let mut rows = HashMap::with_capacity(ids.len());
        for id in ids {
            if rows.contains_key(id) {
                continue;
            }
            if let Some(row) = self.get_snapshot(id)? {
                rows.insert(id.clone(), row);
            }
        }
        Ok(rows)
    }

    /// Whether `target` is a root or reachable from any root by following
    /// snapshot parents. Cycle-safe BFS over ledger rows: a parent digest
    /// with no row is a dead end (it is still compared as a node).
    ///
    /// Database-backed ledgers override this with a single recursive CTE
    /// (`UNION` dedup, no depth column) so an ancestry question over a
    /// thousands-commit chain is one query instead of one per commit.
    fn snapshot_reaches(&self, roots: &[Digest], target: &Digest) -> Result<bool, D6StoreError> {
        if roots.is_empty() {
            return Ok(false);
        }
        let mut seen: HashSet<Digest> = HashSet::new();
        let mut queue: VecDeque<Digest> = VecDeque::new();
        for root in roots {
            if root == target {
                return Ok(true);
            }
            if seen.insert(root.clone()) {
                queue.push_back(root.clone());
            }
        }
        while let Some(id) = queue.pop_front() {
            if id == *target {
                return Ok(true);
            }
            if let Some(row) = self.get_snapshot(&id)? {
                for parent in row.parents {
                    if seen.insert(parent.clone()) {
                        queue.push_back(parent);
                    }
                }
            }
        }
        Ok(false)
    }

    /// Every digest in the transitive parent closure of `roots`: the roots
    /// themselves plus every parent digest referenced by a reachable row,
    /// including dangling parent digests that have no snapshot row.
    ///
    /// The default is a cycle-safe BFS via [`RefLedger::get_snapshot`];
    /// database ledgers override with one recursive CTE.
    fn reachable_snapshots(&self, roots: &[Digest]) -> Result<HashSet<Digest>, D6StoreError> {
        let mut reached: HashSet<Digest> = HashSet::new();
        let mut queue: VecDeque<Digest> = VecDeque::new();
        for root in roots {
            if reached.insert(root.clone()) {
                queue.push_back(root.clone());
            }
        }
        while let Some(id) = queue.pop_front() {
            if let Some(row) = self.get_snapshot(&id)? {
                for parent in row.parents {
                    if reached.insert(parent.clone()) {
                        queue.push_back(parent);
                    }
                }
            }
        }
        Ok(reached)
    }

    /// The snapshot rows present in the ledger for the transitive parent
    /// closure of `roots`, keyed by canonical digest. Dangling parent
    /// digests (no row) are omitted; see [`RefLedger::reachable_snapshots`]
    /// for the full id closure.
    ///
    /// The default walks one row at a time; database ledgers override with a
    /// single recursive CTE joined back to the snapshot table.
    fn reachable_snapshot_rows(
        &self,
        roots: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        let mut rows: HashMap<Digest, LedgerSnapshot> = HashMap::new();
        let mut seen: HashSet<Digest> = HashSet::new();
        let mut queue: VecDeque<Digest> = VecDeque::new();
        for root in roots {
            if seen.insert(root.clone()) {
                queue.push_back(root.clone());
            }
        }
        while let Some(id) = queue.pop_front() {
            if let Some(row) = self.get_snapshot(&id)? {
                for parent in &row.parents {
                    if seen.insert(parent.clone()) {
                        queue.push_back(parent.clone());
                    }
                }
                rows.insert(id.clone(), row);
            }
        }
        Ok(rows)
    }
}

/// The refusal of `row`, which names as its parent `parent`, a row of the
/// same batch the ledger answered as `canonical` (the commit recorded
/// already under another digest: a native `spawn-commit-v2`, or a
/// concurrent writer's row). Recording `row` would record a parent digest
/// that is no row; its writer rebuilds it on `canonical`.
fn remapped_parent_error(
    row: &SnapshotRecord,
    parent: &Digest,
    canonical: &Digest,
) -> D6StoreError {
    D6StoreError::Ledger(format!(
        "snapshot {} (git_oid {}) names parent {parent}, which the ledger records as {canonical}",
        row.id, row.git_oid
    ))
}

/// Refuse a batch in which a row names as its parent another row of the
/// batch that `ids` answered under another id ([`remapped_parent_error`]).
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
            .find_map(|parent| remapped.get(parent).map(|canonical| (parent, *canonical)))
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
    /// The row recorded under `id`, here or in `staged` (the rows a batch
    /// recorded before this one).
    fn snapshot<'a>(&'a self, staged: &'a Self, id: &Digest) -> Option<&'a LedgerSnapshot> {
        staged.snapshots.get(id).or_else(|| self.snapshots.get(id))
    }

    /// The id recording `row` answers, as `spawn_snapshot_record` does,
    /// with `staged` counted as recorded: `Some` for content recorded
    /// already (under `row.id`, or under another id for the same Git
    /// commit), `None` for a new row, and an error for conflicting content.
    fn recorded_id(
        &self,
        staged: &Self,
        row: &SnapshotRecord,
    ) -> Result<Option<Digest>, D6StoreError> {
        if let Some(existing) = self.snapshot(staged, &row.id) {
            // `project` and `created_at_ms` are first-writer-wins metadata
            // (mirrors SQL): a snapshot is its content.
            if existing.git_oid == row.git_oid
                && existing.tree == row.tree
                && existing.parents == row.parents
            {
                return Ok(Some(existing.id.clone()));
            }
            return Err(D6StoreError::Ledger(format!(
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
            _ => Err(D6StoreError::Ledger(format!(
                "git_oid {} already mapped to snapshot {other}",
                row.git_oid
            ))),
        }
    }
}

/// Pure in-memory [`RefLedger`] mirroring SQL CAS/idempotency/main-protection semantics
/// for deterministic unit testing without PostgreSQL.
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
            .ok_or_else(|| D6StoreError::Ledger(format!("no id recorded for snapshot {id}")))
    }

    /// All of `rows` or none, as PostgreSQL's one transaction: each row is
    /// checked against the recorded rows and the ones staged before it, and
    /// the staged rows are recorded only when no row names as its parent a
    /// row answered under another id (the private `refuse_remapped_parents`
    /// guard).
    fn record_snapshots(&self, rows: &[SnapshotRecord]) -> Result<Vec<Digest>, D6StoreError> {
        if rows.iter().any(|row| row.project.trim().is_empty()) {
            return Err(D6StoreError::Ledger(
                "project must be non-empty".to_string(),
            ));
        }
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut staged = InMemoryState::default();
        let mut ids = Vec::with_capacity(rows.len());
        for row in rows {
            let id = if let Some(id) = guard.recorded_id(&staged, row)? {
                id
            } else {
                staged.by_oid.insert(row.git_oid, row.id.clone());
                staged.snapshots.insert(
                    row.id.clone(),
                    LedgerSnapshot {
                        id: row.id.clone(),
                        git_oid: row.git_oid,
                        tree: row.tree.clone(),
                        parents: row.parents.clone(),
                        project: row.project.clone(),
                        created_at_ms: row.created_at_ms,
                    },
                );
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
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard.snapshots.get(id).cloned())
    }

    fn get_snapshot_by_oid(
        &self,
        git_oid: &GitOid,
    ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard
            .by_oid
            .get(git_oid)
            .and_then(|id| guard.snapshots.get(id))
            .cloned())
    }

    /// Batch lookup under a single lock: one traversal of the map instead of
    /// one lock + clone per id.
    fn snapshots_by_ids(
        &self,
        ids: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut rows = HashMap::with_capacity(ids.len());
        for id in ids {
            if let Some(row) = guard.snapshots.get(id) {
                rows.insert(id.clone(), row.clone());
            }
        }
        Ok(rows)
    }

    /// Cycle-safe parent walk under one lock, matching the recursive CTE's
    /// `UNION` dedup semantics (dangling parent ids are nodes but dead ends).
    fn snapshot_reaches(&self, roots: &[Digest], target: &Digest) -> Result<bool, D6StoreError> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if roots.is_empty() {
            return Ok(false);
        }
        let mut seen: HashSet<Digest> = HashSet::new();
        let mut queue: VecDeque<Digest> = VecDeque::new();
        for root in roots {
            if root == target {
                return Ok(true);
            }
            if seen.insert(root.clone()) {
                queue.push_back(root.clone());
            }
        }
        while let Some(id) = queue.pop_front() {
            if id == *target {
                return Ok(true);
            }
            if let Some(row) = guard.snapshots.get(&id) {
                for parent in &row.parents {
                    if seen.insert(parent.clone()) {
                        queue.push_back(parent.clone());
                    }
                }
            }
        }
        Ok(false)
    }

    /// Full transitive id closure under one lock, including dangling parents.
    fn reachable_snapshots(&self, roots: &[Digest]) -> Result<HashSet<Digest>, D6StoreError> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut reached: HashSet<Digest> = HashSet::new();
        let mut queue: VecDeque<Digest> = VecDeque::new();
        for root in roots {
            if reached.insert(root.clone()) {
                queue.push_back(root.clone());
            }
        }
        while let Some(id) = queue.pop_front() {
            if let Some(row) = guard.snapshots.get(&id) {
                for parent in &row.parents {
                    if reached.insert(parent.clone()) {
                        queue.push_back(parent.clone());
                    }
                }
            }
        }
        Ok(reached)
    }

    /// Rows for the transitive closure that are present, under one lock.
    fn reachable_snapshot_rows(
        &self,
        roots: &[Digest],
    ) -> Result<HashMap<Digest, LedgerSnapshot>, D6StoreError> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut rows: HashMap<Digest, LedgerSnapshot> = HashMap::new();
        let mut seen: HashSet<Digest> = HashSet::new();
        let mut queue: VecDeque<Digest> = VecDeque::new();
        for root in roots {
            if seen.insert(root.clone()) {
                queue.push_back(root.clone());
            }
        }
        while let Some(id) = queue.pop_front() {
            if let Some(row) = guard.snapshots.get(&id) {
                for parent in &row.parents {
                    if seen.insert(parent.clone()) {
                        queue.push_back(parent.clone());
                    }
                }
                rows.insert(id.clone(), row.clone());
            }
        }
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
            return Err(D6StoreError::Ledger(
                "main refs must advance via land_main_ref".to_string(),
            ));
        }
        if project.trim().is_empty() || name.trim().is_empty() {
            return Err(D6StoreError::Ledger(
                "project and name must be non-empty".to_string(),
            ));
        }
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.snapshots.contains_key(new_snapshot) {
            return Err(D6StoreError::Ledger(format!(
                "snapshot {new_snapshot} does not exist"
            )));
        }
        let key = (project.to_string(), name.to_string());
        if let Some(existing) = guard.refs.get(&key) {
            if existing.kind == D6RefKind::Main {
                return Err(D6StoreError::Ledger(
                    "existing main ref cannot move via cas_ref".to_string(),
                ));
            }
            if existing.kind != kind {
                return Err(D6StoreError::Ledger(format!(
                    "ref kind mismatch: existing {:?}, requested {:?}",
                    existing.kind, kind
                )));
            }
            if expected != Some(&existing.snapshot) {
                return Err(D6StoreError::Ledger(format!(
                    "ref CAS mismatch on ({project}, {name})"
                )));
            }
        } else if expected.is_some() {
            return Err(D6StoreError::Ledger(format!(
                "ref ({project}, {name}) does not exist"
            )));
        }
        guard.next_seq += 1;
        let seq = guard.next_seq;
        guard.refs.insert(
            key,
            LedgerRef {
                project: project.to_string(),
                name: name.to_string(),
                kind,
                snapshot: new_snapshot.clone(),
                updated_at_ms: i64::try_from(seq).unwrap_or(i64::MAX),
            },
        );
        Ok(seq)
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
        if project.trim().is_empty() || name.trim().is_empty() {
            return Err(D6StoreError::Ledger(
                "project and name must be non-empty".to_string(),
            ));
        }
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.snapshots.contains_key(new_snapshot) {
            return Err(D6StoreError::Ledger(format!(
                "snapshot {new_snapshot} does not exist"
            )));
        }
        let key = (project.to_string(), name.to_string());
        match expected_base {
            None => {
                if task_id.is_some() {
                    return Err(D6StoreError::Ledger(
                        "bootstrapping main ref requires task_id = None".to_string(),
                    ));
                }
                if guard.refs.contains_key(&key) {
                    return Err(D6StoreError::Ledger(format!(
                        "main ref ({project}, {name}) already exists"
                    )));
                }
            }
            Some(base) => {
                if task_id.is_none() {
                    return Err(D6StoreError::Ledger(
                        "advancing main ref requires accepted task_id".to_string(),
                    ));
                }
                if !guard.snapshots.contains_key(base) {
                    return Err(D6StoreError::Ledger(format!(
                        "expected base snapshot {base} does not exist"
                    )));
                }
                let existing = guard.refs.get(&key).ok_or_else(|| {
                    D6StoreError::Ledger(format!("main ref ({project}, {name}) does not exist"))
                })?;
                if existing.kind != D6RefKind::Main {
                    return Err(D6StoreError::Ledger("ref kind is not main".to_string()));
                }
                if &existing.snapshot != base {
                    return Err(D6StoreError::Ledger(format!(
                        "main ref CAS mismatch on ({project}, {name})"
                    )));
                }
            }
        }
        guard.next_seq += 1;
        let seq = guard.next_seq;
        guard.refs.insert(
            key,
            LedgerRef {
                project: project.to_string(),
                name: name.to_string(),
                kind: D6RefKind::Main,
                snapshot: new_snapshot.clone(),
                updated_at_ms: i64::try_from(seq).unwrap_or(i64::MAX),
            },
        );
        Ok(seq)
    }

    fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard
            .refs
            .values()
            .filter(|r| project.is_none_or(|p| r.project == p))
            .cloned()
            .collect())
    }

    fn list_projects(&self) -> Result<Vec<String>, D6StoreError> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let projects: BTreeSet<String> = guard
            .refs
            .values()
            .map(|reference| reference.project.clone())
            .chain(
                guard
                    .snapshots
                    .values()
                    .map(|snapshot| snapshot.project.clone()),
            )
            .collect();
        Ok(projects.into_iter().collect())
    }

    fn retire_project_refs(&self, project: &str, _reason: &str) -> Result<usize, D6StoreError> {
        if project.trim().is_empty() {
            return Err(D6StoreError::Ledger(
                "project must be non-empty".to_string(),
            ));
        }
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let keys: Vec<(String, String)> = guard
            .refs
            .keys()
            .filter(|(p, _)| p == project)
            .cloned()
            .collect();
        let retired = keys.len();
        for key in keys {
            guard.refs.remove(&key);
        }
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
    /// Verbatim raw Git commit body (headers after `tree`/`parent` + blank line + message).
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
    /// Expected prior commit/snapshot on this ref (`None` when creating or bootstrapping).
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

/// Workspace tracking & ignore policy enforcing D6 Safeguard #1 (fail-closed tracked set).
#[derive(Debug, Clone, Default)]
pub struct TrackedSetPolicy<'a> {
    /// Base snapshot tree (paths tracked here survive `.gitignore` unless excluded).
    pub base_tree: Option<&'a Digest>,
    /// Mainline tree (required alongside `base_tree` to retain `ENGINE_RUNTIME_FILES` / `BUILD_OUTPUT`).
    pub main_tree: Option<&'a Digest>,
    /// Optional additional ignore files evaluated alongside `.git/info/exclude` (e.g. global excludes).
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

/// Format standard raw Git commit body bytes (`author` + `committer` + `\n` + message)
/// matching `git commit-tree` and `spawn-snapshot-v1`.
pub fn format_commit_body(author_line: &str, committer_line: &str, message: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(author_line.len() + committer_line.len() + message.len() + 24);
    out.extend_from_slice(b"author ");
    out.extend_from_slice(author_line.as_bytes());
    out.extend_from_slice(b"\ncommitter ");
    out.extend_from_slice(committer_line.as_bytes());
    out.extend_from_slice(b"\n\n");
    out.extend_from_slice(message.as_bytes());
    out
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
    if trimmed.is_empty() {
        "spawn".to_string()
    } else {
        trimmed.to_string()
    }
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
    let trimmed = cleaned.trim_matches(|ch| ch == '.' || ch == '_');
    if trimmed.is_empty() {
        "actor".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Deterministically synthesize edge Git commit body bytes (`author` + `committer` + `\n\n` +
/// message) from any [`CommitObject`] (`V1` body verbatim; `V2` `git_compat_body` if attached,
/// else synthesized cleanly from typed `actor`, `at_ms`, and `intent.message`).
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

struct MutexOidMemo<'a>(&'a Mutex<GitOidCache>);

impl GitOidMemo for MutexOidMemo<'_> {
    fn get_tree(&self, digest: &Digest) -> Option<GitOid> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .trees
            .get(digest)
            .copied()
    }

    fn get_blob(&self, digest: &Digest) -> Option<GitOid> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .blobs
            .get(digest)
            .copied()
    }

    fn put_tree(&mut self, digest: &Digest, oid: GitOid) {
        let mut cache = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.trees.len() >= CAS_OID_CACHE_CAP && !cache.trees.contains_key(digest) {
            cache.trees.clear();
        }
        cache.trees.insert(digest.clone(), oid);
    }

    fn put_blob(&mut self, digest: &Digest, oid: GitOid) {
        let mut cache = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.blobs.len() >= CAS_OID_CACHE_CAP && !cache.blobs.contains_key(digest) {
            cache.blobs.clear();
        }
        cache.blobs.insert(digest.clone(), oid);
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
///
/// Separate sets keep a tree digest from suppressing verification of a blob
/// with the same digest.
#[derive(Debug, Default)]
pub struct VerifiedCasObjects {
    trees: HashSet<Digest>,
    blobs: HashSet<Digest>,
}

fn is_recoverable_blob_damage(error: &CasError) -> bool {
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

    /// Path to the unified outer refs-journal lock at
    /// `<cas_root>/refs.journal.lock`, serializing ledger ref updates with
    /// `refs.journal` appends, checkpoint installs and persistent GC roots.
    pub fn refs_journal_lock_path(&self) -> PathBuf {
        self.cas.refs_journal_lock_path()
    }

    /// Acquire an exclusive OS-level `flock` covering CAS chunk-index
    /// install, PG `RefLedger` ref writes and `refs.journal`
    /// appends/reconciliation (must be acquired BEFORE any PG `cas_ref` call
    /// and across the checkpoint closure verification + commit).
    pub fn lock_refs_journal(&self) -> Result<RefsJournalLock, D6StoreError> {
        Ok(RefsJournalLock {
            _inner: self.cas.lock_refs_journal()?,
        })
    }

    /// Store a byte slice into the persistent `blob` namespace (`NS_BLOB`),
    /// transparently FastCDC-chunking payloads `> 4 MiB`.
    pub fn put_bytes_blob(&self, bytes: &[u8]) -> Result<(Digest, u64), D6StoreError> {
        if bytes.len() <= spawn_cas::CHUNK_MAX {
            let hashed = spawn_cas::HashedBytes::sha256(bytes);
            return self.put_small_hashed_bytes(&hashed);
        }
        let mut cursor = bytes;
        let stored = self.cas.put_blob(NS_BLOB, &mut cursor)?;
        Ok((stored.digest, stored.size))
    }

    /// Store an already-hashed `<= CHUNK_MAX` byte payload into `NS_BLOB`.
    pub(crate) fn put_small_hashed_bytes(
        &self,
        hashed: &spawn_cas::HashedBytes<'_>,
    ) -> Result<(Digest, u64), D6StoreError> {
        Ok(self.cas.put_small_hashed_bytes(NS_BLOB, hashed)?)
    }

    /// Store an already-hashed `<= CHUNK_MAX` byte payload into `NS_BLOB` with
    /// durability deferred to the enclosing [`Store::sync_store`] barrier.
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

    /// Store a workspace file opened `O_NOFOLLOW | O_NONBLOCK` into `NS_BLOB`.
    pub(crate) fn put_file_blob(&self, path: &Path) -> Result<(Digest, u64), D6StoreError> {
        let file = open_regular_nofollow(path)?;
        let mut reader = BufReader::new(file);
        let stored = self.cas.put_blob(NS_BLOB, &mut reader)?;
        Ok((stored.digest, stored.size))
    }

    /// The first object of a snapshot's content this CAS lacks, or `None`
    /// when it holds every one: the envelope `snapshot`, its root `tree`,
    /// then every subtree, blob and chunk under it (P1-2). A mount reads all
    /// of them, so a snapshot whose envelope and root tree survive is still
    /// unusable when a deeper object is gone. A damaged tree (one that does
    /// not hash to its digest) is removed by its read and counts as absent.
    /// `complete` remembers trees and blobs found whole, separately by
    /// object kind: one import's commits share most of their subtrees, so a
    /// caller that checks many snapshots passes the same cache and reads each
    /// object once.
    pub fn missing_object(
        &self,
        snapshot: &Digest,
        tree: &Digest,
        complete: &mut VerifiedCasObjects,
    ) -> Result<Option<Digest>, D6StoreError> {
        match self.cas.get_commit_object(snapshot) {
            Ok(_) => {}
            Err(error)
                if error.is_not_found()
                    || error.is_mismatch()
                    || matches!(&error, CasError::TooLarge { .. } | CasError::BadFormat(_)) =>
            {
                return Ok(Some(snapshot.clone()));
            }
            Err(error) => return Err(error.into()),
        }
        self.missing_in_tree(tree, complete)
    }

    fn missing_in_tree(
        &self,
        tree: &Digest,
        complete: &mut VerifiedCasObjects,
    ) -> Result<Option<Digest>, D6StoreError> {
        // The empty tree needs no object ([`Self::read_tree_cached`]).
        if complete.trees.contains(tree) || *tree == empty_tree_digest() {
            return Ok(None);
        }
        match self.cas.open_object(tree) {
            Ok(_) => {}
            Err(error)
                if error.is_not_found()
                    || error.is_mismatch()
                    || matches!(&error, CasError::TooLarge { .. } | CasError::BadFormat(_)) =>
            {
                return Ok(Some(tree.clone()));
            }
            Err(error) => return Err(error.into()),
        }
        // Read the tree from disk rather than trusting a cache entry: the
        // object may have been removed or damaged since it was cached.
        let node = match self.cas.read_tree(tree) {
            Ok(node) => node,
            Err(error)
                if error.is_not_found()
                    || error.is_mismatch()
                    || matches!(&error, CasError::TooLarge { .. } | CasError::BadFormat(_)) =>
            {
                return Ok(Some(tree.clone()));
            }
            Err(error) => return Err(error.into()),
        };
        for entry in &node.entries {
            // A gitlink names a commit of another repository, never an object here.
            let Some(digest) = entry.digest() else {
                continue;
            };
            let missing = if entry.kind == TreeEntryKind::Dir {
                self.missing_in_tree(&digest, complete)?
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

    /// A blob is one object, or a chunk index and its chunks (past the
    /// chunk size): the absent one of them, if any.
    fn missing_blob(
        &self,
        blob: &Digest,
        complete: &mut VerifiedCasObjects,
    ) -> Result<Option<Digest>, D6StoreError> {
        if complete.blobs.contains(blob) {
            return Ok(None);
        }
        match self.cas.open_object(blob) {
            Ok(_) => match self.cas.stream_blob(blob, &mut io::sink()) {
                Ok(_) => {}
                Err(error) if is_recoverable_blob_damage(&error) => {
                    return Ok(Some(blob.clone()));
                }
                Err(error) => return Err(error.into()),
            },
            Err(error) if error.is_not_found() => {
                // `open_object` looks for the whole-object path. A chunked
                // blob has only its index there, so validate the index and the
                // complete chunk closure rather than assuming absence.
                let index = match self.cas.read_chunk_index(blob) {
                    Ok(index) => index,
                    Err(error) if is_recoverable_blob_damage(&error) => {
                        return Ok(Some(blob.clone()));
                    }
                    Err(error) => return Err(error.into()),
                };
                let declared_sum = index
                    .chunks
                    .iter()
                    .try_fold(0_u64, |sum, chunk| sum.checked_add(u64::from(chunk.len)));
                if index.file_size > spawn_cas::MAX_VERIFIED_CHUNKED_FILE_BYTES
                    || declared_sum != Some(index.file_size)
                {
                    return Ok(Some(blob.clone()));
                }
                match self.cas.stream_blob(blob, &mut io::sink()) {
                    Ok(_) => {}
                    Err(error) if is_recoverable_blob_damage(&error) => {
                        return Ok(Some(blob.clone()));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) if error.is_mismatch() => return Ok(Some(blob.clone())),
            Err(error) => return Err(error.into()),
        }
        complete.blobs.insert(blob.clone());
        Ok(None)
    }

    /// Read and decode a canonical `spawn-tree-v1` object through the immutable in-memory cache.
    pub fn read_tree_cached(&self, digest: &Digest) -> Result<Tree, D6StoreError> {
        self.read_tree_cached_with(digest, OnDamage::Remove)
    }

    /// [`read_tree_cached`](Self::read_tree_cached), with a damaged tree
    /// object removed or kept as `on_damage` says.
    pub fn read_tree_cached_with(
        &self,
        digest: &Digest,
        on_damage: OnDamage,
    ) -> Result<Tree, D6StoreError> {
        self.read_tree_arc_with(digest, on_damage)
            .map(|arc| (*arc).clone())
    }

    /// Read and decode a canonical `spawn-tree-v1` node sharing an `Arc<Tree>`
    /// from the bounded in-memory cache without cloning `entries`.
    pub(crate) fn read_tree_arc(&self, digest: &Digest) -> Result<Arc<Tree>, D6StoreError> {
        self.read_tree_arc_with(digest, OnDamage::Remove)
    }

    pub(crate) fn read_tree_arc_with(
        &self,
        digest: &Digest,
        on_damage: OnDamage,
    ) -> Result<Arc<Tree>, D6StoreError> {
        if let Some(cached) = self
            .tree_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(digest)
            .cloned()
        {
            return Ok(cached);
        }
        let tree = if *digest == empty_tree_digest() && !self.cas.has(digest) {
            Tree::default()
        } else {
            self.cas.read_tree_with(digest, on_damage)?
        };
        let arc = Arc::new(tree);
        let mut guard = self
            .tree_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() >= CAS_TREE_CACHE_CAP && !guard.contains_key(digest) {
            guard.clear();
        }
        guard.insert(digest.clone(), Arc::clone(&arc));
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
        let mut guard = self
            .tree_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() >= CAS_TREE_CACHE_CAP && !guard.contains_key(&digest) {
            guard.clear();
        }
        guard.insert(digest.clone(), Arc::new(tree.clone()));
        Ok(digest)
    }

    /// Record a pre-computed Git blob OID for CAS `blob` without holding
    /// the cache mutex across disk I/O.
    pub(crate) fn cache_blob_git_oid(&self, blob: &Digest, oid: GitOid) {
        let mut memo = MutexOidMemo(&self.oid_cache);
        memo.put_blob(blob, oid);
    }

    /// Project a tree digest to its deterministic 40-hex Git tree OID.
    pub fn project_tree_oid(&self, tree: &Digest) -> Result<GitOid, D6StoreError> {
        let mut memo = MutexOidMemo(&self.oid_cache);
        let mut read_tree = |digest: &Digest| self.read_tree_arc(digest);
        let mut compute_blob =
            |digest: &Digest, size: u64| Ok(project_blob_oid(&self.cas, digest, size)?);
        project_tree_oid_with_io(tree, &mut memo, &mut read_tree, &mut compute_blob)
    }

    /// Project a snapshot and parent digests to its deterministic 40-hex Git commit OID.
    pub fn project_snapshot_oid(
        &self,
        snapshot: &Snapshot,
        parent_oids: &[GitOid],
    ) -> Result<GitOid, D6StoreError> {
        let tree_oid = self.project_tree_oid(&snapshot.tree)?;
        Ok(git_commit_oid_of_tree_oid(tree_oid, snapshot, parent_oids)?)
    }

    /// Project any [`CommitObject`] (`V1` or `V2`) and ordered parent Git OIDs to
    /// its deterministic 40-hex Git commit OID without mutating CAS.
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

    /// Return a cached `Arc`-shared flattened map of `root` (bounded LRU/FIFO cache
    /// of immutable content-addressed trees).
    pub(crate) fn flatten_tree_arc(
        &self,
        root: &Digest,
    ) -> Result<Arc<BTreeMap<Vec<u8>, TreeEntry>>, D6StoreError> {
        if let Some(hit) = self
            .flatten_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(d, _)| d == root)
            .map(|(_, map)| Arc::clone(map))
        {
            return Ok(hit);
        }
        let mut out = BTreeMap::new();
        self.flatten_recursive(root, &[], &mut out)?;
        let flat = Arc::new(out);
        let mut guard = self
            .flatten_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
    ) -> Result<(), D6StoreError> {
        let tree = self.read_tree_arc(tree_digest)?;
        for entry in &tree.entries {
            let mut path = Vec::with_capacity(prefix.len() + 1 + entry.name.len());
            if !prefix.is_empty() {
                path.extend_from_slice(prefix);
                path.push(b'/');
            }
            path.extend_from_slice(&entry.name);
            if entry.kind == TreeEntryKind::Dir {
                let sub = entry
                    .digest()
                    .ok_or_else(|| D6StoreError::InvalidInput("dir without digest".to_string()))?;
                self.flatten_recursive(&sub, &path, out)?;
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

    /// Apply leaf mutations with durability deferred to an enclosing
    /// [`Store::sync_store`] barrier (used inside D6 workspace publish paths).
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
        let mut read_tree = |digest: &Digest| self.read_tree_arc(digest);
        let mut put_tree = |tree: &Tree| self.put_tree_cached_with_barrier(tree, barrier);
        self.cas
            .apply_tree_mutations_with_io(base_tree, mutations, &mut read_tree, &mut put_tree)
    }

    fn flatten_opt_tree(&self, tree: Option<&Digest>) -> Result<FlatTreeMap, D6StoreError> {
        match tree {
            Some(tree) => self.flatten_tree_arc(tree),
            None => Ok(Arc::new(BTreeMap::new())),
        }
    }

    /// The entries of each of `trees`, one map per tree, kept apart: no
    /// tree's entry at a path hides another's (a head's file, a target's
    /// gitlink or link there).
    fn flatten_each(&self, trees: &[&Digest]) -> Result<Vec<FlatTreeMap>, D6StoreError> {
        trees
            .iter()
            .map(|tree| self.flatten_tree_arc(tree))
            .collect()
    }

    /// Scan `workspace_dir` under `policy`, failing closed on malformed ignore files or special files.
    pub fn scan_workspace_tree(
        &self,
        workspace_dir: &Path,
        policy: &TrackedSetPolicy<'_>,
    ) -> Result<Vec<ScannedEntry>, D6StoreError> {
        self.scan_workspace_tree_with_pending(workspace_dir, policy, None)
    }

    pub(crate) fn scan_workspace_tree_with_pending(
        &self,
        workspace_dir: &Path,
        policy: &TrackedSetPolicy<'_>,
        pending_main_tree: Option<&Digest>,
    ) -> Result<Vec<ScannedEntry>, D6StoreError> {
        self.scan_workspace_tree_tracking(
            workspace_dir,
            policy,
            pending_main_tree.as_slice(),
            false,
        )
    }

    pub(crate) fn scan_workspace_tree_with_pending_meta(
        &self,
        workspace_dir: &Path,
        policy: &TrackedSetPolicy<'_>,
        pending_main_tree: Option<&Digest>,
    ) -> Result<Vec<(ScannedEntry, Option<fs::Metadata>)>, D6StoreError> {
        self.scan_workspace_tree_tracking_with_meta(
            workspace_dir,
            policy,
            pending_main_tree.as_slice(),
            false,
        )
    }

    /// [`Self::scan_workspace_tree`], every path of the `tracked` trees
    /// taken as tracked too, as the base's are: scanned (and descended
    /// into) though an ignore rule matches it. A pending merge of main
    /// tracks main's tree so; a fast-forward taken up again after a crash
    /// tracks its head's tree and the trees it was bringing the workspace
    /// to. In `recovery` (a fast-forward's), a path one of them tracks is
    /// scanned though it is an engine's runtime file or build output main
    /// does not track (that tree tracks it, so its entry is that tree's),
    /// and a gitlink's directory one of them has files in, holding some,
    /// is read for them.
    pub(crate) fn scan_workspace_tree_tracking(
        &self,
        workspace_dir: &Path,
        policy: &TrackedSetPolicy<'_>,
        tracked: &[&Digest],
        recovery: bool,
    ) -> Result<Vec<ScannedEntry>, D6StoreError> {
        Ok(self
            .scan_workspace_tree_tracking_with_meta(workspace_dir, policy, tracked, recovery)?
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
        scanner.walk_dir(workspace_dir, b"", false)?;
        scanner
            .entries
            .sort_by(|a, b| a.0.path.as_bytes().cmp(b.0.path.as_bytes()));
        Ok(scanner.entries)
    }

    /// Check that a candidate tree contains zero untracked files/dirs matched by workspace
    /// `.gitignore`, `.git/info/exclude`, `BUILD_OUTPUT`, or `ENGINE_RUNTIME_FILES` (fail-closed).
    pub fn verify_no_ignored_untracked_leaks(
        &self,
        workspace_dir: &Path,
        candidate_tree: &Digest,
        policy: &TrackedSetPolicy<'_>,
    ) -> Result<(), D6StoreError> {
        self.verify_no_ignored_untracked_leaks_with_pending(
            workspace_dir,
            candidate_tree,
            policy,
            None,
        )
    }

    pub(crate) fn verify_no_ignored_untracked_leaks_with_pending(
        &self,
        workspace_dir: &Path,
        candidate_tree: &Digest,
        policy: &TrackedSetPolicy<'_>,
        pending_main_tree: Option<&Digest>,
    ) -> Result<(), D6StoreError> {
        self.verify_no_ignored_untracked_leaks_tracking(
            workspace_dir,
            candidate_tree,
            policy,
            pending_main_tree.as_slice(),
            false,
        )
    }

    /// [`Self::verify_no_ignored_untracked_leaks`], every path of the
    /// `tracked` trees taken as tracked too
    /// ([`Self::scan_workspace_tree_tracking`]): never a leak, though an
    /// ignore rule matches it, nor, in `recovery`, though it is an engine's
    /// runtime file or build output main does not track.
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
        let pending_has = |rel: &[u8]| pending_maps.iter().any(|map| map.contains_key(rel));
        let main_map = self.flatten_opt_tree(policy.main_tree)?;
        let matcher = IgnoreMatcher::for_workspace(workspace_dir, &policy.extra_exclude_files)?;
        let candidate_map = self.flatten_tree_arc(candidate_tree)?;
        for rel_bytes in candidate_map.keys() {
            let rel_str = String::from_utf8_lossy(rel_bytes).into_owned();
            if is_disallowed_git_path(rel_bytes) {
                return Err(D6StoreError::IgnoredLeak {
                    path: rel_str,
                    rule: ".git internal component".to_string(),
                });
            }
            let in_base = base_map.contains_key(rel_bytes) || pending_has(rel_bytes.as_slice());
            let in_both = (in_base && main_map.contains_key(rel_bytes))
                || (recovery && pending_has(rel_bytes.as_slice()));
            if matches_engine_runtime(rel_bytes) && !in_both {
                return Err(D6StoreError::IgnoredLeak {
                    path: rel_str,
                    rule: "ENGINE_RUNTIME_FILES".to_string(),
                });
            }
            if matches_build_output(rel_bytes) && !in_both {
                return Err(D6StoreError::IgnoredLeak {
                    path: rel_str,
                    rule: "BUILD_OUTPUT".to_string(),
                });
            }
            if !in_base
                && let Some(rule) = matcher.check_with_ancestors_on_disk(
                    workspace_dir,
                    rel_bytes,
                    &base_map,
                    &pending_maps,
                )?
            {
                return Err(D6StoreError::IgnoredLeak {
                    path: rel_str,
                    rule,
                });
            }
        }
        Ok(())
    }

    /// Compute minimal `O(|diff|)` [`TreeMutation`] operations transforming `base_tree` into the
    /// tracked-set view of `workspace_dir`, uploading only changed or new blobs.
    pub fn diff_workspace_mutations(
        &self,
        workspace_dir: &Path,
        policy: &TrackedSetPolicy<'_>,
    ) -> Result<Vec<TreeMutation>, D6StoreError> {
        let base_digest = policy.base_tree.cloned().unwrap_or_else(empty_tree_digest);
        let base_map = self.flatten_tree_arc(&base_digest)?;
        let scanned = self.scan_workspace_tree(workspace_dir, policy)?;

        let mut seen: BTreeSet<Vec<u8>> = BTreeSet::new();
        let mut mutations = Vec::new();
        for item in scanned {
            let rel = item.path.as_bytes().to_vec();
            seen.insert(rel.clone());
            let disk_path = workspace_dir.join(item.path.as_path());
            let prev = base_map.get(&rel);

            match item.kind {
                ScannedKind::File | ScannedKind::Executable => {
                    let want_kind = if item.kind == ScannedKind::Executable {
                        TreeEntryKind::Executable
                    } else {
                        TreeEntryKind::File
                    };
                    let (digest, size) = self.hash_or_store_file(&disk_path, prev)?;
                    let same = prev.is_some_and(|e| {
                        e.kind == want_kind
                            && e.id == digest.as_bytes()
                            && e.size == size
                            && self.cas.has_blob(&digest)
                    });
                    if !same {
                        let stored = self.put_file_blob(&disk_path)?;
                        mutations.push(TreeMutation::Upsert {
                            path: split_path(&rel),
                            kind: want_kind,
                            id: stored.0.as_bytes(),
                            size: stored.1,
                        });
                    }
                }
                ScannedKind::Symlink => {
                    let target = fs::read_link(&disk_path)?;
                    let target_bytes = target.as_os_str().as_bytes();
                    let size = u64::try_from(target_bytes.len())
                        .map_err(|_| D6StoreError::InvalidInput("symlink overflow".to_string()))?;
                    let digest = sha256_of(target_bytes);
                    let same = prev.is_some_and(|e| {
                        e.kind == TreeEntryKind::Symlink
                            && e.id == digest.as_bytes()
                            && e.size == size
                            && self.cas.has_blob(&digest)
                    });
                    if !same {
                        let (stored_digest, stored_size) = self.put_bytes_blob(target_bytes)?;
                        mutations.push(TreeMutation::Upsert {
                            path: split_path(&rel),
                            kind: TreeEntryKind::Symlink,
                            id: stored_digest.as_bytes(),
                            size: stored_size,
                        });
                    }
                }
                ScannedKind::Gitlink { oid } => {
                    let entry = TreeEntry::gitlink(b"x".to_vec(), &oid)?;
                    let same = prev.is_some_and(|e| {
                        e.kind == TreeEntryKind::Gitlink && e.id == entry.id && e.size == entry.size
                    });
                    if !same {
                        mutations.push(TreeMutation::Upsert {
                            path: split_path(&rel),
                            kind: TreeEntryKind::Gitlink,
                            id: entry.id,
                            size: entry.size,
                        });
                    }
                }
            }
        }

        for existing_path in base_map.keys() {
            if !seen.contains(existing_path) && !has_ancestor_in(&seen, existing_path) {
                mutations.push(TreeMutation::Remove {
                    path: split_path(existing_path),
                });
            }
        }

        Ok(mutations)
    }

    fn hash_or_store_file(
        &self,
        disk_path: &Path,
        prev: Option<&TreeEntry>,
    ) -> Result<(Digest, u64), D6StoreError> {
        let mut file = open_regular_nofollow(disk_path)?;
        let size = file.metadata()?.len();
        if let Some(entry) = prev
            && entry.size == size
            && matches!(entry.kind, TreeEntryKind::File | TreeEntryKind::Executable)
        {
            let digest = sha256_reader(&mut file)?;
            return Ok((digest, size));
        }
        drop(file);
        self.put_file_blob(disk_path)
    }

    /// Snapshot `workspace_dir` relative to `policy` into CAS (`NS_BLOB` + `NS_TREE`),
    /// returning the new root tree digest and verifying zero ignored leaks.
    pub fn snapshot_workspace(
        &self,
        workspace_dir: &Path,
        policy: &TrackedSetPolicy<'_>,
    ) -> Result<Digest, D6StoreError> {
        let base_digest = policy.base_tree.cloned().unwrap_or_else(empty_tree_digest);
        let mutations = self.diff_workspace_mutations(workspace_dir, policy)?;
        let next_tree = self.apply_mutations(&base_digest, &mutations)?;
        self.verify_no_ignored_untracked_leaks(workspace_dir, &next_tree, policy)?;
        Ok(next_tree)
    }

    /// Execute the 4-step atomic D6 publish sequence (`#113` Fine Item 7.2):
    /// 1. Validate envelope & reject tombstoned `Spawn-Large:` trailer.
    /// 2. Write canonical `spawn-snapshot-v1` object & project deterministic Git OIDs.
    /// 3. **`Store::sync_store()`** durability barrier before any PG transaction.
    /// 4. Record snapshot + CAS/land ref in `RefLedger` (PostgreSQL).
    /// 5. Append and `fsync` entry to `<cas_root>/refs.journal`.
    pub fn publish_snapshot(
        &self,
        ledger: &dyn RefLedger,
        req: &PublishRequest<'_>,
    ) -> Result<PublishedSnapshot, D6StoreError> {
        if has_tombstoned_large_trailer(req.commit_body) {
            return Err(D6StoreError::InvalidInput(format!(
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
        let tree_git_oid = self.project_tree_oid(req.tree)?;
        let git_oid = self.project_snapshot_oid(&snapshot, &parent_oids)?;

        // Durability barrier before publishing roots in PostgreSQL.
        self.cas.sync_store()?;

        self.record_and_advance_ref(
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
            &git_oid,
        )
        .map(|ref_seq| PublishedSnapshot {
            snapshot: snapshot_id,
            tree: req.tree.clone(),
            git_oid,
            tree_git_oid,
            ref_seq,
        })
    }

    /// Execute the atomic 4-step D6 publish sequence storing a canonical
    /// `spawn-commit-v2` object (`git_compat_body: None` for native writes)
    /// while projecting edge `git_oid` deterministically on demand.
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
            return Err(D6StoreError::InvalidInput(format!(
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
        let tree_git_oid = self.project_tree_oid(req.tree)?;
        let git_oid = self.project_commit_object_oid(&CommitObject::V2(commit), &parent_oids)?;

        // Durability barrier before publishing roots in PostgreSQL.
        self.cas.sync_store()?;

        self.record_and_advance_ref(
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
            &git_oid,
        )
        .map(|ref_seq| PublishedSnapshot {
            snapshot: commit_id,
            tree: req.tree.clone(),
            git_oid,
            tree_git_oid,
            ref_seq,
        })
    }

    /// Resolve Git commit OIDs for an ordered parent slice using the ledger first,
    /// falling back recursively to [`Store::get_commit_object`].
    pub fn resolve_parent_oids(
        &self,
        ledger: &dyn RefLedger,
        parents: &[Digest],
    ) -> Result<Vec<GitOid>, D6StoreError> {
        let mut cache = HashMap::new();
        let mut out = Vec::with_capacity(parents.len());
        for parent in parents {
            out.push(self.resolve_snapshot_oid_cached(ledger, parent, &mut cache)?);
        }
        Ok(out)
    }

    fn resolve_snapshot_oid_cached(
        &self,
        ledger: &dyn RefLedger,
        id: &Digest,
        seen: &mut HashMap<Digest, GitOid>,
    ) -> Result<GitOid, D6StoreError> {
        if let Some(oid) = seen.get(id) {
            return Ok(*oid);
        }
        if let Some(row) = ledger.get_snapshot(id)? {
            seen.insert(id.clone(), row.git_oid);
            return Ok(row.git_oid);
        }
        let commit = self.cas.get_commit_object(id)?;
        let mut parent_oids = Vec::with_capacity(commit.parents().len());
        for parent in commit.parents() {
            parent_oids.push(self.resolve_snapshot_oid_cached(ledger, parent, seen)?);
        }
        let oid = self.project_commit_object_oid(&commit, &parent_oids)?;
        seen.insert(id.clone(), oid);
        Ok(oid)
    }

    fn record_and_advance_ref(
        &self,
        ledger: &dyn RefLedger,
        meta: &RefAdvanceMeta<'_>,
        snapshot_id: &Digest,
        git_oid: &GitOid,
    ) -> Result<u64, D6StoreError> {
        let canonical = ledger.record_snapshot(
            snapshot_id,
            git_oid,
            meta.tree,
            meta.parents,
            meta.project,
            meta.created_at_ms,
        )?;
        let snapshot_id = &canonical;
        let _journal_lock = self.lock_refs_journal()?;
        let ref_seq = match meta.kind {
            D6RefKind::Main => ledger.land_main_ref(
                meta.project,
                meta.ref_name,
                meta.expected_ref,
                snapshot_id,
                meta.landing_task_id,
                meta.reason,
            )?,
            D6RefKind::Branch | D6RefKind::Wip | D6RefKind::Tag => ledger.cas_ref(
                meta.project,
                meta.ref_name,
                meta.kind,
                meta.expected_ref,
                snapshot_id,
                meta.reason,
            )?,
        };
        let entry = JournalEntry {
            seq: ref_seq,
            project: meta.project.to_string(),
            name: meta.ref_name.to_string(),
            kind: meta.kind.as_str().to_string(),
            old_snapshot: meta.expected_ref.cloned(),
            new_snapshot: snapshot_id.clone(),
            git_oid: *git_oid,
            at_ms: meta.created_at_ms,
        };
        self.cas.append_ref_journal(&entry)?;
        Ok(ref_seq)
    }

    /// Materialize a canonical `spawn-tree-v1` root into `dest_dir` with proper
    /// `0644` / `0755` permissions and optional `prev_layer` hard-link reuse.
    ///
    /// **Safety rule (D6 Safeguard #4)**: NEVER creates hard links against `0444`
    /// objects inside `cas.root()`; `prev_layer` inside `cas.root()` is refused.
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
                let meta = fs::symlink_metadata(prev)?;
                if !meta.is_dir() {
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

        if let Ok(dest_meta) = fs::symlink_metadata(dest_dir)
            && dest_meta.file_type().is_symlink()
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

        let prev_entries = match prev_tree {
            Some(digest) => Some(self.flatten_tree(digest)?),
            None => None,
        };
        let mut report = MaterializeReport::default();
        self.materialize_recursive(
            tree_digest,
            &dest_canon,
            b"",
            validated_prev.as_deref(),
            prev_entries.as_ref(),
            &mut report,
        )?;
        Ok(report)
    }

    fn materialize_recursive(
        &self,
        tree_digest: &Digest,
        dest_root: &Path,
        prefix: &[u8],
        prev_layer: Option<&Path>,
        prev_entries: Option<&BTreeMap<Vec<u8>, TreeEntry>>,
        report: &mut MaterializeReport,
    ) -> Result<(), D6StoreError> {
        let tree = self.read_tree_arc(tree_digest)?;
        for entry in &tree.entries {
            if !is_valid_entry_name(&entry.name) {
                return Err(D6StoreError::InvalidInput(
                    "invalid tree entry name during materialization".to_string(),
                ));
            }
            let rel_bytes = join_rel(prefix, &entry.name);
            let rel_path = Path::new(OsStr::from_bytes(&rel_bytes));
            let target_path = dest_root.join(rel_path);

            match entry.kind {
                TreeEntryKind::Dir => {
                    if let Ok(m) = fs::symlink_metadata(&target_path)
                        && (m.file_type().is_symlink() || !m.is_dir())
                    {
                        remove_existing_entry(&target_path)?;
                    }
                    fs::create_dir_all(&target_path)?;
                    fs::set_permissions(&target_path, fs::Permissions::from_mode(0o755))?;
                    report.dirs_created += 1;
                    let sub_digest = entry.digest().ok_or_else(|| {
                        D6StoreError::InvalidInput("dir entry missing digest".to_string())
                    })?;
                    self.materialize_recursive(
                        &sub_digest,
                        dest_root,
                        &rel_bytes,
                        prev_layer,
                        prev_entries,
                        report,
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
                    if try_hardlink_from_prev(
                        &self.cas,
                        prev_layer,
                        prev_entries,
                        &rel_bytes,
                        rel_path,
                        &target_path,
                        entry,
                        &blob_digest,
                        mode,
                    )? {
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
                    if let Ok(m) = fs::symlink_metadata(&target_path)
                        && (m.file_type().is_symlink() || !m.is_dir())
                    {
                        remove_existing_entry(&target_path)?;
                    }
                    fs::create_dir_all(&target_path)?;
                    fs::set_permissions(&target_path, fs::Permissions::from_mode(0o755))?;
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
        let write_res = self.cas.stream_blob(blob_digest, &mut out);
        match write_res {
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

#[expect(clippy::too_many_arguments)]
fn try_hardlink_from_prev(
    cas: &Store,
    prev_layer: Option<&Path>,
    prev_entries: Option<&BTreeMap<Vec<u8>, TreeEntry>>,
    rel_bytes: &[u8],
    rel_path: &Path,
    target_path: &Path,
    entry: &TreeEntry,
    blob_digest: &Digest,
    want_mode: u32,
) -> Result<bool, D6StoreError> {
    let Some(prev_root) = prev_layer else {
        return Ok(false);
    };
    if let Some(prev_map) = prev_entries
        && prev_map.get(rel_bytes) != Some(entry)
    {
        return Ok(false);
    }
    let prev_file = prev_root.join(rel_path);
    let Some(parent) = prev_file.parent() else {
        return Ok(false);
    };
    if !canonical_root(parent).starts_with(prev_root) {
        return Ok(false);
    }
    let Ok(meta) = fs::symlink_metadata(&prev_file) else {
        return Ok(false);
    };
    if !meta.file_type().is_file() || meta.len() != entry.size {
        return Ok(false);
    }
    if meta.permissions().mode() & 0o777 != want_mode {
        return Ok(false);
    }
    if let Ok(cas_meta) = fs::symlink_metadata(cas.object_path(blob_digest))
        && cas_meta.dev() == meta.dev()
        && cas_meta.ino() == meta.ino()
    {
        return Ok(false);
    }
    let mut handle = open_regular_nofollow(&prev_file)?;
    if sha256_reader(&mut handle)? != *blob_digest {
        return Ok(false);
    }
    drop(handle);
    remove_existing_entry(target_path)?;
    fs::hard_link(&prev_file, target_path)?;
    Ok(true)
}

/// Reject tombstoned `Spawn-Large:` trailers while leaving legacy `Spawn-Large` references out.
fn has_tombstoned_large_trailer(commit_body: &[u8]) -> bool {
    let prefix = format!("{LARGE_FILE_TRAILER}:");
    let text = String::from_utf8_lossy(commit_body);
    text.lines().any(|line| {
        let trimmed = line.trim_start();
        trimmed.len() >= prefix.len() && trimmed[..prefix.len()].eq_ignore_ascii_case(&prefix)
    })
}

fn open_regular_nofollow(path: &Path) -> Result<fs::File, D6StoreError> {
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
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(D6StoreError::InvalidInput(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    Ok(file)
}

fn remove_existing_entry(path: &Path) -> Result<(), D6StoreError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.is_dir() && !meta.file_type().is_symlink() {
                fs::remove_dir_all(path)?;
            } else {
                fs::remove_file(path)?;
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn join_rel(prefix: &[u8], name: &[u8]) -> Vec<u8> {
    if prefix.is_empty() {
        name.to_vec()
    } else {
        let mut out = Vec::with_capacity(prefix.len() + 1 + name.len());
        out.extend_from_slice(prefix);
        out.push(b'/');
        out.extend_from_slice(name);
        out
    }
}

fn split_path(rel_path: &[u8]) -> Vec<Vec<u8>> {
    rel_path.split(|&b| b == b'/').map(<[u8]>::to_vec).collect()
}

fn is_disallowed_git_path(rel_bytes: &[u8]) -> bool {
    rel_bytes
        .split(|&b| b == b'/')
        .any(|comp| !is_valid_entry_name(comp))
}

fn matches_build_output(rel_bytes: &[u8]) -> bool {
    BUILD_OUTPUT.iter().any(|root_dir| {
        let pat = root_dir.as_bytes();
        rel_bytes == pat || (rel_bytes.starts_with(pat) && rel_bytes.get(pat.len()) == Some(&b'/'))
    })
}

fn matches_engine_runtime(rel_bytes: &[u8]) -> bool {
    ENGINE_RUNTIME_FILES.iter().any(|entry| {
        let pat = entry.strip_suffix('/').unwrap_or(entry).as_bytes();
        rel_bytes == pat
            || (rel_bytes.starts_with(pat) && rel_bytes.get(pat.len()) == Some(&b'/'))
            || contains_subpath(rel_bytes, pat)
    })
}

fn contains_subpath(rel_bytes: &[u8], pat: &[u8]) -> bool {
    let mut offset = 0;
    while let Some(pos) = rel_bytes[offset..].iter().position(|&b| b == b'/') {
        let tail = &rel_bytes[offset + pos + 1..];
        if tail == pat || (tail.starts_with(pat) && tail.get(pat.len()) == Some(&b'/')) {
            return true;
        }
        offset += pos + 1;
    }
    false
}

struct WorkspaceScanner<'a> {
    base_map: &'a BTreeMap<Vec<u8>, TreeEntry>,
    /// The tracked trees' entries, one map per tree
    /// ([`CasMerkleStore::flatten_each`]).
    pending_maps: &'a [Arc<BTreeMap<Vec<u8>, TreeEntry>>],
    main_map: &'a BTreeMap<Vec<u8>, TreeEntry>,
    /// A fast-forward's recovery scan
    /// ([`CasMerkleStore::scan_workspace_tree_tracking`]): a path a tracked
    /// tree (`pending_maps`) has is kept though it is an engine's runtime
    /// file or build output main does not track, a gitlink's directory one
    /// has files in, holding some, is read for them, and an empty directory
    /// at a gitlink only one has is that gitlink ([`Self::gitlink_at`]).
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
    ) -> Result<(), D6StoreError> {
        let pushed = if parent_ignored {
            false
        } else {
            self.matcher
                .push_dir_gitignore(dir, rel_dir, self.base_map, self.pending_maps)?
        };

        let mut dir_entries = Vec::new();
        for entry_res in fs::read_dir(dir)? {
            let entry = entry_res?;
            dir_entries.push(entry);
        }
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
                // A gitlink's directory is the gitlink ([`Self::gitlink_at`]);
                // any other is read like any directory, so what is in it
                // is seen.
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

                let has_base_or_pending_dir =
                    has_descendant(self.base_map, &rel_path) || self.pending_below(&rel_path);
                let in_both_dir = (has_base_or_pending_dir
                    && has_descendant(self.main_map, &rel_path))
                    || (self.recovery && self.pending_below(&rel_path));
                if (matches_engine_runtime(&rel_path) || matches_build_output(&rel_path))
                    && !in_both_dir
                {
                    continue;
                }
                let dir_ignored =
                    parent_ignored || self.matcher.is_ignored(&rel_path, true).is_some();
                if dir_ignored && !has_base_or_pending_dir {
                    continue;
                }
                self.walk_dir(&entry.path(), &rel_path, dir_ignored)?;
            } else if ftype.is_symlink() {
                let in_base = self.base_map.contains_key(&rel_path) || self.pending_has(&rel_path);
                let in_both = self.in_both(&rel_path, in_base);
                if self.should_skip_leaf(&rel_path, in_base, in_both, parent_ignored) {
                    continue;
                }
                self.entries.push((
                    ScannedEntry {
                        path: TreePath::from_bytes(rel_path),
                        kind: ScannedKind::Symlink,
                    },
                    None,
                ));
            } else if ftype.is_file() {
                let in_base = self.base_map.contains_key(&rel_path) || self.pending_has(&rel_path);
                let in_both = self.in_both(&rel_path, in_base);
                if self.should_skip_leaf(&rel_path, in_base, in_both, parent_ignored) {
                    continue;
                }
                let kind = if meta.permissions().mode() & 0o111 != 0 {
                    ScannedKind::Executable
                } else {
                    ScannedKind::File
                };
                self.entries.push((
                    ScannedEntry {
                        path: TreePath::from_bytes(rel_path),
                        kind,
                    },
                    Some(meta),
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

    /// The oid of the gitlink whose directory `path` (`rel_path`) is, if
    /// it is one: the base's gitlink there, unless in recovery a tracked
    /// tree has files below it and `path` holds some (a fast-forward
    /// replacing the gitlink with them cut short); or, in recovery, a
    /// gitlink only a tracked tree has, while `path` is empty (a
    /// fast-forward cut short after it made the new gitlink's directory).
    /// A new gitlink's directory holding anything is no gitlink's yet: read
    /// like any directory, what is in it is seen (and refused).
    fn gitlink_at(&self, rel_path: &[u8], path: &Path) -> Result<Option<Vec<u8>>, D6StoreError> {
        let holds_any = || -> io::Result<bool> { Ok(fs::read_dir(path)?.next().is_some()) };
        if let Some(oid) = self.base_map.get(rel_path).and_then(TreeEntry::gitlink_oid) {
            let converted = self.recovery && self.pending_below(rel_path) && holds_any()?;
            return Ok((!converted).then(|| oid.to_vec()));
        }
        if !self.recovery {
            return Ok(None);
        }
        // Any tracked tree's gitlink there counts, whatever another (the
        // head's file, say) has at the path.
        let Some(oid) = self
            .pending_maps
            .iter()
            .find_map(|map| map.get(rel_path).and_then(TreeEntry::gitlink_oid))
        else {
            return Ok(None);
        };
        Ok((!holds_any()?).then(|| oid.to_vec()))
    }

    /// Whether a tracked tree has an entry at `rel_path`.
    fn pending_has(&self, rel_path: &[u8]) -> bool {
        self.pending_maps
            .iter()
            .any(|map| map.contains_key(rel_path))
    }

    /// Whether a tracked tree has an entry below `rel_path`.
    fn pending_below(&self, rel_path: &[u8]) -> bool {
        self.pending_maps
            .iter()
            .any(|map| has_descendant(map, rel_path))
    }

    /// Whether `rel_path` (`in_base`: tracked by the base or a pending
    /// tree) counts as tracked by both the base and main, as an engine's
    /// runtime file or build output must be to be kept: or by a tracked
    /// tree alone, in recovery.
    fn in_both(&self, rel_path: &[u8], in_base: bool) -> bool {
        (in_base && self.main_map.contains_key(rel_path))
            || (self.recovery && self.pending_has(rel_path))
    }

    fn should_skip_leaf(
        &self,
        rel_path: &[u8],
        in_base: bool,
        in_both: bool,
        parent_ignored: bool,
    ) -> bool {
        if (matches_engine_runtime(rel_path) || matches_build_output(rel_path)) && !in_both {
            return true;
        }
        if in_base {
            return false;
        }
        parent_ignored || self.matcher.is_ignored(rel_path, false).is_some()
    }
}

fn has_ancestor_in(seen: &BTreeSet<Vec<u8>>, rel_path: &[u8]) -> bool {
    let mut offset = 0;
    while let Some(pos) = rel_path[offset..].iter().position(|&b| b == b'/') {
        let cut = offset + pos;
        if seen.contains(&rel_path[..cut]) {
            return true;
        }
        offset = cut + 1;
    }
    false
}

fn has_descendant(map: &BTreeMap<Vec<u8>, TreeEntry>, rel_dir: &[u8]) -> bool {
    let mut prefix = Vec::with_capacity(rel_dir.len() + 1);
    prefix.extend_from_slice(rel_dir);
    prefix.push(b'/');
    map.range(prefix.clone()..)
        .next()
        .is_some_and(|(k, _)| k.starts_with(&prefix))
}

#[derive(Debug, Clone)]
struct IgnoreLayer {
    base_dir: Vec<u8>,
    source_name: String,
    rules: Vec<IgnoreRule>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IgnoreAction {
    Ignore,
    Negate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IgnoreTarget {
    Any,
    DirOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IgnoreAnchor {
    Unanchored,
    Anchored,
}

#[derive(Debug, Clone)]
struct IgnoreRule {
    raw: String,
    action: IgnoreAction,
    target: IgnoreTarget,
    anchor: IgnoreAnchor,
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
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(D6StoreError::InvalidInput(format!(
                        "{} cannot be a symlink",
                        dot_git.display()
                    )));
                }
                if meta.is_dir() {
                    let info_exclude = dot_git.join("info/exclude");
                    if let Some(layer) = load_optional_ignore_file(&info_exclude, b"")? {
                        layers.push(layer);
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        Ok(Self { layers })
    }

    /// Load the rules of `dir`'s `.gitignore` (`rel_dir` in the tree):
    /// whether there were any. A `.gitignore` that is a link the `base` or
    /// any `pending` tree tracks as one (each read apart, so another's file
    /// there hides nothing) is no rule file (git reads none through a link,
    /// and stores the link as it is): passed over. A link no tree tracks
    /// there still refuses ([`load_optional_ignore_file`]).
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
            .any(|map| {
                map.get(&rel)
                    .is_some_and(|entry| entry.kind == TreeEntryKind::Symlink)
            });
        if tracked_link && fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_symlink()) {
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
        let mut matched: Option<(bool, String)> = None;
        for layer in &self.layers {
            let scoped = if layer.base_dir.is_empty() {
                rel_path
            } else if let Some(after) = rel_path.strip_prefix(layer.base_dir.as_slice())
                && let Some(rest) = after.strip_prefix(b"/")
            {
                rest
            } else {
                continue;
            };
            for rule in &layer.rules {
                if rule.matches(scoped, is_dir) {
                    matched = Some((
                        rule.action == IgnoreAction::Ignore,
                        format!("{}:{}", layer.source_name, rule.raw),
                    ));
                }
            }
        }
        match matched {
            Some((true, desc)) => Some(desc),
            _ => None,
        }
    }

    fn check_with_ancestors_on_disk(
        &self,
        workspace_dir: &Path,
        rel_path: &[u8],
        base: &BTreeMap<Vec<u8>, TreeEntry>,
        pending: &[Arc<BTreeMap<Vec<u8>, TreeEntry>>],
    ) -> Result<Option<String>, D6StoreError> {
        // Load all nested `.gitignore` layers along the path's directory prefixes.
        let components = split_path(rel_path);
        let mut local = IgnoreMatcher {
            layers: self.layers.clone(),
        };
        let mut cur_dir = workspace_dir.to_path_buf();
        let mut cur_rel = Vec::new();
        local.push_dir_gitignore(&cur_dir, b"", base, pending)?;
        for idx in 0..components.len() {
            let is_leaf = idx + 1 == components.len();
            let prefix = join_rel(&cur_rel, &components[idx]);
            if !is_leaf {
                if let Some(rule) = local.is_ignored(&prefix, true) {
                    return Ok(Some(rule));
                }
                cur_dir = cur_dir.join(OsStr::from_bytes(&components[idx]));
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
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(D6StoreError::InvalidInput(format!(
                    "ignore file {} must be a plain non-symlink file",
                    path.display()
                )));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let mut file = open_regular_nofollow(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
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
    let (negated, mut pat) = if trimmed[0] == b'!' {
        (true, trimmed[1..].to_vec())
    } else {
        (false, trimmed)
    };
    if pat.is_empty() {
        return Ok(None);
    }
    let dir_only = pat.ends_with(b"/");
    if dir_only {
        pat.pop();
    }
    if pat.is_empty() {
        return Ok(None);
    }
    let anchored = if let Some(stripped) = pat.strip_prefix(b"/") {
        pat = stripped.to_vec();
        true
    } else {
        pat.contains(&b'/')
    };
    if pat.is_empty() {
        return Ok(None);
    }
    let mut segments = Vec::new();
    for seg in pat.split(|&b| b == b'/') {
        validate_glob_segment(seg, source)?;
        segments.push(seg.to_vec());
    }
    Ok(Some(IgnoreRule {
        raw: raw_str,
        action: if negated {
            IgnoreAction::Negate
        } else {
            IgnoreAction::Ignore
        },
        target: if dir_only {
            IgnoreTarget::DirOnly
        } else {
            IgnoreTarget::Any
        },
        anchor: if anchored {
            IgnoreAnchor::Anchored
        } else {
            IgnoreAnchor::Unanchored
        },
        segments,
    }))
}

fn strip_unescaped_trailing_spaces(line: &[u8]) -> Vec<u8> {
    let mut end = line.len();
    while end > 0 && line[end - 1] == b' ' {
        if end >= 2 && line[end - 2] == b'\\' {
            break;
        }
        end -= 1;
    }
    let slice = &line[..end];
    if slice.iter().all(|&b| b == b' ') {
        return Vec::new();
    }
    slice.to_vec()
}

fn validate_glob_segment(seg: &[u8], source: &Path) -> Result<(), D6StoreError> {
    let mut i = 0;
    while i < seg.len() {
        match seg[i] {
            b'\\' => {
                if i + 1 >= seg.len() {
                    return Err(D6StoreError::InvalidInput(format!(
                        "dangling escape in {}",
                        source.display()
                    )));
                }
                i += 2;
            }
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
        if self.target == IgnoreTarget::DirOnly && !is_dir {
            return false;
        }
        if self.anchor == IgnoreAnchor::Unanchored && self.segments.len() == 1 {
            let basename = scoped_rel
                .rsplit(|&b| b == b'/')
                .next()
                .unwrap_or(scoped_rel);
            return match_segment(&self.segments[0], basename);
        }
        let path_segs: Vec<&[u8]> = scoped_rel.split(|&b| b == b'/').collect();
        match_segments(&self.segments, &path_segs)
    }
}

fn match_segments(pat: &[Vec<u8>], path: &[&[u8]]) -> bool {
    if pat.is_empty() {
        return path.is_empty();
    }
    if pat[0].as_slice() == b"**" {
        if pat.len() == 1 {
            return !path.is_empty();
        }
        for split in 0..=path.len() {
            if match_segments(&pat[1..], &path[split..]) {
                return true;
            }
        }
        return false;
    }
    if path.is_empty() {
        return false;
    }
    match_segment(&pat[0], path[0]) && match_segments(&pat[1..], &path[1..])
}

fn match_segment(pat: &[u8], text: &[u8]) -> bool {
    let mut pi = 0;
    let mut ti = 0;
    let mut wildcard_pat_idx: Option<usize> = None;
    let mut backtrack_text_idx = 0;

    while ti < text.len() {
        if pi < pat.len() && pat[pi] == b'*' {
            wildcard_pat_idx = Some(pi);
            pi += 1;
            backtrack_text_idx = ti;
        } else if let Some(next_pi) = match_single_token(pat, pi, text[ti]) {
            pi = next_pi;
            ti += 1;
        } else if let Some(sp) = wildcard_pat_idx {
            pi = sp + 1;
            backtrack_text_idx += 1;
            ti = backtrack_text_idx;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

fn match_single_token(pat: &[u8], pi: usize, ch: u8) -> Option<usize> {
    if pi >= pat.len() {
        return None;
    }
    match pat[pi] {
        b'?' => Some(pi + 1),
        b'\\' => (pi + 1 < pat.len() && pat[pi + 1] == ch).then_some(pi + 2),
        b'[' => match_char_class(pat, pi, ch),
        other => (other == ch).then_some(pi + 1),
    }
}

fn match_char_class(pat: &[u8], start: usize, ch: u8) -> Option<usize> {
    let mut i = start + 1;
    let mut negated = false;
    if i < pat.len() && matches!(pat[i], b'!' | b'^') {
        negated = true;
        i += 1;
    }
    let mut hit = false;
    let mut first = true;
    while i < pat.len() {
        if pat[i] == b']' && !first {
            let ok = if negated { !hit } else { hit };
            return ok.then_some(i + 1);
        }
        first = false;
        let lo = pat[i];
        if i + 2 < pat.len() && pat[i + 1] == b'-' && pat[i + 2] != b']' {
            let hi = pat[i + 2];
            if lo <= ch && ch <= hi {
                hit = true;
            }
            i += 3;
        } else {
            if ch == lo {
                hit = true;
            }
            i += 1;
        }
    }
    None
}

/// Inspect pointer blob cap constant alignment (`D6 Fine Item 7.3`).
pub(crate) fn is_pointer_sized(entry: &TreeEntry) -> bool {
    entry.kind != TreeEntryKind::Symlink
        && entry.kind != TreeEntryKind::Dir
        && entry.kind != TreeEntryKind::Gitlink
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
/// fast-forward validation (`#113` Fine Item 7.2.2). Does not re-append to `refs.journal`.
pub fn reconcile_refs_journal<L: RefLedger + ?Sized>(
    store: &CasMerkleStore,
    ledger: &L,
    pg_latest_ref_seq: u64,
    reason_prefix: &str,
) -> Result<ReconcileReport, D6StoreError> {
    let _journal_lock = store.lock_refs_journal()?;
    let all_entries = store.cas().read_ref_journal()?;
    let last_journal_seq = all_entries.iter().map(|e| e.seq).max().unwrap_or(0);
    let journal_ts: HashMap<Digest, i64> = all_entries
        .into_iter()
        .map(|e| (e.new_snapshot, e.at_ms))
        .collect();

    let suffix = store.cas().reconcile_entries_after(pg_latest_ref_seq)?;
    if suffix.is_empty() {
        return Ok(ReconcileReport {
            entries_considered: 0,
            entries_replayed: 0,
            already_applied: 0,
            last_journal_seq,
            last_ledger_seq: pg_latest_ref_seq,
        });
    }

    let mut current_refs: HashMap<(String, String), Digest> = ledger
        .list_refs(None)?
        .into_iter()
        .map(|r| ((r.project, r.name), r.snapshot))
        .collect();

    let mut oid_cache: HashMap<Digest, GitOid> = HashMap::new();
    let mut last_ledger_seq = pg_latest_ref_seq;
    let mut entries_replayed = 0_usize;
    let mut already_applied = 0_usize;

    for entry in &suffix {
        let kind = parse_ledger_ref_kind(&entry.kind)?;
        let commit = store.cas().get_commit_object(&entry.new_snapshot)?;
        let expected_oid = ensure_snapshot_recorded_in_ledger(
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

        let key = (entry.project.clone(), entry.name.clone());
        let existing = current_refs.get(&key).cloned();
        if existing.as_ref() == Some(&entry.new_snapshot) {
            already_applied += 1;
            continue;
        }
        if existing != entry.old_snapshot {
            return Err(D6StoreError::Ledger(format!(
                "non-fast-forward refs.journal replay on ({}, {}) seq {}: expected old={:?}, found={:?}",
                entry.project, entry.name, entry.seq, entry.old_snapshot, existing
            )));
        }

        let applied_seq = replay_reconcile_entry(ledger, entry, kind, &commit, reason_prefix)?;
        current_refs.insert(key, entry.new_snapshot.clone());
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

fn replay_reconcile_entry<L: RefLedger + ?Sized>(
    ledger: &L,
    entry: &JournalEntry,
    kind: D6RefKind,
    commit: &CommitObject,
    reason_prefix: &str,
) -> Result<u64, D6StoreError> {
    let reason = format!("{reason_prefix}:seq={}", entry.seq);
    match kind {
        D6RefKind::Main => {
            let task_id = if entry.old_snapshot.is_some() {
                let parsed = match commit {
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
                };
                Some(parsed)
            } else {
                None
            };
            ledger.land_main_ref(
                &entry.project,
                &entry.name,
                entry.old_snapshot.as_ref(),
                &entry.new_snapshot,
                task_id,
                &reason,
            )
        }
        D6RefKind::Branch | D6RefKind::Wip | D6RefKind::Tag => ledger.cas_ref(
            &entry.project,
            &entry.name,
            kind,
            entry.old_snapshot.as_ref(),
            &entry.new_snapshot,
            &reason,
        ),
    }
}

fn ensure_snapshot_recorded_in_ledger<L: RefLedger + ?Sized>(
    store: &CasMerkleStore,
    ledger: &L,
    project: &str,
    snapshot_id: &Digest,
    override_at_ms: Option<i64>,
    journal_ts: &HashMap<Digest, i64>,
    oid_cache: &mut HashMap<Digest, GitOid>,
) -> Result<GitOid, D6StoreError> {
    if let Some(row) = ledger.get_snapshot(snapshot_id)? {
        oid_cache.insert(snapshot_id.clone(), row.git_oid);
        return Ok(row.git_oid);
    }
    let commit = store.cas().get_commit_object(snapshot_id)?;
    let mut parent_oids = Vec::with_capacity(commit.parents().len());
    for parent in commit.parents() {
        let p_oid = ensure_snapshot_recorded_in_ledger(
            store, ledger, project, parent, None, journal_ts, oid_cache,
        )?;
        parent_oids.push(p_oid);
    }
    let commit_oid = store.project_commit_object_oid(&commit, &parent_oids)?;
    let at_ms = override_at_ms
        .or_else(|| journal_ts.get(snapshot_id).copied())
        .or_else(|| commit.created_at_ms())
        .unwrap_or(0);
    let _ = ledger.record_snapshot(
        snapshot_id,
        &commit_oid,
        commit.tree(),
        commit.parents(),
        project,
        at_ms,
    )?;
    oid_cache.insert(snapshot_id.clone(), commit_oid);
    Ok(commit_oid)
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
    let text = String::from_utf8_lossy(commit_body);
    let mut parsed = None;
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("Spawn-Task:")
            && let Ok(id) = rest.trim().parse::<i64>()
        {
            parsed = Some(id);
        }
    }
    parsed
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
    store.cas().bind_gc_fence(binding)?;
    Ok(())
}

/// Verify `<cas_root>/.gc-fence` against `live_binding` and assert `pg_latest_ref_seq >= journal_latest_seq`.
pub fn check_gc_fence(
    store: &CasMerkleStore,
    live_binding: &GcFenceBinding,
    pg_latest_ref_seq: u64,
) -> Result<GcFenceStatus, D6StoreError> {
    let _journal_lock = store.lock_refs_journal()?;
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

/// Read a mirror control/ref file without following a symlink. A ref that
/// disappeared during a concurrent `pack-refs` or `update-ref` is absent.
fn read_mirror_text(path: &Path) -> Result<Option<String>, D6StoreError> {
    let mut file = match open_regular_nofollow(path) {
        Ok(file) => file,
        Err(D6StoreError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let mut text = String::new();
    match file.read_to_string(&mut text) {
        Ok(_) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Probe a mirror control entry without following a symlink. Missing paths
/// and a non-directory ancestor are absent; other I/O errors must fail closed.
fn mirror_control_entry_metadata(path: &Path) -> Result<Option<fs::Metadata>, D6StoreError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

fn mirror_git_failure(command: &str, output: &std::process::Output) -> D6StoreError {
    D6StoreError::GitBorder {
        command: command.to_string(),
        detail: format!(
            "status {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

fn reject_mirror_ref_symlinks(dir: &Path) -> Result<(), D6StoreError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            return Err(D6StoreError::InvalidInput(format!(
                "mirror ref {} cannot be a symlink",
                path.display()
            )));
        }
        if metadata.is_dir() {
            reject_mirror_ref_symlinks(&path)?;
        } else if !metadata.is_file() {
            return Err(D6StoreError::InvalidInput(format!(
                "mirror ref {} must be a regular file or directory",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Git can skip unreadable/broken refs while still exiting successfully.
/// Inspect the loose-ref tree and packed-refs before enumerating so GC never
/// mistakes an incomplete ref view for authorization roots that disappeared.
fn validate_mirror_ref_storage(mirror: &Path) -> Result<(), D6StoreError> {
    let refs = mirror.join("refs");
    match fs::symlink_metadata(&refs) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(D6StoreError::InvalidInput(format!(
                    "mirror refs {} must be a non-symlink directory",
                    refs.display()
                )));
            }
            reject_mirror_ref_symlinks(&refs)?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let packed = mirror.join("packed-refs");
    match fs::symlink_metadata(&packed) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(D6StoreError::InvalidInput(format!(
                    "mirror packed-refs {} must be a non-symlink regular file",
                    packed.display()
                )));
            }
            let mut file = open_regular_nofollow(&packed)?;
            io::copy(&mut file, &mut io::sink())?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn peel_nested_mirror_tag(mirror: &Path, tag_oid: &str) -> Result<Option<GitOid>, D6StoreError> {
    let output = crate::git_process::git_command("git")
        .arg("--git-dir")
        .arg(mirror)
        .args(["rev-parse", "--verify"])
        .arg(format!("{tag_oid}^{{}}"))
        .output()?;
    if !output.status.success() || !output.stderr.is_empty() {
        return Err(mirror_git_failure("rev-parse nested tag^{}", &output));
    }
    let final_oid = String::from_utf8(output.stdout).map_err(|error| {
        D6StoreError::InvalidInput(format!("rev-parse returned non-UTF-8 OID: {error}"))
    })?;
    let final_oid = final_oid.trim();
    let kind_output = crate::git_process::git_command("git")
        .arg("--git-dir")
        .arg(mirror)
        .args(["cat-file", "-t", final_oid])
        .output()?;
    if !kind_output.status.success() || !kind_output.stderr.is_empty() {
        return Err(mirror_git_failure("cat-file -t nested tag", &kind_output));
    }
    let kind = String::from_utf8_lossy(&kind_output.stdout);
    match kind.trim() {
        "commit" => Ok(Some(GitOid::parse_hex(final_oid)?)),
        "tree" | "blob" => Ok(None),
        other => Err(D6StoreError::InvalidInput(format!(
            "nested tag {tag_oid} peeled to unsupported object type {other:?}"
        ))),
    }
}

fn mirror_root_is_git(mirror: &Path) -> Result<bool, D6StoreError> {
    match fs::symlink_metadata(mirror) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(D6StoreError::InvalidInput(format!(
                "mirror root {} cannot be a symlink",
                mirror.display()
            )));
        }
        Ok(meta) if !meta.is_dir() => return Ok(false),
        Ok(_) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(false);
        }
        Err(error) => return Err(error.into()),
    }

    let head = mirror_control_entry_metadata(&mirror.join("HEAD"))?;
    let objects = mirror_control_entry_metadata(&mirror.join("objects"))?;
    let refs = mirror_control_entry_metadata(&mirror.join("refs"))?;
    let packed_refs = mirror_control_entry_metadata(&mirror.join("packed-refs"))?;
    if [&head, &objects, &refs, &packed_refs]
        .into_iter()
        .all(Option::is_none)
    {
        return Ok(false);
    }
    let valid_head = head.as_ref().is_some_and(|meta| meta.file_type().is_file());
    let valid_objects = objects
        .as_ref()
        .is_some_and(|meta| meta.file_type().is_dir());
    if !valid_head || !valid_objects {
        return Err(D6StoreError::InvalidInput(format!(
            "damaged mirror {}: HEAD must be a non-symlink regular file and objects a non-symlink directory",
            mirror.display()
        )));
    }
    validate_mirror_ref_storage(mirror)?;
    Ok(true)
}

/// The commit OIDs pinned by a live bare mirror's refs and detached `HEAD`.
/// A non-mirror project path yields no roots; real failures are propagated so
/// GC and authorization cannot silently drop live source-history roots.
///
/// Native `for-each-ref` performs loose-over-packed shadowing and recursive
/// annotated-tag peeling, avoiding stale packed peeled OIDs and nested tags.
pub(crate) fn mirror_ref_oids(mirror: &Path) -> Result<HashSet<GitOid>, D6StoreError> {
    if !mirror_root_is_git(mirror)? {
        return Ok(HashSet::new());
    }

    let output = crate::git_process::git_command("git")
        .arg("--git-dir")
        .arg(mirror)
        .args([
            "for-each-ref",
            "--format=%(objecttype)%00%(objectname)%00%(*objecttype)%00%(*objectname)",
        ])
        .output()?;
    if !output.status.success() || !output.stderr.is_empty() {
        return Err(mirror_git_failure("for-each-ref", &output));
    }

    let stdout = String::from_utf8(output.stdout).map_err(|error| {
        D6StoreError::InvalidInput(format!("for-each-ref returned non-UTF-8 fields: {error}"))
    })?;
    let mut oids = HashSet::new();
    for record in stdout.lines().filter(|line| !line.is_empty()) {
        let fields: Vec<&str> = record.split('\0').collect();
        let [object_type, object_name, peeled_type, peeled_name] = fields.as_slice() else {
            return Err(D6StoreError::GitBorder {
                command: "for-each-ref".to_string(),
                detail: "malformed NUL-delimited ref record".to_string(),
            });
        };
        if *object_type == "commit" {
            oids.insert(GitOid::parse_hex(object_name.trim())?);
        } else if *object_type == "tag" {
            match *peeled_type {
                "commit" => {
                    oids.insert(GitOid::parse_hex(peeled_name.trim())?);
                }
                "tag" => {
                    if let Some(oid) = peel_nested_mirror_tag(mirror, peeled_name.trim())? {
                        oids.insert(oid);
                    }
                }
                "tree" | "blob" => {}
                other => {
                    return Err(D6StoreError::InvalidInput(format!(
                        "tag {object_name} has unsupported peeled object type {other:?}"
                    )));
                }
            }
        }
    }

    if let Some(text) = read_mirror_text(&mirror.join("HEAD"))? {
        let text = text.trim();
        if !text.starts_with("ref:") {
            let output = crate::git_process::git_command("git")
                .arg("--git-dir")
                .arg(mirror)
                .args(["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
                .output()?;
            if !output.stderr.is_empty() {
                return Err(mirror_git_failure("rev-parse HEAD^{commit}", &output));
            }
            match output.status.code() {
                Some(0) => {
                    let oid = String::from_utf8(output.stdout).map_err(|error| {
                        D6StoreError::InvalidInput(format!(
                            "rev-parse returned non-UTF-8 OID: {error}"
                        ))
                    })?;
                    oids.insert(GitOid::parse_hex(oid.trim())?);
                }
                Some(1) => {}
                _ => return Err(mirror_git_failure("rev-parse HEAD^{commit}", &output)),
            }
        }
    }
    Ok(oids)
}

/// Collect live reachability roots across ALL projects in `ledger` and run one 2-round / grace-window
/// [`Store::gc_persistent`] pass protected by `.gc-fence`.
///
/// Ref snapshots are the primary roots; [`RefLedger::list_extra_gc_roots_typed`]
/// adds ledger-recorded typed roots (remote checkpoint digest columns,
/// PR#399 R2 P1 #2 / R3 F2a) which the CAS GC expands with the correct
/// snapshot/tree/blob classification. The outer refs-journal lock is taken
/// first to establish the lock order refs-journal → GC lock.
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
    // Walk seeds: every ref snapshot and every typed extra snapshot is a
    // ledger-graph root. Ref snapshots are unconditional GC roots; extra
    // snapshots additionally flow through `&extra` below and are NOT inserted
    // into `unique_roots` here. All seeds are pre-marked `visited` so the
    // closure pass only classifies genuinely new digests.
    let mut walk_seeds: Vec<Digest> = Vec::new();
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
    // A live mirror ref is an authorization root and a GC root even when the
    // corresponding private tracking/external-main commit was never published
    // as a D6 ref. Walk ledger parents through both present and missing commits:
    // a missing intermediate envelope must not hide a native ancestor. Every
    // present ancestor becomes an explicit root because CAS reachability cannot
    // cross that missing envelope. Other filesystem/CAS errors fail closed.
    for project in project_names {
        let oids = mirror_ref_oids(Path::new(&project))?;
        if oids.is_empty() {
            continue;
        }
        let oids: Vec<GitOid> = oids.into_iter().collect();
        let recorded = ledger.recorded_snapshots(&oids)?;
        for row in recorded.into_values() {
            if !visited.insert(row.id.clone()) {
                continue;
            }
            // Newly seen mirror-recorded row: the local CAS probe keeps the
            // exact match semantics of the per-node walk (Ok -> explicit
            // root; NotFound -> the ledger chain still crosses it; any other
            // CAS error fails the GC pass closed).
            match store.cas().open_object(&row.id) {
                Ok(_) => {
                    unique_roots.insert(row.id.clone());
                }
                Err(error) if error.is_not_found() => {}
                Err(error) => return Err(error.into()),
            }
            walk_seeds.push(row.id);
        }
    }
    // One batched recursive walk replaces the per-node
    // `ledger.get_snapshot(&ancestor)` BFS: the closure is every seed plus
    // every parent digest reachable through ledger rows (dangling parents
    // included). Database ledgers answer this with a single recursive CTE;
    // the trait default is the cycle-safe BFS.
    let closure = ledger.reachable_snapshots(&walk_seeds)?;
    let mut closure_nodes: Vec<Digest> = closure
        .into_iter()
        .filter(|id| visited.insert(id.clone()))
        .collect();
    // Deterministic probe order for reproducible failure and root sets.
    closure_nodes.sort();
    for ancestor in closure_nodes {
        match store.cas().open_object(&ancestor) {
            Ok(_) => {
                unique_roots.insert(ancestor);
            }
            Err(error) if error.is_not_found() => {}
            Err(error) => return Err(error.into()),
        }
    }
    let roots: Vec<Digest> = unique_roots.into_iter().collect();
    let report = store.cas().gc_persistent_with_extra_roots(
        &roots,
        &extra,
        live_binding,
        pg_latest_ref_seq,
        grace,
    )?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use super::*;
    use crate::scratch::Scratch;

    #[test]
    fn recoverable_blob_damage_classification() {
        let digest = sha256_of(b"blob damage");
        let cases = [
            (
                CasError::Io(std::io::Error::new(std::io::ErrorKind::NotFound, "missing")),
                true,
            ),
            (
                CasError::Mismatch {
                    want: digest.clone(),
                    got: "other".to_string(),
                },
                true,
            ),
            (
                CasError::CorruptIndex {
                    want: digest,
                    reason: "corrupt",
                },
                true,
            ),
            (CasError::BadFormat("bad index"), true),
            (
                CasError::TooLarge {
                    kind: "chunk index",
                    size: 5,
                    max: 4,
                },
                true,
            ),
            (
                CasError::Io(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "denied",
                )),
                false,
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(
                is_recoverable_blob_damage(&error),
                expected,
                "unexpected classification for {error}"
            );
        }
    }

    /// [`InMemoryRefLedger`] behind the trait's default
    /// [`RefLedger::record_snapshots`]: only the required methods forward.
    struct DefaultBatchLedger(InMemoryRefLedger);

    impl RefLedger for DefaultBatchLedger {
        fn record_snapshot(
            &self,
            id: &Digest,
            git_oid: &GitOid,
            tree: &Digest,
            parents: &[Digest],
            project: &str,
            created_at_ms: i64,
        ) -> Result<Digest, D6StoreError> {
            self.0
                .record_snapshot(id, git_oid, tree, parents, project, created_at_ms)
        }

        fn get_snapshot(&self, id: &Digest) -> Result<Option<LedgerSnapshot>, D6StoreError> {
            self.0.get_snapshot(id)
        }

        fn get_snapshot_by_oid(
            &self,
            git_oid: &GitOid,
        ) -> Result<Option<LedgerSnapshot>, D6StoreError> {
            self.0.get_snapshot_by_oid(git_oid)
        }

        fn cas_ref(
            &self,
            project: &str,
            name: &str,
            kind: D6RefKind,
            expected: Option<&Digest>,
            new_snapshot: &Digest,
            reason: &str,
        ) -> Result<u64, D6StoreError> {
            self.0
                .cas_ref(project, name, kind, expected, new_snapshot, reason)
        }

        fn land_main_ref(
            &self,
            project: &str,
            name: &str,
            expected_base: Option<&Digest>,
            new_snapshot: &Digest,
            task_id: Option<i64>,
            reason: &str,
        ) -> Result<u64, D6StoreError> {
            self.0
                .land_main_ref(project, name, expected_base, new_snapshot, task_id, reason)
        }

        fn list_refs(&self, project: Option<&str>) -> Result<Vec<LedgerRef>, D6StoreError> {
            self.0.list_refs(project)
        }

        fn list_projects(&self) -> Result<Vec<String>, D6StoreError> {
            self.0.list_projects()
        }
    }

    /// A snapshot row named `tag`, with its own Git OID, a fixed tree and
    /// `parents`.
    fn batch_row(tag: &str, parents: Vec<Digest>) -> SnapshotRecord {
        let id = sha256_of(tag.as_bytes());
        let hex: String = id.to_string().chars().skip(7).take(40).collect();
        SnapshotRecord {
            id,
            git_oid: GitOid::parse_hex(&hex).expect("git oid"),
            tree: sha256_of(b"default-batch-tree"),
            parents,
            project: "default-batch".to_string(),
            created_at_ms: 1_000,
        }
    }

    /// The default batch records one row at a time, so it can see a
    /// parent's canonical id only once that parent is recorded: a child
    /// listed before its parent, and a row naming itself (even under the id
    /// of a valid row before it), are refused before any row is recorded,
    /// the valid row leading the batch included.
    #[test]
    fn default_record_snapshots_refuses_a_child_before_its_parent_and_records_nothing() {
        let ledger = DefaultBatchLedger(InMemoryRefLedger::new());
        let lead = batch_row("default-batch-lead", Vec::new());
        let parent = batch_row("default-batch-parent", Vec::new());
        let child = batch_row("default-batch-child", vec![parent.id.clone()]);
        let looped = batch_row("default-batch-self", vec![sha256_of(b"default-batch-self")]);
        let lead_looped = batch_row("default-batch-lead", vec![lead.id.clone()]);
        assert_eq!(lead_looped.id, lead.id, "the same id as the leading row");

        for (what, batch) in [
            (
                "a child before its parent",
                vec![lead.clone(), child.clone(), parent.clone()],
            ),
            ("a row naming itself", vec![lead.clone(), looped.clone()]),
            (
                "a repeated id naming itself",
                vec![lead.clone(), lead_looped],
            ),
        ] {
            let error = ledger.record_snapshots(&batch).expect_err(what);
            assert!(
                matches!(error, D6StoreError::InvalidInput(_)),
                "{what}: {error:?}"
            );
            for row in [&lead, &parent, &child, &looped] {
                assert_eq!(
                    ledger.get_snapshot(&row.id).expect("ledger"),
                    None,
                    "{what}: nothing is recorded"
                );
            }
        }
    }

    /// Parent first, the default batch learns that the parent's Git commit
    /// is recorded under another id and refuses the child, which would
    /// name a parent digest that is no row.
    #[test]
    fn default_record_snapshots_refuses_a_child_of_a_remapped_parent() {
        let ledger = DefaultBatchLedger(InMemoryRefLedger::new());
        let canonical = batch_row("default-batch-canonical", Vec::new());
        ledger
            .record_snapshot(
                &canonical.id,
                &canonical.git_oid,
                &canonical.tree,
                &canonical.parents,
                &canonical.project,
                canonical.created_at_ms,
            )
            .expect("the canonical row");
        let rebuilt = SnapshotRecord {
            id: sha256_of(b"default-batch-rebuilt"),
            ..canonical.clone()
        };
        let child = batch_row("default-batch-remapped-child", vec![rebuilt.id.clone()]);

        let error = ledger
            .record_snapshots(&[rebuilt.clone(), child.clone()])
            .expect_err("the child of a remapped parent is refused");
        assert!(matches!(error, D6StoreError::Ledger(_)), "{error:?}");
        assert_eq!(ledger.get_snapshot(&child.id).expect("ledger"), None);
        assert_eq!(ledger.get_snapshot(&rebuilt.id).expect("ledger"), None);
        assert_eq!(
            ledger
                .get_snapshot_by_oid(&canonical.git_oid)
                .expect("ledger")
                .map(|row| row.id),
            Some(canonical.id),
        );
    }
    #[test]
    fn refs_journal_lock_serializes_threads_and_rejects_symlink_lock_file() {
        let scratch = Scratch::new("cas-merkle-jlock");
        let cas_dir = scratch.join("cas");
        let store_a = CasMerkleStore::open(&cas_dir).expect("open store a");
        let store_b = CasMerkleStore::open(&cas_dir).expect("open store b");

        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let barrier = Barrier::new(6);
        thread::scope(|scope| {
            for idx in 0..6 {
                let store = if idx % 2 == 0 { &store_a } else { &store_b };
                let active = &active;
                let peak = &peak;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    for _ in 0..8 {
                        let _guard = store.lock_refs_journal().expect("acquire journal lock");
                        let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(current, Ordering::SeqCst);
                        thread::yield_now();
                        active.fetch_sub(1, Ordering::SeqCst);
                    }
                });
            }
        });
        assert_eq!(peak.load(Ordering::SeqCst), 1);

        let lock_path = store_a.refs_journal_lock_path();
        fs::remove_file(&lock_path).expect("remove lock file");
        let outside = scratch.join("outside-target");
        fs::write(&outside, b"keep").expect("write target");
        symlink(&outside, &lock_path).expect("symlink lock");
        let err = store_a.lock_refs_journal().err().expect("reject symlink");
        assert!(matches!(err, D6StoreError::Cas(CasError::NotPlain(_))));
    }

    #[test]
    fn extract_spawn_task_trailer_reads_last_valid_task_line() {
        let body =
            b"author a 1 +0000\ncommitter b 2 +0000\n\nmsg\n\nSpawn-Task: 42\nSpawn-Head: abcdef\n";
        assert_eq!(extract_spawn_task_trailer(body), Some(42));
        let none = b"author a 1 +0000\ncommitter b 2 +0000\n\nplain commit\n";
        assert_eq!(extract_spawn_task_trailer(none), None);
    }

    #[test]
    fn mirror_ref_oids_prefers_loose_tag_over_stale_packed_peel() {
        let scratch = Scratch::new("mirror-packed-tag");
        let work = scratch.join("work");
        let init = crate::git_process::git_command("git")
            .args(["init", "-q", "--initial-branch=main"])
            .arg(&work)
            .output()
            .expect("git init");
        assert!(init.status.success(), "{init:?}");

        let run = |args: &[&str]| {
            let output = crate::git_process::git_command("git")
                .current_dir(&work)
                .args(args)
                .output()
                .expect("run git");
            assert!(output.status.success(), "{args:?}: {output:?}");
            String::from_utf8(output.stdout).expect("UTF-8 git output")
        };
        run(&["config", "user.name", "Mirror Test"]);
        run(&["config", "user.email", "mirror@example.invalid"]);
        fs::write(work.join("file.txt"), b"first\n").expect("first file");
        run(&["add", "file.txt"]);
        run(&["commit", "--no-gpg-sign", "-qm", "first"]);
        let ancestor = run(&["rev-parse", "HEAD"]).trim().to_string();
        run(&["tag", "-a", "moving", "-m", "first", "HEAD"]);
        run(&["pack-refs", "--all"]);

        fs::write(work.join("file.txt"), b"second\n").expect("second file");
        run(&["add", "file.txt"]);
        run(&["commit", "--no-gpg-sign", "-qm", "second"]);
        let tip = run(&["rev-parse", "HEAD"]).trim().to_string();
        run(&["tag", "-f", "-a", "moving", "-m", "second", "HEAD"]);

        let git_dir = work.join(".git");
        let packed = fs::read_to_string(git_dir.join("packed-refs")).expect("read packed refs");
        assert!(
            packed.contains(&format!("^{ancestor}")),
            "setup must retain the stale packed peeled OID: {packed}"
        );
        let ancestor_oid = GitOid::parse_hex(&ancestor).expect("ancestor OID");
        let tip_oid = GitOid::parse_hex(&tip).expect("tip OID");
        let oids = mirror_ref_oids(&git_dir).expect("enumerate native mirror refs");
        assert!(
            !oids.contains(&ancestor_oid),
            "the stale packed peel must not survive loose-ref shadowing: {oids:?}"
        );
        assert_eq!(oids, HashSet::from([tip_oid]));
    }

    #[test]
    fn missing_blob_verifies_reordered_and_wrong_length_chunk_indexes() {
        let scratch = Scratch::new("missing-chunk-index");
        let store = CasMerkleStore::open(scratch.join("cas")).expect("open CAS");
        let mut bytes = vec![0_u8; 5 * 1024 * 1024 + 123];
        let mut random = 0x5eed_c0de_f00d_beef_u64;
        for byte in &mut bytes {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            *byte = random.to_le_bytes()[0];
        }
        let (blob, size) = store.put_bytes_blob(&bytes).expect("store chunked blob");
        assert!(size > 4 * 1024 * 1024);
        let index = store
            .cas()
            .read_chunk_index(&blob)
            .expect("read valid chunk index");
        assert!(index.chunks.len() >= 2, "test data must span chunks");
        let valid = index.encode().expect("encode valid index");

        let mut reordered = index.clone();
        reordered.chunks.reverse();
        let mut wrong_lengths = index.clone();
        let expand = wrong_lengths
            .chunks
            .iter()
            .position(|chunk| chunk.len < 4 * 1024 * 1024)
            .expect("a chunk below the maximum length");
        let shrink = (0..wrong_lengths.chunks.len())
            .find(|&idx| idx != expand && wrong_lengths.chunks[idx].len > 1)
            .expect("another shrinkable chunk");
        wrong_lengths.chunks[expand].len += 1;
        wrong_lengths.chunks[shrink].len -= 1;
        assert!(wrong_lengths.chunks[shrink].len > 0);
        let mut bad_format = valid.clone();
        bad_format.truncate(20);

        let cases = [
            ("reordered", reordered.encode().expect("encode reordered")),
            (
                "wrong-length",
                wrong_lengths.encode().expect("encode wrong lengths"),
            ),
            ("bad-format", bad_format),
        ];
        for (label, encoded) in cases {
            let path = store.cas().chunk_index_path(&blob);
            fs::remove_file(&path).expect("remove read-only valid index");
            fs::write(&path, encoded).expect("plant damaged index");
            assert!(
                store.cas().verify_stored_chunk_index(&blob).is_err(),
                "{label} index must fail verification"
            );

            // A digest inserted as a *tree* must not suppress blob checks.
            let mut complete = VerifiedCasObjects::default();
            complete.trees.insert(blob.clone());
            let missing = store
                .missing_blob(&blob, &mut complete)
                .unwrap_or_else(|error| panic!("{label}: damage is repairable, got {error}"));
            assert_eq!(
                missing.as_ref(),
                Some(&blob),
                "{label}: expected the damaged index to be reported missing"
            );
            assert!(
                !complete.blobs.contains(&blob),
                "failed verification must not cache the blob"
            );
        }

        let path = store.cas().chunk_index_path(&blob);
        fs::remove_file(&path).expect("remove damaged index");
        fs::write(&path, valid).expect("restore valid index");
        let mut complete = VerifiedCasObjects::default();
        complete.trees.insert(blob.clone());
        assert_eq!(
            store
                .missing_blob(&blob, &mut complete)
                .expect("repaired index"),
            None
        );
        assert!(complete.blobs.contains(&blob));
    }

    fn simple_commit_mirror(label: &str) -> (Scratch, PathBuf, String) {
        let scratch = Scratch::new(label);
        let work = scratch.join("work");
        let init = crate::git_process::git_command("git")
            .args(["init", "-q", "--initial-branch=main"])
            .arg(&work)
            .output()
            .expect("git init");
        assert!(init.status.success(), "{init:?}");
        let run = |args: &[&str]| {
            let output = crate::git_process::git_command("git")
                .current_dir(&work)
                .args(args)
                .output()
                .expect("run git");
            assert!(output.status.success(), "{args:?}: {output:?}");
            String::from_utf8(output.stdout).expect("UTF-8 git output")
        };
        run(&["config", "user.name", "Mirror Test"]);
        run(&["config", "user.email", "mirror@example.invalid"]);
        fs::write(work.join("file.txt"), b"first\n").expect("first file");
        run(&["add", "file.txt"]);
        run(&["commit", "--no-gpg-sign", "-qm", "first"]);
        let commit = run(&["rev-parse", "HEAD"]).trim().to_string();
        (scratch, work.join(".git"), commit)
    }

    fn run_mirror_git(mirror: &Path, args: &[&str]) -> String {
        let output = crate::git_process::git_command("git")
            .arg("--git-dir")
            .arg(mirror)
            .args(args)
            .output()
            .expect("run git");
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).expect("UTF-8 git output")
    }

    #[test]
    fn mirror_ref_oids_recursively_peels_nested_annotated_tags() {
        let (_scratch, mirror, commit) = simple_commit_mirror("mirror-nested-tags");
        run_mirror_git(&mirror, &["tag", "-a", "inner", "-m", "inner", &commit]);
        let inner = run_mirror_git(&mirror, &["rev-parse", "refs/tags/inner"])
            .trim()
            .to_string();
        run_mirror_git(&mirror, &["tag", "-a", "outer", "-m", "outer", &inner]);
        run_mirror_git(&mirror, &["update-ref", "-d", "refs/heads/main"]);

        let expected = GitOid::parse_hex(&commit).expect("commit OID");
        let oids = mirror_ref_oids(&mirror).expect("recursively enumerate nested tag");
        assert_eq!(oids, HashSet::from([expected]));
    }

    struct RestorePermissions {
        path: PathBuf,
        mode: u32,
    }

    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            let mut permissions = fs::metadata(&self.path)
                .expect("stat directory before restoring permissions")
                .permissions();
            permissions.set_mode(self.mode);
            let _ = fs::set_permissions(&self.path, permissions);
        }
    }

    #[test]
    fn mirror_ref_oids_fails_closed_on_unreadable_refs_directory() {
        let (_scratch, mirror, _commit) = simple_commit_mirror("mirror-unreadable-refs");
        let locked = mirror.join("refs/heads/locked");
        fs::create_dir(&locked).expect("create unreadable ref directory");
        let mode = fs::metadata(&locked)
            .expect("stat ref directory")
            .permissions()
            .mode();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000))
            .expect("remove directory read permission");
        let restore = RestorePermissions {
            path: locked.clone(),
            mode,
        };

        let error = mirror_ref_oids(&mirror).expect_err("unreadable refs must fail closed");
        assert!(
            matches!(error, D6StoreError::Io(_)),
            "expected propagated read_dir I/O error: {error}"
        );
        drop(restore);
    }

    #[test]
    fn mirror_ref_oids_fails_closed_on_broken_loose_ref_warning() {
        let (_scratch, mirror, _commit) = simple_commit_mirror("mirror-broken-loose-ref");
        fs::write(mirror.join("refs/heads/broken"), b"not-an-oid\n")
            .expect("plant broken loose ref");

        let error = mirror_ref_oids(&mirror).expect_err("broken-ref warning must fail closed");
        let detail = error.to_string();
        assert!(detail.contains("for-each-ref"), "{detail}");
        assert!(detail.contains("broken ref"), "{detail}");
    }

    #[test]
    fn mirror_ref_oids_fails_closed_on_missing_or_symlink_head() {
        for symlink_head in [false, true] {
            let label = if symlink_head {
                "symlink-head"
            } else {
                "missing-head"
            };
            let (_scratch, mirror, _commit) = simple_commit_mirror(label);
            let head = mirror.join("HEAD");
            fs::remove_file(&head).expect("remove mirror HEAD");
            if symlink_head {
                symlink("HEAD-target-missing", &head).expect("replace HEAD with a symlink");
            }
            assert!(
                mirror.join("objects").is_dir(),
                "{label}: objects must remain so the directory looks damaged rather than plain"
            );

            let error = mirror_ref_oids(&mirror)
                .expect_err("{label}: damaged mirror HEAD must fail closed");
            assert!(
                matches!(error, D6StoreError::InvalidInput(_)),
                "{label}: expected InvalidInput, got {error:?}"
            );
            assert!(
                error.to_string().contains("HEAD"),
                "{label}: error must identify HEAD: {error}"
            );
        }
    }
}
