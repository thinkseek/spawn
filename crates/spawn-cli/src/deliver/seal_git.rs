//! The git side of sealing (Phase 2A): a commit's tree, read from the
//! controller's bare mirror of a source, as the [`CommitView`] a remote
//! agent's handoff is sealed against and the [`Sources`] the pre-gate
//! checks read; and what a remote agent's return reports
//! ([`remote_report`]).
//!
//! A node returns its agent's work as a bundle fetched into the mirror; a
//! contracted task's agent commits its draft as `.spawn/handoff.json` in
//! that work. The draft is read from the returned commit, sealed against it
//! exactly as a local draft is against the turn's checkpoint
//! ([`super::seal`]: every artifact and cited file read from the commit's
//! tree, a blob's sha256 computed from the bytes git hands out), and
//! checked against the contract's path-only invariants
//! ([`super::invariants`]). Its `touched` paths are the tree diff from
//! where the returned head meets the source's main to the head, without
//! Spawn's own `.spawn/` files.
//!
//! Every git run goes through [`crate::sources::controller_git`], reads
//! only, and runs under a hold of the mirror ([`remote_report`]).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Instant;

use spawn_core::coord::{Evidence, FileLockLease, HandoffPacket, RepoPath, Sha256};
use spawn_core::id::CommitId;
use spawn_postgres::PostgresStore;

use super::context_files::context_store;
use super::context_pack::{Record, feature_slice};
use super::invariants::{self, REGISTRY, Sources, Violation};
use super::seal::{CommitView, Entry, SealRefusal, Sealing, parse_draft, seal};
use super::stub::HANDOFF;
use crate::coord_cli::cas::ContextCas;

/// Where Spawn's own files are in a workspace: never a task's work.
const SPAWN_DIR: &str = ".spawn/";

/// `git --literal-pathspecs --git-dir <mirror> <arguments>`, as the
/// controller runs git: its stdout, whole; a git that could not run or
/// ended without success is an error.
fn git_bytes(mirror: &Path, arguments: &[&str]) -> Result<Vec<u8>, String> {
    let output = crate::sources::controller_git()
        .arg("--literal-pathspecs")
        .arg("--git-dir")
        .arg(mirror)
        .args(arguments)
        .output()
        .map_err(|error| format!("run git: {error}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(format!(
            "git {} in {}: {}",
            arguments.first().copied().unwrap_or_default(),
            mirror.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// The tree of one commit in a bare mirror.
pub(crate) struct GitTree<'a> {
    mirror: &'a Path,
    commit: String,
    /// The context store a protected list is read from.
    cas: Option<&'a ContextCas>,
    /// Every blob read, by the sha256 of its bytes: what
    /// [`CommitView::blob_verifies`] vouches for.
    blobs: RefCell<BTreeMap<Sha256, Vec<u8>>>,
}

impl<'a> GitTree<'a> {
    /// The tree of `commit` in `mirror`, protected lists read from `cas`.
    pub(crate) fn new(mirror: &'a Path, commit: &str, cas: Option<&'a ContextCas>) -> Self {
        Self {
            mirror,
            commit: commit.to_string(),
            cas,
            blobs: RefCell::new(BTreeMap::new()),
        }
    }

    /// The mode and object id the tree holds exactly at `path`; none when
    /// it holds nothing there.
    fn listed(&self, path: &str) -> Result<Option<(String, String)>, String> {
        let listed = git_bytes(self.mirror, &["ls-tree", "-z", &self.commit, "--", path])?;
        for line in listed
            .split(|byte| *byte == 0)
            .filter(|line| !line.is_empty())
        {
            let line = std::str::from_utf8(line)
                .map_err(|_| format!("`{path}` is listed in {} as no UTF-8", self.commit))?;
            // `<mode> <type> <oid>\t<name>`
            let Some((meta, name)) = line.split_once('\t') else {
                return Err(format!("git ls-tree said {line:?}"));
            };
            if name != path {
                continue;
            }
            let mut fields = meta.split(' ');
            let (Some(mode), Some(_), Some(oid)) = (fields.next(), fields.next(), fields.next())
            else {
                return Err(format!("git ls-tree said {line:?}"));
            };
            return Ok(Some((mode.to_string(), oid.to_string())));
        }
        Ok(None)
    }

    /// The sha256 of the blob `oid`'s bytes, which are kept.
    fn blob_of(&self, oid: &str) -> Result<Sha256, String> {
        let bytes = git_bytes(self.mirror, &["cat-file", "blob", oid])?;
        let digest = Sha256::of(&bytes);
        self.blobs.borrow_mut().insert(digest, bytes);
        Ok(digest)
    }

    /// The bytes of the blob `digest`, read through this tree.
    fn bytes_of(&self, digest: &Sha256) -> Result<Vec<u8>, String> {
        self.blobs
            .borrow()
            .get(digest)
            .cloned()
            .ok_or_else(|| format!("{digest} was not read from {}", self.commit))
    }

    /// The bytes of the file at `path`; none when the tree holds nothing
    /// there, an error when it holds no file.
    pub(crate) fn read_file(&self, path: &RepoPath) -> Result<Option<Vec<u8>>, String> {
        match self.entry(path)? {
            Some(Entry::Blob(digest)) => self.bytes_of(&digest).map(Some),
            Some(other) => Err(format!("`{path}` is {}", other.kind())),
            None => Ok(None),
        }
    }
}

impl CommitView for GitTree<'_> {
    fn entry(&self, path: &RepoPath) -> Result<Option<Entry>, String> {
        let mut names = path.as_str().split('/').peekable();
        let mut prefix = String::new();
        while let Some(name) = names.next() {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(name);
            let last = names.peek().is_none();
            let Some((mode, oid)) = self.listed(&prefix)? else {
                return Ok(None);
            };
            match (mode.as_str(), last) {
                ("100644" | "100755", true) => {
                    return self.blob_of(&oid).map(|blob| Some(Entry::Blob(blob)));
                }
                ("040000", true) => return Ok(Some(Entry::Directory)),
                ("120000", true) => return Ok(Some(Entry::Symlink)),
                ("160000", true) => return Ok(Some(Entry::Gitlink)),
                ("040000", false) => {}
                ("120000", false) => return Ok(Some(Entry::ThroughSymlink)),
                // A file where a directory would be: nothing is below it.
                ("100644" | "100755" | "160000", false) => return Ok(None),
                (other, _) => return Err(format!("`{prefix}` has the mode {other}")),
            }
        }
        Ok(None)
    }

    /// A blob this tree read: its digest is the sha256 of the very bytes
    /// git handed out, so it holds them whole by construction.
    fn blob_verifies(&self, digest: &Sha256) -> Result<bool, String> {
        Ok(self.blobs.borrow().contains_key(digest))
    }
}

impl Sources for GitTree<'_> {
    /// A protected list, from the context store a contract put it in.
    fn object(&self, digest: &Sha256) -> Result<Option<Vec<u8>>, String> {
        match self.cas {
            Some(cas) => cas.get(digest),
            None => Ok(None),
        }
    }

    fn registry(&self) -> Result<Option<Vec<u8>>, String> {
        let path = RepoPath::new(REGISTRY).map_err(|error| error.to_string())?;
        self.read_file(&path)
    }
}

