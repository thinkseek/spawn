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
//! the handoff itself (the one file its agent is told to commit); every
//! other path under `.spawn/` answers to the contract like any other.
//!
//! Every git run goes through [`crate::sources::controller_git`], reads
//! only, runs under a hold of the mirror ([`remote_report`]), and is
//! bounded twice over: its output is read within a cap and it is stopped
//! at the collection's deadline ([`git_bytes`], [`stream_blob`]), so a
//! huge tree or a stalled git leaves the pass instead of holding it.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, sync_channel};
use std::time::{Duration, Instant};

use sha2::Digest as _;
use spawn_core::coord::{
    Evidence, FileLockLease, HandoffDraft, HandoffPacket, RECORD_CAP, RepoPath, Sha256,
};
use spawn_core::id::CommitId;
use spawn_postgres::PostgresStore;

use super::context_files::context_store;
use super::context_pack::{Record, feature_slice};
use super::invariants::{self, REGISTRY, Sources, Violation};
use super::seal::{
    CommitView, Entry, MAX_SEAL_BLOB_BYTES, SealRefusal, Sealing, parse_draft, seal,
};
use super::stub::HANDOFF;
use crate::coord_cli::cas::ContextCas;

/// How much of a blob is read from git at a time.
const CHUNK: usize = 64 * 1024;

/// How much one path's listing (`git ls-tree` of a single path, or a
/// `merge-base`) may hand back.
const LISTING_BYTES_CAP: usize = 64 * 1024;

/// How many bytes of changed paths one return may hand back
/// (`git diff-tree`): a larger diff is refused to its worker, never read.
const DIFF_TREE_BYTES_CAP: usize = 4 * 1024 * 1024;

/// How much of a git run's standard error is kept for its message.
const STDERR_BYTES_CAP: usize = 16 * 1024;

/// How often a bounded git run is looked in on.
const POLL: Duration = Duration::from_millis(5);

/// What a bounded git read handed back.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Bounded {
    /// Its whole output, within the cap it was read under.
    Read(Vec<u8>),
    /// More than that cap: the output is not kept, and git was stopped.
    Over,
}

impl Bounded {
    /// The output, where more than the cap is the host's own error (a
    /// listing, a blob): only a return's changed paths are refused for it.
    fn whole(self, what: &str, cap: usize) -> Result<Vec<u8>, String> {
        match self {
            Self::Read(bytes) => Ok(bytes),
            Self::Over => Err(format!("git {what} wrote more than {cap} bytes")),
        }
    }
}

/// `child` stopped and reaped: what a run that may not go on does with it.
fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// `reader` read to its end, at most `cap` bytes; `over` is set, and
/// reading stops, past that. What was read.
fn read_capped(mut reader: impl std::io::Read, cap: usize, over: &AtomicBool) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut buffer = vec![0u8; CHUNK];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return bytes,
            Ok(read) => {
                if bytes.len() + read > cap {
                    over.store(true, Ordering::Relaxed);
                    return bytes;
                }
                bytes.extend_from_slice(&buffer[..read]);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return bytes,
        }
    }
}

/// How a bounded git run ended.
enum Ended {
    /// It ended on its own, with this status.
    Status(std::process::ExitStatus),
    /// It wrote past its cap and was stopped.
    Over,
    /// It ran past the deadline and was stopped.
    TimedOut,
}

