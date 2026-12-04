//! Offline R2 `git bundle` export -> blank-CAS import roundtrip verification for pure-D6 stores.
//!
//! Safety invariants:
//! - Depends strictly on `spawn-host` + `spawn-cas` (zero database dependencies).
//! - All Git commands go exclusively through [`crate::git_process::git_command`].

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use spawn_cas::{
    CommitObject, Digest, ExtraGcRoots, GIT_POINTER_THRESHOLD, GitOid, NS_BLOB, Snapshot, Store,
    Tree, TreeEntry, git_pointer_bytes,
};

use crate::cas_merkle::{
    CasMerkleStore, D6RefKind, D6StoreError, RefLedger, SnapshotRecord, is_pointer_sized,
};
use crate::git_border::GitBorderAdapter;
use crate::git_process::git_command;
use crate::tree_path::{TreePath, nul_fields};

static BUNDLE_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Description of one `> GIT_POINTER_THRESHOLD` (`100 MiB`) local-durable-only blob omitted from R2 bundles.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct LocalOnlyLargeFile {
    /// Snapshot digest referencing this large blob.
    pub snapshot: Digest,
    /// Repository-relative path inside that snapshot's tree.
    pub path: TreePath,
    /// Canonical whole-file SHA-256 digest in host CAS.
    pub digest: Digest,
    /// Unchunked byte length (`> GIT_POINTER_THRESHOLD`).
    pub size: u64,
}