/// Where `head` meets the source's main in `mirror` (`git merge-base`):
/// what a returned head's changes are measured from, so main's own moves
/// and earlier merges of it are never the task's.
fn meets_main(mirror: &Path, head: &str) -> Result<String, String> {
    let found = git_bytes(mirror, &["merge-base", "refs/heads/main", head])?;
    let commit = String::from_utf8_lossy(&found).trim().to_string();
    if commit.len() == 40 && commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(commit)
    } else {
        Err(format!("git merge-base of main and {head} said {commit:?}"))
    }
}

/// What a remote agent's return reports (Phase 2A).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemoteReport {
    /// The task has no contract: its agent's prose report, as before.
    Prose,
    /// The task's contract: the handoff sealed from the returned commit.
    Sealed(HandoffPacket),
    /// The task's contract, and no handoff seals from the returned commit:
    /// why, which a person is told (the agent is gone).
    Refused(String),
}

/// What the return of task `task`'s remote agent at `head` (in the source's
/// `mirror`, fetched) reports: prose when the task has no contract;
/// otherwise its `.spawn/handoff.json` in `head`, sealed under the task's
/// latest contract against `head`'s tree and checked against the contract's
/// path-only invariants, or why not. The sealed packet and the blobs it
/// cites are kept in the context store of the host whose workspaces are
/// under `root`, pinned under `task`, when there is one. An error (the
/// ledger, the mirror's hold until `deadline`, git) is the host's: the
/// collection tries again on a later pass.
pub(crate) fn remote_report(
    store: &PostgresStore,
    root: &Path,
    mirror: &Path,
    task: i64,
    head: &str,
    deadline: Instant,
) -> Result<RemoteReport, String> {
    let Some(contracted) = store
        .task_contract_held(task)
        .map_err(|error| format!("task {task}'s contract: {error}"))?
    else {
        return Ok(RemoteReport::Prose);
    };
    let cas = context_store(root).ok();
    let _hold = crate::sources::hold_safe_mirror_within(mirror, deadline)
        .map_err(|error| error.to_string())?;
    let turn = GitTree::new(mirror, head, cas.as_ref());
    let draft = RepoPath::new(HANDOFF).map_err(|error| error.to_string())?;
    let bytes = match turn.entry(&draft)? {
        Some(Entry::Blob(digest)) => turn.bytes_of(&digest)?,
        None => {
            return Ok(RemoteReport::Refused(format!(
                "the returned commit {head} holds no `{HANDOFF}`: a contracted task's report is \
                 its handoff, committed with its work"
            )));
        }
        Some(other) => {
            return Ok(RemoteReport::Refused(format!(
                "`{HANDOFF}` is {} in the returned commit {head}, not a file",
                other.kind()
            )));
        }
    };
    let draft = match parse_draft(&bytes) {
        Ok(draft) => draft,
        Err(refusal) => return Ok(RemoteReport::Refused(refusal.describe())),
    };
    let from = meets_main(mirror, head)?;
    let touched = match touched(mirror, &from, head)? {
        Ok(touched) => touched,
        Err(why) => return Ok(RemoteReport::Refused(why)),
    };
    let sealing = Sealing {
        task,
        contract: contracted.digest,
        commit: CommitId::new(head).map_err(|error| error.to_string())?,
        touched,
    };
    let (packet, _) = match seal(draft, sealing, &turn) {
        Ok(sealed) => sealed,
        Err(SealRefusal::Store(error)) => return Err(error),
        Err(refusal) => return Ok(RemoteReport::Refused(refusal.describe())),
    };
    let base = GitTree::new(mirror, &from, cas.as_ref());
    let added = invariants::added(&packet.touched, &turn, &base)?;
    let violations = invariants::check(&contracted.contract, &packet.touched, &added, &turn);
    if !violations.is_empty() {
        return Ok(RemoteReport::Refused(
            violations
                .iter()
                .map(Violation::describe)
                .collect::<Vec<_>>()
                .join("; "),
        ));
    }
    if let Some(cas) = &cas
        && let Err(error) = keep_sealed(cas, task, &packet, &turn)
    {
        eprintln!(
            "integrate: task {task}: its sealed handoff is not in the context store: {error}"
        );
    }
    Ok(RemoteReport::Sealed(packet))
}

