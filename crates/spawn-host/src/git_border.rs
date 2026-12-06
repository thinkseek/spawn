//! D6 Phase 4 Step 2 (`#113` Fine Item 7.3): `GitBorderAdapter` — lossless
//! bidirectional border translation between `CasMerkleStore` + `RefLedger` and
//! external Git bare repositories (`git fast-import` export + history import)
//! with deterministic 40-hex OID verification.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use spawn_cas::{
    CommitObject, Digest, GIT_POINTER_THRESHOLD, GitOid, JournalEntry, NS_BLOB, Snapshot, Store,
    Tree, TreeEntry, TreeEntryKind, git_pointer_bytes,
};

use crate::cas_merkle::{
    CasMerkleStore, D6RefKind, D6StoreError, LedgerRef, LedgerSnapshot, RefLedger, SnapshotRecord,
    VerifiedCasObjects, is_pointer_sized, project_commit_git_body,
};
use crate::git_process::git_command;
use crate::tree_path::nul_fields;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// What one import has already read or written, by Git OID (its blobs, its
/// trees), and the CAS objects it found whole ([`CasMerkleStore::missing_object`]).
#[derive(Default)]
struct ImportCaches {
    blobs: HashMap<(GitOid, bool), (Digest, u64)>,
    trees: HashMap<GitOid, Digest>,
    complete: VerifiedCasObjects,
}

/// Runs of one import ([`GitBorderAdapter::import_bare_repo`]): the first,
/// and one more for each fresh ledger lookup that answers other rows after
/// the batched record refused a row a concurrent writer recorded meanwhile.
const MAX_IMPORT_ATTEMPTS: usize = 3;

/// Snapshots one import has resolved or built, keyed by source Git OID.
type ImportedCommitMap = HashMap<GitOid, (Digest, Digest, Vec<Digest>, i64)>;

/// The import's `commit_map` entry for a commit whose ledger row it reuses:
/// the row's id, tree, parents and creation time.
fn recorded_entry(row: &LedgerSnapshot) -> (Digest, Digest, Vec<Digest>, i64) {
    (
        row.id.clone(),
        row.tree.clone(),
        row.parents.clone(),
        row.created_at_ms,
    )
}

/// A directory one call created exclusively under the temporary directory
/// (never a path that was there before), removed when the guard drops: on
/// every return, an error and an unwind alike.
struct OwnedDir(PathBuf);

impl OwnedDir {
    /// `<temp_dir>/<prefix>-<pid>-<n>.git`, mode `0700`, with the first `n`
    /// no one has taken.
    fn create(prefix: &str) -> io::Result<Self> {
        for _ in 0..1024 {
            let run_id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("{prefix}-{}-{run_id}.git", std::process::id()));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self(path)),
                // Left by an earlier process of this pid, or anyone's: not ours.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("no free {prefix} directory under the temporary directory"),
        ))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for OwnedDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The `objects/info/alternates` line that names the object directory
/// `objects`, byte for byte: a Unix path is any bytes but NUL, and
/// `Path::display` would replace the ones that are not UTF-8. Git reads one
/// path per line, a line that starts with `#` as a comment and one that
/// starts with `"` as a C-quoted path (gitrepository-layout(5)), so a path
/// that holds a newline, or starts with either, is written C-quoted.
fn alternates_line(objects: &Path) -> Vec<u8> {
    let bytes = objects.as_os_str().as_bytes();
    let mut line = Vec::with_capacity(bytes.len() + 3);
    if bytes.contains(&b'\n') || matches!(bytes.first(), Some(b'"' | b'#')) {
        line.push(b'"');
        for &byte in bytes {
            match byte {
                b'"' => line.extend_from_slice(b"\\\""),
                b'\\' => line.extend_from_slice(b"\\\\"),
                b'\n' => line.extend_from_slice(b"\\n"),
                control if control < 0x20 || control == 0x7f => {
                    let _ = write!(line, "\\{control:03o}");
                }
                other => line.push(other),
            }
        }
        line.push(b'"');
    } else {
        line.extend_from_slice(bytes);
    }
    line.push(b'\n');
    line
}

/// Ref target to materialize on a Git boundary mirror.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BorderRefTarget {
    /// Full Git reference name (e.g. `refs/heads/main`, `refs/tags/v1.0`).
    pub git_ref: String,
    /// Target `spawn-snapshot-v1` digest.
    pub snapshot: Digest,
}

/// Verification & throughput report produced by [`GitBorderAdapter::export_refs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportReport {
    /// Target bare mirror directory.
    pub mirror_dir: PathBuf,
    /// Verified mapping of exported Git ref -> 40-hex commit OID.
    pub refs: BTreeMap<String, GitOid>,
    /// Total snapshots exported in topological order.
    pub snapshots_exported: usize,
    /// Distinct CAS blobs streamed to `git fast-import`.
    pub blobs_streamed: usize,
}

/// One Git reference imported into [`CasMerkleStore`] + [`RefLedger`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedRef {
    /// Source full Git ref (e.g. `refs/heads/main`).
    pub git_ref: String,
    /// Ref name written to `spawn_refs` (`main`, `feat/x`, `tags/v1`).
    pub ledger_name: String,
    /// Classification in `spawn_refs`.
    pub kind: D6RefKind,
    /// Imported `spawn-snapshot-v1` digest.
    pub snapshot: Digest,
    /// Verified 40-hex Git commit OID (`== git rev-parse`).
    pub git_oid: GitOid,
    /// Committed `spawn_ref_log.seq`.
    pub ref_seq: u64,
}

/// Verification report produced by [`GitBorderAdapter::import_bare_repo`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportReport {
    /// Source bare repository path.
    pub source_repo: PathBuf,
    /// Number of commits imported as `spawn-snapshot-v1` objects.
    pub snapshots_imported: usize,
    /// All imported branch/tag refs with verified OIDs.
    pub refs: Vec<ImportedRef>,
}

/// Bidirectional border translator between internal D6 CAS/PG state and external Git bare repos.
#[derive(Debug, Clone)]
pub struct GitBorderAdapter {
    git_program: OsString,
}

impl Default for GitBorderAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl GitBorderAdapter {
    /// Construct a border adapter using the default `git` binary under `LC_ALL=C`.
    pub fn new() -> Self {
        Self {
            git_program: OsString::from("git"),
        }
    }

    /// Construct a border adapter invoking a custom `git` executable path.
    pub fn with_program(program: impl Into<OsString>) -> Self {
        Self {
            git_program: program.into(),
        }
    }

    fn git_bare(&self, bare_dir: &Path) -> Command {
        let mut cmd = git_command(&self.git_program);
        cmd.arg("--git-dir")
            .arg(bare_dir)
            .arg("-c")
            .arg("core.quotepath=false");
        cmd
    }

    /// Initialize an empty read-only-intended bare boundary mirror repository.
    fn init_bare_mirror(&self, mirror_dir: &Path) -> Result<(), D6StoreError> {
        fs::create_dir_all(mirror_dir)?;
        let out = git_command(&self.git_program)
            .arg("init")
            .arg("--bare")
            .arg(mirror_dir)
            .output()?;
        ensure_git_ok("init --bare", &out)?;
        self.configure_readonly_receive(mirror_dir)
    }