/// Result of an end-to-end R2 `git bundle` export -> blank-store import recovery drill.
///
/// For `CommitV2` or mixed V1/V2 DAGs, roundtrip verification proves identical `(GitOid -> tree)`
/// content, ref targets, and `> 100 MiB` local-only file inventories. Structured `CommitV2`
/// `actor` and `intent` metadata live exclusively in CAS (`spawn-commit-v2`) and are not carried
/// through a plain Git bundle roundtrip (off-host bundle re-imports materialize `V1` snapshots from
/// projected Git commit bodies).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleDrillReport {
    /// Audited project name.
    pub project: String,
    /// Path to generated `.bundle` file.
    pub bundle_path: PathBuf,
    /// Bundle byte size on disk.
    pub bundle_bytes: u64,
    /// Number of reachable snapshots recomputed bit-for-bit in an isolated blank `CasMerkleStore`.
    pub snapshots_verified: usize,
    /// Recomputed `(snapshot_id, git_oid)` per exported Git ref.
    pub refs_verified: BTreeMap<String, (Digest, GitOid)>,
    /// All `> 100 MiB` (`GIT_POINTER_THRESHOLD`) local-only entries observed in source snapshots.
    pub local_only_large_files: Vec<LocalOnlyLargeFile>,
    /// Missing `> 100 MiB` local-only entries explicitly reported (not errored) during off-host restore.
    pub missing_local_only_large_files: Vec<LocalOnlyLargeFile>,
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn create(tag: &str) -> Result<Self, D6StoreError> {
        let seq = BUNDLE_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "spawn-d6-bundle-{tag}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct DynLedgerBridge<'a, L: RefLedger + ?Sized>(&'a L);

impl<L: RefLedger + ?Sized> RefLedger for DynLedgerBridge<'_, L> {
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

    fn record_snapshots(&self, rows: &[SnapshotRecord]) -> Result<Vec<Digest>, D6StoreError> {
        self.0.record_snapshots(rows)
    }

    fn get_snapshot(
        &self,
        id: &Digest,
    ) -> Result<Option<crate::cas_merkle::LedgerSnapshot>, D6StoreError> {
        self.0.get_snapshot(id)
    }

    fn get_snapshot_by_oid(
        &self,
        git_oid: &GitOid,
    ) -> Result<Option<crate::cas_merkle::LedgerSnapshot>, D6StoreError> {
        self.0.get_snapshot_by_oid(git_oid)
    }

    fn recorded_snapshots(
        &self,
        git_oids: &[GitOid],
    ) -> Result<HashMap<GitOid, crate::cas_merkle::LedgerSnapshot>, D6StoreError> {
        self.0.recorded_snapshots(git_oids)
    }

    // Forward the batch graph reads so the wrapped ledger's PostgreSQL
    // recursive-CTE overrides are not shadowed by trait defaults.
    fn snapshots_by_ids(
        &self,
        ids: &[Digest],
    ) -> Result<HashMap<Digest, crate::cas_merkle::LedgerSnapshot>, D6StoreError> {
        self.0.snapshots_by_ids(ids)
    }

    fn snapshot_reaches(&self, roots: &[Digest], target: &Digest) -> Result<bool, D6StoreError> {
        self.0.snapshot_reaches(roots, target)
    }

    fn reachable_snapshots(&self, roots: &[Digest]) -> Result<HashSet<Digest>, D6StoreError> {
        self.0.reachable_snapshots(roots)
    }

    fn reachable_snapshot_rows(
        &self,
        roots: &[Digest],
    ) -> Result<HashMap<Digest, crate::cas_merkle::LedgerSnapshot>, D6StoreError> {
        self.0.reachable_snapshot_rows(roots)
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

    fn list_refs(
        &self,
        project: Option<&str>,
    ) -> Result<Vec<crate::cas_merkle::LedgerRef>, D6StoreError> {
        self.0.list_refs(project)
    }

    fn list_projects(&self) -> Result<Vec<String>, D6StoreError> {
        self.0.list_projects()
    }

    fn list_extra_gc_roots(&self) -> Result<Vec<Digest>, D6StoreError> {
        self.0.list_extra_gc_roots()
    }

    fn list_extra_gc_roots_typed(&self) -> Result<ExtraGcRoots, D6StoreError> {
        self.0.list_extra_gc_roots_typed()
    }

    fn retire_project_refs(&self, project: &str, reason: &str) -> Result<usize, D6StoreError> {
        self.0.retire_project_refs(project, reason)
    }
}

/// Execute an end-to-end R2 backup & disaster-recovery drill:
/// 1. Enumerate all reachable snapshots, refs, and `> 100 MiB` local-only files for `project`.
/// 2. Export `project` via `adapter` into a temporary bare mirror and write `bundle_path` (`git bundle create`).
/// 3. Verify and unbundle `bundle_path` into a fresh empty bare repo (`git bundle verify` + `git fsck --full --strict`).
/// 4. Import the unbundled repo into a blank temporary [`CasMerkleStore`] (tolerating missing
///    `> 100 MiB` local-only blobs via `spawn-pointer-v1` while listing them explicitly).
/// 5. For pure-V1 DAGs, assert every `snapshot_id` and `git_oid` recomputes bit-for-bit; for
///    `CommitV2` or mixed V1/V2 DAGs, verify `(GitOid -> tree)` equivalence and refs because
///    structured `CommitV2` `actor` / `intent` metadata live in CAS and are not carried inside a
///    plain Git bundle roundtrip.
pub fn verify_bundle_snapshot_roundtrip<L: RefLedger + ?Sized>(
    store: &CasMerkleStore,
    ledger: &L,
    adapter: &GitBorderAdapter,
    project: &str,
    bundle_path: &Path,
) -> Result<BundleDrillReport, D6StoreError> {
    let source = collect_project_dag_inventory(store, ledger, project)?;
    if source.refs.is_empty() {
        return Err(D6StoreError::InvalidInput(format!(
            "project {project:?} has no non-WIP refs to bundle"
        )));
    }

    if let Some(parent) = bundle_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let drill_dir = TempDirGuard::create("drill")?;
    let export_mirror = drill_dir.path().join("export_mirror.git");
    let restore_bare = drill_dir.path().join("restore_bare.git");
    let blank_cas_dir = drill_dir.path().join("blank_cas");

    let bridge = DynLedgerBridge(ledger);
    let _export_report = adapter.export_project(store, &bridge, project, &export_mirror)?;

    let create_out = git_bare_cmd(&export_mirror)
        .arg("bundle")
        .arg("create")
        .arg(bundle_path)
        .arg("--all")
        .output()?;
    ensure_git_cmd_ok("bundle create", &create_out)?;
    let bundle_bytes = fs::symlink_metadata(bundle_path)?.len();

    let init_out = git_command("git")
        .arg("init")
        .arg("--bare")
        .arg(&restore_bare)
        .output()?;
    ensure_git_cmd_ok("init --bare restore", &init_out)?;

    let verify_out = git_bare_cmd(&restore_bare)
        .arg("bundle")
        .arg("verify")
        .arg(bundle_path)
        .output()?;
    ensure_git_cmd_ok("bundle verify", &verify_out)?;

    let unbundle_out = git_bare_cmd(&restore_bare)
        .arg("bundle")
        .arg("unbundle")
        .arg(bundle_path)
        .output()?;
    ensure_git_cmd_ok("bundle unbundle", &unbundle_out)?;
    apply_unbundled_refs(&restore_bare, &unbundle_out.stdout)?;

    let fsck_out = git_bare_cmd(&restore_bare)
        .args(["fsck", "--full", "--strict"])
        .output()?;
    ensure_git_cmd_ok("fsck --full --strict", &fsck_out)?;

    let blank_cas = CasMerkleStore::open(&blank_cas_dir)?;
    let restored = import_bare_repo_into_blank_store(&blank_cas, &restore_bare)?;

    verify_restored_matches_source(&source, &restored)?;

    Ok(BundleDrillReport {
        project: project.to_string(),
        bundle_path: bundle_path.to_path_buf(),
        bundle_bytes,
        snapshots_verified: restored.snapshots.len(),
        refs_verified: restored.refs,
        local_only_large_files: source.local_only_large_files,
        missing_local_only_large_files: restored.missing_large_files,
    })
}

struct ProjectInventory {
    snapshots: BTreeMap<Digest, GitOid>,
    oid_trees: BTreeMap<GitOid, Digest>,
    refs: BTreeMap<String, (Digest, GitOid)>,
    local_only_large_files: Vec<LocalOnlyLargeFile>,
    all_v1: bool,
}

fn collect_project_dag_inventory<L: RefLedger + ?Sized>(
    store: &CasMerkleStore,
    ledger: &L,
    project: &str,
) -> Result<ProjectInventory, D6StoreError> {
    let rows = ledger.list_refs(Some(project))?;
    let mut oid_cache = HashMap::new();
    let mut refs = BTreeMap::new();
    let mut queue = VecDeque::new();
    let mut snapshots = BTreeMap::new();
    let mut oid_trees = BTreeMap::new();
    let mut all_v1 = true;
    let mut tree_large_cache: HashMap<Digest, Vec<(TreePath, Digest, u64)>> = HashMap::new();
    let mut large_files = BTreeSet::new();

    for row in rows {
        if row.kind == D6RefKind::Wip {
            continue;
        }
        let git_ref = ledger_ref_to_git_ref(row.kind, &row.name);
        let oid = resolve_cas_snapshot_oid(store, &row.snapshot, &mut oid_cache)?;
        if let Some(ledger_row) = ledger.get_snapshot(&row.snapshot)?
            && ledger_row.git_oid != oid
        {
            return Err(D6StoreError::OidMismatch {
                what: "source ledger snapshot",
                expected: oid.to_hex(),
                actual: ledger_row.git_oid.to_hex(),
            });
        }
        refs.insert(git_ref, (row.snapshot.clone(), oid));
        queue.push_back(row.snapshot);
    }

    while let Some(snap_id) = queue.pop_front() {
        if snapshots.contains_key(&snap_id) {
            continue;
        }
        let oid = resolve_cas_snapshot_oid(store, &snap_id, &mut oid_cache)?;
        let commit = store.cas().get_commit_object(&snap_id)?;
        if matches!(commit, CommitObject::V2(_)) {
            all_v1 = false;
        }
        let tree_digest = commit.tree().clone();
        oid_trees.insert(oid, tree_digest.clone());
        let large_in_tree = if let Some(cached) = tree_large_cache.get(&tree_digest) {
            cached.clone()
        } else {
            let mut found = Vec::new();
            for (path_bytes, entry) in store.flatten_tree(&tree_digest)? {
                if is_pointer_sized(&entry)
                    && let Some(digest) = entry.digest()
                {
                    found.push((TreePath::from_bytes(path_bytes), digest, entry.size));
                }
            }
            tree_large_cache.insert(tree_digest, found.clone());
            found
        };
        for (path, digest, size) in large_in_tree {
            large_files.insert(LocalOnlyLargeFile {
                snapshot: snap_id.clone(),
                path,
                digest,
                size,
            });
        }
        for p in commit.parents() {
            if !snapshots.contains_key(p) {
                queue.push_back(p.clone());
            }
        }
        snapshots.insert(snap_id, oid);
    }

    Ok(ProjectInventory {
        snapshots,
        oid_trees,
        refs,
        local_only_large_files: large_files.into_iter().collect(),
        all_v1,
    })
}

fn apply_unbundled_refs(restore_bare: &Path, unbundle_stdout: &[u8]) -> Result<(), D6StoreError> {
    let text = String::from_utf8_lossy(unbundle_stdout);
    let mut script = String::new();
    let mut main_present = false;
    let mut first_branch = None::<String>;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((oid_hex, ref_name)) = trimmed.split_once(' ') else {
            continue;
        };
        if !ref_name.starts_with("refs/") {
            continue;
        }
        let oid = GitOid::parse_hex(oid_hex)?;
        let _ = writeln!(script, "update {ref_name} {oid}");
        if ref_name == "refs/heads/main" {
            main_present = true;
        } else if first_branch.is_none() && ref_name.starts_with("refs/heads/") {
            first_branch = Some(ref_name.to_string());
        }
    }

    if !script.is_empty() {
        let out = run_cmd_with_stdin(
            git_bare_cmd(restore_bare).args(["update-ref", "--stdin"]),
            script.as_bytes(),
        )?;
        ensure_git_cmd_ok("update-ref --stdin unbundle", &out)?;
    }
    let head_target = if main_present {
        Some("refs/heads/main")
    } else {
        first_branch.as_deref()
    };
    if let Some(target) = head_target {
        let out = git_bare_cmd(restore_bare)
            .args(["symbolic-ref", "HEAD", target])
            .output()?;
        ensure_git_cmd_ok("symbolic-ref HEAD", &out)?;
    }
    Ok(())
}