/// The paths the commit `head` of `mirror` changes from `from`, never one
/// under `.spawn/`; `Ok(Err(why))` when one is no repository path.
fn touched(
    mirror: &Path,
    from: &str,
    head: &str,
) -> Result<Result<BTreeSet<RepoPath>, String>, String> {
    let changed = git_bytes(
        mirror,
        &[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--name-only",
            from,
            head,
        ],
    )?;
    let mut touched = BTreeSet::new();
    for name in changed
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        let Ok(text) = std::str::from_utf8(name) else {
            return Ok(Err(format!(
                "the returned commit {head} changes a path that is not UTF-8"
            )));
        };
        if text.starts_with(SPAWN_DIR) {
            continue;
        }
        match RepoPath::new(text) {
            Ok(path) => {
                touched.insert(path);
            }
            Err(error) => {
                return Ok(Err(format!(
                    "the returned commit {head} changes `{text}`: {error}"
                )));
            }
        }
    }
    Ok(Ok(touched))
}

/// `packet` and every blob it cites (read through `turn`) put in `cas`,
/// pinned under task `task`: the copies a later reader fetches by digest.
fn keep_sealed(
    cas: &ContextCas,
    task: i64,
    packet: &HandoffPacket,
    turn: &GitTree<'_>,
) -> Result<(), String> {
    let mut pinned = vec![cas.put(packet)?];
    let cited = packet.artifacts.iter().map(|artifact| artifact.blob).chain(
        packet.facts.iter().filter_map(|fact| match &fact.evidence {
            Evidence::Blob { blob, .. } => Some(*blob),
            Evidence::Test { .. } | Evidence::Check { .. } => None,
        }),
    );
    for blob in cited {
        pinned.push(cas.put_bytes(&turn.bytes_of(&blob)?)?);
    }
    cas.pin_task(task, &pinned)
}

/// The domain feature-map slice ([`feature_slice`]) of the registry the
/// commit `commit` of `mirror` holds, for `leases`; none when it holds
/// none, the mirror cannot be held until `deadline`, or no feature is
/// leased.
pub(crate) fn feature_slice_at(
    mirror: &Path,
    commit: &str,
    leases: &BTreeSet<FileLockLease>,
    deadline: Instant,
) -> Option<Record> {
    let _hold = crate::sources::hold_safe_mirror_within(mirror, deadline).ok()?;
    let path = RepoPath::new(REGISTRY).ok()?;
    let registry = GitTree::new(mirror, commit, None).read_file(&path).ok()??;
    feature_slice(&registry, leases)
}