    /// Configure a bare mirror to reject external pushes directly (`receive.denyCurrentBranch`,
    /// `receive.denyNonFastForwards`, `receive.denyDeletes`, plus an executable `hooks/pre-receive`).
    pub(crate) fn configure_readonly_receive(&self, mirror_dir: &Path) -> Result<(), D6StoreError> {
        for (key, val) in [
            ("receive.denyNonFastForwards", "true"),
            ("receive.denyDeletes", "true"),
            ("receive.denyCurrentBranch", "refuse"),
            ("gc.auto", "0"),
        ] {
            let out = self
                .git_bare(mirror_dir)
                .args(["config", key, val])
                .output()?;
            ensure_git_ok("config", &out)?;
        }
        let hooks_dir = mirror_dir.join("hooks");
        match fs::symlink_metadata(&hooks_dir) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                return Err(D6StoreError::InvalidInput(format!(
                    "{} must be a real directory",
                    hooks_dir.display()
                )));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => fs::create_dir_all(&hooks_dir)?,
            Err(err) => return Err(err.into()),
        }
        let hook_path = hooks_dir.join("pre-receive");
        match fs::symlink_metadata(&hook_path) {
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
                return Err(D6StoreError::InvalidInput(format!(
                    "{} cannot be a directory",
                    hook_path.display()
                )));
            }
            Ok(_) => fs::remove_file(&hook_path)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let mut hook = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&hook_path)?;
        hook.write_all(
            b"#!/bin/sh\necho \"read-only D6 border mirror: direct pushes are disabled\" >&2\nexit 1\n",
        )?;
        hook.flush()?;
        hook.set_permissions(fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    /// Export all `main`, `branch`, and `tag` refs for `project` from `ledger` into `mirror_dir`.
    pub fn export_project(
        &self,
        store: &CasMerkleStore,
        ledger: &dyn RefLedger,
        project: &str,
        mirror_dir: &Path,
    ) -> Result<ExportReport, D6StoreError> {
        let rows = ledger.list_refs(Some(project))?;
        let mut targets = Vec::new();
        for row in rows {
            let git_ref = match row.kind {
                D6RefKind::Main | D6RefKind::Branch => {
                    if row.name.starts_with("refs/") {
                        row.name
                    } else {
                        format!("refs/heads/{}", row.name)
                    }
                }
                D6RefKind::Tag => {
                    if row.name.starts_with("refs/") {
                        row.name
                    } else if let Some(stripped) = row.name.strip_prefix("tags/") {
                        format!("refs/tags/{stripped}")
                    } else {
                        format!("refs/tags/{}", row.name)
                    }
                }
                D6RefKind::Wip => continue,
            };
            targets.push(BorderRefTarget {
                git_ref,
                snapshot: row.snapshot,
            });
        }
        self.export_refs(store, Some(ledger), mirror_dir, &targets)
    }

    /// Export a slice of [`BorderRefTarget`] DAGs via `git fast-import` into `mirror_dir`,
    /// asserting real-time equality between Git's generated tree/commit OIDs and D6 deterministic
    /// projections (`project_tree_oid` / `project_snapshot_oid`).
    pub fn export_refs(
        &self,
        store: &CasMerkleStore,
        ledger: Option<&dyn RefLedger>,
        mirror_dir: &Path,
        targets: &[BorderRefTarget],
    ) -> Result<ExportReport, D6StoreError> {
        for target in targets {
            validate_git_ref(target.git_ref.as_str())?;
        }
        if !mirror_dir.join("HEAD").is_file() {
            self.init_bare_mirror(mirror_dir)?;
        }

        let plan = build_export_plan(store, ledger, mirror_dir, targets)?;
        // A checkpoint exports on every commit: only the commits the mirror
        // does not have yet are streamed, and an existing parent is named by
        // its OID. The ledger planned the walk when it could (one probe per
        // ancestry level, stopping at the mirror's commits); a plan built
        // from the CAS is probed once for the whole ancestry.
        let existing = if plan.fully_planned {
            plan.held.clone()
        } else {
            self.existing_commits(mirror_dir, &plan.expected_commits)?
        };
        let marks_path = temp_marks_path();
        let run_id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_prefix = format!("refs/d6-stage/run-{}-{run_id}", std::process::id());
        let mut commit_oids: HashMap<Digest, GitOid> = existing.clone();
        let mut blob_marks: HashMap<(Digest, bool), usize> = HashMap::new();
        let mut exported_blobs = BTreeSet::new();
        let mut staging_refs = Vec::new();

        let run_result = self.execute_export_runs(
            store,
            mirror_dir,
            &plan,
            &existing,
            &marks_path,
            &stage_prefix,
            &mut commit_oids,
            &mut blob_marks,
            &mut exported_blobs,
            &mut staging_refs,
        );
        let _ = fs::remove_file(&marks_path);
        let commit_oids = match run_result {
            Ok(oids) => oids,
            Err(err) => {
                self.cleanup_stage_prefix(mirror_dir, &stage_prefix);
                return Err(err);
            }
        };

        let mut ref_map = BTreeMap::new();
        let mut ref_script = String::new();
        for target in targets {
            let oid = commit_oids.get(&target.snapshot).ok_or_else(|| {
                D6StoreError::InvalidInput(format!(
                    "missing exported commit for {}",
                    target.snapshot
                ))
            })?;
            let _ = writeln!(ref_script, "update {} {oid}", target.git_ref);
            ref_map.insert(target.git_ref.clone(), *oid);
        }
        for stage in &staging_refs {
            let _ = writeln!(ref_script, "delete {stage}");
        }
        if !ref_script.is_empty() {
            let out = run_with_stdin(
                self.git_bare(mirror_dir).args(["update-ref", "--stdin"]),
                ref_script.as_bytes(),
            )?;
            ensure_git_ok("update-ref --stdin", &out)?;
        }

        if let Some(head_target) = default_head_ref(&ref_map) {
            let out = self
                .git_bare(mirror_dir)
                .args(["symbolic-ref", "HEAD", head_target])
                .output()?;
            ensure_git_ok("symbolic-ref HEAD", &out)?;
        }

        for (git_ref, expected_oid) in &ref_map {
            let rev = self.rev_parse_commit(mirror_dir, git_ref)?;
            if rev != *expected_oid {
                return Err(D6StoreError::OidMismatch {
                    what: "ref",
                    expected: expected_oid.to_hex(),
                    actual: rev.to_hex(),
                });
            }
        }

        Ok(ExportReport {
            mirror_dir: mirror_dir.to_path_buf(),
            refs: ref_map,
            snapshots_exported: plan.topo.len(),
            blobs_streamed: exported_blobs.len(),
        })
    }

    /// Write `snapshot` and its ancestors into the mirror's object database
    /// and create no ref at all: what a push by commit OID reads.
    ///
    /// A landing candidate is recorded in D6 but has no mirrored ref of its
    /// own; the landing's push names it by OID. Fast-import names a ref for
    /// every commit it writes, so it runs in a throwaway bare repository
    /// that sees the mirror's objects through `objects/info/alternates`
    /// (only the objects the mirror lacks are written); the result is then
    /// fetched into the mirror by that ref's name, which moves no ref and
    /// writes no `FETCH_HEAD`: the mirror's own fetches share that file
    /// (P2-5). The scratch repository is one this call created, and goes
    /// however the call ends, an unwind too.
    pub fn materialize_snapshot(
        &self,
        store: &CasMerkleStore,
        ledger: Option<&dyn RefLedger>,
        mirror_dir: &Path,
        snapshot: &Digest,
    ) -> Result<(), D6StoreError> {
        if !mirror_dir.join("HEAD").is_file() {
            self.init_bare_mirror(mirror_dir)?;
        }
        let scratch = OwnedDir::create("spawn-d6-materialize")?;
        self.materialize_snapshot_objects(store, ledger, mirror_dir, snapshot, scratch.path())?;
        // An interrupted materialization of an older build could have left
        // this fixed ref behind; it names nothing anyone started.
        let _ = self
            .git_bare(mirror_dir)
            .args(["update-ref", "-d", "refs/spawn/border/materialized"])
            .output();
        Ok(())
    }

    fn materialize_snapshot_objects(
        &self,
        store: &CasMerkleStore,
        ledger: Option<&dyn RefLedger>,
        mirror_dir: &Path,
        snapshot: &Digest,
        scratch: &Path,
    ) -> Result<(), D6StoreError> {
        self.init_bare_mirror(scratch)?;
        let info = scratch.join("objects").join("info");
        fs::create_dir_all(&info)?;
        let mirror_objects = mirror_dir.join("objects").canonicalize()?;
        fs::write(info.join("alternates"), alternates_line(&mirror_objects))?;
        let run_id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_ref = format!("refs/d6-stage/materialize-{}-{run_id}", std::process::id());
        let report = self.export_refs(
            store,
            ledger,
            scratch,
            &[BorderRefTarget {
                git_ref: stage_ref.clone(),
                snapshot: snapshot.clone(),
            }],
        )?;
        let oid = report.refs.get(&stage_ref).copied().ok_or_else(|| {
            D6StoreError::InvalidInput(format!("materialized snapshot {snapshot} has no commit"))
        })?;
        let out = self
            .git_bare(mirror_dir)
            .args([
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "--",
            ])
            .arg(scratch)
            .arg(&stage_ref)
            .output()?;
        ensure_git_ok("fetch materialized", &out)?;
        let got = self.rev_parse_commit(mirror_dir, &oid.to_hex())?;
        if got != oid {
            return Err(D6StoreError::OidMismatch {
                what: "materialized commit",
                expected: got.to_hex(),
                actual: oid.to_hex(),
            });
        }
        Ok(())
    }

    /// The commits of `expected` the mirror already holds: one
    /// `git cat-file --batch-check` for all of them.
    fn existing_commits(
        &self,
        mirror_dir: &Path,
        expected: &HashMap<Digest, GitOid>,
    ) -> Result<HashMap<Digest, GitOid>, D6StoreError> {
        if expected.is_empty() {
            return Ok(HashMap::new());
        }
        let mut input = String::with_capacity(expected.len() * 41);
        for oid in expected.values() {
            let _ = writeln!(input, "{oid}");
        }
        let out = run_with_stdin(
            self.git_bare(mirror_dir)
                .args(["cat-file", "--batch-check"]),
            input.as_bytes(),
        )?;
        ensure_git_ok("cat-file --batch-check", &out)?;
        let mut present = HashSet::with_capacity(expected.len());
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let mut fields = line.split_whitespace();
            let (Some(hex), Some(kind)) = (fields.next(), fields.next()) else {
                continue;
            };
            if kind != "missing"
                && let Ok(oid) = GitOid::parse_hex(hex)
            {
                present.insert(oid);
            }
        }
        Ok(expected
            .iter()
            .filter(|(_, oid)| present.contains(*oid))
            .map(|(digest, oid)| (digest.clone(), *oid))
            .collect())
    }

    /// The OIDs among `oids` the mirror already holds: one
    /// `git cat-file --batch-check` for the whole level (the answer stream
    /// is drained while the request is written).
    fn mirror_has_commits(
        &self,
        mirror_dir: &Path,
        oids: &[GitOid],
    ) -> Result<HashSet<GitOid>, D6StoreError> {
        if oids.is_empty() {
            return Ok(HashSet::new());
        }
        let mut input = String::with_capacity(oids.len() * 41);
        for oid in oids {
            let _ = writeln!(input, "{oid}");
        }
        let out = run_with_stdin(
            self.git_bare(mirror_dir)
                .args(["cat-file", "--batch-check"]),
            input.as_bytes(),
        )?;
        ensure_git_ok("cat-file --batch-check", &out)?;
        let mut present = HashSet::with_capacity(oids.len());
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let mut fields = line.split_whitespace();
            let (Some(hex), Some(kind)) = (fields.next(), fields.next()) else {
                continue;
            };
            if kind != "missing"
                && let Ok(oid) = GitOid::parse_hex(hex)
            {
                present.insert(oid);
            }
        }
        Ok(present)
    }

    #[expect(clippy::too_many_arguments)]
    fn execute_export_runs(
        &self,
        store: &CasMerkleStore,
        mirror_dir: &Path,
        plan: &ExportPlan,
        existing: &HashMap<Digest, GitOid>,
        marks_path: &Path,
        stage_prefix: &str,
        commit_oids: &mut HashMap<Digest, GitOid>,
        _blob_marks: &mut HashMap<(Digest, bool), usize>,
        exported_blobs: &mut BTreeSet<(Digest, bool)>,
        staging_refs: &mut Vec<String>,
    ) -> Result<HashMap<Digest, GitOid>, D6StoreError> {
        let todo: Vec<&Digest> = plan
            .topo
            .iter()
            .filter(|id| !existing.contains_key(*id))
            .collect();
        let mut idx = 0_usize;
        let mut stage_counter = 0_usize;

        while idx < todo.len() {
            // Group contiguous runs of standard commits into one `git fast-import` pass.
            let start = idx;
            while idx < todo.len()
                && parse_standard_commit_body(&plan.projected_bodies[todo[idx]]).is_some()
            {
                idx += 1;
            }
            if idx > start {
                let slice: Vec<Digest> = todo[start..idx].iter().map(|id| (*id).clone()).collect();
                self.run_fast_import_batch(
                    store,
                    mirror_dir,
                    plan,
                    &slice,
                    marks_path,
                    stage_prefix,
                    &mut stage_counter,
                    commit_oids,
                    exported_blobs,
                    staging_refs,
                )?;
            }

            // Emit any non-standard commit (`gpgsig` / custom headers) via staging tree + hash-object.
            if idx < todo.len() {
                let snap_id = todo[idx];
                let commit = &plan.commits[snap_id];
                let commit_body = &plan.projected_bodies[snap_id];
                let tree_oid = self.materialize_git_tree_via_fast_import(
                    store,
                    mirror_dir,
                    plan,
                    commit.tree(),
                    marks_path,
                    stage_prefix,
                    &mut stage_counter,
                    exported_blobs,
                    staging_refs,
                )?;
                let expected_tree = plan.expected_trees[snap_id];
                if tree_oid != expected_tree {
                    return Err(D6StoreError::OidMismatch {
                        what: "tree",
                        expected: expected_tree.to_hex(),
                        actual: tree_oid.to_hex(),
                    });
                }
                let oid = self.write_verbatim_commit(
                    mirror_dir,
                    commit.parents(),
                    commit_body,
                    tree_oid,
                    commit_oids,
                )?;
                let expected_commit = plan.expected_commits[snap_id];
                if oid != expected_commit {
                    return Err(D6StoreError::OidMismatch {
                        what: "commit",
                        expected: expected_commit.to_hex(),
                        actual: oid.to_hex(),
                    });
                }
                commit_oids.insert((*snap_id).clone(), oid);
                idx += 1;
            }
        }

        Ok(commit_oids.clone())
    }

    fn cleanup_stage_prefix(&self, mirror_dir: &Path, stage_prefix: &str) {
        let Ok(out) = self
            .git_bare(mirror_dir)
            .args(["for-each-ref", "--format=%(refname)", stage_prefix])
            .output()
        else {
            return;
        };
        if !out.status.success() {
            return;
        }
        let mut script = String::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                let _ = writeln!(script, "delete {trimmed}");
            }
        }
        if !script.is_empty() {
            let _ = run_with_stdin(
                self.git_bare(mirror_dir).args(["update-ref", "--stdin"]),
                script.as_bytes(),
            );
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn run_fast_import_batch(
        &self,
        store: &CasMerkleStore,
        mirror_dir: &Path,
        plan: &ExportPlan,
        slice: &[Digest],
        marks_path: &Path,
        stage_prefix: &str,
        stage_counter: &mut usize,
        commit_oids: &mut HashMap<Digest, GitOid>,
        exported_blobs: &mut BTreeSet<(Digest, bool)>,
        staging_refs: &mut Vec<String>,
    ) -> Result<(), D6StoreError> {
        let mut cmd = self.git_bare(mirror_dir);
        cmd.args(["fast-import", "--quiet", "--force", "--done"])
            .arg(format!("--export-marks={}", marks_path.display()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn()?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| D6StoreError::InvalidInput("missing fast-import stdin".to_string()))?;

        let stream_res = write_fast_import_batch_stream(
            &mut stdin,
            store,
            plan,
            slice,
            stage_prefix,
            stage_counter,
            commit_oids,
            exported_blobs,
            staging_refs,
        );

        drop(stdin);
        let out = child.wait_with_output()?;
        let commit_list = stream_res?;
        ensure_git_ok("fast-import", &out)?;

        let marks = parse_marks_file(marks_path)?;
        for (snap_id, mark) in commit_list {
            let actual_oid = marks
                .get(&mark)
                .copied()
                .ok_or_else(|| D6StoreError::GitBorder {
                    command: "fast-import marks".to_string(),
                    detail: format!("missing exported mark :{mark}"),
                })?;
            let expected_commit = plan.expected_commits[&snap_id];
            if actual_oid != expected_commit {
                return Err(D6StoreError::OidMismatch {
                    what: "commit",
                    expected: expected_commit.to_hex(),
                    actual: actual_oid.to_hex(),
                });
            }
            let actual_tree = self.rev_parse_tree(mirror_dir, actual_oid)?;
            let expected_tree = plan.expected_trees[&snap_id];
            if actual_tree != expected_tree {
                return Err(D6StoreError::OidMismatch {
                    what: "tree",
                    expected: expected_tree.to_hex(),
                    actual: actual_tree.to_hex(),
                });
            }
            commit_oids.insert(snap_id, actual_oid);
        }
        Ok(())
    }

    #[expect(clippy::too_many_arguments)]
    fn materialize_git_tree_via_fast_import(
        &self,
        store: &CasMerkleStore,
        mirror_dir: &Path,
        plan: &ExportPlan,
        tree_digest: &Digest,
        marks_path: &Path,
        stage_prefix: &str,
        stage_counter: &mut usize,
        exported_blobs: &mut BTreeSet<(Digest, bool)>,
        staging_refs: &mut Vec<String>,
    ) -> Result<GitOid, D6StoreError> {
        *stage_counter += 1;
        let stage_ref = format!("{stage_prefix}/tree-{}", *stage_counter);
        let leaves = &plan.tree_leaves[tree_digest];

        let mut cmd = self.git_bare(mirror_dir);
        cmd.args(["fast-import", "--quiet", "--force", "--done"])
            .arg(format!("--export-marks={}", marks_path.display()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn()?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| D6StoreError::InvalidInput("missing fast-import stdin".to_string()))?;

        let commit_mark = {
            let mut batch_blob_marks: HashMap<(Digest, bool), usize> = HashMap::new();
            let mut next_mark = 1_usize;
            for entry in leaves.values() {
                if entry.kind == TreeEntryKind::Gitlink {
                    continue;
                }
                let Some(digest) = entry.digest() else {
                    continue;
                };
                let key = (digest.clone(), is_pointer_sized(entry));
                if batch_blob_marks.contains_key(&key) {
                    continue;
                }
                let mark = next_mark;
                next_mark += 1;
                write_blob_command(&mut stdin, store, mark, &key.0, entry.size, key.1)?;
                batch_blob_marks.insert(key.clone(), mark);
                exported_blobs.insert(key);
            }
            let cmark = next_mark;
            writeln!(stdin, "commit {stage_ref}")?;
            writeln!(stdin, "mark :{cmark}")?;
            writeln!(stdin, "committer d6 <d6@localhost> 0 +0000")?;
            writeln!(stdin, "data 0")?;
            writeln!(stdin)?;
            write_tree_leaves(&mut stdin, leaves, &batch_blob_marks)?;
            writeln!(stdin, "done")?;
            stdin.flush()?;
            cmark
        };

        drop(stdin);
        let out = child.wait_with_output()?;
        ensure_git_ok("fast-import (tree staging)", &out)?;
        staging_refs.push(stage_ref);

        let marks = parse_marks_file(marks_path)?;
        let stage_commit_oid =
            marks
                .get(&commit_mark)
                .copied()
                .ok_or_else(|| D6StoreError::GitBorder {
                    command: "fast-import tree staging".to_string(),
                    detail: format!("missing mark :{commit_mark}"),
                })?;
        self.rev_parse_tree(mirror_dir, stage_commit_oid)
    }

    fn write_verbatim_commit(
        &self,
        mirror_dir: &Path,
        parents: &[Digest],
        commit_body: &[u8],
        tree_oid: GitOid,
        commit_oids: &HashMap<Digest, GitOid>,
    ) -> Result<GitOid, D6StoreError> {
        let mut raw = Vec::with_capacity(64 + parents.len() * 48 + commit_body.len());
        let _ = writeln!(raw, "tree {tree_oid}");
        for p in parents {
            let p_oid = commit_oids.get(p).ok_or_else(|| {
                D6StoreError::InvalidInput(format!("missing exported parent {p}"))
            })?;
            let _ = writeln!(raw, "parent {p_oid}");
        }
        raw.extend_from_slice(commit_body);

        let out = run_with_stdin(
            self.git_bare(mirror_dir)
                .args(["hash-object", "-t", "commit", "-w", "--stdin"]),
            &raw,
        )?;
        ensure_git_ok("hash-object -t commit", &out)?;
        let hex = String::from_utf8_lossy(&out.stdout).trim().to_string();
        GitOid::parse_hex(&hex).map_err(D6StoreError::from)
    }

    fn rev_parse_commit(&self, mirror_dir: &Path, rev: &str) -> Result<GitOid, D6StoreError> {
        let arg = format!("{rev}^{{commit}}");
        let out = self
            .git_bare(mirror_dir)
            .args(["rev-parse", "--verify", &arg])
            .output()?;
        ensure_git_ok("rev-parse commit", &out)?;
        let hex = String::from_utf8_lossy(&out.stdout).trim().to_string();
        GitOid::parse_hex(&hex).map_err(D6StoreError::from)
    }

    fn verify_source_ref_oid(
        &self,
        source_repo: &Path,
        raw: &SourceRef,
    ) -> Result<GitOid, D6StoreError> {
        let verified_oid = self.rev_parse_commit(source_repo, &raw.git_ref)?;
        if verified_oid != raw.commit_oid {
            return Err(D6StoreError::OidMismatch {
                what: "ref",
                expected: raw.commit_oid.to_hex(),
                actual: verified_oid.to_hex(),
            });
        }
        Ok(verified_oid)
    }

    fn rev_parse_tree(
        &self,
        mirror_dir: &Path,
        commit_oid: GitOid,
    ) -> Result<GitOid, D6StoreError> {
        let arg = format!("{commit_oid}^{{tree}}");
        let out = self
            .git_bare(mirror_dir)
            .args(["rev-parse", "--verify", &arg])
            .output()?;
        ensure_git_ok("rev-parse tree", &out)?;
        let hex = String::from_utf8_lossy(&out.stdout).trim().to_string();
        GitOid::parse_hex(&hex).map_err(D6StoreError::from)
    }

    /// Import all branch and tag history from an existing bare Git repository `source_repo`
    /// into [`CasMerkleStore`] (`NS_BLOB` + `NS_TREE`), sync CAS, record snapshots/refs in
    /// `ledger`, append `refs.journal`, and verify every ref `git_oid == git rev-parse`.
    pub fn import_bare_repo(
        &self,
        store: &CasMerkleStore,
        ledger: &dyn RefLedger,
        project: &str,
        source_repo: &Path,
        reason: &str,
    ) -> Result<ImportReport, D6StoreError> {
        let raw_refs = self.list_bare_commit_refs(source_repo)?;
        if raw_refs.is_empty() {
            return Ok(ImportReport {
                source_repo: source_repo.to_path_buf(),
                snapshots_imported: 0,
                refs: Vec::new(),
            });
        }

        let tips = raw_refs
            .iter()
            .map(|raw| raw.commit_oid)
            .collect::<Vec<_>>();
        let commit_order = self.topo_rev_list(source_repo, &tips)?;
        let (commit_map, snapshots_imported) = self.import_snapshots(
            store,
            ledger,
            project,
            source_repo,
            &raw_refs,
            &commit_order,
        )?;

        let imported_refs = self.publish_imported_refs(
            store,
            ledger,
            project,
            source_repo,
            reason,
            &raw_refs,
            &commit_map,
        )?;

        Ok(ImportReport {
            source_repo: source_repo.to_path_buf(),
            snapshots_imported,
            refs: imported_refs,
        })
    }

    /// Whether `repo` is a readable bare Git repository exposing at least one
    /// branch or tag ref the importer can read.
    ///
    /// The D6 default workspace store names the operator's `SPAWN_GIT_REPO`
    /// bare repository as its project; base seeding uses this probe to tell
    /// that source repository apart from a pure-D6 scratch project (whose
    /// project path does not exist or is not a Git directory). A probe error
    /// (a non-bare working tree, an unreadable repository, a malformed ref
    /// stream) answers `false`: the caller keeps the empty-base behaviour
    /// and any later explicit import still reports the real error.
    pub fn is_importable_bare_repo(&self, repo: &Path) -> bool {
        if !repo.is_dir() {
            return false;
        }
        self.list_bare_commit_refs(repo)
            .is_ok_and(|refs| !refs.is_empty())
    }

    /// Import one pinned commit and its unrecorded ancestors into CAS and the
    /// snapshot ledger without publishing any branch, tag, main, or private
    /// tracking ref. `reaching_ref` is used only to identify the source in
    /// diagnostics. The history uses the same deduplication, canonical-row
    /// handling, CAS sync, and bounded concurrent-record retries as
    /// [`Self::import_bare_repo`].
    pub fn import_bare_commit(
        &self,
        store: &CasMerkleStore,
        ledger: &dyn RefLedger,
        project: &str,
        source_repo: &Path,
        commit_oid: GitOid,
        reaching_ref: &str,
    ) -> Result<usize, D6StoreError> {
        let raw_refs = [SourceRef {
            git_ref: reaching_ref.to_string(),
            ledger_name: String::new(),
            kind: D6RefKind::Branch,
            commit_oid,
        }];
        let type_out = self
            .git_bare(source_repo)
            .args(["cat-file", "-t", &commit_oid.to_hex()])
            .output()?;
        ensure_git_ok("cat-file -t", &type_out)?;
        let kind = String::from_utf8_lossy(&type_out.stdout).trim().to_string();
        if kind != "commit" {
            return Err(D6StoreError::InvalidInput(format!(
                "git object {commit_oid} is {kind}, expected commit"
            )));
        }
        let commit_order = self.topo_rev_list(source_repo, &[commit_oid])?;
        if commit_order.last() != Some(&commit_oid) {
            return Err(D6StoreError::InvalidInput(format!(
                "rev-list for {commit_oid} did not end at requested commit"
            )));
        }
        let (_commit_map, snapshots_imported) = self.import_snapshots(
            store,
            ledger,
            project,
            source_repo,
            &raw_refs,
            &commit_order,
        )?;
        Ok(snapshots_imported)
    }

    /// Import and record every commit in `commit_order`, reusing rows and CAS
    /// objects already present. The returned map feeds ref verification and
    /// publication for a full bare-repo import; the count is the number of
    /// commits newly built by the successful attempt.
    fn import_snapshots(
        &self,
        store: &CasMerkleStore,
        ledger: &dyn RefLedger,
        project: &str,
        source_repo: &Path,
        raw_refs: &[SourceRef],
        commit_order: &[GitOid],
    ) -> Result<(ImportedCommitMap, usize), D6StoreError> {
        // One lookup for the whole history: a commit already recorded and
        // still whole in this root's CAS is not imported again, whichever
        // project recorded it first (a snapshot is its content; this
        // project's refs may name it). A recorded commit whose envelope this
        // root does not have (a fresh root sharing the ledger) is imported
        // like any other ([`Self::reuse_recorded`]).
        let mut recorded = ledger.recorded_snapshots(commit_order)?;
        let mut reused: HashSet<GitOid> = HashSet::new();
        let mut caches = ImportCaches::default();
        let mut commit_map: ImportedCommitMap = HashMap::new();

        // A concurrent writer can record one of these commits under another
        // id after the lookup. The batched record then refuses the row's
        // children (`Ledger`: their parent would name a digest that is no
        // row) and records nothing, and the import runs again on a fresh
        // lookup, which reuses the writer's row or names its missing
        // envelope. A lookup answering the same rows would fail the same
        // way: its error stands.
        for attempt in 1..=MAX_IMPORT_ATTEMPTS {
            reused.clear();
            commit_map.clear();
            for commit_oid in commit_order {
                let row = recorded.get(commit_oid);
                if let Some(row) = row
                    && self.reuse_recorded(
                        store,
                        project,
                        source_repo,
                        raw_refs,
                        row,
                        &mut caches,
                    )?
                {
                    commit_map.insert(*commit_oid, recorded_entry(row));
                    reused.insert(*commit_oid);
                    continue;
                }
                let built = self.build_commit_snapshot(
                    store,
                    source_repo,
                    *commit_oid,
                    &commit_map,
                    &mut caches,
                )?;
                // The ledger holds this commit under another id (a native
                // `spawn-commit-v2`): its children must name that row.
                if let Some(row) = row
                    && row.id != built.0
                {
                    self.reuse_canonical(store, project, source_repo, raw_refs, row, &mut caches)?;
                    commit_map.insert(*commit_oid, recorded_entry(row));
                    reused.insert(*commit_oid);
                    continue;
                }
                commit_map.insert(*commit_oid, built);
            }

            // Durability barrier before publishing snapshots/refs to PG ledger & refs.journal.
            store.cas().sync_store()?;

            match self.record_imported_snapshots(
                store,
                ledger,
                project,
                source_repo,
                raw_refs,
                commit_order,
                &reused,
                &mut commit_map,
            ) {
                Ok(()) => break,
                Err(error @ D6StoreError::Ledger(_)) if attempt < MAX_IMPORT_ATTEMPTS => {
                    let fresh = ledger.recorded_snapshots(commit_order)?;
                    if fresh == recorded {
                        return Err(error);
                    }
                    recorded = fresh;
                }
                Err(error) => return Err(error),
            }
        }
        let snapshots_imported = commit_order.len() - reused.len();
        Ok((commit_map, snapshots_imported))
    }

    /// Build `commit_oid`'s snapshot from `source_repo` into `store`: its
    /// tree, its parents as `commit_map` names them (each imported before
    /// it, in history order), and the snapshot, whose projected Git OIDs
    /// must be the source's. Returns the snapshot's `commit_map` entry: its
    /// id, tree, parents and committer time.
    fn build_commit_snapshot(
        &self,
        store: &CasMerkleStore,
        source_repo: &Path,
        commit_oid: GitOid,
        commit_map: &ImportedCommitMap,
        caches: &mut ImportCaches,
    ) -> Result<(Digest, Digest, Vec<Digest>, i64), D6StoreError> {
        let parsed = self.read_git_commit(source_repo, commit_oid)?;
        let tree_digest = self.import_git_tree_recursive(
            store,
            source_repo,
            parsed.tree_oid,
            &mut caches.blobs,
            &mut caches.trees,
        )?;

        let expected_tree_oid = store.project_tree_oid(&tree_digest)?;
        if expected_tree_oid != parsed.tree_oid {
            return Err(D6StoreError::OidMismatch {
                what: "tree",
                expected: parsed.tree_oid.to_hex(),
                actual: expected_tree_oid.to_hex(),
            });
        }

        let mut parent_digests = Vec::with_capacity(parsed.parent_oids.len());
        for p_oid in &parsed.parent_oids {
            let (p_digest, ..) = commit_map.get(p_oid).ok_or_else(|| {
                D6StoreError::InvalidInput(format!("missing imported parent commit {p_oid}"))
            })?;
            parent_digests.push(p_digest.clone());
        }

        let snapshot = Snapshot {
            tree: tree_digest.clone(),
            parents: parent_digests.clone(),
            commit_body: parsed.commit_body,
        };
        let snap_id = store.cas().put_merkle_snapshot(&snapshot)?;
        let projected_oid = store.project_snapshot_oid(&snapshot, &parsed.parent_oids)?;
        if projected_oid != commit_oid {
            return Err(D6StoreError::OidMismatch {
                what: "commit",
                expected: commit_oid.to_hex(),
                actual: projected_oid.to_hex(),
            });
        }
        Ok((snap_id, tree_digest, parent_digests, parsed.committer_ms))
    }

    /// Record in `ledger` the commits this import built (not the ones it
    /// reused), under the canonical id the ledger answers, so the refs that
    /// follow name the row that exists.
    ///
    /// The canonical id can be another digest than the v1 snapshot this
    /// import built (a native `spawn-commit-v2` recorded earlier for the
    /// same Git commit). That row is usable only when this root's CAS
    /// holds its envelope: the v1 object built here is a different,
    /// content-addressed object, and substituting the id silently would
    /// leave every later export reading a missing envelope. When the CAS
    /// has the canonical object, use it; otherwise fail here, naming the
    /// project, a ref that reaches the commit, its Git OID and the missing
    /// digest.
    #[expect(clippy::too_many_arguments)]
    fn record_imported_snapshots(
        &self,
        store: &CasMerkleStore,
        ledger: &dyn RefLedger,
        project: &str,
        source_repo: &Path,
        raw_refs: &[SourceRef],
        commit_order: &[GitOid],
        reused: &HashSet<GitOid>,
        commit_map: &mut ImportedCommitMap,
    ) -> Result<(), D6StoreError> {
        let mut rows = Vec::with_capacity(commit_order.len() - reused.len());
        for commit_oid in commit_order {
            if reused.contains(commit_oid) {
                continue;
            }
            let (snap_id, tree_digest, parents, at_ms) = &commit_map[commit_oid];
            rows.push(SnapshotRecord {
                id: snap_id.clone(),
                git_oid: *commit_oid,
                tree: tree_digest.clone(),
                parents: parents.clone(),
                project: project.to_string(),
                created_at_ms: *at_ms,
            });
        }
        if rows.is_empty() {
            return Ok(());
        }
        let ids = ledger.record_snapshots(&rows)?;
        if ids.len() != rows.len() {
            return Err(D6StoreError::Ledger(format!(
                "ledger returned {} ids for {} recorded snapshots",
                ids.len(),
                rows.len()
            )));
        }
        for (row, canonical_id) in rows.iter().zip(ids) {
            let commit_oid = &row.git_oid;
            let Some(entry) = commit_map.get_mut(commit_oid) else {
                continue;
            };
            if entry.0 != canonical_id {
                if !store.cas().has(&canonical_id) {
                    return Err(self.missing_canonical_snapshot(
                        project,
                        source_repo,
                        raw_refs,
                        commit_oid,
                        &canonical_id,
                    ));
                }
                entry.0 = canonical_id;
            }
        }
        Ok(())
    }

    /// Reuse `row`, the ledger's row of a commit this import built under
    /// another id (a native `spawn-commit-v2`): the ledger answers that row
    /// for the commit, so its children must name it as their parent. Its
    /// envelope may have arrived in this root's CAS since
    /// [`Self::reuse_recorded`] first looked; without it, refuse here, in
    /// history order, before any child is recorded on the digest built here.
    fn reuse_canonical(
        &self,
        store: &CasMerkleStore,
        project: &str,
        source_repo: &Path,
        raw_refs: &[SourceRef],
        row: &LedgerSnapshot,
        caches: &mut ImportCaches,
    ) -> Result<(), D6StoreError> {
        if self.reuse_recorded(store, project, source_repo, raw_refs, row, caches)? {
            return Ok(());
        }
        Err(self.missing_canonical_snapshot(project, source_repo, raw_refs, &row.git_oid, &row.id))
    }

    /// The refusal for a commit the ledger records as `canonical`, a
    /// snapshot whose envelope this root's CAS lacks: names the project, a
    /// ref that reaches the commit, its Git OID and the missing digest.
    fn missing_canonical_snapshot(
        &self,
        project: &str,
        source_repo: &Path,
        raw_refs: &[SourceRef],
        commit_oid: &GitOid,
        canonical: &Digest,
    ) -> D6StoreError {
        D6StoreError::MissingSnapshotObject {
            project: project.to_string(),
            reference: self.reaching_ref(source_repo, raw_refs, commit_oid),
            git_oid: commit_oid.to_hex(),
            snapshot: canonical.to_string(),
            missing: canonical.to_string(),
        }
    }

    /// Whether `recorded`, the ledger's row of one of this import's commits,
    /// is this import's snapshot of it: when this root's CAS holds its
    /// content whole (the envelope, the tree and everything under it), and
    /// when only objects under its tree are gone (the envelope kept), once
    /// Git's copy of the tree has put them back (P1-2). `false` when its
    /// envelope itself is gone: the commit is imported again like any other
    /// ([`Self::record_imported_snapshots`]). Content that Git cannot give
    /// back fails the import, naming the project, a ref that reaches the
    /// commit, its Git OID and the missing digest.
    fn reuse_recorded(
        &self,
        store: &CasMerkleStore,
        project: &str,
        source_repo: &Path,
        raw_refs: &[SourceRef],
        recorded: &LedgerSnapshot,
        caches: &mut ImportCaches,
    ) -> Result<bool, D6StoreError> {
        let Some(missing) =
            store.missing_object(&recorded.id, &recorded.tree, &mut caches.complete)?
        else {
            return Ok(true);
        };
        if missing == recorded.id {
            return Ok(false);
        }
        let parsed = self.read_git_commit(source_repo, recorded.git_oid)?;
        self.import_git_tree_recursive(
            store,
            source_repo,
            parsed.tree_oid,
            &mut caches.blobs,
            &mut caches.trees,
        )?;
        match store.missing_object(&recorded.id, &recorded.tree, &mut caches.complete)? {
            None => Ok(true),
            Some(still) => Err(D6StoreError::MissingSnapshotObject {
                project: project.to_string(),
                reference: self.reaching_ref(source_repo, raw_refs, &recorded.git_oid),
                git_oid: recorded.git_oid.to_hex(),
                snapshot: recorded.id.to_string(),
                missing: still.to_string(),
            }),
        }
    }

    /// A ref of `repo` that reaches `oid`, for an error that must say where
    /// the commit is: the ref whose tip it is, else the first ref (by name)
    /// whose history holds it. A checkpoint with a later checkpoint on top
    /// is the tip of no ref, and the first ref listed (often
    /// `refs/heads/main`) need not reach it at all.
    fn reaching_ref(&self, repo: &Path, raw_refs: &[SourceRef], oid: &GitOid) -> String {
        if let Some(raw) = raw_refs.iter().find(|raw| raw.commit_oid == *oid) {
            return raw.git_ref.clone();
        }
        self.git_bare(repo)
            .args(["for-each-ref", "--count=1", "--format=%(refname)"])
            .arg(format!("--contains={}", oid.to_hex()))
            .args(["refs/heads", "refs/tags"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
            .filter(|name| !name.is_empty())
            .or_else(|| raw_refs.first().map(|raw| raw.git_ref.clone()))
            .unwrap_or_else(|| format!("a ref of {}", repo.display()))
    }

    #[expect(clippy::too_many_arguments)]
    fn publish_imported_refs(
        &self,
        store: &CasMerkleStore,
        ledger: &dyn RefLedger,
        project: &str,
        source_repo: &Path,
        reason: &str,
        raw_refs: &[SourceRef],
        commit_map: &ImportedCommitMap,
    ) -> Result<Vec<ImportedRef>, D6StoreError> {
        let existing_refs: HashMap<String, LedgerRef> = ledger
            .list_refs(Some(project))?
            .into_iter()
            .map(|r| (r.name.clone(), r))
            .collect();

        let mut imported_refs = Vec::with_capacity(raw_refs.len());
        for raw in raw_refs {
            let (snap_id, _, _, at_ms) = &commit_map[&raw.commit_oid];
            let expected = existing_refs
                .get(&raw.ledger_name)
                .map(|r| r.snapshot.clone());
            if expected.as_ref() == Some(snap_id) {
                let verified_oid = self.verify_source_ref_oid(source_repo, raw)?;
                imported_refs.push(ImportedRef {
                    git_ref: raw.git_ref.clone(),
                    ledger_name: raw.ledger_name.clone(),
                    kind: raw.kind,
                    snapshot: snap_id.clone(),
                    git_oid: verified_oid,
                    ref_seq: 0,
                });
                continue;
            }

            let seq = match raw.kind {
                // An existing ref is D6's truth. `main` belongs to the gate:
                // an import bootstraps it when the project has none, and
                // never advances it (a source that moved on is imported as
                // commits; work that starts from them forks their OID). A
                // worker's branch, tag or wip ref was advanced durably
                // before any export, so the mirror copy is stale whenever
                // the two differ and importing it back would rewind a
                // checkpoint the agent already made. The source's ref is
                // still verified below; `ref_seq = 0` says nothing was
                // published.
                D6RefKind::Main | D6RefKind::Branch | D6RefKind::Tag | D6RefKind::Wip
                    if expected.is_some() =>
                {
                    0
                }
                D6RefKind::Main => {
                    let _journal_lock = store.lock_refs_journal()?;
                    self.verify_source_ref_oid(source_repo, raw)?;
                    let seq = ledger.land_main_ref(
                        project,
                        &raw.ledger_name,
                        expected.as_ref(),
                        snap_id,
                        None,
                        reason,
                    )?;
                    store.cas().append_ref_journal(&JournalEntry {
                        seq,
                        project: project.to_string(),
                        name: raw.ledger_name.clone(),
                        kind: raw.kind.as_str().to_string(),
                        old_snapshot: expected,
                        new_snapshot: snap_id.clone(),
                        git_oid: raw.commit_oid,
                        at_ms: *at_ms,
                    })?;
                    seq
                }
                // An import hydrates history and creates the refs D6
                // lacks.
                D6RefKind::Branch | D6RefKind::Tag | D6RefKind::Wip => {
                    let _journal_lock = store.lock_refs_journal()?;
                    self.verify_source_ref_oid(source_repo, raw)?;
                    let seq = ledger.cas_ref(
                        project,
                        &raw.ledger_name,
                        raw.kind,
                        expected.as_ref(),
                        snap_id,
                        reason,
                    )?;
                    store.cas().append_ref_journal(&JournalEntry {
                        seq,
                        project: project.to_string(),
                        name: raw.ledger_name.clone(),
                        kind: raw.kind.as_str().to_string(),
                        old_snapshot: expected,
                        new_snapshot: snap_id.clone(),
                        git_oid: raw.commit_oid,
                        at_ms: *at_ms,
                    })?;
                    seq
                }
            };

            let verified_oid = self.verify_source_ref_oid(source_repo, raw)?;

            imported_refs.push(ImportedRef {
                git_ref: raw.git_ref.clone(),
                ledger_name: raw.ledger_name.clone(),
                kind: raw.kind,
                snapshot: snap_id.clone(),
                git_oid: verified_oid,
                ref_seq: seq,
            });
        }
        Ok(imported_refs)
    }

    fn peel_nested_bare_tag(
        &self,
        repo: &Path,
        tag_oid: &str,
    ) -> Result<Option<GitOid>, D6StoreError> {
        let out = self
            .git_bare(repo)
            .args(["rev-parse", "--verify"])
            .arg(format!("{tag_oid}^{{}}"))
            .output()?;
        if !out.status.success() || !out.stderr.is_empty() {
            return Err(D6StoreError::GitBorder {
                command: "rev-parse nested tag^{}".to_string(),
                detail: format!(
                    "status {}: {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            });
        }
        let final_oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let kind_out = self
            .git_bare(repo)
            .args(["cat-file", "-t", &final_oid])
            .output()?;
        if !kind_out.status.success() || !kind_out.stderr.is_empty() {
            return Err(D6StoreError::GitBorder {
                command: "cat-file -t nested tag".to_string(),
                detail: format!(
                    "status {}: {}",
                    kind_out.status,
                    String::from_utf8_lossy(&kind_out.stderr).trim()
                ),
            });
        }
        match String::from_utf8_lossy(&kind_out.stdout).trim() {
            "commit" => Ok(Some(GitOid::parse_hex(&final_oid)?)),
            "tree" | "blob" => Ok(None),
            other => Err(D6StoreError::InvalidInput(format!(
                "nested tag {tag_oid} peeled to unsupported object type {other:?}"
            ))),
        }
    }

    fn list_bare_commit_refs(&self, repo: &Path) -> Result<Vec<SourceRef>, D6StoreError> {
        let out = self
            .git_bare(repo)
            .args([
                "for-each-ref",
                "--format=%(refname)%09%(objecttype)%09%(*objecttype)%09%(*objectname)%09%(objectname)%00",
                "refs/heads",
                "refs/tags",
            ])
            .output()?;
        ensure_git_ok("for-each-ref", &out)?;
        if !out.stderr.is_empty() {
            return Err(D6StoreError::GitBorder {
                command: "for-each-ref".to_string(),
                detail: format!(
                    "ref enumeration emitted warnings: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            });
        }
        let mut items = Vec::new();
        for raw_rec in out.stdout.split(|&b| b == 0) {
            let rec = raw_rec.strip_prefix(b"\n").unwrap_or(raw_rec);
            if rec.is_empty() {
                continue;
            }
            let fields: Vec<&[u8]> = rec.splitn(5, |&b| b == b'\t').collect();
            if fields.len() != 5 {
                return Err(D6StoreError::InvalidInput(
                    "malformed for-each-ref record".to_string(),
                ));
            }
            let git_ref = std::str::from_utf8(fields[0])
                .map_err(|_| D6StoreError::InvalidInput("non-utf8 git refname".to_string()))?
                .trim()
                .to_string();
            let obj_type = std::str::from_utf8(fields[1]).unwrap_or("").trim();
            let peeled_type = std::str::from_utf8(fields[2]).unwrap_or("").trim();
            let peeled = std::str::from_utf8(fields[3]).unwrap_or("").trim();
            let direct = std::str::from_utf8(fields[4]).unwrap_or("").trim();

            let commit_hex = if obj_type == "tag" {
                match peeled_type {
                    "commit" => GitOid::parse_hex(peeled)?,
                    "tag" => {
                        let Some(oid) = self.peel_nested_bare_tag(repo, peeled)? else {
                            continue;
                        };
                        oid
                    }
                    _ => continue,
                }
            } else if obj_type == "commit" {
                GitOid::parse_hex(direct)?
            } else {
                continue;
            };

            let (ledger_name, kind) = if let Some(branch) = git_ref.strip_prefix("refs/heads/") {
                if branch == "main" {
                    ("main".to_string(), D6RefKind::Main)
                } else {
                    (branch.to_string(), D6RefKind::Branch)
                }
            } else if let Some(tag) = git_ref.strip_prefix("refs/tags/") {
                (format!("tags/{tag}"), D6RefKind::Tag)
            } else {
                continue;
            };

            items.push(SourceRef {
                git_ref,
                ledger_name,
                kind,
                commit_oid: commit_hex,
            });
        }
        Ok(items)
    }

    fn topo_rev_list(&self, repo: &Path, tips: &[GitOid]) -> Result<Vec<GitOid>, D6StoreError> {
        let mut unique_tips = BTreeSet::new();
        for tip in tips {
            unique_tips.insert(tip.to_hex());
        }
        // Tips go on stdin, never argv: a mirror with tens of thousands of
        // refs (a branch per agent) would overrun the argument list before
        // git runs, failing the import with E2BIG (P2-6).
        let mut tips = String::with_capacity(unique_tips.len() * 41);
        for tip in &unique_tips {
            let _ = writeln!(tips, "{tip}");
        }
        let out = run_with_stdin(
            self.git_bare(repo)
                .args(["rev-list", "--topo-order", "--reverse", "--stdin"]),
            tips.as_bytes(),
        )?;
        ensure_git_ok("rev-list", &out)?;
        let mut commits = Vec::new();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                commits.push(GitOid::parse_hex(trimmed)?);
            }
        }
        Ok(commits)
    }

    fn read_git_commit(
        &self,
        repo: &Path,
        commit_oid: GitOid,
    ) -> Result<ParsedGitCommit, D6StoreError> {
        let out = self
            .git_bare(repo)
            .args(["cat-file", "commit", &commit_oid.to_hex()])
            .output()?;
        ensure_git_ok("cat-file commit", &out)?;
        let raw = out.stdout;
        let mut pos = 0_usize;

        let tree_line = next_line(&raw, &mut pos).ok_or_else(|| {
            D6StoreError::InvalidInput("missing tree line in git commit".to_string())
        })?;
        let tree_hex = std::str::from_utf8(tree_line.strip_prefix(b"tree ").ok_or_else(|| {
            D6StoreError::InvalidInput("expected tree header in git commit".to_string())
        })?)
        .map_err(|_| D6StoreError::InvalidInput("non-utf8 tree header".to_string()))?;
        let tree_oid = GitOid::parse_hex(tree_hex)?;

        let mut parent_oids = Vec::new();
        loop {
            let line_start = pos;
            let Some(line) = next_line(&raw, &mut pos) else {
                break;
            };
            if let Some(p_bytes) = line.strip_prefix(b"parent ") {
                let p_hex = std::str::from_utf8(p_bytes).map_err(|_| {
                    D6StoreError::InvalidInput("non-utf8 parent header".to_string())
                })?;
                parent_oids.push(GitOid::parse_hex(p_hex)?);
            } else {
                pos = line_start;
                break;
            }
        }

        let commit_body = raw[pos..].to_vec();
        let committer_ms = extract_committer_ms(&commit_body);
        Ok(ParsedGitCommit {
            tree_oid,
            parent_oids,
            commit_body,
            committer_ms,
        })
    }

    fn import_git_tree_recursive(
        &self,
        store: &CasMerkleStore,
        repo: &Path,
        tree_oid: GitOid,
        blob_cache: &mut HashMap<(GitOid, bool), (Digest, u64)>,
        tree_cache: &mut HashMap<GitOid, Digest>,
    ) -> Result<Digest, D6StoreError> {
        if let Some(cached) = tree_cache.get(&tree_oid) {
            return Ok(cached.clone());
        }
        let out = self
            .git_bare(repo)
            .args(["ls-tree", "-z", &tree_oid.to_hex()])
            .output()?;
        ensure_git_ok("ls-tree -z", &out)?;

        let mut entries = Vec::new();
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
                    let sub_digest = self
                        .import_git_tree_recursive(store, repo, obj_oid, blob_cache, tree_cache)?;
                    entries.push(TreeEntry::dir(name, &sub_digest));
                }
                ("160000", "commit") => {
                    entries.push(TreeEntry::gitlink(name, obj_oid.as_bytes())?);
                }
                ("100644" | "100755" | "120000", "blob") => {
                    let allow_pointer = mode != "120000";
                    let cache_key = (obj_oid, allow_pointer);
                    let (digest, size) = if let Some(hit) = blob_cache.get(&cache_key) {
                        hit.clone()
                    } else {
                        let imported =
                            self.import_git_blob(store.cas(), repo, obj_oid, allow_pointer)?;
                        blob_cache.insert(cache_key, imported.clone());
                        imported
                    };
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
                        "unsupported ls-tree entry mode={mode} type={obj_type}"
                    )));
                }
            }
        }

        let tree = Tree::from_entries(entries)?;
        let digest = store.put_tree_cached(&tree)?;
        tree_cache.insert(tree_oid, digest.clone());
        Ok(digest)
    }

    fn import_git_blob(
        &self,
        cas: &Store,
        repo: &Path,
        blob_oid: GitOid,
        allow_pointer_resolution: bool,
    ) -> Result<(Digest, u64), D6StoreError> {
        let hex = blob_oid.to_hex();
        let size_out = self
            .git_bare(repo)
            .args(["cat-file", "-s", &hex])
            .output()?;
        ensure_git_ok("cat-file -s", &size_out)?;
        let git_size: u64 = String::from_utf8_lossy(&size_out.stdout)
            .trim()
            .parse()
            .map_err(|_| D6StoreError::InvalidInput("invalid git blob size".to_string()))?;

        let mut child = self
            .git_bare(repo)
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
            ensure_git_ok("cat-file blob", &out)?;
            if let Some((ptr_digest, ptr_size)) = parse_pointer_bytes(&small)
                && ptr_size > GIT_POINTER_THRESHOLD
                && cas.has_blob(&ptr_digest)
            {
                let verified_len = cas.stream_blob(&ptr_digest, &mut io::sink())?;
                if verified_len == ptr_size {
                    cas.touch(NS_BLOB, &ptr_digest)?;
                    return Ok((ptr_digest, ptr_size));
                }
            }
            let stored = cas.put_blob(NS_BLOB, &mut small.as_slice())?;
            return Ok((stored.digest, stored.size));
        }

        let mut reader = BufReader::new(stdout);
        let stored_res = cas.put_blob(NS_BLOB, &mut reader);
        drop(reader);
        let out = child.wait_with_output()?;
        ensure_git_ok("cat-file blob", &out)?;
        let stored = stored_res?;
        if stored.size != git_size {
            return Err(D6StoreError::InvalidInput(format!(
                "blob {hex} streamed {} bytes vs git size {git_size}",
                stored.size
            )));
        }
        Ok((stored.digest, stored.size))
    }
}

/// Held snapshot ids and the ledger rows the plan was classified from.
type MirrorClassification = (HashSet<Digest>, HashMap<Digest, LedgerSnapshot>);

struct ExportPlan {
    topo: Vec<Digest>,
    commits: HashMap<Digest, CommitObject>,
    projected_bodies: HashMap<Digest, Vec<u8>>,
    expected_trees: HashMap<Digest, GitOid>,
    expected_commits: HashMap<Digest, GitOid>,
    tree_leaves: HashMap<Digest, BTreeMap<Vec<u8>, TreeEntry>>,
    /// Ancestors the mirror already holds, from the ledger and one
    /// `cat-file --batch-check` per level: the export stops there.
    held: HashMap<Digest, GitOid>,
    /// `held` is the complete answer: no `existing_commits` probe is owed.
    fully_planned: bool,
}

/// Classify the targets' ancestry into commits the mirror already holds and
/// commits to export, from the ledger's rows alone: no CAS object is opened
/// for an ancestor the mirror holds, and the walk stops at each held
/// commit, so a long exported history costs one level, not one query per
/// ancestor. `None`: a target or ancestor has no ledger row, so the plan is
/// not derivable here and the caller walks the CAS.
fn classify_against_mirror(
    adapter: &GitBorderAdapter,
    ledger: &dyn RefLedger,
    mirror_dir: &Path,
    targets: &[BorderRefTarget],
) -> Result<Option<MirrorClassification>, D6StoreError> {
    let mut rows: HashMap<Digest, LedgerSnapshot> = HashMap::new();
    let mut held: HashSet<Digest> = HashSet::new();
    let mut seen: HashSet<Digest> = HashSet::new();
    let mut frontier: Vec<Digest> = Vec::new();
    for target in targets {
        if seen.insert(target.snapshot.clone()) {
            frontier.push(target.snapshot.clone());
        }
    }
    // Depth of the level being classified (the targets are depth 0).
    let mut depth = 0u32;
    let mut prefetched = false;
    while !frontier.is_empty() {
        let level = std::mem::take(&mut frontier);
        // One batch read for every level row not already in the closure
        // cache. A level id with no ledger row makes the plan un-derivable
        // here, exactly as the per-id lookup did, and the caller falls back
        // to the CAS walk.
        let missing: Vec<Digest> = level
            .iter()
            .filter(|id| !rows.contains_key(*id))
            .cloned()
            .collect();
        if !missing.is_empty() {
            let fetched = ledger.snapshots_by_ids(&missing)?;
            for id in &missing {
                match fetched.get(id) {
                    Some(row) => {
                        rows.insert(id.clone(), row.clone());
                    }
                    None => return Ok(None),
                }
            }
        }
        let oids: Vec<GitOid> = level.iter().map(|id| rows[id].git_oid).collect();
        let present = adapter.mirror_has_commits(mirror_dir, &oids)?;
        for id in &level {
            let row = &rows[id];
            if present.contains(&row.git_oid) {
                held.insert(id.clone());
            } else {
                for parent in &row.parents {
                    if seen.insert(parent.clone()) {
                        frontier.push(parent.clone());
                    }
                }
            }
        }
        // Past the second level, one recursive closure read prefetches the
        // whole remaining chain into `rows`: a cold 6,000-commit
        // mirrorless export then costs at most four ledger queries (three
        // level batches plus this walk) instead of one round trip per
        // commit. `reachable_snapshot_rows` returns only rows that exist;
        // a dangling parent still surfaces at its level and triggers the
        // CAS fallback exactly as before.
        if depth >= 2 && !prefetched && !frontier.is_empty() {
            prefetched = true;
            let closure = ledger.reachable_snapshot_rows(&frontier)?;
            for (id, row) in closure {
                rows.entry(id).or_insert(row);
            }
        }
        depth += 1;
    }
    Ok(Some((held, rows)))
}

fn build_export_plan(
    store: &CasMerkleStore,
    ledger: Option<&dyn RefLedger>,
    mirror_dir: &Path,
    targets: &[BorderRefTarget],
) -> Result<ExportPlan, D6StoreError> {
    let classified = match ledger {
        Some(ledger) => {
            classify_against_mirror(&GitBorderAdapter::new(), ledger, mirror_dir, targets)?
        }
        None => None,
    };
    let Some((held, rows)) = classified else {
        return build_export_plan_from_cas(store, ledger, targets);
    };
    let held_oids: HashMap<Digest, GitOid> = held
        .iter()
        .map(|id| (id.clone(), rows[id].git_oid))
        .collect();

    let mut visited = HashMap::<Digest, CommitObject>::new();
    let mut stack = targets
        .iter()
        .map(|t| t.snapshot.clone())
        .collect::<VecDeque<_>>();
    while let Some(id) = stack.pop_front() {
        if held.contains(&id) || visited.contains_key(&id) {
            continue;
        }
        let commit = store.cas().get_commit_object(&id)?;
        for parent in commit.parents() {
            if !held.contains(parent) && !visited.contains_key(parent) {
                stack.push_back(parent.clone());
            }
        }
        visited.insert(id, commit);
    }

    let mut topo = Vec::with_capacity(visited.len());
    let mut perm = HashMap::<Digest, u8>::new();
    for t in targets {
        dfs_topo(&t.snapshot, &visited, &held, &mut perm, &mut topo)?;
    }

    let mut projected_bodies = HashMap::with_capacity(visited.len());
    let mut expected_trees = HashMap::new();
    let mut expected_commits = HashMap::new();
    let mut tree_leaves = HashMap::new();
    for id in &topo {
        let commit = &visited[id];
        let tree_digest = commit.tree();
        if !tree_leaves.contains_key(tree_digest) {
            let leaves = store.flatten_tree(tree_digest)?;
            tree_leaves.insert(tree_digest.clone(), leaves);
        }
        let tree_oid = store.project_tree_oid(tree_digest)?;
        let mut p_oids = Vec::with_capacity(commit.parents().len());
        for p in commit.parents() {
            let p_oid = expected_commits
                .get(p)
                .or_else(|| held_oids.get(p))
                .ok_or_else(|| D6StoreError::InvalidInput(format!("missing planned parent {p}")))?;
            p_oids.push(*p_oid);
        }
        let git_body = project_commit_git_body(commit);
        let commit_oid = store.project_commit_object_oid(commit, &p_oids)?;

        if let Some(row) = rows.get(id)
            && (row.tree != *tree_digest || row.git_oid != commit_oid)
        {
            return Err(D6StoreError::OidMismatch {
                what: "ledger_snapshot",
                expected: commit_oid.to_hex(),
                actual: row.git_oid.to_hex(),
            });
        }
        projected_bodies.insert(id.clone(), git_body);
        expected_trees.insert(id.clone(), tree_oid);
        expected_commits.insert(id.clone(), commit_oid);
    }

    Ok(ExportPlan {
        topo,
        commits: visited,
        projected_bodies,
        expected_trees,
        expected_commits,
        tree_leaves,
        held: held_oids,
        fully_planned: true,
    })
}

fn build_export_plan_from_cas(
    store: &CasMerkleStore,
    ledger: Option<&dyn RefLedger>,
    targets: &[BorderRefTarget],
) -> Result<ExportPlan, D6StoreError> {
    let mut visited = HashMap::<Digest, CommitObject>::new();
    let mut stack = targets
        .iter()
        .map(|t| t.snapshot.clone())
        .collect::<VecDeque<_>>();

    while let Some(id) = stack.pop_front() {
        if visited.contains_key(&id) {
            continue;
        }
        let commit = store.cas().get_commit_object(&id)?;
        for parent in commit.parents() {
            if !visited.contains_key(parent) {
                stack.push_back(parent.clone());
            }
        }
        visited.insert(id, commit);
    }

    let no_terminal = HashSet::new();
    let mut topo = Vec::with_capacity(visited.len());
    let mut perm = HashMap::<Digest, u8>::new();
    for t in targets {
        dfs_topo(&t.snapshot, &visited, &no_terminal, &mut perm, &mut topo)?;
    }

    // One batch read for every topo id instead of a ledger round trip per
    // commit; ids absent from the ledger simply skip the OID cross-check, as
    // the per-id `get_snapshot` returning `None` did.
    let ledger_rows = match ledger {
        Some(ledger_ref) => ledger_ref.snapshots_by_ids(&topo)?,
        None => HashMap::new(),
    };

    let mut projected_bodies = HashMap::with_capacity(visited.len());
    let mut expected_trees = HashMap::new();
    let mut expected_commits = HashMap::new();
    let mut tree_leaves = HashMap::new();
    for id in &topo {
        let commit = &visited[id];
        let tree_digest = commit.tree();
        if !tree_leaves.contains_key(tree_digest) {
            let leaves = store.flatten_tree(tree_digest)?;
            tree_leaves.insert(tree_digest.clone(), leaves);
        }
        let tree_oid = store.project_tree_oid(tree_digest)?;
        let mut p_oids = Vec::with_capacity(commit.parents().len());
        for p in commit.parents() {
            p_oids.push(expected_commits[p]);
        }
        let git_body = project_commit_git_body(commit);
        let commit_oid = store.project_commit_object_oid(commit, &p_oids)?;

        if let Some(row) = ledger_rows.get(id)
            && (row.tree != *tree_digest || row.git_oid != commit_oid)
        {
            return Err(D6StoreError::OidMismatch {
                what: "ledger_snapshot",
                expected: commit_oid.to_hex(),
                actual: row.git_oid.to_hex(),
            });
        }
        projected_bodies.insert(id.clone(), git_body);
        expected_trees.insert(id.clone(), tree_oid);
        expected_commits.insert(id.clone(), commit_oid);
    }

    Ok(ExportPlan {
        topo,
        commits: visited,
        projected_bodies,
        expected_trees,
        expected_commits,
        tree_leaves,
        held: HashMap::new(),
        fully_planned: false,
    })
}

fn dfs_topo(
    id: &Digest,
    commits: &HashMap<Digest, CommitObject>,
    terminal: &HashSet<Digest>,
    state: &mut HashMap<Digest, u8>,
    out: &mut Vec<Digest>,
) -> Result<(), D6StoreError> {
    if terminal.contains(id) {
        return Ok(());
    }
    match state.get(id).copied() {
        Some(2) => return Ok(()),
        Some(1) => {
            return Err(D6StoreError::InvalidInput(format!(
                "cycle detected in snapshot ancestry at {id}"
            )));
        }
        _ => {}
    }
    state.insert(id.clone(), 1);
    let commit = commits
        .get(id)
        .ok_or_else(|| D6StoreError::InvalidInput(format!("missing snapshot {id}")))?;
    for parent in commit.parents() {
        dfs_topo(parent, commits, terminal, state, out)?;
    }
    state.insert(id.clone(), 2);
    out.push(id.clone());
    Ok(())
}

struct StandardCommit<'a> {
    author: &'a str,
    committer: &'a str,
    encoding: Option<&'a str>,
    message: &'a [u8],
}