struct BlankRestoreResult {
    snapshots: BTreeMap<Digest, GitOid>,
    oid_trees: BTreeMap<GitOid, Digest>,
    refs: BTreeMap<String, (Digest, GitOid)>,
    missing_large_files: Vec<LocalOnlyLargeFile>,
}

type DrillLargeEntry = (TreePath, Digest, u64);
type DrillBlobCache = HashMap<(GitOid, bool), (Digest, u64, bool)>;
type DrillTreeCache = HashMap<GitOid, (Digest, Vec<DrillLargeEntry>)>;

fn import_bare_repo_into_blank_store(
    store: &CasMerkleStore,
    bare_repo: &Path,
) -> Result<BlankRestoreResult, D6StoreError> {
    let raw_refs = list_bare_commit_refs(bare_repo)?;
    let commit_order = topo_rev_list(bare_repo, &raw_refs)?;
    let mut blob_cache: DrillBlobCache = HashMap::new();
    let mut tree_cache: DrillTreeCache = HashMap::new();
    let mut commit_map: HashMap<GitOid, (Digest, GitOid)> = HashMap::new();
    let mut snapshots = BTreeMap::new();
    let mut oid_trees = BTreeMap::new();
    let mut missing_large = BTreeSet::new();

    for commit_oid in &commit_order {
        let parsed = read_git_commit(bare_repo, *commit_oid)?;
        let (tree_digest, tree_missing_large) = import_tree_tolerating_missing_large(
            store,
            bare_repo,
            parsed.tree_oid,
            &mut blob_cache,
            &mut tree_cache,
        )?;
        let projected_tree = store.project_tree_oid(&tree_digest)?;
        if projected_tree != parsed.tree_oid {
            return Err(D6StoreError::OidMismatch {
                what: "restored bundle tree",
                expected: parsed.tree_oid.to_hex(),
                actual: projected_tree.to_hex(),
            });
        }

        let mut parent_digests = Vec::with_capacity(parsed.parent_oids.len());
        let mut parent_oids = Vec::with_capacity(parsed.parent_oids.len());
        for p_oid in &parsed.parent_oids {
            let (p_digest, _) = commit_map.get(p_oid).ok_or_else(|| {
                D6StoreError::InvalidInput(format!("missing restored parent commit {p_oid}"))
            })?;
            parent_digests.push(p_digest.clone());
            parent_oids.push(*p_oid);
        }

        let snap = Snapshot {
            tree: tree_digest,
            parents: parent_digests,
            commit_body: parsed.commit_body,
        };
        let snap_id = store.cas().put_merkle_snapshot(&snap)?;
        let projected_commit = store.project_snapshot_oid(&snap, &parent_oids)?;
        if projected_commit != *commit_oid {
            return Err(D6StoreError::OidMismatch {
                what: "restored bundle commit",
                expected: commit_oid.to_hex(),
                actual: projected_commit.to_hex(),
            });
        }
        for (path, digest, size) in tree_missing_large {
            missing_large.insert(LocalOnlyLargeFile {
                snapshot: snap_id.clone(),
                path,
                digest,
                size,
            });
        }
        oid_trees.insert(projected_commit, snap.tree);
        commit_map.insert(*commit_oid, (snap_id.clone(), projected_commit));
        snapshots.insert(snap_id, projected_commit);
    }

    store.cas().sync_store()?;

    let mut refs = BTreeMap::new();
    for raw in raw_refs {
        let (snap_id, oid) = &commit_map[&raw.commit_oid];
        refs.insert(raw.git_ref, (snap_id.clone(), *oid));
    }

    Ok(BlankRestoreResult {
        snapshots,
        oid_trees,
        refs,
        missing_large_files: missing_large.into_iter().collect(),
    })
}

