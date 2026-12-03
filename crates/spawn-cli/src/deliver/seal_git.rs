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
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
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

/// How long a pipe is drained for once git is gone: a descendant that
/// still holds one open is let go rather than waited on.
const PIPE_DRAIN_CAP: Duration = Duration::from_millis(250);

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

/// One pipe of a git run, drained on a thread of its own within a cap.
/// The thread is never joined: a pipe a descendant of the run still holds
/// open would block it, and the run's own answer must not wait on that
/// (the thread ends when that descendant does, or when this side is
/// dropped and its send fails).
struct Drained {
    /// Set once more than the cap was written: the run may be stopped
    /// there, before it writes the rest.
    over: Arc<AtomicBool>,
    /// What was read, handed over once the pipe ends.
    pipe: Receiver<Vec<u8>>,
}

/// `reader` drained within `cap` on a thread of its own, so a git that
/// writes more than it may neither fills this process nor blocks on a pipe
/// nobody reads.
fn drain(reader: impl std::io::Read + Send + 'static, cap: usize) -> Drained {
    let over = Arc::new(AtomicBool::new(false));
    let (send, pipe) = sync_channel::<Vec<u8>>(1);
    let flag = Arc::clone(&over);
    std::thread::spawn(move || {
        let _ = send.send(read_capped(reader, cap, &flag));
    });
    Drained { over, pipe }
}

impl Drained {
    /// What was read, waited for until `until` only: a pipe a descendant
    /// of the run still holds open is never waited on past it.
    fn taken(&self, until: Instant) -> Option<Vec<u8>> {
        self.pipe
            .recv_timeout(until.saturating_duration_since(Instant::now()))
            .ok()
    }
}

/// Until when a pipe of a run that is over may be drained: what is left of
/// `deadline`, and at most [`PIPE_DRAIN_CAP`] of it.
fn drain_by(deadline: Instant) -> Instant {
    Instant::now()
        .checked_add(PIPE_DRAIN_CAP)
        .map_or(deadline, |soon| soon.min(deadline))
}

/// How a bounded git run ended.
#[derive(Debug)]
enum Ended {
    /// It ended on its own, with this status.
    Status(std::process::ExitStatus),
    /// It wrote past its cap and was stopped.
    Over,
}

/// What one bounded git run did: how it ended, and what it wrote within
/// its caps.
#[derive(Debug)]
pub(super) struct Run {
    ended: Ended,
    out: Vec<u8>,
    err: Vec<u8>,
}

impl Run {
    /// Its standard error as a line for a message.
    fn said(&self) -> String {
        String::from_utf8_lossy(&self.err).trim().to_string()
    }

    /// Whether it ended well, and its whole output within its cap: what a
    /// test reads of a run it made itself.
    #[cfg(test)]
    pub(super) fn read(&self) -> (bool, &[u8]) {
        (
            matches!(self.ended, Ended::Status(status) if status.success()),
            &self.out,
        )
    }
}

/// `child` waited for until `deadline`, looked in on every [`POLL`]: the
/// status it ended with, [`Ended::Over`] once `over` is set (stopped
/// there), and an error when the deadline passes first (stopped there
/// too). No run outlives the deadline the collection gave it.
fn waited(
    child: &mut Child,
    named: &str,
    deadline: Instant,
    over: Option<&AtomicBool>,
) -> Result<Ended, String> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Ended::Status(status)),
            Ok(None) => {}
            Err(error) => {
                stop(child);
                return Err(format!("wait for git {named}: {error}"));
            }
        }
        if over.is_some_and(|over| over.load(Ordering::Relaxed)) {
            stop(child);
            return Ok(Ended::Over);
        }
        if Instant::now() >= deadline {
            stop(child);
            return Err(format!("git {named} ran past its deadline"));
        }
        std::thread::sleep(POLL);
    }
}

/// What `child` (spawned with both pipes) wrote and how it ended: its
/// stdout within `cap` bytes and its standard error within
/// [`STDERR_BYTES_CAP`], each drained on a thread of its own, the run
/// waited for until `deadline` ([`waited`]) and both pipes then drained
/// within what is left of it ([`drain_by`]). A run that ran past the
/// deadline, or whose pipes a descendant still holds open past it, is an
/// error: nothing here waits without a bound, and what it ended as is the
/// caller's to read. The one process loop of this module; the tests read
/// it with children git cannot be made to be.
pub(super) fn piped(
    mut child: Child,
    named: &str,
    cap: usize,
    deadline: Instant,
) -> Result<Run, String> {
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        stop(&mut child);
        return Err(format!("git {named} gave no output"));
    };
    let out = drain(stdout, cap);
    let err = drain(stderr, STDERR_BYTES_CAP);
    let ended = waited(&mut child, named, deadline, Some(out.over.as_ref()))?;
    let until = drain_by(deadline);
    let Some(read) = out.taken(until) else {
        return Err(format!(
            "git {named} left its output held open past its deadline"
        ));
    };
    Ok(Run {
        ended,
        out: read,
        err: err.taken(until).unwrap_or_default(),
    })
}