fn parse_standard_commit_body(body: &[u8]) -> Option<StandardCommit<'_>> {
    let sep = body.windows(2).position(|w| w == b"\n\n")?;
    let headers_raw = &body[..sep];
    let message = &body[sep + 2..];
    let headers_str = std::str::from_utf8(headers_raw).ok()?;
    let mut lines = headers_str.split('\n');
    let author_line = lines.next()?.strip_prefix("author ")?;
    let committer_line = lines.next()?.strip_prefix("committer ")?;
    if !is_fast_import_ident(author_line) || !is_fast_import_ident(committer_line) {
        return None;
    }
    let encoding = match lines.next() {
        Some(line) => Some(line.strip_prefix("encoding ")?),
        None => None,
    };
    if lines.next().is_some() {
        return None;
    }
    if encoding.is_some_and(|e| {
        e.is_empty()
            || e.contains('\r')
            || e.contains('\n')
            || e.starts_with(' ')
            || e.ends_with(' ')
    }) {
        return None;
    }
    Some(StandardCommit {
        author: author_line,
        committer: committer_line,
        encoding,
        message,
    })
}

fn is_fast_import_ident(ident: &str) -> bool {
    if ident.contains('\r')
        || ident.contains('\n')
        || ident.starts_with(' ')
        || ident.ends_with(' ')
    {
        return false;
    }
    let Some(lt) = ident.find('<') else {
        return false;
    };
    let Some(gt) = ident.rfind('>') else {
        return false;
    };
    if lt >= gt {
        return false;
    }
    let email = &ident[lt + 1..gt];
    if email.contains('<') || email.contains('>') {
        return false;
    }
    let Some(after_gt) = ident.get(gt + 1..).and_then(|s| s.strip_prefix(' ')) else {
        return false;
    };
    let Some((secs, tz)) = after_gt.split_once(' ') else {
        return false;
    };
    !secs.is_empty()
        && secs.bytes().all(|b| b.is_ascii_digit())
        && tz.len() == 5
        && matches!(tz.as_bytes()[0], b'+' | b'-')
        && tz.as_bytes()[1..].iter().all(u8::is_ascii_digit)
}