fn import_tree_tolerating_missing_large(
    store: &CasMerkleStore,
    repo: &Path,
    tree_oid: GitOid,
    blob_cache: &mut DrillBlobCache,
    tree_cache: &mut DrillTreeCache,
) -> Result<(Digest, Vec<DrillLargeEntry>), D6StoreError> {
    if let Some(cached) = tree_cache.get(&tree_oid) {
        return Ok(cached.clone());
    }
    let out = git_bare_cmd(repo)
        .args(["ls-tree", "-z", &tree_oid.to_hex()])
        .output()?;
    ensure_git_cmd_ok("ls-tree -z", &out)?;

    let mut entries = Vec::new();
    let mut missing_large = Vec::new();
    for record in nul_fields(&out.stdout) {
        let tab_pos = record.iter().position(|&b| b == b'\t').ok_or_else(|| {
            D6StoreError::InvalidInput("malformed ls-tree record missing tab".to_string())
        })?;
        let meta = std::str::from_utf8(&record[..tab_pos])
            .map_err(|_| D6StoreError::InvalidInput("non-utf8 ls-tree header".to_string()))?;
        let name = record[tab_pos + 1..].to_vec();
        let parts: Vec<&str> = meta.split(' ').collect();
        if parts.len() != 3 {
            return Err(D6StoreError::InvalidInput(format!(
                "unexpected ls-tree metadata: {meta:?}"
            )));
        }
        let (mode, obj_type, oid_hex) = (parts[0], parts[1], parts[2]);
        let obj_oid = GitOid::parse_hex(oid_hex)?;
        match (mode, obj_type) {
            ("040000", "tree") => {
                let (sub_digest, sub_missing) = import_tree_tolerating_missing_large(
                    store, repo, obj_oid, blob_cache, tree_cache,
                )?;
                for (sub_path, digest, size) in sub_missing {
                    let mut full = Vec::with_capacity(name.len() + 1 + sub_path.as_bytes().len());
                    full.extend_from_slice(&name);
                    full.push(b'/');
                    full.extend_from_slice(sub_path.as_bytes());
                    missing_large.push((TreePath::from_bytes(full), digest, size));
                }
                entries.push(TreeEntry::dir(name, &sub_digest));
            }
            ("160000", "commit") => {
                entries.push(TreeEntry::gitlink(name, obj_oid.as_bytes())?);
            }
            ("100644" | "100755" | "120000", "blob") => {
                let allow_ptr = mode != "120000";
                let key = (obj_oid, allow_ptr);
                let (digest, size, missing_local) = if let Some(hit) = blob_cache.get(&key) {
                    hit.clone()
                } else {
                    let imported = import_blob_for_drill(store.cas(), repo, obj_oid, allow_ptr)?;
                    blob_cache.insert(key, imported.clone());
                    imported
                };
                if missing_local {
                    missing_large.push((TreePath::from_bytes(name.clone()), digest.clone(), size));
                }
                let entry = match mode {
                    "100644" => TreeEntry::file(name, &digest, size),
                    "100755" => TreeEntry::executable(name, &digest, size),
                    "120000" => TreeEntry::symlink(name, &digest, size),
                    _ => unreachable!(),
                };
                entries.push(entry);
            }
            _ => {
                return Err(D6StoreError::InvalidInput(format!(
                    "unsupported ls-tree mode={mode} type={obj_type}"
                )));
            }
        }
    }

    let tree = Tree::from_entries(entries)?;
    let digest = store.put_tree_cached(&tree)?;
    let value = (digest.clone(), missing_large.clone());
    tree_cache.insert(tree_oid, value);
    Ok((digest, missing_large))
}

