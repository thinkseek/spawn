//! Bidirectional Git border translation between `CasMerkleStore` + `RefLedger` and
//! external Git bare repositories (`git fast-import` export + history import) with
//! deterministic 40-hex OID verification.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use spawn_cas::{
    CommitObject, Digest, GIT_POINTER_THRESHOLD, GitOid, JournalEntry, MAX_TREE_DEPTH, NS_BLOB,
    Snapshot, Store, Tree, TreeEntry, TreeEntryKind, git_pointer_bytes,
};

use crate::cas_merkle::{
    CasMerkleStore, D6RefKind, D6StoreError, LedgerRef, LedgerSnapshot, RefLedger, SnapshotRecord,
    VerifiedCasObjects, is_pointer_sized, project_commit_git_body,
};
use crate::git_process::git_command;
use crate::tree_path::TreePath;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);
const MAX_IMPORT_ATTEMPTS: usize = 3;
const MAX_GIT_OBJECT_BYTES: u64 = spawn_cas::CHUNK_MAX as u64;

type ImportedCommitMap = HashMap<GitOid, (Digest, Digest, Vec<Digest>, i64)>;
type MirrorClassification = (HashSet<Digest>, HashMap<Digest, LedgerSnapshot>);
pub(crate) type LargeTreeEntry = (TreePath, Digest, u64);
pub(crate) type ImportBlobCache = HashMap<(GitOid, bool), (Digest, u64, bool)>;
pub(crate) type ImportTreeCache = HashMap<GitOid, (Digest, Vec<LargeTreeEntry>)>;

#[derive(Default)]
struct ImportCaches {
    blobs: ImportBlobCache,
    trees: ImportTreeCache,
    complete: VerifiedCasObjects,
}

fn recorded_entry(row: &LedgerSnapshot) -> (Digest, Digest, Vec<Digest>, i64) {
    (
        row.id.clone(),
        row.tree.clone(),
        row.parents.clone(),
        row.created_at_ms,
    )
}

pub(crate) struct OwnedDir(PathBuf);

impl OwnedDir {
    pub(crate) fn create(prefix: &str) -> io::Result<Self> {
        for _ in 0..1024 {
            let run_id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("{prefix}-{}-{run_id}.git", std::process::id()));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("no free {prefix} directory under the temporary directory"),
        ))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for OwnedDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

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

/// One `for-each-ref` record produced by [`GitBorderAdapter::for_each_ref_peeled`].
#[derive(Debug, Clone)]
pub struct PeeledRef {
    /// Full ref name (`refs/heads/...` or `refs/tags/...`).
    pub name: String,
    /// Git object type the ref points at (`commit`, `tag`, `tree`, `blob`).
    pub object_type: String,
    /// Object OID the ref points at.
    pub object_oid: String,
    /// Peeled type of an annotated tag (`""` when the ref is not a tag).
    pub peeled_type: String,
    /// Peeled OID of an annotated tag (`""` when the ref is not a tag).
    pub peeled_oid: String,
}

impl PeeledRef {
    /// Resolve this record to the commit it names, peeling annotated tags recursively. `strict`
    /// rejects an annotated tag whose peeled type is neither commit, tag, tree nor blob.
    pub fn commit_oid(
        &self,
        adapter: &GitBorderAdapter,
        repo: &Path,
        strict: bool,
    ) -> Result<Option<GitOid>, D6StoreError> {
        match (self.object_type.as_str(), self.peeled_type.as_str()) {
            ("commit", _) => Ok(Some(GitOid::parse_hex(self.object_oid.trim())?)),
            ("tag", "commit") => Ok(Some(GitOid::parse_hex(self.peeled_oid.trim())?)),
            ("tag", "tag") => adapter.peel_nested_bare_tag(repo, self.peeled_oid.trim()),
            ("tag", "tree" | "blob") | ("tree" | "blob", _) => Ok(None),
            ("tag", other) if strict => Err(D6StoreError::InvalidInput(format!(
                "tag {} has unsupported peeled object type {other:?}",
                self.object_oid
            ))),
            _ => Ok(None),
        }
    }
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

    pub(crate) fn git_bare(&self, bare_dir: &Path) -> Command {
        let mut cmd = git_command(&self.git_program);
        cmd.arg("--git-dir")
            .arg(bare_dir)
            .args(["-c", "core.quotepath=false"]);
        cmd
    }

    pub(crate) fn init_bare_repo(&self, dir: &Path) -> Result<(), D6StoreError> {
        fs::create_dir_all(dir)?;
        let out = git_command(&self.git_program)
            .args(["init", "--bare"])
            .arg(dir)
            .output()?;
        ensure_git_ok("init --bare", &out)
    }

    fn init_bare_mirror(&self, mirror_dir: &Path) -> Result<(), D6StoreError> {
        self.init_bare_repo(mirror_dir)?;
        self.configure_readonly_receive(mirror_dir)
    }