fn write_blob_command(
    stdin: &mut impl Write,
    store: &CasMerkleStore,
    mark: usize,
    digest: &Digest,
    size: u64,
    pointer: bool,
) -> Result<(), D6StoreError> {
    writeln!(stdin, "blob")?;
    writeln!(stdin, "mark :{mark}")?;
    if pointer {
        let ptr = git_pointer_bytes(digest, size);
        writeln!(stdin, "data {}", ptr.len())?;
        stdin.write_all(&ptr)?;
    } else {
        writeln!(stdin, "data {size}")?;
        let streamed = store.cas().stream_blob(digest, stdin)?;
        if streamed != size {
            return Err(D6StoreError::InvalidInput(format!(
                "blob {digest} size {streamed} != tree entry size {size}"
            )));
        }
    }
    stdin.write_all(b"\n")?;
    Ok(())
}

fn write_parent_ref(
    stdin: &mut impl Write,
    keyword: &str,
    parent: &Digest,
    batch_marks: &HashMap<Digest, usize>,
    resolved_oids: &HashMap<Digest, GitOid>,
) -> Result<(), D6StoreError> {
    if let Some(mark) = batch_marks.get(parent) {
        writeln!(stdin, "{keyword} :{mark}")?;
    } else if let Some(oid) = resolved_oids.get(parent) {
        writeln!(stdin, "{keyword} {oid}")?;
    } else {
        return Err(D6StoreError::InvalidInput(format!(
            "parent {parent} missing from topological export"
        )));
    }
    Ok(())
}