/// `git --literal-pathspecs --git-dir <mirror> <arguments>`, as the
/// controller runs git: its stdout within `cap` bytes, read until
/// `deadline`. A git that could not run, ended without success, or ran
/// past the deadline (stopped there, as is one with no time left to start)
/// is an error; more than `cap` bytes is [`Bounded::Over`], git stopped
/// there too. Neither its output nor its standard error is ever held
/// unbounded, and no run outlives the deadline the collection gave it.
fn git_bytes(
    mirror: &Path,
    arguments: &[&str],
    cap: usize,
    deadline: Instant,
) -> Result<Bounded, String> {
    let named = arguments.first().copied().unwrap_or_default();
    if Instant::now() >= deadline {
        return Err(format!(
            "git {named} in {} is not started: its deadline has passed",
            mirror.display()
        ));
    }
    let mut child = crate::sources::controller_git()
        .arg("--literal-pathspecs")
        .arg("--git-dir")
        .arg(mirror)
        .args(arguments)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("run git: {error}"))?;
    let over = Arc::new(AtomicBool::new(false));
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        stop(&mut child);
        return Err(format!("git {named} gave no output"));
    };
    // Both pipes are drained on threads of their own, each within a cap, so
    // a git that writes more than it may neither fills this process nor
    // blocks on a pipe nobody reads.
    let reading = {
        let over = Arc::clone(&over);
        std::thread::spawn(move || read_capped(stdout, cap, &over))
    };
    let failing =
        std::thread::spawn(move || read_capped(stderr, STDERR_BYTES_CAP, &AtomicBool::new(false)));
    let ended = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ended::Status(status),
            Ok(None) => {}
            Err(error) => {
                stop(&mut child);
                return Err(format!("wait for git {named}: {error}"));
            }
        }
        if over.load(Ordering::Relaxed) {
            stop(&mut child);
            break Ended::Over;
        }
        if Instant::now() >= deadline {
            stop(&mut child);
            break Ended::TimedOut;
        }
        std::thread::sleep(POLL);
    };
    let output = reading.join().unwrap_or_default();
    let failure = failing.join().unwrap_or_default();
    match ended {
        Ended::TimedOut => Err(format!(
            "git {named} in {} ran past its deadline",
            mirror.display()
        )),
        Ended::Over => Ok(Bounded::Over),
        // A run stopped for its cap may still be reaped as ended: the cap
        // answers before the status does.
        Ended::Status(_) if over.load(Ordering::Relaxed) => Ok(Bounded::Over),
        Ended::Status(status) if status.success() => Ok(Bounded::Read(output)),
        Ended::Status(_) => Err(format!(
            "git {named} in {}: {}",
            mirror.display(),
            String::from_utf8_lossy(&failure).trim()
        )),
    }
}

/// Whether `size` bytes are within `cap`.
fn fits(size: u64, cap: usize) -> bool {
    usize::try_from(size).is_ok_and(|size| size <= cap)
}

/// The blob `oid` of `mirror` (`git cat-file blob`) handed to `sink` a
/// chunk at a time, never held whole: more than `cap` bytes, or a run past
/// `deadline`, is an error and git is stopped there. The bytes handed.
fn stream_blob(
    mirror: &Path,
    oid: &str,
    cap: usize,
    deadline: Instant,
    mut sink: impl FnMut(&[u8]),
) -> Result<usize, String> {
    if Instant::now() >= deadline {
        return Err(format!(
            "git cat-file blob {oid} is not started: its deadline has passed"
        ));
    }
    let mut child = crate::sources::controller_git()
        .arg("--git-dir")
        .arg(mirror)
        .args(["cat-file", "blob", oid])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("run git: {error}"))?;
    let Some(stdout) = child.stdout.take() else {
        stop(&mut child);
        return Err(format!("git cat-file blob {oid} gave no output"));
    };
    // The chunks are read on a thread of their own and handed over one at a
    // time, so a git that stalls mid-blob is waited for until the deadline
    // only, never forever, and the sink stays here (it hashes, or holds a
    // bounded record).
    let (send, recv) = sync_channel::<Vec<u8>>(2);
    let pump = std::thread::spawn(move || {
        let mut reader = stdout;
        let mut buffer = vec![0u8; CHUNK];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => return,
                Ok(read) => {
                    if send.send(buffer[..read].to_vec()).is_err() {
                        return;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    });
    let mut total = 0usize;
    let streamed = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break Err(format!("git cat-file blob {oid} ran past its deadline"));
        }
        match recv.recv_timeout(left) {
            Ok(chunk) => {
                total += chunk.len();
                if total > cap {
                    break Err(format!("blob {oid} is over {cap} bytes"));
                }
                sink(&chunk);
            }
            Err(RecvTimeoutError::Timeout) => {
                break Err(format!("git cat-file blob {oid} ran past its deadline"));
            }
            Err(RecvTimeoutError::Disconnected) => break Ok(total),
        }
    };
    // Dropped before the pump is joined: a pump still holding a chunk is
    // let go rather than waited on.
    drop(recv);
    let total = match streamed {
        Ok(total) => total,
        Err(why) => {
            stop(&mut child);
            let _ = pump.join();
            return Err(why);
        }
    };
    let status = child.wait();
    let _ = pump.join();
    match status.map_err(|error| format!("wait for git: {error}"))? {
        status if status.success() => Ok(total),
        status => Err(format!(
            "git cat-file blob {oid} in {}: {status}",
            mirror.display()
        )),
    }
}