fn import_blob_for_drill(
    cas: &Store,
    repo: &Path,
    blob_oid: GitOid,
    allow_pointer_resolution: bool,
) -> Result<(Digest, u64, bool), D6StoreError> {
    let hex = blob_oid.to_hex();
    let size_out = git_bare_cmd(repo).args(["cat-file", "-s", &hex]).output()?;
    ensure_git_cmd_ok("cat-file -s", &size_out)?;
    let git_size: u64 = String::from_utf8_lossy(&size_out.stdout)
        .trim()
        .parse()
        .map_err(|_| D6StoreError::InvalidInput("invalid git blob size".to_string()))?;

    let mut child = git_bare_cmd(repo)
        .args(["cat-file", "blob", &hex])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| D6StoreError::InvalidInput("missing cat-file stdout".to_string()))?;

    if allow_pointer_resolution && git_size <= 256 {
        let mut small = Vec::new();
        stdout.read_to_end(&mut small)?;
        let out = child.wait_with_output()?;
        ensure_git_cmd_ok("cat-file blob", &out)?;
        if let Some((ptr_digest, ptr_size)) = parse_pointer_bytes(&small)
            && ptr_size > GIT_POINTER_THRESHOLD
        {
            if cas.has_blob(&ptr_digest)
                && cas.stream_blob(&ptr_digest, &mut io::sink())? == ptr_size
            {
                cas.touch(NS_BLOB, &ptr_digest)?;
                return Ok((ptr_digest, ptr_size, false));
            }
            return Ok((ptr_digest, ptr_size, true));
        }
        let stored = cas.put_blob(NS_BLOB, &mut small.as_slice())?;
        return Ok((stored.digest, stored.size, false));
    }

    let mut reader = BufReader::new(stdout);
    let stored_res = cas.put_blob(NS_BLOB, &mut reader);
    drop(reader);
    let out = child.wait_with_output()?;
    ensure_git_cmd_ok("cat-file blob", &out)?;
    let stored = stored_res?;
    if stored.size != git_size {
        return Err(D6StoreError::InvalidInput(format!(
            "blob {hex} streamed {} bytes vs git size {git_size}",
            stored.size
        )));
    }
    Ok((stored.digest, stored.size, false))
}