fn write_tree_leaves(
    stdin: &mut impl Write,
    leaves: &BTreeMap<Vec<u8>, TreeEntry>,
    blob_marks: &HashMap<(Digest, bool), usize>,
) -> Result<(), D6StoreError> {
    writeln!(stdin, "deleteall")?;
    for (path_bytes, entry) in leaves {
        let quoted_path = format_fast_import_path(path_bytes);
        match entry.kind {
            TreeEntryKind::Gitlink => {
                let raw_oid = entry.gitlink_oid().ok_or_else(|| {
                    D6StoreError::InvalidInput("gitlink entry missing OID".to_string())
                })?;
                if raw_oid.len() != 20 {
                    return Err(D6StoreError::InvalidInput(
                        "git border requires 20-byte SHA-1 gitlink OID".to_string(),
                    ));
                }
                let mut arr = [0_u8; 20];
                arr.copy_from_slice(raw_oid);
                let oid = GitOid::from_bytes(arr);
                writeln!(stdin, "M 160000 {oid} {quoted_path}")?;
            }
            TreeEntryKind::File | TreeEntryKind::Executable | TreeEntryKind::Symlink => {
                let mode = match entry.kind {
                    TreeEntryKind::File => "100644",
                    TreeEntryKind::Executable => "100755",
                    TreeEntryKind::Symlink => "120000",
                    TreeEntryKind::Dir | TreeEntryKind::Gitlink => unreachable!(),
                };
                let digest = entry.digest().ok_or_else(|| {
                    D6StoreError::InvalidInput("leaf entry missing digest".to_string())
                })?;
                let mark = blob_marks
                    .get(&(digest, is_pointer_sized(entry)))
                    .ok_or_else(|| D6StoreError::InvalidInput("missing blob mark".to_string()))?;
                writeln!(stdin, "M {mode} :{mark} {quoted_path}")?;
            }
            TreeEntryKind::Dir => {}
        }
    }
    Ok(())
}