/// The bytes of the blob `oid` of `mirror`, at most `cap` of them.
fn read_blob(mirror: &Path, oid: &str, cap: usize, deadline: Instant) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    stream_blob(mirror, oid, cap, deadline, |chunk| {
        bytes.extend_from_slice(chunk);
    })?;
    Ok(bytes)
}

/// The sha256 of the blob `oid` of `mirror` (at most `cap` bytes), streamed:
/// its bytes are never held.
fn hash_blob(mirror: &Path, oid: &str, cap: usize, deadline: Instant) -> Result<Sha256, String> {
    let mut hasher = sha2::Sha256::new();
    stream_blob(mirror, oid, cap, deadline, |chunk| hasher.update(chunk))?;
    let hex = spawn_core::node_proto::codec::hex(&hasher.finalize());
    format!("sha256:{hex}")
        .parse()
        .map_err(|error| format!("the sha256 of blob {oid}: {error}"))
}

/// What a tree lists exactly at a path (`git ls-tree -l`): its mode, its
/// object id, and a blob's size.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Listed {
    mode: String,
    oid: String,
    size: Option<u64>,
}

/// What a tree holds at a path, told from its listings alone: no file's
/// bytes are read to tell it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Found {
    /// A regular file (executable or not): its blob and size.
    File {
        oid: String,
        size: u64,
    },
    Symlink,
    Gitlink,
    Directory,
    /// Nothing at the path itself: a directory on the way is a symlink.
    ThroughSymlink,
}

impl Found {
    /// What a refusal calls it, as [`Entry::kind`] does.
    const fn kind(&self) -> &'static str {
        match self {
            Self::File { .. } => "a regular file",
            Self::Symlink => "a symlink",
            Self::Gitlink => "a gitlink",
            Self::Directory => "a directory",
            Self::ThroughSymlink => "reached through a symlink",
        }
    }

    /// Whether it is a leaf exactly at the path, as [`Entry::is_leaf`].
    const fn is_leaf(&self) -> bool {
        matches!(self, Self::File { .. } | Self::Symlink | Self::Gitlink)
    }
}

/// The tree of one commit in a bare mirror, every git run of it bounded by
/// the deadline the collection gave.
pub(crate) struct GitTree<'a> {
    mirror: &'a Path,
    commit: String,
    /// The context store a protected list is read from.
    cas: Option<&'a ContextCas>,
    /// When every git run of this tree must be over.
    deadline: Instant,
    /// Every blob hashed, by the sha256 of its bytes: its object id and
    /// size, never its bytes. What [`CommitView::blob_verifies`] vouches
    /// for.
    blobs: RefCell<BTreeMap<Sha256, (String, u64)>>,
}

impl<'a> GitTree<'a> {
    /// The tree of `commit` in `mirror`, protected lists read from `cas`,
    /// read until `deadline`.
    pub(crate) fn new(
        mirror: &'a Path,
        commit: &str,
        cas: Option<&'a ContextCas>,
        deadline: Instant,
    ) -> Self {
        Self {
            mirror,
            commit: commit.to_string(),
            cas,
            deadline,
            blobs: RefCell::new(BTreeMap::new()),
        }
    }