/// `git --literal-pathspecs --git-dir <mirror> <arguments>` run as the
/// controller runs git, read only, read and waited for within `cap` and
/// `deadline` ([`piped`]). A git that could not run, or had no time left
/// to start, is an error too.
fn git_run(
    mirror: &Path,
    arguments: &[&str],
    cap: usize,
    deadline: Instant,
) -> Result<Run, String> {
    let named = arguments.first().copied().unwrap_or_default();
    if Instant::now() >= deadline {
        return Err(format!(
            "git {named} in {} is not started: its deadline has passed",
            mirror.display()
        ));
    }
    let child = crate::sources::controller_git()
        .arg("--literal-pathspecs")
        .arg("--git-dir")
        .arg(mirror)
        .args(arguments)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("run git: {error}"))?;
    piped(child, named, cap, deadline).map_err(|why| format!("{why} in {}", mirror.display()))
}

/// [`git_run`]'s stdout: its whole output when it ended well, or
/// [`Bounded::Over`] when it wrote past `cap` (git stopped there). A run
/// that ended without success is an error, with what it said.
fn git_bytes(
    mirror: &Path,
    arguments: &[&str],
    cap: usize,
    deadline: Instant,
) -> Result<Bounded, String> {
    let named = arguments.first().copied().unwrap_or_default();
    let run = git_run(mirror, arguments, cap, deadline)?;
    match run.ended {
        Ended::Over => Ok(Bounded::Over),
        Ended::Status(status) if status.success() => Ok(Bounded::Read(run.out)),
        Ended::Status(_) => Err(format!(
            "git {named} in {}: {}",
            mirror.display(),
            run.said()
        )),
    }
}

/// Whether `mirror` holds `commit` as a commit object (`git cat-file -t`):
/// a name it does not know is `false`, never an error, so a contract whose
/// base this mirror never fetched is told apart from a git that failed.
pub(super) fn holds_commit(mirror: &Path, commit: &str, deadline: Instant) -> Result<bool, String> {
    let run = git_run(
        mirror,
        &["cat-file", "-t", commit],
        LISTING_BYTES_CAP,
        deadline,
    )?;
    match run.ended {
        Ended::Status(status) if status.success() => {
            Ok(String::from_utf8_lossy(&run.out).trim() == "commit")
        }
        Ended::Status(_) => Ok(false),
        Ended::Over => Err(format!(
            "git cat-file -t {commit} in {} wrote more than {LISTING_BYTES_CAP} bytes",
            mirror.display()
        )),
    }
}

/// Whether `ancestor` is an ancestor of `descendant` in `mirror`
/// (`git merge-base --is-ancestor`, which writes nothing): exit 0 yes,
/// exit 1 no, anything else (a name git does not know, a run past
/// `deadline`, a signal) the host's error, so a pass tries again rather
/// than take an answer git never gave.
pub(super) fn is_ancestor(
    mirror: &Path,
    ancestor: &str,
    descendant: &str,
    deadline: Instant,
) -> Result<bool, String> {
    let run = git_run(
        mirror,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        LISTING_BYTES_CAP,
        deadline,
    )?;
    match run.ended {
        Ended::Status(status) if status.success() => Ok(true),
        Ended::Status(status) if status.code() == Some(1) => Ok(false),
        Ended::Status(status) => Err(format!(
            "git merge-base --is-ancestor {ancestor} {descendant} in {} ended {status}: {}",
            mirror.display(),
            run.said()
        )),
        Ended::Over => Err(format!(
            "git merge-base --is-ancestor in {} wrote anything at all",
            mirror.display()
        )),
    }
}