fn format_fast_import_path(bytes: &[u8]) -> String {
    let needs_quote = bytes.starts_with(b"\"")
        || bytes
            .iter()
            .any(|&b| !(0x20..0x7f).contains(&b) || b == b'\\' || b == b'"');
    if !needs_quote {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let mut out = String::with_capacity(bytes.len() + 8);
    out.push('"');
    for &b in bytes {
        match b {
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x00..=0x1f | 0x7f..=0xff => {
                let _ = write!(out, "\\{b:03o}");
            }
            _ => out.push(char::from(b)),
        }
    }
    out.push('"');
    out
}

#[expect(clippy::too_many_arguments)]
fn write_fast_import_batch_stream(
    stdin: &mut impl Write,
    store: &CasMerkleStore,
    plan: &ExportPlan,
    slice: &[Digest],
    stage_prefix: &str,
    stage_counter: &mut usize,
    commit_oids: &HashMap<Digest, GitOid>,
    exported_blobs: &mut BTreeSet<(Digest, bool)>,
    staging_refs: &mut Vec<String>,
) -> Result<Vec<(Digest, usize)>, D6StoreError> {
    let mut batch_blob_marks: HashMap<(Digest, bool), usize> = HashMap::new();
    let mut next_mark = 1_usize;

    for snap_id in slice {
        let commit = &plan.commits[snap_id];
        let leaves = &plan.tree_leaves[commit.tree()];
        for entry in leaves.values() {
            if entry.kind == TreeEntryKind::Gitlink {
                continue;
            }
            let Some(digest) = entry.digest() else {
                continue;
            };
            let key = (digest.clone(), is_pointer_sized(entry));
            if batch_blob_marks.contains_key(&key) {
                continue;
            }
            let mark = next_mark;
            next_mark += 1;
            write_blob_command(stdin, store, mark, &key.0, entry.size, key.1)?;
            batch_blob_marks.insert(key.clone(), mark);
            exported_blobs.insert(key);
        }
    }

    let mut batch_commit_marks: HashMap<Digest, usize> = HashMap::new();
    let mut commit_list = Vec::with_capacity(slice.len());
    for snap_id in slice {
        let commit = &plan.commits[snap_id];
        let parsed =
            parse_standard_commit_body(&plan.projected_bodies[snap_id]).ok_or_else(|| {
                D6StoreError::InvalidInput("non-standard commit in fast-import batch".to_string())
            })?;

        *stage_counter += 1;
        let stage_ref = format!("{stage_prefix}/{}", *stage_counter);
        let mark = next_mark;
        next_mark += 1;

        writeln!(stdin, "commit {stage_ref}")?;
        writeln!(stdin, "mark :{mark}")?;
        writeln!(stdin, "author {}", parsed.author)?;
        writeln!(stdin, "committer {}", parsed.committer)?;
        if let Some(enc) = parsed.encoding {
            writeln!(stdin, "encoding {enc}")?;
        }
        writeln!(stdin, "data {}", parsed.message.len())?;
        stdin.write_all(parsed.message)?;
        stdin.write_all(b"\n")?;

        if let Some((first_parent, rest_parents)) = commit.parents().split_first() {
            write_parent_ref(
                stdin,
                "from",
                first_parent,
                &batch_commit_marks,
                commit_oids,
            )?;
            for merge_parent in rest_parents {
                write_parent_ref(
                    stdin,
                    "merge",
                    merge_parent,
                    &batch_commit_marks,
                    commit_oids,
                )?;
            }
        }

        let same_tree_as_first_parent = commit
            .parents()
            .first()
            .and_then(|p| plan.commits.get(p))
            .is_some_and(|p_commit| p_commit.tree() == commit.tree());

        if !same_tree_as_first_parent {
            let leaves = &plan.tree_leaves[commit.tree()];
            write_tree_leaves(stdin, leaves, &batch_blob_marks)?;
        }
        stdin.write_all(b"\n")?;

        batch_commit_marks.insert(snap_id.clone(), mark);
        staging_refs.push(stage_ref);
        commit_list.push((snap_id.clone(), mark));
    }
    writeln!(stdin, "done")?;
    stdin.flush()?;
    Ok(commit_list)
}

fn temp_marks_path() -> PathBuf {
    let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("spawn-d6-marks-{}-{n}.marks", std::process::id()))
}