    /// What the tree lists exactly at `path`; none when nothing.
    fn listed(&self, path: &str) -> Result<Option<Listed>, String> {
        let listed = git_bytes(
            self.mirror,
            &["ls-tree", "-l", "-z", &self.commit, "--", path],
            LISTING_BYTES_CAP,
            self.deadline,
        )?
        .whole("ls-tree", LISTING_BYTES_CAP)?;
        for line in listed
            .split(|byte| *byte == 0)
            .filter(|line| !line.is_empty())
        {
            let line = std::str::from_utf8(line)
                .map_err(|_| format!("`{path}` is listed in {} as no UTF-8", self.commit))?;
            // `<mode> <type> <oid> <size>\t<name>`, the size `-` for no blob.
            let Some((meta, name)) = line.split_once('\t') else {
                return Err(format!("git ls-tree said {line:?}"));
            };
            if name != path {
                continue;
            }
            let mut fields = meta.split_whitespace();
            let (Some(mode), Some(_), Some(oid), Some(size)) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                return Err(format!("git ls-tree said {line:?}"));
            };
            let size = match size {
                "-" => None,
                size => Some(
                    size.parse::<u64>()
                        .map_err(|_| format!("git ls-tree said {line:?}"))?,
                ),
            };
            return Ok(Some(Listed {
                mode: mode.to_string(),
                oid: oid.to_string(),
                size,
            }));
        }
        Ok(None)
    }

    /// What the tree holds at `path`, from listings only; none when
    /// nothing (a path below a file among them).
    fn find(&self, path: &RepoPath) -> Result<Option<Found>, String> {
        let mut names = path.as_str().split('/').peekable();
        let mut prefix = String::new();
        while let Some(name) = names.next() {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(name);
            let last = names.peek().is_none();
            let Some(listed) = self.listed(&prefix)? else {
                return Ok(None);
            };
            match (listed.mode.as_str(), last) {
                ("100644" | "100755", true) => {
                    let size = listed
                        .size
                        .ok_or_else(|| format!("`{prefix}` is listed with no size"))?;
                    return Ok(Some(Found::File {
                        oid: listed.oid,
                        size,
                    }));
                }
                ("040000", true) => return Ok(Some(Found::Directory)),
                ("120000", true) => return Ok(Some(Found::Symlink)),
                ("160000", true) => return Ok(Some(Found::Gitlink)),
                ("040000", false) => {}
                ("120000", false) => return Ok(Some(Found::ThroughSymlink)),
                // A file where a directory would be: nothing is below it.
                ("100644" | "100755" | "160000", false) => return Ok(None),
                (other, _) => return Err(format!("`{prefix}` has the mode {other}")),
            }
        }
        Ok(None)
    }

    /// The bytes of the blob `digest`, hashed through this tree, read
    /// again from git (at most [`MAX_SEAL_BLOB_BYTES`]).
    fn bytes_of(&self, digest: &Sha256) -> Result<Vec<u8>, String> {
        let (oid, _) = self
            .blobs
            .borrow()
            .get(digest)
            .cloned()
            .ok_or_else(|| format!("{digest} was not read from {}", self.commit))?;
        read_blob(self.mirror, &oid, MAX_SEAL_BLOB_BYTES, self.deadline)
    }

    /// The bytes of the file at `path` (at most [`MAX_SEAL_BLOB_BYTES`]);
    /// none when the tree holds nothing there, an error when it holds no
    /// file, or a larger one.
    pub(crate) fn read_file(&self, path: &RepoPath) -> Result<Option<Vec<u8>>, String> {
        match self.find(path)? {
            Some(Found::File { oid, size }) if fits(size, MAX_SEAL_BLOB_BYTES) => {
                read_blob(self.mirror, &oid, MAX_SEAL_BLOB_BYTES, self.deadline).map(Some)
            }
            Some(Found::File { size, .. }) => Err(format!(
                "`{path}` is {size} bytes, over {MAX_SEAL_BLOB_BYTES}"
            )),
            Some(other) => Err(format!("`{path}` is {}", other.kind())),
            None => Ok(None),
        }
    }
}