fn verify_restored_matches_source(
    source: &ProjectInventory,
    restored: &BlankRestoreResult,
) -> Result<(), D6StoreError> {
    if source.all_v1 {
        if source.snapshots != restored.snapshots {
            return Err(D6StoreError::InvalidInput(format!(
                "restored bundle snapshot inventory diverged: expected {}, got {}",
                source.snapshots.len(),
                restored.snapshots.len()
            )));
        }
        if source.refs != restored.refs {
            return Err(D6StoreError::InvalidInput(format!(
                "restored bundle refs diverged: expected {}, got {}",
                source.refs.len(),
                restored.refs.len()
            )));
        }
        if source.local_only_large_files != restored.missing_large_files {
            return Err(D6StoreError::InvalidInput(format!(
                "restored bundle local-only large file report diverged: expected {}, got {}",
                source.local_only_large_files.len(),
                restored.missing_large_files.len()
            )));
        }
        return Ok(());
    }

    if source.oid_trees != restored.oid_trees || source.snapshots.len() != restored.snapshots.len()
    {
        return Err(D6StoreError::InvalidInput(format!(
            "restored bundle CommitV2 commit/tree OID inventory diverged: expected {} ({}), got {} ({})",
            source.snapshots.len(),
            source.oid_trees.len(),
            restored.snapshots.len(),
            restored.oid_trees.len()
        )));
    }
    let source_ref_oids: BTreeMap<&String, GitOid> =
        source.refs.iter().map(|(k, (_, oid))| (k, *oid)).collect();
    let restored_ref_oids: BTreeMap<&String, GitOid> = restored
        .refs
        .iter()
        .map(|(k, (_, oid))| (k, *oid))
        .collect();
    if source_ref_oids != restored_ref_oids {
        return Err(D6StoreError::InvalidInput(format!(
            "restored bundle ref GitOids diverged: expected {}, got {}",
            source_ref_oids.len(),
            restored_ref_oids.len()
        )));
    }
    let map_large = |items: &[LocalOnlyLargeFile], snaps: &BTreeMap<Digest, GitOid>| {
        items
            .iter()
            .map(|f| {
                let oid = snaps.get(&f.snapshot).copied();
                (oid, f.path.clone(), f.digest.clone(), f.size)
            })
            .collect::<BTreeSet<_>>()
    };
    if map_large(&source.local_only_large_files, &source.snapshots)
        != map_large(&restored.missing_large_files, &restored.snapshots)
    {
        return Err(D6StoreError::InvalidInput(format!(
            "restored bundle local-only large file report diverged: expected {}, got {}",
            source.local_only_large_files.len(),
            restored.missing_large_files.len()
        )));
    }
    Ok(())
}