    /// Configure a bare mirror to reject external pushes directly.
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
        let targets: Vec<BorderRefTarget> = ledger
            .list_refs(Some(project))?
            .into_iter()
            .filter(|row| row.kind != D6RefKind::Wip)
            .map(|row| BorderRefTarget {
                git_ref: ledger_ref_to_git_ref(row.kind, &row.name),
                snapshot: row.snapshot,
            })
            .collect();
        self.export_refs(store, Some(ledger), mirror_dir, &targets)
    }

    /// Export a slice of [`BorderRefTarget`] DAGs via `git fast-import` into `mirror_dir`,
    /// asserting real-time equality between Git's generated tree/commit OIDs and D6 projections.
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

        let plan = self.build_export_plan(store, ledger, mirror_dir, targets)?;
        let existing = if plan.fully_planned {
            plan.held.clone()
        } else {
            self.existing_commits(mirror_dir, &plan.expected_commits)?
        };
        let (marks_path, _marks_guard) = temp_marks()?;
        let run_id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_prefix = format!("refs/d6-stage/run-{}-{run_id}", std::process::id());
        let mut run = ExportRun {
            adapter: self,
            store,
            mirror_dir,
            plan: &plan,
            marks_path: &marks_path,
            stage_prefix: &stage_prefix,
            stage_counter: 0,
            commit_oids: existing.clone(),
            exported_blobs: BTreeSet::new(),
            staging_refs: Vec::new(),
        };

        let run_res = run.execute(&existing);
        if let Err(err) = run_res {
            self.cleanup_stage_prefix(mirror_dir, &stage_prefix);
            return Err(err);
        }

        let mut ref_map = BTreeMap::new();
        let mut ref_script = String::new();
        for target in targets {
            let oid = run.commit_oids.get(&target.snapshot).ok_or_else(|| {
                D6StoreError::InvalidInput(format!(
                    "missing exported commit for {}",
                    target.snapshot
                ))
            })?;
            let _ = writeln!(ref_script, "update {} {oid}", target.git_ref);
            ref_map.insert(target.git_ref.clone(), *oid);
        }
        for stage in &run.staging_refs {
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
            let rev = self.rev_parse_oid(mirror_dir, &format!("{git_ref}^{{commit}}"), "commit")?;
            check_oid("ref", *expected_oid, rev)?;
        }

        Ok(ExportReport {
            mirror_dir: mirror_dir.to_path_buf(),
            refs: ref_map,
            snapshots_exported: plan.topo.len(),
            blobs_streamed: run.exported_blobs.len(),
        })
    }

    /// Write `snapshot` and its ancestors into the mirror's object database without creating any ref.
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
        self.init_bare_mirror(scratch.path())?;
        let info = scratch.path().join("objects").join("info");
        fs::create_dir_all(&info)?;
        let mirror_objects = mirror_dir.join("objects").canonicalize()?;
        fs::write(info.join("alternates"), alternates_line(&mirror_objects))?;
        let run_id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let stage_ref = format!("refs/d6-stage/materialize-{}-{run_id}", std::process::id());
        let report = self.export_refs(
            store,
            ledger,
            scratch.path(),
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
            .arg(scratch.path())
            .arg(&stage_ref)
            .output()?;
        ensure_git_ok("fetch materialized", &out)?;
        let got = self.rev_parse_oid(mirror_dir, &format!("{oid}^{{commit}}"), "commit")?;
        check_oid("materialized commit", got, oid)?;
        let _ = self
            .git_bare(mirror_dir)
            .args(["update-ref", "-d", "refs/spawn/border/materialized"])
            .output();
        Ok(())
    }

    fn existing_commits(
        &self,
        mirror_dir: &Path,
        expected: &HashMap<Digest, GitOid>,
    ) -> Result<HashMap<Digest, GitOid>, D6StoreError> {
        let oids: Vec<GitOid> = expected.values().copied().collect();
        let present = self.mirror_has_commits(mirror_dir, &oids)?;
        Ok(expected
            .iter()
            .filter(|(_, oid)| present.contains(*oid))
            .map(|(digest, oid)| (digest.clone(), *oid))
            .collect())
    }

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
            if let (Some(hex), Some(kind)) = (fields.next(), fields.next())
                && kind != "missing"
                && let Ok(oid) = GitOid::parse_hex(hex)
            {
                present.insert(oid);
            }
        }
        Ok(present)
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
        GitOid::parse_hex(String::from_utf8_lossy(&out.stdout).trim()).map_err(D6StoreError::from)
    }

    fn rev_parse_oid(&self, repo: &Path, spec: &str, label: &str) -> Result<GitOid, D6StoreError> {
        let out = self
            .git_bare(repo)
            .args(["rev-parse", "--verify", spec])
            .output()?;
        ensure_git_ok(&format!("rev-parse {label}"), &out)?;
        GitOid::parse_hex(String::from_utf8_lossy(&out.stdout).trim()).map_err(D6StoreError::from)
    }

    /// Resolve every revision spec with a bounded number of `git rev-parse` forks (not one per
    /// commit).
    fn batch_resolve(&self, repo: &Path, specs: &[String]) -> Result<Vec<GitOid>, D6StoreError> {
        let mut oids = Vec::with_capacity(specs.len());
        for chunk in specs.chunks(2048) {
            let out = self.git_bare(repo).arg("rev-parse").args(chunk).output()?;
            ensure_git_ok("rev-parse", &out)?;
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                oids.push(GitOid::parse_hex(line.trim())?);
            }
        }
        Ok(oids)
    }

    fn verify_source_ref_oid(
        &self,
        source_repo: &Path,
        raw: &SourceRef,
    ) -> Result<GitOid, D6StoreError> {
        let verified = self.rev_parse_oid(
            source_repo,
            &format!("{}^{{commit}}", raw.git_ref),
            "commit",
        )?;
        check_oid("ref", raw.commit_oid, verified)?;
        Ok(verified)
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
        let tips: Vec<GitOid> = raw_refs.iter().map(|r| r.commit_oid).collect();
        let commit_order = self.topo_rev_list(source_repo, &tips)?;
        let ctx = ImportCtx {
            adapter: self,
            store,
            ledger,
            project,
            source_repo,
            raw_refs: &raw_refs,
        };
        let (commit_map, snapshots_imported) = ctx.import_snapshots(&commit_order)?;
        let refs = ctx.publish_imported_refs(reason, &commit_map)?;
        Ok(ImportReport {
            source_repo: source_repo.to_path_buf(),
            snapshots_imported,
            refs,
        })
    }

    /// Whether `repo` is a readable bare Git repository exposing at least one branch or tag ref.
    pub fn is_importable_bare_repo(&self, repo: &Path) -> bool {
        repo.is_dir()
            && self
                .list_bare_commit_refs(repo)
                .is_ok_and(|refs| !refs.is_empty())
    }

    /// Import one pinned commit and its unrecorded ancestors into CAS and the snapshot ledger
    /// without publishing any ref.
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
        let ctx = ImportCtx {
            adapter: self,
            store,
            ledger,
            project,
            source_repo,
            raw_refs: &raw_refs,
        };
        let (_, snapshots_imported) = ctx.import_snapshots(&commit_order)?;
        Ok(snapshots_imported)
    }

    /// Peel a nested annotated tag to its commit (or `None` for tree/blob targets).
    pub fn peel_nested_bare_tag(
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
            return Err(git_status_err("rev-parse nested tag^{}", &out));
        }
        let final_oid = String::from_utf8(out.stdout).map_err(|e| {
            D6StoreError::InvalidInput(format!("rev-parse returned non-UTF-8 OID: {e}"))
        })?;
        let final_oid = final_oid.trim();
        let kind_out = self
            .git_bare(repo)
            .args(["cat-file", "-t", final_oid])
            .output()?;
        if !kind_out.status.success() || !kind_out.stderr.is_empty() {
            return Err(git_status_err("cat-file -t nested tag", &kind_out));
        }
        match String::from_utf8_lossy(&kind_out.stdout).trim() {
            "commit" => Ok(Some(GitOid::parse_hex(final_oid)?)),
            "tree" | "blob" => Ok(None),
            other => Err(D6StoreError::InvalidInput(format!(
                "nested tag {tag_oid} peeled to unsupported object type {other:?}"
            ))),
        }
    }

    /// One `for-each-ref` record: the ref name, its Git object type/OID, and the peeled (`*`)
    /// type/OID for annotated tags.
    pub fn for_each_ref_peeled(
        &self,
        repo: &Path,
        patterns: &[&str],
        count: Option<usize>,
    ) -> Result<Vec<PeeledRef>, D6StoreError> {
        let mut cmd = self.git_bare(repo);
        cmd.arg("for-each-ref");
        if let Some(count) = count {
            cmd.arg(format!("--count={count}"));
        }
        cmd.arg(
            "--format=%(refname)%00%(objecttype)%00%(objectname)%00%(*objecttype)%00%(*objectname)%00",
        );
        cmd.args(patterns);
        let out = cmd.output()?;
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
        let stdout = String::from_utf8(out.stdout).map_err(|_| {
            D6StoreError::InvalidInput("for-each-ref returned non-UTF-8 ref data".to_string())
        })?;
        let mut refs = Vec::new();
        for line in stdout.lines().filter(|line| !line.is_empty()) {
            // Empty peeled fields are legitimate, so keep the trailing NULs and take the first
            // five fields rather than trimming them away.
            let fields: Vec<&str> = line.split('\0').collect();
            if fields.len() < 5 {
                return Err(D6StoreError::InvalidInput(
                    "malformed for-each-ref record".to_string(),
                ));
            }
            refs.push(PeeledRef {
                name: fields[0].to_string(),
                object_type: fields[1].to_string(),
                object_oid: fields[2].to_string(),
                peeled_type: fields[3].to_string(),
                peeled_oid: fields[4].to_string(),
            });
        }
        Ok(refs)
    }

    pub(crate) fn list_bare_commit_refs(
        &self,
        repo: &Path,
    ) -> Result<Vec<SourceRef>, D6StoreError> {
        let mut items = Vec::new();
        for rec in self.for_each_ref_peeled(repo, &["refs/heads", "refs/tags"], None)? {
            let Some(commit_oid) = rec.commit_oid(self, repo, false)? else {
                continue;
            };
            let (ledger_name, kind) = if let Some(branch) = rec.name.strip_prefix("refs/heads/") {
                if branch == "main" {
                    ("main".to_string(), D6RefKind::Main)
                } else {
                    (branch.to_string(), D6RefKind::Branch)
                }
            } else if let Some(tag) = rec.name.strip_prefix("refs/tags/") {
                (format!("tags/{tag}"), D6RefKind::Tag)
            } else {
                continue;
            };
            items.push(SourceRef {
                git_ref: rec.name,
                ledger_name,
                kind,
                commit_oid,
            });
        }
        Ok(items)
    }

    pub(crate) fn topo_rev_list(
        &self,
        repo: &Path,
        tips: &[GitOid],
    ) -> Result<Vec<GitOid>, D6StoreError> {
        let unique_tips: BTreeSet<String> = tips.iter().map(GitOid::to_hex).collect();
        let mut stdin = String::with_capacity(unique_tips.len() * 41);
        for tip in &unique_tips {
            let _ = writeln!(stdin, "{tip}");
        }
        let out = run_with_stdin(
            self.git_bare(repo)
                .args(["rev-list", "--topo-order", "--reverse", "--stdin"]),
            stdin.as_bytes(),
        )?;
        ensure_git_ok("rev-list", &out)?;
        out.stdout
            .split(|&b| b == b'\n')
            .filter_map(|line| {
                let s = String::from_utf8_lossy(line);
                let trimmed = s.trim();
                (!trimmed.is_empty())
                    .then(|| GitOid::parse_hex(trimmed).map_err(D6StoreError::from))
            })
            .collect()
    }

    pub(crate) fn read_git_commit(
        &self,
        repo: &Path,
        commit_oid: GitOid,
    ) -> Result<ParsedGitCommit, D6StoreError> {
        let size_out = self
            .git_bare(repo)
            .args(["cat-file", "-s", &commit_oid.to_hex()])
            .output()?;
        ensure_git_ok("cat-file -s", &size_out)?;
        let size: u64 = String::from_utf8_lossy(&size_out.stdout)
            .trim()
            .parse()
            .map_err(|_| D6StoreError::InvalidInput("invalid cat-file -s size".to_string()))?;
        if size > MAX_GIT_OBJECT_BYTES {
            return Err(D6StoreError::InvalidInput(format!(
                "git commit {commit_oid} exceeds {MAX_GIT_OBJECT_BYTES} bytes"
            )));
        }
        let out = self
            .git_bare(repo)
            .args(["cat-file", "commit", &commit_oid.to_hex()])
            .output()?;
        ensure_git_ok("cat-file commit", &out)?;
        parse_git_commit_bytes(&out.stdout)
    }

    pub(crate) fn import_git_tree_with_opts(
        &self,
        store: &CasMerkleStore,
        repo: &Path,
        tree_oid: GitOid,
        tolerate_missing_large: bool,
        blob_cache: &mut ImportBlobCache,
        tree_cache: &mut ImportTreeCache,
    ) -> Result<(Digest, Vec<LargeTreeEntry>), D6StoreError> {
        let mut batch = GitCatFileBatch::spawn(self, repo)?;
        Self::import_git_tree_batch(
            &mut batch,
            store,
            tree_oid,
            tolerate_missing_large,
            blob_cache,
            tree_cache,
            0,
        )
    }

    fn import_git_tree_batch(
        batch: &mut GitCatFileBatch,
        store: &CasMerkleStore,
        tree_oid: GitOid,
        tolerate_missing_large: bool,
        blob_cache: &mut ImportBlobCache,
        tree_cache: &mut ImportTreeCache,
        depth: usize,
    ) -> Result<(Digest, Vec<LargeTreeEntry>), D6StoreError> {
        if depth > MAX_TREE_DEPTH {
            return Err(D6StoreError::InvalidInput(format!(
                "git tree depth exceeds maximum {MAX_TREE_DEPTH}"
            )));
        }
        if let Some(cached) = tree_cache.get(&tree_oid) {
            return Ok(cached.clone());
        }
        let body = batch.read_body("tree", tree_oid)?;
        let mut entries = Vec::new();
        let mut missing_large = Vec::new();
        for (mode, name, obj_oid) in raw_tree_entries(&body)? {
            match mode {
                "40000" | "040000" => {
                    let (sub_digest, sub_missing) = Self::import_git_tree_batch(
                        batch,
                        store,
                        obj_oid,
                        tolerate_missing_large,
                        blob_cache,
                        tree_cache,
                        depth + 1,
                    )?;
                    for (sub_path, digest, size) in sub_missing {
                        let mut full =
                            Vec::with_capacity(name.len() + 1 + sub_path.as_bytes().len());
                        full.extend_from_slice(&name);
                        full.push(b'/');
                        full.extend_from_slice(sub_path.as_bytes());
                        missing_large.push((TreePath::from_bytes(full), digest, size));
                    }
                    entries.push(TreeEntry::dir(name, &sub_digest));
                }
                "160000" => entries.push(TreeEntry::gitlink(name, obj_oid.as_bytes())?),
                mode @ ("100644" | "100755" | "120000") => {
                    let allow_pointer = mode != "120000";
                    let cache_key = (obj_oid, allow_pointer);
                    let (digest, size, missing_local) =
                        if let Some(hit) = blob_cache.get(&cache_key) {
                            hit.clone()
                        } else {
                            let imported = Self::import_git_blob_batch(
                                batch,
                                store.cas(),
                                obj_oid,
                                allow_pointer,
                                tolerate_missing_large,
                            )?;
                            blob_cache.insert(cache_key, imported.clone());
                            imported
                        };
                    if missing_local {
                        missing_large.push((
                            TreePath::from_bytes(name.clone()),
                            digest.clone(),
                            size,
                        ));
                    }
                    let entry = match mode {
                        "100644" => TreeEntry::file(name, &digest, size),
                        "100755" => TreeEntry::executable(name, &digest, size),
                        _ => TreeEntry::symlink(name, &digest, size),
                    };
                    entries.push(entry);
                }
                other => {
                    return Err(D6StoreError::InvalidInput(format!(
                        "unsupported tree entry mode={other} for {obj_oid}"
                    )));
                }
            }
        }
        let digest = store.put_tree_cached(&Tree::from_entries(entries)?)?;
        tree_cache.insert(tree_oid, (digest.clone(), missing_large.clone()));
        Ok((digest, missing_large))
    }

    fn import_git_blob_batch(
        batch: &mut GitCatFileBatch,
        cas: &Store,
        blob_oid: GitOid,
        allow_pointer_resolution: bool,
        tolerate_missing_large: bool,
    ) -> Result<(Digest, u64, bool), D6StoreError> {
        let hex = blob_oid.to_hex();
        let (kind, git_size) = batch.header(&hex)?;
        if kind != "blob" {
            return Err(D6StoreError::InvalidInput(format!(
                "git object {hex} is {kind}, expected blob"
            )));
        }
        if allow_pointer_resolution && git_size <= 256 {
            let small = batch.read_exact_body(git_size)?;
            batch.finish_body()?;
            if let Some((ptr_digest, ptr_size)) = parse_pointer_bytes(&small)
                && ptr_size > GIT_POINTER_THRESHOLD
            {
                if cas.has_blob(&ptr_digest)
                    && cas.stream_blob(&ptr_digest, &mut io::sink())? == ptr_size
                {
                    cas.touch(NS_BLOB, &ptr_digest)?;
                    return Ok((ptr_digest, ptr_size, false));
                }
                if tolerate_missing_large {
                    return Ok((ptr_digest, ptr_size, true));
                }
            }
            let stored = cas.put_blob(NS_BLOB, &mut small.as_slice())?;
            return Ok((stored.digest, stored.size, false));
        }
        let (digest, size) = batch.put_blob_body(cas, NS_BLOB, git_size)?;
        if size != git_size {
            return Err(D6StoreError::InvalidInput(format!(
                "blob {hex} streamed {size} bytes vs git size {git_size}"
            )));
        }
        Ok((digest, size, false))
    }

    fn classify_against_mirror(
        &self,
        ledger: &dyn RefLedger,
        mirror_dir: &Path,
        targets: &[BorderRefTarget],
    ) -> Result<Option<MirrorClassification>, D6StoreError> {
        let mut rows: HashMap<Digest, LedgerSnapshot> = HashMap::new();
        let mut held: HashSet<Digest> = HashSet::new();
        let mut seen: HashSet<Digest> = HashSet::new();
        let mut frontier: Vec<Digest> = targets
            .iter()
            .filter(|t| seen.insert(t.snapshot.clone()))
            .map(|t| t.snapshot.clone())
            .collect();
        let mut depth = 0_u32;
        let mut prefetched = false;
        while !frontier.is_empty() {
            let level = std::mem::take(&mut frontier);
            let missing: Vec<Digest> = level
                .iter()
                .filter(|id| !rows.contains_key(*id))
                .cloned()
                .collect();
            if !missing.is_empty() {
                let fetched = ledger.snapshots_by_ids(&missing)?;
                for id in &missing {
                    let Some(row) = fetched.get(id) else {
                        return Ok(None);
                    };
                    rows.insert(id.clone(), row.clone());
                }
            }
            let oids: Vec<GitOid> = level.iter().map(|id| rows[id].git_oid).collect();
            let present = self.mirror_has_commits(mirror_dir, &oids)?;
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
            if depth >= 2 && !prefetched && !frontier.is_empty() {
                prefetched = true;
                for (id, row) in ledger.reachable_snapshot_rows(&frontier)? {
                    rows.entry(id).or_insert(row);
                }
            }
            depth += 1;
        }
        Ok(Some((held, rows)))
    }

    fn build_export_plan(
        &self,
        store: &CasMerkleStore,
        ledger: Option<&dyn RefLedger>,
        mirror_dir: &Path,
        targets: &[BorderRefTarget],
    ) -> Result<ExportPlan, D6StoreError> {
        let classified = match ledger {
            Some(ledger) => self.classify_against_mirror(ledger, mirror_dir, targets)?,
            None => None,
        };
        let (held, mut rows, fully_planned) = match classified {
            Some((held, rows)) => (held, rows, true),
            None => (HashSet::new(), HashMap::new(), false),
        };
        let held_oids: HashMap<Digest, GitOid> = held
            .iter()
            .map(|id| (id.clone(), rows[id].git_oid))
            .collect();

        let mut visited = HashMap::<Digest, CommitObject>::new();
        let mut stack: VecDeque<Digest> = targets.iter().map(|t| t.snapshot.clone()).collect();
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
        if !fully_planned && let Some(ledger_ref) = ledger {
            rows = ledger_ref.snapshots_by_ids(&topo)?;
        }

        let mut projected_bodies = HashMap::with_capacity(visited.len());
        let mut expected_trees = HashMap::new();
        let mut expected_commits = HashMap::new();
        let mut tree_leaves = HashMap::new();
        for id in &topo {
            let commit = &visited[id];
            let tree_digest = commit.tree();
            if !tree_leaves.contains_key(tree_digest) {
                tree_leaves.insert(tree_digest.clone(), store.flatten_tree(tree_digest)?);
            }
            let tree_oid = store.project_tree_oid(tree_digest)?;
            let mut p_oids = Vec::with_capacity(commit.parents().len());
            for p in commit.parents() {
                let p_oid = expected_commits
                    .get(p)
                    .or_else(|| held_oids.get(p))
                    .ok_or_else(|| {
                        D6StoreError::InvalidInput(format!("missing planned parent {p}"))
                    })?;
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
            fully_planned,
        })
    }
}