fn parse_marks_file(path: &Path) -> Result<HashMap<usize, GitOid>, D6StoreError> {
    let text = fs::read_to_string(path)?;
    let mut out = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((mark_str, oid_str)) = trimmed.split_once(' ') else {
            return Err(D6StoreError::InvalidInput(format!(
                "malformed fast-import mark line: {trimmed:?}"
            )));
        };
        let mark_num: usize = mark_str
            .strip_prefix(':')
            .ok_or_else(|| D6StoreError::InvalidInput(format!("bad mark token {mark_str:?}")))?
            .parse()
            .map_err(|_| D6StoreError::InvalidInput(format!("bad mark int {mark_str:?}")))?;
        let oid = GitOid::parse_hex(oid_str)?;
        out.insert(mark_num, oid);
    }
    Ok(out)
}

fn default_head_ref(refs: &BTreeMap<String, GitOid>) -> Option<&str> {
    if refs.contains_key("refs/heads/main") {
        return Some("refs/heads/main");
    }
    refs.keys()
        .find(|name| name.starts_with("refs/heads/"))
        .map(String::as_str)
}

fn validate_git_ref(git_ref: &str) -> Result<(), D6StoreError> {
    if !git_ref.starts_with("refs/")
        || git_ref.contains('\n')
        || git_ref.contains('\r')
        || git_ref.contains('\0')
        || git_ref.contains(' ')
        || git_ref.contains("..")
    {
        return Err(D6StoreError::InvalidInput(format!(
            "invalid git border ref {git_ref:?}"
        )));
    }
    Ok(())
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

fn extract_committer_ms(commit_body: &[u8]) -> i64 {
    let text = String::from_utf8_lossy(commit_body);
    let headers = text.split("\n\n").next().unwrap_or("");
    for line in headers.lines() {
        if let Some(rest) = line.strip_prefix("committer ")
            && let Some(gt) = rest.rfind('>')
        {
            let mut parts = rest[gt + 1..].split_ascii_whitespace();
            if let Some(secs_str) = parts.next()
                && let Ok(secs) = secs_str.parse::<i64>()
            {
                return secs.saturating_mul(1000);
            }
        }
    }
    0
}

fn run_with_stdin(
    cmd: &mut Command,
    stdin_bytes: &[u8],
) -> Result<std::process::Output, D6StoreError> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| D6StoreError::InvalidInput("child stdin was not piped".to_string()))?;
    // The child's stdout is drained by `wait_with_output` while this thread
    // writes stdin. Writing all of stdin first deadlocks as soon as the
    // child fills its stdout pipe (`cat-file --batch-check` on a large
    // history: one answer line per input line).
    let bytes = stdin_bytes.to_vec();
    let writer = std::thread::Builder::new()
        .name("spawn-git-stdin".to_string())
        .spawn(move || {
            stdin.write_all(&bytes)?;
            stdin.flush()
        })?;
    let out = child.wait_with_output()?;
    let written = writer
        .join()
        .map_err(|_| D6StoreError::InvalidInput("git stdin writer panicked".to_string()))?;
    // A failing child already explains itself on stderr (its reader may have
    // stopped reading); a successful one must have consumed all input.
    if out.status.success() {
        written?;
    }
    Ok(out)
}