fn resolve_cas_snapshot_oid(
    store: &CasMerkleStore,
    id: &Digest,
    cache: &mut HashMap<Digest, GitOid>,
) -> Result<GitOid, D6StoreError> {
    if let Some(&oid) = cache.get(id) {
        return Ok(oid);
    }
    let commit = store.cas().get_commit_object(id)?;
    let mut p_oids = Vec::with_capacity(commit.parents().len());
    for parent in commit.parents() {
        p_oids.push(resolve_cas_snapshot_oid(store, parent, cache)?);
    }
    let oid = store.project_commit_object_oid(&commit, &p_oids)?;
    cache.insert(id.clone(), oid);
    Ok(oid)
}

fn ledger_ref_to_git_ref(kind: D6RefKind, name: &str) -> String {
    match kind {
        D6RefKind::Main | D6RefKind::Branch => {
            if name.starts_with("refs/") {
                name.to_string()
            } else {
                format!("refs/heads/{name}")
            }
        }
        D6RefKind::Tag => {
            if name.starts_with("refs/") {
                name.to_string()
            } else if let Some(stripped) = name.strip_prefix("tags/") {
                format!("refs/tags/{stripped}")
            } else {
                format!("refs/tags/{name}")
            }
        }
        D6RefKind::Wip => format!("refs/wip/{name}"),
    }
}

fn parse_pointer_bytes(bytes: &[u8]) -> Option<(Digest, u64)> {
    let text = std::str::from_utf8(bytes).ok()?;
    let rest = text.strip_prefix("spawn-pointer-v1\n")?;
    let mut lines = rest.split('\n');
    let digest_line = lines.next()?;
    let size_line = lines.next()?;
    let trailing = lines.next()?;
    if !trailing.is_empty() || lines.next().is_some() {
        return None;
    }
    let digest = Digest::parse(digest_line).ok()?;
    let size_str = size_line.strip_prefix("size ")?;
    let size: u64 = size_str.parse().ok()?;
    if git_pointer_bytes(&digest, size) != bytes {
        return None;
    }
    Some((digest, size))
}

fn next_line<'a>(bytes: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let rest = bytes.get(*pos..)?;
    if rest.is_empty() {
        return None;
    }
    let end = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
    let line = &rest[..end];
    *pos += if *pos + end < bytes.len() {
        end + 1
    } else {
        end
    };
    Some(line)
}

fn git_bare_cmd(bare_dir: &Path) -> Command {
    let mut cmd = git_command("git");
    cmd.arg("--git-dir")
        .arg(bare_dir)
        .arg("-c")
        .arg("core.quotepath=false");
    cmd
}

fn ensure_git_cmd_ok(action: &str, out: &std::process::Output) -> Result<(), D6StoreError> {
    if out.status.success() {
        return Ok(());
    }
    Err(D6StoreError::GitBorder {
        command: action.to_string(),
        detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    })
}

fn run_cmd_with_stdin(
    cmd: &mut Command,
    stdin_bytes: &[u8],
) -> Result<std::process::Output, D6StoreError> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stdin_bytes)?;
        stdin.flush()?;
    }
    Ok(child.wait_with_output()?)
}

struct BareRefItem {
    git_ref: String,
    commit_oid: GitOid,
}