struct ExportRun<'a> {
    adapter: &'a GitBorderAdapter,
    store: &'a CasMerkleStore,
    mirror_dir: &'a Path,
    plan: &'a ExportPlan,
    marks_path: &'a Path,
    stage_prefix: &'a str,
    stage_counter: usize,
    commit_oids: HashMap<Digest, GitOid>,
    exported_blobs: BTreeSet<(Digest, bool)>,
    staging_refs: Vec<String>,
}

impl ExportRun<'_> {
    fn execute(&mut self, existing: &HashMap<Digest, GitOid>) -> Result<(), D6StoreError> {
        let todo: Vec<&Digest> = self
            .plan
            .topo
            .iter()
            .filter(|id| !existing.contains_key(*id))
            .collect();
        let mut idx = 0_usize;
        while idx < todo.len() {
            let start = idx;
            while idx < todo.len()
                && parse_standard_commit_body(&self.plan.projected_bodies[todo[idx]]).is_some()
            {
                idx += 1;
            }
            if idx > start {
                let slice: Vec<Digest> = todo[start..idx].iter().map(|id| (*id).clone()).collect();
                self.run_fast_import_batch(&slice)?;
            }
            if idx < todo.len() {
                let snap_id = todo[idx];
                let commit = &self.plan.commits[snap_id];
                let tree_oid = self.materialize_git_tree(commit.tree())?;
                check_oid("tree", self.plan.expected_trees[snap_id], tree_oid)?;
                let oid = self.adapter.write_verbatim_commit(
                    self.mirror_dir,
                    commit.parents(),
                    &self.plan.projected_bodies[snap_id],
                    tree_oid,
                    &self.commit_oids,
                )?;
                check_oid("commit", self.plan.expected_commits[snap_id], oid)?;
                self.commit_oids.insert((*snap_id).clone(), oid);
                idx += 1;
            }
        }
        Ok(())
    }

    fn invoke_fast_import<T>(
        &mut self,
        action: &str,
        stream_fn: impl FnOnce(&mut Self, &mut ChildStdin) -> Result<T, D6StoreError>,
    ) -> Result<(T, HashMap<usize, GitOid>), D6StoreError> {
        let mut cmd = self.adapter.git_bare(self.mirror_dir);
        cmd.args(["fast-import", "--quiet", "--force", "--done"])
            .arg(format!("--export-marks={}", self.marks_path.display()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn()?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| D6StoreError::InvalidInput("missing fast-import stdin".to_string()))?;
        let res = stream_fn(self, &mut stdin);
        drop(stdin);
        let out = child.wait_with_output()?;
        let value = res?;
        ensure_git_ok(action, &out)?;
        Ok((value, parse_marks_file(self.marks_path)?))
    }

    fn emit_tree_blobs(
        &mut self,
        stdin: &mut impl Write,
        leaves: &BTreeMap<Vec<u8>, TreeEntry>,
        batch_blob_marks: &mut HashMap<(Digest, bool), usize>,
        next_mark: &mut usize,
    ) -> Result<(), D6StoreError> {
        for entry in leaves.values() {
            if entry.kind == TreeEntryKind::Gitlink {
                continue;
            }
            let Some(digest) = entry.digest() else {
                continue;
            };
            let key = (digest, is_pointer_sized(entry));
            if batch_blob_marks.contains_key(&key) {
                continue;
            }
            let mark = *next_mark;
            *next_mark += 1;
            write_blob_command(stdin, self.store, mark, &key.0, entry.size, key.1)?;
            batch_blob_marks.insert(key.clone(), mark);
            self.exported_blobs.insert(key);
        }
        Ok(())
    }

    fn run_fast_import_batch(&mut self, slice: &[Digest]) -> Result<(), D6StoreError> {
        let (commit_list, marks) = self.invoke_fast_import("fast-import", |run, stdin| {
            let mut batch_blob_marks = HashMap::new();
            let mut next_mark = 1_usize;
            for snap_id in slice {
                let leaves = &run.plan.tree_leaves[run.plan.commits[snap_id].tree()];
                run.emit_tree_blobs(stdin, leaves, &mut batch_blob_marks, &mut next_mark)?;
            }
            let mut batch_commit_marks = HashMap::new();
            let mut list = Vec::with_capacity(slice.len());
            for snap_id in slice {
                let commit = &run.plan.commits[snap_id];
                let parsed = parse_standard_commit_body(&run.plan.projected_bodies[snap_id])
                    .ok_or_else(|| {
                        D6StoreError::InvalidInput(
                            "non-standard commit in fast-import batch".to_string(),
                        )
                    })?;
                run.stage_counter += 1;
                let stage_ref = format!("{}/{}", run.stage_prefix, run.stage_counter);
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
                        &run.commit_oids,
                    )?;
                    for merge_parent in rest_parents {
                        write_parent_ref(
                            stdin,
                            "merge",
                            merge_parent,
                            &batch_commit_marks,
                            &run.commit_oids,
                        )?;
                    }
                }
                let same_tree = commit
                    .parents()
                    .first()
                    .and_then(|p| run.plan.commits.get(p))
                    .is_some_and(|p_commit| p_commit.tree() == commit.tree());
                if !same_tree {
                    write_tree_leaves(
                        stdin,
                        &run.plan.tree_leaves[commit.tree()],
                        &batch_blob_marks,
                    )?;
                }
                stdin.write_all(b"\n")?;
                batch_commit_marks.insert(snap_id.clone(), mark);
                run.staging_refs.push(stage_ref);
                list.push((snap_id.clone(), mark));
            }
            writeln!(stdin, "done")?;
            stdin.flush()?;
            Ok(list)
        })?;

        let mut resolved = Vec::with_capacity(commit_list.len());
        for (snap_id, mark) in commit_list {
            let actual_oid = marks
                .get(&mark)
                .copied()
                .ok_or_else(|| D6StoreError::GitBorder {
                    command: "fast-import marks".to_string(),
                    detail: format!("missing exported mark :{mark}"),
                })?;
            check_oid("commit", self.plan.expected_commits[&snap_id], actual_oid)?;
            resolved.push((snap_id, actual_oid));
        }
        // One `cat-file --batch-check` process resolves every staged `^{tree}` instead of a fork
        // per commit.
        let specs: Vec<String> = resolved
            .iter()
            .map(|(_, oid)| format!("{oid}^{{tree}}"))
            .collect();
        let trees = self.adapter.batch_resolve(self.mirror_dir, &specs)?;
        for ((snap_id, actual_oid), actual_tree) in resolved.into_iter().zip(trees) {
            check_oid("tree", self.plan.expected_trees[&snap_id], actual_tree)?;
            self.commit_oids.insert(snap_id, actual_oid);
        }
        Ok(())
    }

    fn materialize_git_tree(&mut self, tree_digest: &Digest) -> Result<GitOid, D6StoreError> {
        self.stage_counter += 1;
        let stage_ref = format!("{}/tree-{}", self.stage_prefix, self.stage_counter);
        let (commit_mark, marks) =
            self.invoke_fast_import("fast-import (tree staging)", |run, stdin| {
                let mut batch_blob_marks = HashMap::new();
                let mut next_mark = 1_usize;
                let leaves = &run.plan.tree_leaves[tree_digest];
                run.emit_tree_blobs(stdin, leaves, &mut batch_blob_marks, &mut next_mark)?;
                writeln!(stdin, "commit {stage_ref}")?;
                writeln!(stdin, "mark :{next_mark}")?;
                writeln!(stdin, "committer d6 <d6@localhost> 0 +0000")?;
                writeln!(stdin, "data 0\n")?;
                write_tree_leaves(stdin, leaves, &batch_blob_marks)?;
                writeln!(stdin, "done")?;
                stdin.flush()?;
                Ok(next_mark)
            })?;
        self.staging_refs.push(stage_ref);
        let stage_commit_oid =
            marks
                .get(&commit_mark)
                .copied()
                .ok_or_else(|| D6StoreError::GitBorder {
                    command: "fast-import tree staging".to_string(),
                    detail: format!("missing mark :{commit_mark}"),
                })?;
        self.adapter.rev_parse_oid(
            self.mirror_dir,
            &format!("{stage_commit_oid}^{{tree}}"),
            "tree",
        )
    }
}