impl CommitView for GitTree<'_> {
    /// A file is its blob, by the sha256 of the bytes git streams out
    /// (never held); one over [`MAX_SEAL_BLOB_BYTES`] is never read.
    fn entry(&self, path: &RepoPath) -> Result<Option<Entry>, String> {
        Ok(match self.find(path)? {
            None => None,
            Some(Found::File { size, .. }) if !fits(size, MAX_SEAL_BLOB_BYTES) => {
                Some(Entry::Oversized(size))
            }
            Some(Found::File { oid, size }) => {
                let digest = hash_blob(self.mirror, &oid, MAX_SEAL_BLOB_BYTES, self.deadline)?;
                self.blobs.borrow_mut().insert(digest, (oid, size));
                Some(Entry::Blob(digest))
            }
            Some(Found::Symlink) => Some(Entry::Symlink),
            Some(Found::Gitlink) => Some(Entry::Gitlink),
            Some(Found::Directory) => Some(Entry::Directory),
            Some(Found::ThroughSymlink) => Some(Entry::ThroughSymlink),
        })
    }

    /// From the listings alone: no file is read to tell.
    fn is_leaf(&self, path: &RepoPath) -> Result<bool, String> {
        Ok(self.find(path)?.as_ref().is_some_and(Found::is_leaf))
    }

    /// A blob this tree hashed: its digest is the sha256 of the very bytes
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
fn meets_main(mirror: &Path, head: &str, deadline: Instant) -> Result<String, String> {
    let found = git_bytes(
        mirror,
        &["merge-base", "refs/heads/main", head],
        LISTING_BYTES_CAP,
        deadline,
    )?
    .whole("merge-base", LISTING_BYTES_CAP)?;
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
/// `mirror`, fetched), delivered on `base`, reports: prose when the task
/// has no contract; otherwise its `.spawn/handoff.json` in `head`, written
/// for this delivery (`fresh_draft`: never the one `base` held), sealed
/// under the task's latest contract against `head`'s tree, checked against
/// the contract's path-only invariants and for credential-shaped text, or
/// why not. Only then are the sealed packet and the blobs it cites kept in
/// the context store of the host whose workspaces are under `root`, pinned
/// under `task`, when there is one. An error (the ledger, a base not known,
/// the mirror's hold until `deadline`, git) is the host's: the collection
/// tries again on a later pass.
pub(crate) fn remote_report(
    store: &PostgresStore,
    root: &Path,
    mirror: &Path,
    task: i64,
    base: Option<&str>,
    head: &str,
    deadline: Instant,
) -> Result<RemoteReport, String> {
    let Some(contracted) = store
        .task_contract_held(task)
        .map_err(|error| format!("task {task}'s contract: {error}"))?
    else {
        return Ok(RemoteReport::Prose);
    };
    let Some(base) = base else {
        return Err(format!(
            "task {task}'s delivery base is not known: its handoff is told from that base's"
        ));
    };
    if head == base {
        return Ok(RemoteReport::Refused(format!(
            "the returned commit {head} is its delivery's base: a contracted task commits a new \
             `{HANDOFF}` with its work for each delivery"
        )));
    }
    let cas = context_store(root).ok();
    let _hold = crate::sources::hold_safe_mirror_within(mirror, deadline)
        .map_err(|error| error.to_string())?;
    let turn = GitTree::new(mirror, head, cas.as_ref(), deadline);
    let delivered = GitTree::new(mirror, base, None, deadline);
    let draft = match fresh_draft(&turn, &delivered)? {
        Ok(draft) => draft,
        Err(why) => return Ok(RemoteReport::Refused(why)),
    };
    let from = meets_main(mirror, head, deadline)?;
    let touched = match touched(mirror, &from, head, DIFF_TREE_BYTES_CAP, deadline)? {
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
    let since = GitTree::new(mirror, &from, cas.as_ref(), deadline);
    let added = invariants::added(&packet.touched, &turn, &since)?;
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
    // Refused before anything is kept: the store never holds such text.
    if let Err(error) = spawn_postgres::credential_free("handoff", &packet) {
        return Ok(RemoteReport::Refused(error.to_string()));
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

/// The draft `turn` (the returned commit) holds as `.spawn/handoff.json`,
/// written for this delivery; why not (`Ok(Err(..))`) when it holds none
/// there, no file, one over [`RECORD_CAP`] (never read), the very blob
/// `delivered` (the delivery's base) holds there (a draft of an earlier
/// turn, whatever its file mode), or one that does not parse.
pub(super) fn fresh_draft(
    turn: &GitTree<'_>,
    delivered: &GitTree<'_>,
) -> Result<Result<HandoffDraft, String>, String> {
    let (head, base) = (&turn.commit, &delivered.commit);
    let path = RepoPath::new(HANDOFF).map_err(|error| error.to_string())?;
    let (oid, bytes) = match turn.find(&path)? {
        Some(Found::File { oid, size }) if fits(size, RECORD_CAP) => {
            let bytes = read_blob(turn.mirror, &oid, RECORD_CAP, turn.deadline)?;
            (oid, bytes)
        }
        Some(Found::File { size, .. }) => {
            return Ok(Err(format!(
                "`{HANDOFF}` is {size} bytes in the returned commit {head}, over the {RECORD_CAP} \
                 a draft may hold"
            )));
        }
        None => {
            return Ok(Err(format!(
                "the returned commit {head} holds no `{HANDOFF}`: a contracted task's report is \
                 its handoff, committed with its work"
            )));
        }
        Some(other) => {
            return Ok(Err(format!(
                "`{HANDOFF}` is {} in the returned commit {head}, not a file",
                other.kind()
            )));
        }
    };
    // The same blob, by object id alone: a draft of an earlier turn stays
    // one when its file mode changed (`chmod +x`) and its content did not.
    if matches!(
        delivered.find(&path)?,
        Some(Found::File { oid: prior_oid, .. }) if prior_oid == oid
    ) {
        return Ok(Err(format!(
            "`{HANDOFF}` in the returned commit {head} is the one its delivery's base {base} \
             holds: a contracted task writes its handoff afresh for each delivery"
        )));
    }
    Ok(parse_draft(&bytes).map_err(|refusal| refusal.describe()))
}

/// The paths the commit `head` of `mirror` changes from `from`, never its
/// own `.spawn/handoff.json` (the one file a contracted task's agent is
/// told to commit, so it is no change of the task's own); every other
/// path under `.spawn/` is the task's like any other, and answers to its
/// leases, its protected lists and the registry. `Ok(Err(why))` when one
/// is no repository path, or there are more than `cap` bytes of changed
/// path names ([`DIFF_TREE_BYTES_CAP`] for a return).
pub(super) fn touched(
    mirror: &Path,
    from: &str,
    head: &str,
    cap: usize,
    deadline: Instant,
) -> Result<Result<BTreeSet<RepoPath>, String>, String> {
    let read = git_bytes(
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
        cap,
        deadline,
    )?;
    let changed = match read {
        Bounded::Read(changed) => changed,
        // Refused to its worker, never read: a return of that many paths
        // is no task's turn, and a later pass would read it just as far.
        Bounded::Over => {
            return Ok(Err(format!(
                "the returned commit {head} changes more paths than the {cap} bytes of names a \
                 turn may hand back"
            )));
        }
    };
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
        if text == HANDOFF {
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

/// `packet` and every blob it cites (read again through `turn`, one at a
/// time, each dropped once put) put in `cas`, pinned under task `task`:
/// the copies a later reader fetches by digest.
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
    let registry = GitTree::new(mirror, commit, None, deadline)
        .read_file(&path)
        .ok()??;
    feature_slice(&registry, leases)
}