/// Where `a` and `b` meet in `mirror` (`git merge-base`): the commit, as
/// 40 lowercase hex.
fn merge_base(mirror: &Path, a: &str, b: &str, deadline: Instant) -> Result<String, String> {
    let found = git_bytes(mirror, &["merge-base", a, b], LISTING_BYTES_CAP, deadline)?
        .whole("merge-base", LISTING_BYTES_CAP)?;
    let commit = String::from_utf8_lossy(&found).trim().to_string();
    if commit.len() == 40 && commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(commit)
    } else {
        Err(format!("git merge-base of {a} and {b} said {commit:?}"))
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
    // The chunks are read on a thread of its own and handed over one at a
    // time, so a git that stalls mid-blob is waited for until the deadline
    // only, never forever, and the sink stays here (it hashes, or holds a
    // bounded record).
    let (send, recv) = sync_channel::<Vec<u8>>(2);
    std::thread::spawn(move || {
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
    // Dropped before git is waited for: a reader still holding a chunk is
    // let go rather than waited on, and its send then fails.
    drop(recv);
    let total = match streamed {
        Ok(total) => total,
        Err(why) => {
            stop(&mut child);
            return Err(why);
        }
    };
    let named = format!("cat-file blob {oid}");
    match waited(&mut child, &named, deadline, None)? {
        Ended::Status(status) if status.success() => Ok(total),
        Ended::Status(status) => Err(format!(
            "git cat-file blob {oid} in {}: {status}",
            mirror.display()
        )),
        Ended::Over => Err(format!(
            "git cat-file blob {oid} in {} wrote past its cap",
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

/// Where `head` meets the source's main in `mirror` ([`merge_base`]):
/// what a returned head's changes are measured from when the task's
/// contract names no base this mirror holds, so main's own moves and
/// earlier merges of it are never the task's.
fn meets_main(mirror: &Path, head: &str, deadline: Instant) -> Result<String, String> {
    merge_base(mirror, "refs/heads/main", head, deadline)
}

/// What a return changed, told against the task's contract: the paths it
/// touched and, of those, the ones it added.
pub(super) struct Changes {
    pub(super) touched: BTreeSet<RepoPath>,
    pub(super) added: BTreeSet<RepoPath>,
}

/// What the return `turn` changed, measured from the commit `from` alone:
/// the tree diff, and the leaves `from` holds none of.
fn measured_from(
    mirror: &Path,
    from: &str,
    turn: &GitTree<'_>,
    cas: Option<&ContextCas>,
    deadline: Instant,
) -> Result<Result<Changes, String>, String> {
    let touched = match touched(mirror, from, &turn.commit, DIFF_TREE_BYTES_CAP, deadline)? {
        Ok(touched) => touched,
        Err(why) => return Ok(Err(why)),
    };
    let before = GitTree::new(mirror, from, cas, deadline);
    let added = invariants::added(&touched, turn, &before)?;
    Ok(Ok(Changes { touched, added }))
}

/// The paths `mirror` changes from `from` to `to`, where more of them than
/// one diff may hand back is the host's own error: the controller's own
/// history, never a worker's return, is read this way.
fn history_touched(
    mirror: &Path,
    from: &str,
    to: &str,
    deadline: Instant,
) -> Result<BTreeSet<RepoPath>, String> {
    match touched(mirror, from, to, DIFF_TREE_BYTES_CAP, deadline)? {
        Ok(paths) => Ok(paths),
        Err(why) => Err(format!("the controller's history {from}..{to}: {why}")),
    }
}

/// The paths in both `left` and `right`.
fn shared(left: &BTreeSet<RepoPath>, right: &BTreeSet<RepoPath>) -> BTreeSet<RepoPath> {
    left.intersection(right).cloned().collect()
}

/// What the return `turn` changed where its contract's base `contract_base`
/// and the main it met (`main_mb`) have diverged: the task started on a
/// branch ahead of main, and the controller merged a main that had moved
/// since into its work. Neither side's own changes are the task's, so the
/// paths kept are those the return changed against both (its own work),
/// those it changed against its contract's base that the branch had
/// changed before it (it edited or reverted one of those), and those it
/// changed against main that main had moved (likewise). A file added is
/// one neither side holds a leaf at.
fn measured_across(
    mirror: &Path,
    contract_base: &str,
    main_mb: &str,
    turn: &GitTree<'_>,
    cas: Option<&ContextCas>,
    deadline: Instant,
) -> Result<Result<Changes, String>, String> {
    let head = turn.commit.as_str();
    let from_contract = match touched(mirror, contract_base, head, DIFF_TREE_BYTES_CAP, deadline)? {
        Ok(paths) => paths,
        Err(why) => return Ok(Err(why)),
    };
    let from_main = match touched(mirror, main_mb, head, DIFF_TREE_BYTES_CAP, deadline)? {
        Ok(paths) => paths,
        Err(why) => return Ok(Err(why)),
    };
    let began = merge_base(mirror, contract_base, main_mb, deadline)?;
    let prior_branch = history_touched(mirror, &began, contract_base, deadline)?;
    let moved_main = history_touched(mirror, &began, main_mb, deadline)?;
    let mut touched = shared(&from_contract, &from_main);
    touched.extend(shared(&from_contract, &prior_branch));
    touched.extend(shared(&from_main, &moved_main));
    let branch_tree = GitTree::new(mirror, contract_base, cas, deadline);
    let main_tree = GitTree::new(mirror, main_mb, cas, deadline);
    let added = shared(
        &invariants::added(&touched, turn, &branch_tree)?,
        &invariants::added(&touched, turn, &main_tree)?,
    );
    Ok(Ok(Changes { touched, added }))
}

/// What the return `turn` changed, measured from the base its contract
/// names (`contract_base`), with the controller's own merges of main
/// accounted for, so the task's work across every revision of it is its
/// own and neither main's moves nor the branch it started on are:
///
/// - the mirror holds no such commit, or the return does not descend from
///   it (an older revision's work was dropped): from where the head meets
///   main, as a task whose contract names main's tip is measured anyway;
/// - no main newer than the contract's base was merged in: from that base;
/// - the contract's base was an older main commit and newer main came in:
///   from the main the head met, never the merge, which holds the task's
///   own earlier work;
/// - both have moved apart: from both ([`measured_across`]).
///
/// The local D6 seal reads the same two trees (`super::handoffs`: the
/// contract's base when unmerged, the merge's main side when merged).
pub(super) fn changes(
    mirror: &Path,
    contract_base: &str,
    turn: &GitTree<'_>,
    cas: Option<&ContextCas>,
    deadline: Instant,
) -> Result<Result<Changes, String>, String> {
    let head = turn.commit.as_str();
    let main_mb = meets_main(mirror, head, deadline)?;
    let known = holds_commit(mirror, contract_base, deadline)?
        && is_ancestor(mirror, contract_base, head, deadline)?;
    if !known || is_ancestor(mirror, &main_mb, contract_base, deadline)? {
        // Measured from main when the contract names a base this return
        // is not built on, and from that base when no newer main is in.
        let from = if known {
            contract_base
        } else {
            main_mb.as_str()
        };
        return measured_from(mirror, from, turn, cas, deadline);
    }
    if is_ancestor(mirror, contract_base, &main_mb, deadline)? {
        return measured_from(mirror, &main_mb, turn, cas, deadline);
    }
    measured_across(mirror, contract_base, &main_mb, turn, cas, deadline)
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
    // A return that does not descend from the base it was delivered on
    // commits no work of this delivery: the controller's own guard hands
    // back a conflicted merge's first parent as the head when its agent
    // returned the merge unchanged, and that parent's `.spawn/handoff.json`
    // is an earlier turn's however its blob differs from the merge's.
    if !is_ancestor(mirror, base, head, deadline)? {
        return Ok(RemoteReport::Refused(format!(
            "the returned commit {head} does not descend from its delivery's base {base}: \
             an unchanged conflicted return commits no resolution"
        )));
    }
    let turn = GitTree::new(mirror, head, cas.as_ref(), deadline);
    let delivered = GitTree::new(mirror, base, None, deadline);
    let draft = match fresh_draft(&turn, &delivered)? {
        Ok(draft) => draft,
        Err(why) => return Ok(RemoteReport::Refused(why)),
    };
    let contract_base = contracted.contract.base.commit.as_str();
    let changed = match changes(mirror, contract_base, &turn, cas.as_ref(), deadline)? {
        Ok(changed) => changed,
        Err(why) => return Ok(RemoteReport::Refused(why)),
    };
    let sealing = Sealing {
        task,
        contract: contracted.digest,
        commit: CommitId::new(head).map_err(|error| error.to_string())?,
        touched: changed.touched,
    };
    let (packet, _) = match seal(draft, sealing, &turn) {
        Ok(sealed) => sealed,
        Err(SealRefusal::Store(error)) => return Err(error),
        Err(refusal) => return Ok(RemoteReport::Refused(refusal.describe())),
    };
    let violations =
        invariants::check(&contracted.contract, &packet.touched, &changed.added, &turn)?;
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