struct ImportCtx<'a> {
    adapter: &'a GitBorderAdapter,
    store: &'a CasMerkleStore,
    ledger: &'a dyn RefLedger,
    project: &'a str,
    source_repo: &'a Path,
    raw_refs: &'a [SourceRef],
}

impl ImportCtx<'_> {
    fn import_snapshots(
        &self,
        commit_order: &[GitOid],
    ) -> Result<(ImportedCommitMap, usize), D6StoreError> {
        let mut recorded = self.ledger.recorded_snapshots(commit_order)?;
        let mut reused: HashSet<GitOid> = HashSet::new();
        let mut caches = ImportCaches::default();
        let mut commit_map: ImportedCommitMap = HashMap::new();
        let mut batch = GitCatFileBatch::spawn(self.adapter, self.source_repo)?;

        for attempt in 1..=MAX_IMPORT_ATTEMPTS {
            reused.clear();
            commit_map.clear();
            for &commit_oid in commit_order {
                let row = recorded.get(&commit_oid);
                if let Some(row) = row
                    && self.reuse_recorded(row, &mut caches, &mut batch)?
                {
                    commit_map.insert(commit_oid, recorded_entry(row));
                    reused.insert(commit_oid);
                    continue;
                }
                let built =
                    self.build_commit_snapshot(commit_oid, &commit_map, &mut caches, &mut batch)?;
                if let Some(row) = row
                    && row.id != built.0
                {
                    if !self.reuse_recorded(row, &mut caches, &mut batch)? {
                        return Err(self.missing_snapshot_err(&row.git_oid, &row.id, &row.id));
                    }
                    commit_map.insert(commit_oid, recorded_entry(row));
                    reused.insert(commit_oid);
                    continue;
                }
                commit_map.insert(commit_oid, built);
            }
            self.store.cas().sync_store()?;
            match self.record_imported_snapshots(commit_order, &reused, &mut commit_map) {
                Ok(()) => break,
                Err(error @ D6StoreError::Ledger(_)) if attempt < MAX_IMPORT_ATTEMPTS => {
                    let fresh = self.ledger.recorded_snapshots(commit_order)?;
                    if fresh == recorded {
                        return Err(error);
                    }
                    recorded = fresh;
                }
                Err(error) => return Err(error),
            }
        }
        Ok((commit_map, commit_order.len() - reused.len()))
    }

    fn build_commit_snapshot(
        &self,
        commit_oid: GitOid,
        commit_map: &ImportedCommitMap,
        caches: &mut ImportCaches,
        batch: &mut GitCatFileBatch,
    ) -> Result<(Digest, Digest, Vec<Digest>, i64), D6StoreError> {
        let parsed = batch.read_commit(commit_oid)?;
        let (tree_digest, _) = GitBorderAdapter::import_git_tree_batch(
            batch,
            self.store,
            parsed.tree_oid,
            false,
            &mut caches.blobs,
            &mut caches.trees,
            0,
        )?;
        check_oid(
            "tree",
            parsed.tree_oid,
            self.store.project_tree_oid(&tree_digest)?,
        )?;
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
        let snap_id = self.store.cas().put_merkle_snapshot(&snapshot)?;
        check_oid(
            "commit",
            commit_oid,
            self.store
                .project_snapshot_oid(&snapshot, &parsed.parent_oids)?,
        )?;
        Ok((snap_id, tree_digest, parent_digests, parsed.committer_ms))
    }

    fn record_imported_snapshots(
        &self,
        commit_order: &[GitOid],
        reused: &HashSet<GitOid>,
        commit_map: &mut ImportedCommitMap,
    ) -> Result<(), D6StoreError> {
        let rows: Vec<SnapshotRecord> = commit_order
            .iter()
            .filter(|oid| !reused.contains(oid))
            .map(|oid| {
                let (snap_id, tree, parents, created_at_ms) = &commit_map[oid];
                SnapshotRecord {
                    id: snap_id.clone(),
                    git_oid: *oid,
                    tree: tree.clone(),
                    parents: parents.clone(),
                    project: self.project.to_string(),
                    created_at_ms: *created_at_ms,
                }
            })
            .collect();
        if rows.is_empty() {
            return Ok(());
        }
        let ids = self.ledger.record_snapshots(&rows)?;
        if ids.len() != rows.len() {
            return Err(D6StoreError::Ledger(format!(
                "ledger returned {} ids for {} recorded snapshots",
                ids.len(),
                rows.len()
            )));
        }
        for (row, canonical_id) in rows.iter().zip(ids) {
            if let Some(entry) = commit_map.get_mut(&row.git_oid)
                && entry.0 != canonical_id
            {
                if !self.store.cas().has(&canonical_id) {
                    return Err(self.missing_snapshot_err(
                        &row.git_oid,
                        &canonical_id,
                        &canonical_id,
                    ));
                }
                entry.0 = canonical_id;
            }
        }
        Ok(())
    }

    fn reuse_recorded(
        &self,
        recorded: &LedgerSnapshot,
        caches: &mut ImportCaches,
        batch: &mut GitCatFileBatch,
    ) -> Result<bool, D6StoreError> {
        let Some(missing) =
            self.store
                .missing_object(&recorded.id, &recorded.tree, &mut caches.complete)?
        else {
            return Ok(true);
        };
        if missing == recorded.id {
            return Ok(false);
        }
        let parsed = batch.read_commit(recorded.git_oid)?;
        GitBorderAdapter::import_git_tree_batch(
            batch,
            self.store,
            parsed.tree_oid,
            false,
            &mut caches.blobs,
            &mut caches.trees,
            0,
        )?;
        match self
            .store
            .missing_object(&recorded.id, &recorded.tree, &mut caches.complete)?
        {
            None => Ok(true),
            Some(still) => Err(self.missing_snapshot_err(&recorded.git_oid, &recorded.id, &still)),
        }
    }

    fn missing_snapshot_err(
        &self,
        commit_oid: &GitOid,
        snapshot: &Digest,
        missing: &Digest,
    ) -> D6StoreError {
        D6StoreError::MissingSnapshotObject {
            project: self.project.to_string(),
            reference: self.reaching_ref(commit_oid),
            git_oid: commit_oid.to_hex(),
            snapshot: snapshot.to_string(),
            missing: missing.to_string(),
        }
    }

    fn reaching_ref(&self, oid: &GitOid) -> String {
        if let Some(raw) = self.raw_refs.iter().find(|r| r.commit_oid == *oid) {
            return raw.git_ref.clone();
        }
        self.adapter
            .git_bare(self.source_repo)
            .args(["for-each-ref", "--count=1", "--format=%(refname)"])
            .arg(format!("--contains={}", oid.to_hex()))
            .args(["refs/heads", "refs/tags"])
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
            .filter(|name| !name.is_empty())
            .or_else(|| self.raw_refs.first().map(|r| r.git_ref.clone()))
            .unwrap_or_else(|| format!("a ref of {}", self.source_repo.display()))
    }

    fn publish_imported_refs(
        &self,
        reason: &str,
        commit_map: &ImportedCommitMap,
    ) -> Result<Vec<ImportedRef>, D6StoreError> {
        let existing_refs: HashMap<String, LedgerRef> = self
            .ledger
            .list_refs(Some(self.project))?
            .into_iter()
            .map(|r| (r.name.clone(), r))
            .collect();
        let mut imported_refs = Vec::with_capacity(self.raw_refs.len());
        for raw in self.raw_refs {
            let (snap_id, _, _, at_ms) = &commit_map[&raw.commit_oid];
            // Verify the source ref once, before any ref lands; reuse the OID below.
            let git_oid = self.adapter.verify_source_ref_oid(self.source_repo, raw)?;
            let expected = existing_refs
                .get(&raw.ledger_name)
                .map(|r| r.snapshot.clone());
            let seq = if expected.is_some() {
                0
            } else {
                let _journal_lock = self.store.lock_refs_journal()?;
                let seq = if raw.kind == D6RefKind::Main {
                    self.ledger.land_main_ref(
                        self.project,
                        &raw.ledger_name,
                        None,
                        snap_id,
                        None,
                        reason,
                    )?
                } else {
                    self.ledger.cas_ref(
                        self.project,
                        &raw.ledger_name,
                        raw.kind,
                        None,
                        snap_id,
                        reason,
                    )?
                };
                self.store.cas().append_ref_journal(&JournalEntry {
                    seq,
                    project: self.project.to_string(),
                    name: raw.ledger_name.clone(),
                    kind: raw.kind.as_str().to_string(),
                    old_snapshot: None,
                    new_snapshot: snap_id.clone(),
                    git_oid: raw.commit_oid,
                    at_ms: *at_ms,
                })?;
                seq
            };
            imported_refs.push(ImportedRef {
                git_ref: raw.git_ref.clone(),
                ledger_name: raw.ledger_name.clone(),
                kind: raw.kind,
                snapshot: snap_id.clone(),
                git_oid,
                ref_seq: seq,
            });
        }
        Ok(imported_refs)
    }
}