fn list_bare_commit_refs(bare_dir: &Path) -> Result<Vec<BareRefItem>, D6StoreError> {
    let out = git_bare_cmd(bare_dir)
        .args([
            "for-each-ref",
            "--format=%(refname)%09%(objecttype)%09%(*objectname)%09%(objectname)%00",
            "refs/heads",
            "refs/tags",
        ])
        .output()?;
    ensure_git_cmd_ok("for-each-ref", &out)?;
    let mut items = Vec::new();
    for raw_rec in out.stdout.split(|&b| b == 0) {
        let rec = raw_rec.strip_prefix(b"\n").unwrap_or(raw_rec);
        if rec.is_empty() {
            continue;
        }
        let fields: Vec<&[u8]> = rec.splitn(4, |&b| b == b'\t').collect();
        if fields.len() != 4 {
            return Err(D6StoreError::InvalidInput(
                "malformed for-each-ref record".to_string(),
            ));
        }
        let git_ref = std::str::from_utf8(fields[0])
            .map_err(|_| D6StoreError::InvalidInput("non-utf8 git refname".to_string()))?
            .trim()
            .to_string();
        let obj_type = std::str::from_utf8(fields[1]).unwrap_or("").trim();
        let peeled = std::str::from_utf8(fields[2]).unwrap_or("").trim();
        let direct = std::str::from_utf8(fields[3]).unwrap_or("").trim();

        let commit_oid = if obj_type == "tag" {
            let oid = GitOid::parse_hex(peeled)?;
            let kind_out = git_bare_cmd(bare_dir)
                .args(["cat-file", "-t", peeled])
                .output()?;
            ensure_git_cmd_ok("cat-file -t", &kind_out)?;
            if String::from_utf8_lossy(&kind_out.stdout).trim() != "commit" {
                continue;
            }
            oid
        } else if obj_type == "commit" {
            GitOid::parse_hex(direct)?
        } else {
            continue;
        };

        items.push(BareRefItem {
            git_ref,
            commit_oid,
        });
    }
    Ok(items)
}

fn topo_rev_list(repo: &Path, refs: &[BareRefItem]) -> Result<Vec<GitOid>, D6StoreError> {
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    let mut tips = BTreeSet::new();
    for r in refs {
        tips.insert(r.commit_oid.to_hex());
    }
    let mut cmd = git_bare_cmd(repo);
    cmd.args(["rev-list", "--topo-order", "--reverse"]);
    for tip in &tips {
        cmd.arg(tip);
    }
    let out = cmd.output()?;
    ensure_git_cmd_ok("rev-list", &out)?;
    let mut commits = Vec::new();
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            commits.push(GitOid::parse_hex(trimmed)?);
        }
    }
    Ok(commits)
}

struct ParsedCommitData {
    tree_oid: GitOid,
    parent_oids: Vec<GitOid>,
    commit_body: Vec<u8>,
}

fn read_git_commit(repo: &Path, commit_oid: GitOid) -> Result<ParsedCommitData, D6StoreError> {
    let out = git_bare_cmd(repo)
        .args(["cat-file", "commit", &commit_oid.to_hex()])
        .output()?;
    ensure_git_cmd_ok("cat-file commit", &out)?;
    let raw = out.stdout;
    let mut pos = 0_usize;

    let tree_line = next_line(&raw, &mut pos)
        .ok_or_else(|| D6StoreError::InvalidInput("missing tree line".to_string()))?;
    let tree_hex = std::str::from_utf8(
        tree_line
            .strip_prefix(b"tree ")
            .ok_or_else(|| D6StoreError::InvalidInput("expected tree header".to_string()))?,
    )
    .map_err(|_| D6StoreError::InvalidInput("non-utf8 tree header".to_string()))?;
    let tree_oid = GitOid::parse_hex(tree_hex)?;

    let mut parent_oids = Vec::new();
    loop {
        let start = pos;
        let Some(line) = next_line(&raw, &mut pos) else {
            break;
        };
        if let Some(p_bytes) = line.strip_prefix(b"parent ") {
            let p_hex = std::str::from_utf8(p_bytes)
                .map_err(|_| D6StoreError::InvalidInput("non-utf8 parent header".to_string()))?;
            parent_oids.push(GitOid::parse_hex(p_hex)?);
        } else {
            pos = start;
            break;
        }
    }

    let commit_body = raw[pos..].to_vec();
    Ok(ParsedCommitData {
        tree_oid,
        parent_oids,
        commit_body,
    })
}
