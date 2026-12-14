//! Offline R2 `git bundle` export -> blank-CAS import roundtrip verification for pure-D6 stores.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use spawn_cas::{CommitObject, Digest, GitOid, Snapshot};

use crate::cas_merkle::{CasMerkleStore, D6RefKind, D6StoreError, RefLedger, is_pointer_sized};
use crate::git_border::{
    GitBorderAdapter, ImportBlobCache, ImportTreeCache, OwnedDir, ensure_git_ok,
    ledger_ref_to_git_ref, run_with_stdin,
};
use crate::tree_path::TreePath;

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

/// Execute an end-to-end R2 backup & disaster-recovery drill: export `project` to a bundle,
/// verify/unbundle/fsck into a fresh bare repo, re-import into a blank [`CasMerkleStore`],
/// and assert full DAG, ref, and `> 100 MiB` local-only file parity.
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

    let drill_dir = OwnedDir::create("spawn-d6-bundle-drill")?;
    let export_mirror = drill_dir.path().join("export_mirror.git");
    let restore_bare = drill_dir.path().join("restore_bare.git");
    let blank_cas_dir = drill_dir.path().join("blank_cas");

    adapter.export_project(store, &ledger, project, &export_mirror)?;
    let create_out = adapter
        .git_bare(&export_mirror)
        .args(["bundle", "create"])
        .arg(bundle_path)
        .arg("--all")
        .output()?;
    ensure_git_ok("bundle create", &create_out)?;
    let bundle_bytes = fs::symlink_metadata(bundle_path)?.len();

    adapter.init_bare_repo(&restore_bare)?;
    for (label, args) in [
        ("bundle verify", vec!["bundle", "verify"]),
        ("bundle unbundle", vec!["bundle", "unbundle"]),
    ] {
        let out = adapter
            .git_bare(&restore_bare)
            .args(args)
            .arg(bundle_path)
            .output()?;
        ensure_git_ok(label, &out)?;
        if label == "bundle unbundle" {
            apply_unbundled_refs(adapter, &restore_bare, &out.stdout)?;
        }
    }
    let fsck_out = adapter
        .git_bare(&restore_bare)
        .args(["fsck", "--full", "--strict"])
        .output()?;
    ensure_git_ok("fsck --full --strict", &fsck_out)?;

    let blank_cas = CasMerkleStore::open(&blank_cas_dir)?;
    let restored = import_bare_repo_into_blank_store(adapter, &blank_cas, &restore_bare)?;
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
    let mut oid_cache = HashMap::new();
    let mut refs = BTreeMap::new();
    let mut queue = VecDeque::new();
    let mut snapshots = BTreeMap::new();
    let mut oid_trees = BTreeMap::new();
    let mut all_v1 = true;
    let mut tree_large_cache: HashMap<Digest, Vec<(TreePath, Digest, u64)>> = HashMap::new();
    let mut large_files = BTreeSet::new();

    for row in ledger.list_refs(Some(project))? {
        if row.kind == D6RefKind::Wip {
            continue;
        }
        let oid = store.resolve_snapshot_oid_cached(None, &row.snapshot, &mut oid_cache)?;
        if let Some(ledger_row) = ledger.get_snapshot(&row.snapshot)?
            && ledger_row.git_oid != oid
        {
            return Err(D6StoreError::OidMismatch {
                what: "source ledger snapshot",
                expected: oid.to_hex(),
                actual: ledger_row.git_oid.to_hex(),
            });
        }
        refs.insert(
            ledger_ref_to_git_ref(row.kind, &row.name),
            (row.snapshot.clone(), oid),
        );
        queue.push_back(row.snapshot);
    }

    while let Some(snap_id) = queue.pop_front() {
        if snapshots.contains_key(&snap_id) {
            continue;
        }
        let oid = store.resolve_snapshot_oid_cached(None, &snap_id, &mut oid_cache)?;
        let commit = store.cas().get_commit_object(&snap_id)?;
        if matches!(commit, CommitObject::V2(_)) {
            all_v1 = false;
        }
        let tree_digest = commit.tree().clone();
        oid_trees.insert(oid, tree_digest.clone());
        let large_in_tree = if let Some(cached) = tree_large_cache.get(&tree_digest) {
            cached.clone()
        } else {
            let found: Vec<_> = store
                .flatten_tree(&tree_digest)?
                .into_iter()
                .filter_map(|(path_bytes, entry)| {
                    is_pointer_sized(&entry)
                        .then(|| {
                            entry
                                .digest()
                                .map(|d| (TreePath::from_bytes(path_bytes), d, entry.size))
                        })
                        .flatten()
                })
                .collect();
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

fn apply_unbundled_refs(
    adapter: &GitBorderAdapter,
    restore_bare: &Path,
    unbundle_stdout: &[u8],
) -> Result<(), D6StoreError> {
    let mut script = String::new();
    let mut main_present = false;
    let mut first_branch = None::<String>;
    for line in String::from_utf8_lossy(unbundle_stdout).lines() {
        let Some((oid_hex, ref_name)) = line.trim().split_once(' ') else {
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
        let out = run_with_stdin(
            adapter
                .git_bare(restore_bare)
                .args(["update-ref", "--stdin"]),
            script.as_bytes(),
        )?;
        ensure_git_ok("update-ref --stdin unbundle", &out)?;
    }
    if let Some(target) = main_present
        .then_some("refs/heads/main")
        .or(first_branch.as_deref())
    {
        let out = adapter
            .git_bare(restore_bare)
            .args(["symbolic-ref", "HEAD", target])
            .output()?;
        ensure_git_ok("symbolic-ref HEAD", &out)?;
    }
    Ok(())
}

struct BlankRestoreResult {
    snapshots: BTreeMap<Digest, GitOid>,
    oid_trees: BTreeMap<GitOid, Digest>,
    refs: BTreeMap<String, (Digest, GitOid)>,
    missing_large_files: Vec<LocalOnlyLargeFile>,
}

fn import_bare_repo_into_blank_store(
    adapter: &GitBorderAdapter,
    store: &CasMerkleStore,
    bare_repo: &Path,
) -> Result<BlankRestoreResult, D6StoreError> {
    let raw_refs = adapter.list_bare_commit_refs(bare_repo)?;
    let tips: Vec<GitOid> = raw_refs.iter().map(|r| r.commit_oid).collect();
    let commit_order = adapter.topo_rev_list(bare_repo, &tips)?;
    let mut blob_cache = ImportBlobCache::new();
    let mut tree_cache = ImportTreeCache::new();
    let mut commit_map: HashMap<GitOid, (Digest, GitOid)> = HashMap::new();
    let mut snapshots = BTreeMap::new();
    let mut oid_trees = BTreeMap::new();
    let mut missing_large = BTreeSet::new();

    for &commit_oid in &commit_order {
        let parsed = adapter.read_git_commit(bare_repo, commit_oid)?;
        let (tree_digest, tree_missing_large) = adapter.import_git_tree_with_opts(
            store,
            bare_repo,
            parsed.tree_oid,
            true,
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
        for p_oid in &parsed.parent_oids {
            let (p_digest, _) = commit_map.get(p_oid).ok_or_else(|| {
                D6StoreError::InvalidInput(format!("missing restored parent commit {p_oid}"))
            })?;
            parent_digests.push(p_digest.clone());
        }
        let snap = Snapshot {
            tree: tree_digest,
            parents: parent_digests,
            commit_body: parsed.commit_body,
        };
        let snap_id = store.cas().put_merkle_snapshot(&snap)?;
        let projected_commit = store.project_snapshot_oid(&snap, &parsed.parent_oids)?;
        if projected_commit != commit_oid {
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
        commit_map.insert(commit_oid, (snap_id.clone(), projected_commit));
        snapshots.insert(snap_id, projected_commit);
    }

    store.cas().sync_store()?;
    let refs = raw_refs
        .into_iter()
        .map(|raw| (raw.git_ref, commit_map[&raw.commit_oid].clone()))
        .collect();
    Ok(BlankRestoreResult {
        snapshots,
        oid_trees,
        refs,
        missing_large_files: missing_large.into_iter().collect(),
    })
}

fn verify_restored_matches_source(
    source: &ProjectInventory,
    restored: &BlankRestoreResult,
) -> Result<(), D6StoreError> {
    fn ref_oids(m: &BTreeMap<String, (Digest, GitOid)>) -> BTreeMap<&String, GitOid> {
        m.iter().map(|(k, (_, oid))| (k, *oid)).collect()
    }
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
    if ref_oids(&source.refs) != ref_oids(&restored.refs) {
        return Err(D6StoreError::InvalidInput(format!(
            "restored bundle ref GitOids diverged: expected {}, got {}",
            source.refs.len(),
            restored.refs.len()
        )));
    }
    let map_large = |items: &[LocalOnlyLargeFile], snaps: &BTreeMap<Digest, GitOid>| {
        items
            .iter()
            .map(|f| {
                (
                    snaps.get(&f.snapshot).copied(),
                    f.path.clone(),
                    f.digest.clone(),
                    f.size,
                )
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