fn ensure_git_ok(action: &str, out: &std::process::Output) -> Result<(), D6StoreError> {
    if out.status.success() {
        return Ok(());
    }
    Err(D6StoreError::GitBorder {
        command: action.to_string(),
        detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
    })
}

struct SourceRef {
    git_ref: String,
    ledger_name: String,
    kind: D6RefKind,
    commit_oid: GitOid,
}

struct ParsedGitCommit {
    tree_oid: GitOid,
    parent_oids: Vec<GitOid>,
    commit_body: Vec<u8>,
    committer_ms: i64,
}

#[cfg(test)]
mod stdin_drain_tests {
    use super::{ensure_git_ok, run_with_stdin};
    use crate::Scratch;
    use std::fmt::Write as _;
    use std::process::Stdio;

    /// Review probe (D2): the presence probe writes one request line per
    /// ancestor. On a 5,731-commit history that is 234,971 bytes, more than
    /// a pipe holds; writing it all before reading deadlocks. The probe must
    /// answer every OID without hanging.
    #[test]
    fn a_large_presence_probe_drains_its_answers() {
        const COMMITS: usize = 5_731;
        let scratch = Scratch::new("stdin-drain");
        let repo = scratch.join("big.git");
        let out = crate::test_git_command()
            .args(["init", "--quiet", "--bare"])
            .arg(&repo)
            .output()
            .expect("init bare");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        let mut stream = String::new();
        for i in 0..COMMITS {
            let message = format!("commit {i}");
            let payload = format!("{i}\n");
            let _ = writeln!(stream, "commit refs/heads/main\nmark :{}", i + 1);
            let _ = writeln!(
                stream,
                "committer Spawn Test <test@example.invalid> {} +0000",
                1_700_000_000 + i
            );
            let _ = writeln!(stream, "data {}", message.len());
            let _ = writeln!(stream, "{message}");
            if i > 0 {
                let _ = writeln!(stream, "from :{i}");
            }
            let _ = writeln!(stream, "M 100644 inline file.txt\ndata {}", payload.len());
            let _ = writeln!(stream, "{payload}");
        }
        stream.push_str("done\n");
        let mut import = crate::test_git_command()
            .arg("--git-dir")
            .arg(&repo)
            .args(["fast-import", "--quiet", "--force", "--done"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("fast-import");
        let stdout = {
            use std::io::Write as _;
            let mut stdin = import.stdin.take().expect("stdin");
            stdin.write_all(stream.as_bytes()).expect("write stream");
            stdin.flush().expect("flush");
            drop(stdin);
            import.wait_with_output().expect("wait")
        };
        assert!(
            stdout.status.success(),
            "{}",
            String::from_utf8_lossy(&stdout.stderr)
        );

        let revs = crate::test_git_command()
            .arg("--git-dir")
            .arg(&repo)
            .args(["rev-list", "refs/heads/main"])
            .output()
            .expect("rev-list");
        assert!(revs.status.success());
        let oids: Vec<&str> = std::str::from_utf8(&revs.stdout)
            .expect("utf8")
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        assert_eq!(oids.len(), COMMITS);
        let mut probe = String::with_capacity(COMMITS * 41);
        for oid in &oids {
            let _ = writeln!(probe, "{oid}");
        }
        assert!(probe.len() > 234_000, "the probe is the reviewer's volume");

        let out = run_with_stdin(
            crate::test_git_command()
                .arg("--git-dir")
                .arg(&repo)
                .args(["cat-file", "--batch-check"]),
            probe.as_bytes(),
        )
        .expect("the probe must not deadlock");
        ensure_git_ok("cat-file --batch-check", &out).expect("probe succeeds");
        let answers = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            answers
                .lines()
                .filter(|line| line.split(' ').nth(1) == Some("commit"))
                .count(),
            COMMITS,
            "every OID is answered"
        );
    }
}

#[cfg(test)]
mod rev_list_tips_tests {
    use super::{GitBorderAdapter, GitOid, parse_marks_file};
    use crate::Scratch;
    use std::fmt::Write as _;
    use std::process::Stdio;

    /// Review probe (P2-6): a mirror with 60,000 branch tips must import.
    /// Passing the tips on argv names about 2.4 MB of commits and overruns
    /// the argument list (E2BIG) before `git rev-list` runs; `--stdin`
    /// reads them all.
    #[test]
    fn sixty_thousand_rev_list_tips_do_not_overrun_argv() {
        const COMMITS: usize = 60_000;
        let scratch = Scratch::new("rev-list-tips");
        let repo = scratch.join("many.git");
        let out = crate::test_git_command()
            .args(["init", "--quiet", "--bare"])
            .arg(&repo)
            .output()
            .expect("init bare");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        let mut stream = String::new();
        for i in 0..COMMITS {
            let _ = writeln!(stream, "commit refs/heads/main");
            let _ = writeln!(stream, "mark :{}", i + 1);
            let _ = writeln!(
                stream,
                "committer Spawn Test <test@example.invalid> {} +0000",
                1_700_000_000 + i
            );
            let _ = writeln!(stream, "data 0");
            if i > 0 {
                let _ = writeln!(stream, "from :{i}");
            }
        }
        stream.push_str("done\n");
        let marks_path = scratch.join("marks");
        let mut import = crate::test_git_command()
            .arg("--git-dir")
            .arg(&repo)
            .args(["fast-import", "--quiet", "--force", "--done"])
            .arg(format!("--export-marks={}", marks_path.display()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("fast-import");
        {
            use std::io::Write as _;
            let mut stdin = import.stdin.take().expect("stdin");
            stdin.write_all(stream.as_bytes()).expect("write stream");
            stdin.flush().expect("flush");
        }
        let imported = import.wait_with_output().expect("wait");
        assert!(
            imported.status.success(),
            "{}",
            String::from_utf8_lossy(&imported.stderr)
        );
        let marks: std::collections::HashMap<usize, GitOid> =
            parse_marks_file(&marks_path).expect("marks");
        assert_eq!(marks.len(), COMMITS);
        let tips: Vec<GitOid> = (1..=COMMITS).map(|mark| marks[&mark]).collect();
        assert!(
            tips.len() * 41 > 2_000_000,
            "the tips overrun a 2 MB argument list"
        );

        let commits = GitBorderAdapter::new()
            .topo_rev_list(&repo, &tips)
            .expect("60,000 tips are read from stdin");
        assert_eq!(commits.len(), COMMITS);
    }
}

#[cfg(test)]
mod import_commit_type_tests {
    use super::{D6StoreError, GitBorderAdapter, GitOid};
    use crate::Scratch;
    use crate::cas_merkle::{CasMerkleStore, InMemoryRefLedger, RefLedger};
    use std::sync::Arc;

    #[test]
    fn bare_commit_import_rejects_blobs_and_annotated_tags() {
        let scratch = Scratch::new("import-commit-type");
        let work = scratch.join("work");
        let work_s = work.to_string_lossy().into_owned();
        let git = |args: &[&str]| {
            let out = crate::test_git_command()
                .args(args)
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q", &work_s]);
        std::fs::write(work.join("file.txt"), b"content\n").expect("write blob");
        git(&["-C", &work_s, "add", "file.txt"]);
        git(&[
            "-C",
            &work_s,
            "-c",
            "user.name=Spawn Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-q",
            "-m",
            "base",
        ]);
        git(&[
            "-C",
            &work_s,
            "-c",
            "user.name=Spawn Test",
            "-c",
            "user.email=test@example.invalid",
            "tag",
            "-a",
            "-m",
            "annotated",
            "v1",
        ]);
        let parse = |hex: String| GitOid::parse_hex(&hex).expect("parse oid");
        let commit_oid = parse(git(&["-C", &work_s, "rev-parse", "HEAD"]));
        let blob_oid = parse(git(&["-C", &work_s, "rev-parse", "HEAD:file.txt"]));
        let tag_oid = parse(git(&["-C", &work_s, "rev-parse", "refs/tags/v1"]));
        assert_eq!(
            git(&["-C", &work_s, "cat-file", "-t", &tag_oid.to_hex()]),
            "tag"
        );

        let store = Arc::new(CasMerkleStore::open(scratch.join("cas")).expect("open CAS"));
        let ledger = Arc::new(InMemoryRefLedger::new());
        let adapter = GitBorderAdapter::new();
        let repo = work.join(".git");
        for (kind, oid) in [("blob", blob_oid), ("annotated tag", tag_oid)] {
            let error = adapter
                .import_bare_commit(
                    &store,
                    ledger.as_ref(),
                    "test-project",
                    &repo,
                    oid,
                    "test-pin",
                )
                .expect_err(&format!("{kind} must not import as a commit"));
            assert!(
                matches!(error, D6StoreError::InvalidInput(_)),
                "{kind}: {error}"
            );
        }
        let recorded = ledger
            .recorded_snapshots(&[commit_oid, blob_oid, tag_oid])
            .expect("count recorded objects");
        assert!(
            recorded.is_empty(),
            "rejected objects recorded no snapshots"
        );
    }
}

#[cfg(test)]
mod alternates_tests {
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use super::alternates_line;
    use crate::Scratch;

    /// `git args`, which must succeed: its trimmed stdout.
    fn git(args: &[&OsStr]) -> String {
        let out = crate::test_git_command()
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Review probe (P2-5): the alternates file names the mirror's object
    /// directory byte for byte. A plain path is written as it is, a path
    /// that is not UTF-8 keeps its bytes, and one holding a newline (a line
    /// break to Git) is C-quoted. Git then reads an object through each.
    #[test]
    fn git_reads_objects_through_an_alternates_line_of_any_path() {
        assert_eq!(
            alternates_line(Path::new("/srv/mirror.git/objects")),
            b"/srv/mirror.git/objects\n"
        );
        assert_eq!(
            alternates_line(Path::new(OsStr::from_bytes(b"/srv/caf\xe9.git/objects"))),
            b"/srv/caf\xe9.git/objects\n"
        );
        assert_eq!(
            alternates_line(Path::new("/srv/a\nb\"c\\d/objects")),
            b"\"/srv/a\\nb\\\"c\\\\d/objects\"\n"
        );
        let scratch = Scratch::new("alternates-bytes");
        let mut names = vec![OsString::from("odd\n\"x\\y.git")];
        // A name that is not UTF-8: ext4 and the like take any byte but NUL
        // and `/`, where APFS refuses it.
        if cfg!(target_os = "linux") {
            names.push(OsStr::from_bytes(b"caf\xe9.git").to_os_string());
        }
        for (index, name) in names.iter().enumerate() {
            let holder = scratch.join(name);
            git(&[
                "init".as_ref(),
                "--quiet".as_ref(),
                "--bare".as_ref(),
                holder.as_os_str(),
            ]);
            let file = scratch.join(format!("blob-{index}.txt"));
            std::fs::write(&file, format!("{name:?}\n")).expect("write the blob");
            let blob = git(&[
                "--git-dir".as_ref(),
                holder.as_os_str(),
                "hash-object".as_ref(),
                "-w".as_ref(),
                file.as_os_str(),
            ]);
            let reader = scratch.join(format!("reader-{index}.git"));
            git(&[
                "init".as_ref(),
                "--quiet".as_ref(),
                "--bare".as_ref(),
                reader.as_os_str(),
            ]);
            std::fs::write(
                reader.join("objects").join("info").join("alternates"),
                alternates_line(&holder.join("objects")),
            )
            .expect("write the alternates file");
            git(&[
                "--git-dir".as_ref(),
                reader.as_os_str(),
                "cat-file".as_ref(),
                "-e".as_ref(),
                blob.as_ref(),
            ]);
        }
    }
}