struct ExportPlan {
    topo: Vec<Digest>,
    commits: HashMap<Digest, CommitObject>,
    projected_bodies: HashMap<Digest, Vec<u8>>,
    expected_trees: HashMap<Digest, GitOid>,
    expected_commits: HashMap<Digest, GitOid>,
    tree_leaves: HashMap<Digest, BTreeMap<Vec<u8>, TreeEntry>>,
    held: HashMap<Digest, GitOid>,
    fully_planned: bool,
}

fn check_oid(what: &'static str, expected: GitOid, actual: GitOid) -> Result<(), D6StoreError> {
    if actual != expected {
        return Err(D6StoreError::OidMismatch {
            what,
            expected: expected.to_hex(),
            actual: actual.to_hex(),
        });
    }
    Ok(())
}

pub(crate) fn ledger_ref_to_git_ref(kind: D6RefKind, name: &str) -> String {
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
            } else {
                format!("refs/tags/{}", name.strip_prefix("tags/").unwrap_or(name))
            }
        }
        D6RefKind::Wip => format!("refs/wip/{name}"),
    }
}

fn dfs_topo<'a>(
    id: &'a Digest,
    commits: &'a HashMap<Digest, CommitObject>,
    terminal: &HashSet<Digest>,
    state: &mut HashMap<Digest, u8>,
    out: &mut Vec<Digest>,
) -> Result<(), D6StoreError> {
    enum Step<'a> {
        Enter(&'a Digest),
        Exit(&'a Digest),
    }
    let mut stack = vec![Step::Enter(id)];
    while let Some(step) = stack.pop() {
        match step {
            Step::Enter(cur) => {
                if terminal.contains(cur) {
                    continue;
                }
                match state.get(cur).copied() {
                    Some(2) => continue,
                    Some(1) => {
                        return Err(D6StoreError::InvalidInput(format!(
                            "cycle detected in snapshot ancestry at {cur}"
                        )));
                    }
                    _ => {}
                }
                state.insert(cur.clone(), 1);
                let commit = commits
                    .get(cur)
                    .ok_or_else(|| D6StoreError::InvalidInput(format!("missing snapshot {cur}")))?;
                stack.push(Step::Exit(cur));
                for parent in commit.parents().iter().rev() {
                    stack.push(Step::Enter(parent));
                }
            }
            Step::Exit(cur) => {
                state.insert(cur.clone(), 2);
                out.push(cur.clone());
            }
        }
    }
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
    let mut lines = std::str::from_utf8(&body[..sep]).ok()?.split('\n');
    let author = lines.next()?.strip_prefix("author ")?;
    let committer = lines.next()?.strip_prefix("committer ")?;
    if !is_fast_import_ident(author) || !is_fast_import_ident(committer) {
        return None;
    }
    let encoding = match lines.next() {
        Some(line) => Some(line.strip_prefix("encoding ")?),
        None => None,
    };
    if lines.next().is_some()
        || encoding.is_some_and(|e| {
            e.is_empty() || e.contains(['\r', '\n']) || e.starts_with(' ') || e.ends_with(' ')
        })
    {
        return None;
    }
    Some(StandardCommit {
        author,
        committer,
        encoding,
        message: &body[sep + 2..],
    })
}

fn is_fast_import_ident(ident: &str) -> bool {
    if ident.contains(['\r', '\n']) || ident.starts_with(' ') || ident.ends_with(' ') {
        return false;
    }
    let (Some(lt), Some(gt)) = (ident.find('<'), ident.rfind('>')) else {
        return false;
    };
    if lt >= gt || ident[lt + 1..gt].contains(['<', '>']) {
        return false;
    }
    let Some((secs, tz)) = ident
        .get(gt + 1..)
        .and_then(|s| s.strip_prefix(' '))
        .and_then(|s| s.split_once(' '))
    else {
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
    writeln!(stdin, "blob\nmark :{mark}")?;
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
                let arr: [u8; 20] = raw_oid.try_into().map_err(|_| {
                    D6StoreError::InvalidInput(
                        "git border requires 20-byte SHA-1 gitlink OID".to_string(),
                    )
                })?;
                writeln!(stdin, "M 160000 {} {quoted_path}", GitOid::from_bytes(arr))?;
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

struct TempMarksGuard {
    dir: PathBuf,
}

impl Drop for TempMarksGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn temp_marks() -> Result<(PathBuf, TempMarksGuard), D6StoreError> {
    let base = std::env::temp_dir();
    for _ in 0..16 {
        let n = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("spawn-d6-marks-{}-{n}", std::process::id()));
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {
                let file = dir.join("marks");
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                    .open(&file)?;
                return Ok((file, TempMarksGuard { dir }));
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
    }
    Err(D6StoreError::InvalidInput(
        "could not create a private fast-import marks directory".to_string(),
    ))
}

fn parse_marks_file(path: &Path) -> Result<HashMap<usize, GitOid>, D6StoreError> {
    let text = fs::read_to_string(path)?;
    let mut out = HashMap::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Some((mark_str, oid_str)) = line.split_once(' ') else {
            return Err(D6StoreError::InvalidInput(format!(
                "malformed fast-import mark line: {line:?}"
            )));
        };
        let mark_num: usize = mark_str
            .strip_prefix(':')
            .ok_or_else(|| D6StoreError::InvalidInput(format!("bad mark token {mark_str:?}")))?
            .parse()
            .map_err(|_| D6StoreError::InvalidInput(format!("bad mark int {mark_str:?}")))?;
        out.insert(mark_num, GitOid::parse_hex(oid_str)?);
    }
    Ok(out)
}

fn default_head_ref(refs: &BTreeMap<String, GitOid>) -> Option<&str> {
    if refs.contains_key("refs/heads/main") {
        Some("refs/heads/main")
    } else {
        refs.keys()
            .find(|name| name.starts_with("refs/heads/"))
            .map(String::as_str)
    }
}

fn validate_git_ref(git_ref: &str) -> Result<(), D6StoreError> {
    if !git_ref.starts_with("refs/")
        || git_ref.contains(['\n', '\r', '\0', ' '])
        || git_ref.contains("..")
    {
        return Err(D6StoreError::InvalidInput(format!(
            "invalid git border ref {git_ref:?}"
        )));
    }
    Ok(())
}

fn parse_pointer_bytes(bytes: &[u8]) -> Option<(Digest, u64)> {
    let mut lines = std::str::from_utf8(bytes)
        .ok()?
        .strip_prefix("spawn-pointer-v1\n")?
        .split('\n');
    let digest = Digest::parse(lines.next()?).ok()?;
    let size: u64 = lines.next()?.strip_prefix("size ")?.parse().ok()?;
    if !lines.next()?.is_empty()
        || lines.next().is_some()
        || git_pointer_bytes(&digest, size) != bytes
    {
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
    *pos += end + usize::from(*pos + end < bytes.len());
    Some(&rest[..end])
}

fn extract_committer_ms(commit_body: &[u8]) -> i64 {
    let text = String::from_utf8_lossy(commit_body);
    for line in text.split("\n\n").next().unwrap_or("").lines() {
        if let Some(secs) = line
            .strip_prefix("committer ")
            .and_then(|r| r.rfind('>').map(|gt| &r[gt + 1..]))
            .and_then(|r| r.split_ascii_whitespace().next())
            .and_then(|s| s.parse::<i64>().ok())
        {
            return secs.saturating_mul(1000);
        }
    }
    0
}

pub(crate) fn run_with_stdin(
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
    if out.status.success() {
        written?;
    }
    Ok(out)
}

pub(crate) fn ensure_git_ok(action: &str, out: &std::process::Output) -> Result<(), D6StoreError> {
    if out.status.success() {
        Ok(())
    } else {
        Err(D6StoreError::GitBorder {
            command: action.to_string(),
            detail: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        })
    }
}

pub(crate) fn git_status_err(action: &str, out: &std::process::Output) -> D6StoreError {
    D6StoreError::GitBorder {
        command: action.to_string(),
        detail: format!(
            "status {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

pub(crate) struct SourceRef {
    pub(crate) git_ref: String,
    pub(crate) ledger_name: String,
    pub(crate) kind: D6RefKind,
    pub(crate) commit_oid: GitOid,
}

pub(crate) struct ParsedGitCommit {
    pub(crate) tree_oid: GitOid,
    pub(crate) parent_oids: Vec<GitOid>,
    pub(crate) commit_body: Vec<u8>,
    pub(crate) committer_ms: i64,
}

fn parse_git_commit_bytes(raw: &[u8]) -> Result<ParsedGitCommit, D6StoreError> {
    let mut pos = 0_usize;
    let tree_line = next_line(raw, &mut pos)
        .ok_or_else(|| D6StoreError::InvalidInput("missing tree line in git commit".to_string()))?;
    let tree_hex = std::str::from_utf8(tree_line.strip_prefix(b"tree ").ok_or_else(|| {
        D6StoreError::InvalidInput("expected tree header in git commit".to_string())
    })?)
    .map_err(|_| D6StoreError::InvalidInput("non-utf8 tree header".to_string()))?;
    let tree_oid = GitOid::parse_hex(tree_hex)?;
    let mut parent_oids = Vec::new();
    loop {
        let line_start = pos;
        let Some(line) = next_line(raw, &mut pos) else {
            break;
        };
        if let Some(p_bytes) = line.strip_prefix(b"parent ") {
            let p_hex = std::str::from_utf8(p_bytes)
                .map_err(|_| D6StoreError::InvalidInput("non-utf8 parent header".to_string()))?;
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

type RawTreeEntry<'a> = (&'a str, Vec<u8>, GitOid);

/// Parse raw `spawn-tree-v1`-source Git tree bytes into `(mode, name, oid)` triples.
fn raw_tree_entries(body: &[u8]) -> Result<Vec<RawTreeEntry<'_>>, D6StoreError> {
    let mut out = Vec::new();
    let mut rest = body;
    while !rest.is_empty() {
        let space = rest.iter().position(|&b| b == b' ').ok_or_else(|| {
            D6StoreError::InvalidInput("tree entry missing mode separator".to_string())
        })?;
        let mode = std::str::from_utf8(&rest[..space])
            .map_err(|_| D6StoreError::InvalidInput("non-utf8 tree mode".to_string()))?;
        let after = &rest[space + 1..];
        let nul = after.iter().position(|&b| b == 0).ok_or_else(|| {
            D6StoreError::InvalidInput("tree entry missing name terminator".to_string())
        })?;
        let oid_bytes: [u8; 20] = after
            .get(nul + 1..nul + 21)
            .ok_or_else(|| D6StoreError::InvalidInput("tree entry truncated oid".to_string()))?
            .try_into()
            .expect("slice length checked above");
        out.push((mode, after[..nul].to_vec(), GitOid::from_bytes(oid_bytes)));
        rest = &after[nul + 21..];
    }
    Ok(out)
}

/// Long-lived `git cat-file --batch` process: one fork serves an entire history import.
struct GitCatFileBatch {
    child: std::process::Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl GitCatFileBatch {
    fn spawn(adapter: &GitBorderAdapter, repo: &Path) -> Result<Self, D6StoreError> {
        let mut cmd = adapter.git_bare(repo);
        cmd.args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| D6StoreError::InvalidInput("missing cat-file stdin".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| D6StoreError::InvalidInput("missing cat-file stdout".to_string()))?;
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }

    /// Request `oid`, returning the `(type, size)` from the response header.
    fn header(&mut self, oid: &str) -> Result<(String, u64), D6StoreError> {
        writeln!(self.stdin, "{oid}")?;
        self.stdin.flush()?;
        let mut line = Vec::new();
        self.stdout.read_until(b'\n', &mut line)?;
        let text = std::str::from_utf8(line.strip_suffix(b"\n").unwrap_or(&line))
            .map_err(|_| D6StoreError::InvalidInput("non-utf8 cat-file header".to_string()))?;
        let mut parts = text.split(' ');
        let (Some(_oid), Some(kind), Some(size)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(D6StoreError::InvalidInput(format!(
                "malformed cat-file header: {text:?}"
            )));
        };
        if kind == "missing" {
            return Err(D6StoreError::InvalidInput(format!(
                "git object {oid} is missing"
            )));
        }
        let size = size
            .parse::<u64>()
            .map_err(|_| D6StoreError::InvalidInput(format!("invalid cat-file size: {text:?}")))?;
        Ok((kind.to_string(), size))
    }

    fn read_exact_body(&mut self, size: u64) -> Result<Vec<u8>, D6StoreError> {
        if size > MAX_GIT_OBJECT_BYTES {
            return Err(D6StoreError::InvalidInput(format!(
                "cat-file body too large: {size} > {MAX_GIT_OBJECT_BYTES}"
            )));
        }
        let len = usize::try_from(size)
            .map_err(|_| D6StoreError::InvalidInput("cat-file body too large".to_string()))?;
        let mut body = vec![0_u8; len];
        self.stdout.read_exact(&mut body)?;
        Ok(body)
    }

    fn read_body(&mut self, expected: &str, oid: GitOid) -> Result<Vec<u8>, D6StoreError> {
        let (kind, size) = self.header(&oid.to_hex())?;
        if kind != expected {
            return Err(D6StoreError::InvalidInput(format!(
                "git object {oid} is {kind}, expected {expected}"
            )));
        }
        let body = self.read_exact_body(size)?;
        self.finish_body()?;
        Ok(body)
    }

    fn read_commit(&mut self, oid: GitOid) -> Result<ParsedGitCommit, D6StoreError> {
        let body = self.read_body("commit", oid)?;
        parse_git_commit_bytes(&body)
    }

    fn put_blob_body(
        &mut self,
        cas: &Store,
        ns: &str,
        size: u64,
    ) -> Result<(Digest, u64), D6StoreError> {
        let stored = {
            let mut take = (&mut self.stdout).take(size);
            let stored = cas.put_blob(ns, &mut take)?;
            io::copy(&mut take, &mut io::sink())?;
            stored
        };
        self.finish_body()?;
        Ok((stored.digest, stored.size))
    }

    fn finish_body(&mut self) -> Result<(), D6StoreError> {
        let mut newline = [0_u8; 1];
        self.stdout.read_exact(&mut newline)?;
        if newline[0] != b'\n' {
            return Err(D6StoreError::InvalidInput(
                "cat-file body not newline-terminated".to_string(),
            ));
        }
        Ok(())
    }
}

impl Drop for GitCatFileBatch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spawn_cas::empty_tree_digest;

    fn digest_for(n: u64) -> Digest {
        let mut bytes = [0u8; 32];
        bytes[..8].copy_from_slice(&n.to_be_bytes());
        Digest::from_raw_sha256(bytes)
    }

    fn snap_commit(tree: &Digest, parents: Vec<Digest>) -> CommitObject {
        CommitObject::V1(Snapshot {
            tree: tree.clone(),
            parents,
            commit_body: Vec::new(),
        })
    }

    #[test]
    fn dfs_topo_handles_deep_chain_on_2mib_stack_and_detects_cycles() {
        let handle = std::thread::Builder::new()
            .name("test-dfs-topo-2mib".to_string())
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                const DEPTH: usize = 5_000;
                let tree = empty_tree_digest();
                let mut commits = HashMap::with_capacity(DEPTH);
                let mut expected: Vec<Digest> = Vec::with_capacity(DEPTH);
                for i in 0..DEPTH {
                    let id = digest_for(i as u64);
                    let parents = if i == 0 {
                        Vec::new()
                    } else {
                        vec![expected[i - 1].clone()]
                    };
                    commits.insert(id.clone(), snap_commit(&tree, parents));
                    expected.push(id);
                }

                let tip = expected.last().expect("non-empty chain");
                let terminal = HashSet::new();
                let mut state = HashMap::new();
                let mut out = Vec::with_capacity(DEPTH);
                dfs_topo(tip, &commits, &terminal, &mut state, &mut out)
                    .expect("iterative dfs_topo succeeds on 5,000-commit chain");
                assert_eq!(out.len(), DEPTH);
                assert_eq!(out, expected);

                // Verify cycle detection still returns InvalidInput.
                let a = digest_for(100_001);
                let b = digest_for(100_002);
                let mut cyclic = HashMap::new();
                cyclic.insert(a.clone(), snap_commit(&tree, vec![b.clone()]));
                cyclic.insert(b.clone(), snap_commit(&tree, vec![a.clone()]));
                let mut cyc_state = HashMap::new();
                let mut cyc_out = Vec::new();
                let err = dfs_topo(&a, &cyclic, &terminal, &mut cyc_state, &mut cyc_out)
                    .expect_err("cycle must error");
                assert!(
                    matches!(err, D6StoreError::InvalidInput(ref msg) if msg.contains("cycle detected in snapshot ancestry")),
                    "unexpected cycle error: {err:?}"
                );
            })
            .expect("spawn 2 MiB test thread");
        handle.join().expect("2 MiB stack thread panicked");
    }

    #[test]
    fn fast_import_marks_live_in_private_temp_dir() {
        use std::os::unix::fs::MetadataExt as _;
        let (file, guard) = temp_marks().unwrap();
        let dir = file.parent().unwrap().to_path_buf();
        assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
        assert!(file.is_file());
        assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o600);
        drop(guard);
        assert!(!dir.exists());
    }
}

#[cfg(test)]
#[path = "git_border_tests.rs"]
mod git_border_tests;
