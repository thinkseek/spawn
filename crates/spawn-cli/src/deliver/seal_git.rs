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
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
use super::invariants::{self, REGISTRY, RegistryFile, Sources, Violation};
use super::seal::{
    CommitView, Entry, MAX_SEAL_BLOB_BYTES, SealRefusal, Sealing, fits, parse_draft, seal,
};
use super::stub::HANDOFF;
use crate::coord_store::cas::ContextCas;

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

/// How many scratch object directories this process has made.
static MERGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Where a write-free merge puts the objects it builds: a directory of
/// this process's own, whose `info/alternates` names the mirror's
/// objects, so git reads everything it needs from the mirror and writes
/// the tree it builds here. Removed whole when it is dropped, however the
/// run it was made for ended.
pub(super) struct MergeObjects {
    /// The directory git writes to (`GIT_OBJECT_DIRECTORY`).
    dir: PathBuf,
    /// The mirror's own objects, read through
    /// (`GIT_ALTERNATE_OBJECT_DIRECTORIES` and `info/alternates`).
    alternate: PathBuf,
}

impl MergeObjects {
    /// A scratch object directory reading `mirror`'s objects, made fresh:
    /// a path something already holds is never taken over.
    fn beside(mirror: &Path) -> Result<Self, String> {
        let alternate = std::fs::canonicalize(mirror.join("objects"))
            .map_err(|error| format!("the objects of {}: {error}", mirror.display()))?;
        let dir = loop {
            let seq = MERGE_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("spawn-merge-{}-{seq:x}", std::process::id()));
            match std::fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(format!("make {}: {error}", dir.display())),
            }
        };
        let made = std::fs::create_dir(dir.join("info")).and_then(|()| {
            let mut line = alternate.clone().into_os_string();
            line.push("\n");
            std::fs::write(dir.join("info").join("alternates"), line.as_encoded_bytes())
        });
        let objects = Self { dir, alternate };
        match made {
            Ok(()) => Ok(objects),
            Err(error) => Err(format!(
                "name {} as the objects of {}: {error}",
                objects.alternate.display(),
                objects.dir.display()
            )),
        }
    }
}

impl Drop for MergeObjects {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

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

/// Why a run that wrote past [`STDERR_BYTES_CAP`] is the host's own
/// error: its trouble could not be read whole, so nothing it ended with
/// is taken for an answer, however well it ended.
fn noisy(named: &str) -> String {
    format!("git {named} wrote more than {STDERR_BYTES_CAP} bytes to its standard error")
}

/// What one pipe of a run held: all of it, or more than its cap. The
/// drain's own answer, so a caller that reads it reads what the whole
/// pipe turned out to be and never a flag a fast run could outrun.
#[derive(Debug)]
enum ReadCap {
    /// Everything the pipe held, within the cap.
    Fit(Vec<u8>),
    /// More than the cap: nothing of it is handed over.
    Over,
}

/// `reader` read to its end, at most `cap` bytes; `over` is set, and
/// reading stops, past that ([`ReadCap::Over`]). What was read, where a
/// pipe that could not be read at all is an error of its own: a short
/// read is never taken for the whole of a run's output. The flag is only
/// how a run is stopped early; what it wrote is told from this answer.
fn read_capped(
    mut reader: impl std::io::Read,
    cap: usize,
    over: &AtomicBool,
) -> Result<ReadCap, String> {
    let mut bytes = Vec::new();
    let mut buffer = vec![0u8; CHUNK];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(ReadCap::Fit(bytes)),
            Ok(read) => {
                if bytes.len() + read > cap {
                    over.store(true, Ordering::Release);
                    return Ok(ReadCap::Over);
                }
                bytes.extend_from_slice(&buffer[..read]);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(format!("read git output: {error}")),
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
    /// What was read, handed over once the pipe ends, or why it could
    /// not be.
    pipe: Receiver<Result<ReadCap, String>>,
}

/// `reader` drained within `cap` on a thread of its own, so a git that
/// writes more than it may neither fills this process nor blocks on a pipe
/// nobody reads.
fn drain(reader: impl std::io::Read + Send + 'static, cap: usize) -> Drained {
    let over = Arc::new(AtomicBool::new(false));
    let (send, pipe) = sync_channel::<Result<ReadCap, String>>(1);
    let flag = Arc::clone(&over);
    std::thread::spawn(move || {
        let _ = send.send(read_capped(reader, cap, &flag));
    });
    Drained { over, pipe }
}

impl Drained {
    /// What was read, waited for until `until` only: a pipe a descendant
    /// of the run still holds open is never waited on past it.
    fn taken(&self, until: Instant) -> Option<Result<ReadCap, String>> {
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
/// there), and an error when `said` is set (more written to its standard
/// error than may be read: stopped there, and no answer is taken from it)
/// or when the deadline passes first (stopped there too). No run outlives
/// the deadline the collection gave it.
fn waited(
    child: &mut Child,
    named: &str,
    deadline: Instant,
    over: Option<&AtomicBool>,
    said: Option<&AtomicBool>,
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
        if said.is_some_and(|said| said.load(Ordering::Acquire)) {
            stop(child);
            return Err(noisy(named));
        }
        if over.is_some_and(|over| over.load(Ordering::Acquire)) {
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
    let ended = waited(
        &mut child,
        named,
        deadline,
        Some(out.over.as_ref()),
        Some(err.over.as_ref()),
    )?;
    let until = drain_by(deadline);
    let Some(read) = out.taken(until) else {
        return Err(format!(
            "git {named} left its output held open past its deadline"
        ));
    };
    // Over its cap is read from the drain's own answer, never from the
    // flag alone: a run that wrote past its cap and ended before
    // [`waited`] looked in on it again is over its cap, not a run that
    // ended well with nothing to show.
    let over = matches!(ended, Ended::Over) || matches!(read, Ok(ReadCap::Over));
    let read = match read {
        Ok(ReadCap::Fit(read)) => read,
        // Over its cap: what it wrote is not kept whatever the pipe did.
        Ok(ReadCap::Over) => Vec::new(),
        Err(why) => {
            if over {
                Vec::new()
            } else {
                return Err(format!("git {named}: {why}"));
            }
        }
    };
    // What it said is read as strictly as what it wrote, since a caller
    // may accept the status it ended with (a `merge-tree` conflict ends
    // 1): a standard error that could not be read, or that a descendant
    // still holds open, is the host's own error and no answer at all.
    // Past the standard error cap it is the host's error too, taken from
    // the drain's own answer and so never outrun by a run that wrote it
    // and was gone before [`waited`] looked in again. Past its output cap
    // the run is stopped and nothing of its standard error is read.
    let said = match err.taken(until) {
        Some(Ok(ReadCap::Over)) => return Err(noisy(named)),
        Some(Ok(ReadCap::Fit(said))) => said,
        Some(Err(_)) | None if over => Vec::new(),
        Some(Err(why)) => return Err(format!("git {named} stderr: {why}")),
        None => {
            return Err(format!(
                "git {named} left its stderr held open past its deadline"
            ));
        }
    };
    Ok(Run {
        ended: if over { Ended::Over } else { ended },
        out: read,
        err: said,
    })
}

/// `git --literal-pathspecs --git-dir <mirror> <arguments>` run as the
/// controller runs git, read only, read and waited for within `cap` and
/// `deadline` ([`piped`]). A git that could not run, or had no time left
/// to start, is an error too.
///
/// With `objects`, the run writes the objects it builds there and reads
/// the mirror's through it ([`MergeObjects`]), so a run that builds a
/// tree leaves the mirror exactly as it is. Neither git command clears
/// the environment (`spawn_host::git_command` sets `LC_ALL` and removes
/// `LANGUAGE`; [`crate::sources::controller_git`] adds the protocol
/// allowance and an empty standard input), so both variables reach git
/// as they are set here.
fn git_run(
    mirror: &Path,
    objects: Option<&MergeObjects>,
    arguments: &[&str],
    cap: usize,
    deadline: Instant,
) -> Result<Run, String> {
    let (named, mut command) = git_for(mirror, objects, arguments, deadline)?;
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("run git: {error}"))?;
    piped(child, named, cap, deadline).map_err(|why| format!("{why} in {}", mirror.display()))
}

/// The read-only controller git of `mirror` for `arguments`, and the name
/// of the subcommand a message says: a run with no time left to start is
/// an error here, before a process is made.
fn git_for<'a>(
    mirror: &Path,
    objects: Option<&MergeObjects>,
    arguments: &[&'a str],
    deadline: Instant,
) -> Result<(&'a str, Command), String> {
    let named = arguments.first().copied().unwrap_or_default();
    if Instant::now() >= deadline {
        return Err(format!(
            "git {named} in {} is not started: its deadline has passed",
            mirror.display()
        ));
    }
    let mut command = crate::sources::controller_git();
    command
        .arg("--literal-pathspecs")
        .arg("--git-dir")
        .arg(mirror)
        .args(arguments);
    if let Some(objects) = objects {
        command
            .env("GIT_OBJECT_DIRECTORY", &objects.dir)
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &objects.alternate);
    }
    Ok((named, command))
}

/// [`git_run`] with `ask` written to git's standard input, which is then
/// closed (`cat-file --batch-check` reads the names it is asked about
/// from there). Only requests small enough for a pipe's own buffer go
/// through here, so nothing waits on a git that never reads its input.
fn git_asked(
    mirror: &Path,
    arguments: &[&str],
    ask: &[u8],
    cap: usize,
    deadline: Instant,
) -> Result<Run, String> {
    use std::io::Write as _;

    let (named, mut command) = git_for(mirror, None, arguments, deadline)?;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("run git: {error}"))?;
    let Some(mut input) = child.stdin.take() else {
        stop(&mut child);
        return Err(format!("git {named} in {} took no input", mirror.display()));
    };
    // Written unbuffered, then closed before the run is waited for: git
    // reads to the end of its input and then answers.
    let asked = input.write_all(ask);
    drop(input);
    if let Err(error) = asked {
        stop(&mut child);
        return Err(format!("ask git {named} in {}: {error}", mirror.display()));
    }
    piped(child, named, cap, deadline).map_err(|why| format!("{why} in {}", mirror.display()))
}

/// [`git_run`]'s stdout: its whole output when it ended well, or
/// [`Bounded::Over`] when it wrote past `cap` (git stopped there). A run
/// that ended without success is an error, with what it said.
fn git_bytes(
    mirror: &Path,
    objects: Option<&MergeObjects>,
    arguments: &[&str],
    cap: usize,
    deadline: Instant,
) -> Result<Bounded, String> {
    let named = arguments.first().copied().unwrap_or_default();
    let run = git_run(mirror, objects, arguments, cap, deadline)?;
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

/// Whether `mirror` holds `commit` as a commit object, asked of
/// `git cat-file --batch-check`, which answers for the name it is given
/// and ends well whether or not the object is there: `commit` is `true`,
/// another kind of object or `<name> missing` is `false`, and anything
/// else — a name it finds ambiguous, a repository it cannot read, a
/// non-zero exit, a run past its cap — is the host's own error. A git
/// that failed is never read as a mirror that simply holds no such
/// commit: the seal of a contract whose base cannot be looked up waits
/// for a later pass.
pub(super) fn holds_commit(mirror: &Path, commit: &str, deadline: Instant) -> Result<bool, String> {
    let ask = format!("{commit}\n");
    let run = git_asked(
        mirror,
        &["cat-file", "--batch-check=%(objecttype)"],
        ask.as_bytes(),
        LISTING_BYTES_CAP,
        deadline,
    )?;
    let said = String::from_utf8_lossy(&run.out).trim().to_string();
    let asked = "cat-file --batch-check";
    match run.ended {
        Ended::Status(status) if status.success() => match said.as_str() {
            "commit" => Ok(true),
            "blob" | "tree" | "tag" => Ok(false),
            _ if said
                .strip_prefix(commit)
                .is_some_and(|rest| rest == " missing") =>
            {
                Ok(false)
            }
            other => Err(format!(
                "git {asked} {commit} in {} said {other:?}",
                mirror.display()
            )),
        },
        Ended::Status(status) => Err(format!(
            "git {asked} {commit} in {} ended {status}: {}",
            mirror.display(),
            run.said()
        )),
        Ended::Over => Err(format!(
            "git {asked} {commit} in {} wrote more than {LISTING_BYTES_CAP} bytes",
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
        None,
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
    let found = git_bytes(
        mirror,
        None,
        &["merge-base", a, b],
        LISTING_BYTES_CAP,
        deadline,
    )?
    .whole("merge-base", LISTING_BYTES_CAP)?;
    let commit = String::from_utf8_lossy(&found).trim().to_string();
    if is_object_name(&commit) {
        Ok(commit)
    } else {
        Err(format!("git merge-base of {a} and {b} said {commit:?}"))
    }
}

/// Whether `name` is an object name git wrote: 40 hex digits, or 64 of
/// them in a repository git keeps as sha256.
fn is_object_name(name: &str) -> bool {
    matches!(name.len(), 40 | 64) && name.bytes().all(|byte| byte.is_ascii_hexdigit())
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
    let (send, recv) = sync_channel::<Result<Vec<u8>, String>>(2);
    let blob = oid.to_string();
    std::thread::spawn(move || {
        let mut reader = stdout;
        let mut buffer = vec![0u8; CHUNK];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => return,
                Ok(read) => {
                    if send.send(Ok(buffer[..read].to_vec())).is_err() {
                        return;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                // Said in place of the rest: a blob read this far and no
                // further is never handed over as the whole of it.
                Err(error) => {
                    let _ = send.send(Err(format!("read git cat-file blob {blob}: {error}")));
                    return;
                }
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
            Ok(Ok(chunk)) => {
                total += chunk.len();
                if total > cap {
                    break Err(format!("blob {oid} is over {cap} bytes"));
                }
                sink(&chunk);
            }
            Ok(Err(why)) => break Err(why),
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
    match waited(&mut child, &named, deadline, None, None)? {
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

/// How a tree reaches the host's context store, where a contract's
/// protected lists are: open, there and not opened, or none at all. Told
/// apart because only the middle one is the host's own failure: a list
/// read through a store that could not be opened is an error the pass
/// tries again, never a violation its worker is refused for, and a host
/// with no store at all holds no such object to begin with.
#[derive(Clone, Copy)]
pub(crate) enum ContextAccess<'a> {
    /// The store, open.
    Open(&'a ContextCas),
    /// A store is configured and could not be opened: why.
    Unopened(&'a str),
    /// No store is there: every read of one is none.
    Absent,
}

/// Which of the three it is, and why when it is none: the open store
/// holds a `spawn_cas::Store`, which is no `Debug`, and nothing of its
/// insides belongs in a message.
impl std::fmt::Debug for ContextAccess<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Open(_) => out.write_str("Open(the context store)"),
            Self::Unopened(why) => write!(out, "Unopened({why:?})"),
            Self::Absent => out.write_str("Absent"),
        }
    }
}

/// The tree of one commit in a bare mirror, every git run of it bounded by
/// the deadline the collection gave.
pub(crate) struct GitTree<'a> {
    mirror: &'a Path,
    commit: String,
    /// The context store a protected list is read from.
    cas: ContextAccess<'a>,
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
        cas: ContextAccess<'a>,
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
            None,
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
    /// A protected list, from the context store a contract put it in: a
    /// store that is there and could not be opened is the host's own
    /// error, so the pass tries again instead of refusing the return for
    /// a list nobody could have read.
    fn object(&self, digest: &Sha256) -> Result<Option<Vec<u8>>, String> {
        match self.cas {
            ContextAccess::Open(cas) => cas.get(digest),
            ContextAccess::Absent => Ok(None),
            ContextAccess::Unopened(why) => Err(format!("open the context store: {why}")),
        }
    }

    /// The registry the commit holds. What the commit holds there is the
    /// worker's own ([`RegistryFile::Unreadable`]: none, no regular file,
    /// or larger than a seal reads); only git itself failing is an error.
    fn registry(&self) -> Result<RegistryFile, String> {
        let path = RepoPath::new(REGISTRY).map_err(|error| error.to_string())?;
        let commit = &self.commit;
        Ok(match self.find(&path)? {
            Some(Found::File { oid, size }) if fits(size, MAX_SEAL_BLOB_BYTES) => {
                RegistryFile::Bytes(read_blob(
                    self.mirror,
                    &oid,
                    MAX_SEAL_BLOB_BYTES,
                    self.deadline,
                )?)
            }
            Some(Found::File { size, .. }) => RegistryFile::Unreadable(format!(
                "`{REGISTRY}` is {size} bytes in the commit {commit}, over the \
                 {MAX_SEAL_BLOB_BYTES} a seal reads"
            )),
            Some(other) => RegistryFile::Unreadable(format!(
                "`{REGISTRY}` is {} in the commit {commit}, not a file",
                other.kind()
            )),
            None => RegistryFile::Unreadable(format!("the commit {commit} holds no `{REGISTRY}`")),
        })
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
#[derive(Debug)]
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
    cas: ContextAccess<'_>,
    deadline: Instant,
) -> Result<Result<Changes, String>, String> {
    let touched = match touched(
        mirror,
        None,
        from,
        &turn.commit,
        DIFF_TREE_BYTES_CAP,
        deadline,
    )? {
        Ok(touched) => touched,
        Err(why) => return Ok(Err(why)),
    };
    let before = GitTree::new(mirror, from, cas, deadline);
    let added = invariants::added(&touched, turn, &before)?;
    Ok(Ok(Changes { touched, added }))
}

/// What the controller's own merge of two commits builds: the merged
/// tree, and the paths the merge conflicts on.
struct Merged {
    tree: String,
    conflicted: BTreeSet<RepoPath>,
}

/// The merge of `main_mb` into the contract's base `contract_base` in
/// `mirror`, made again here and read only (`git merge-tree
/// --write-tree`, a real merge): the tree it builds goes to `objects` and
/// the mirror receives nothing. Exit 0 is a clean merge and exit 1 one
/// with conflicts, whose paths follow the tree (its own
/// `.spawn/handoff.json` left out, as a diff leaves it out); any other
/// status, more output than the cap, a name that is no repository path,
/// and a tree that is no object name are all the host's own error, since
/// this is the controller's own merge and no worker's return.
fn merge_tree(
    mirror: &Path,
    objects: &MergeObjects,
    contract_base: &str,
    main_mb: &str,
    deadline: Instant,
) -> Result<Merged, String> {
    let named = format!(
        "merge-tree of {contract_base} and {main_mb} in {}",
        mirror.display()
    );
    let run = git_run(
        mirror,
        Some(objects),
        &[
            "merge-tree",
            "--write-tree",
            "--name-only",
            "-z",
            contract_base,
            main_mb,
        ],
        DIFF_TREE_BYTES_CAP,
        deadline,
    )?;
    let clean = match run.ended {
        Ended::Status(status) if status.success() => true,
        Ended::Status(status) if status.code() == Some(1) => false,
        Ended::Status(status) => {
            return Err(format!("git {named} ended {status}: {}", run.said()));
        }
        Ended::Over => {
            return Err(format!(
                "git {named} wrote more than {DIFF_TREE_BYTES_CAP} bytes"
            ));
        }
    };
    // `<tree> NUL` alone when it merged clean; otherwise the conflicted
    // paths follow it and an empty name ends them, git's own
    // informational messages coming after that.
    let mut parts = run.out.split(|byte| *byte == 0);
    let tree = parts
        .next()
        .map(|part| String::from_utf8_lossy(part).trim().to_string())
        .unwrap_or_default();
    if !is_object_name(&tree) {
        return Err(format!("git {named} said {tree:?}"));
    }
    let mut conflicted = BTreeSet::new();
    if !clean {
        for part in parts {
            if part.is_empty() {
                break;
            }
            let text = std::str::from_utf8(part)
                .map_err(|_| format!("git {named} named a path that is not UTF-8"))?;
            if text == HANDOFF {
                continue;
            }
            let path = RepoPath::new(text)
                .map_err(|error| format!("git {named} named `{text}`: {error}"))?;
            conflicted.insert(path);
        }
    }
    Ok(Merged { tree, conflicted })
}

/// The paths in both `left` and `right`.
fn shared(left: &BTreeSet<RepoPath>, right: &BTreeSet<RepoPath>) -> BTreeSet<RepoPath> {
    left.intersection(right).cloned().collect()
}

/// What the return `turn` changed where its contract's base `contract_base`
/// and the main it met (`main_mb`) have diverged: the task started on a
/// branch ahead of main, and the controller merged a main that had moved
/// since into its work. What the task changed is what its return holds
/// over the merge of those two sides — the very merge the controller
/// made — so neither side's own changes are the task's, and two changes
/// to one file that merged cleanly (each side's own lines of it) are
/// neither. The merge is made again here and read only ([`merge_tree`]:
/// its tree goes to a scratch object directory, the mirror receives
/// nothing). A path the merge conflicts on holds no one merged side, so
/// it counts among the return's own changes. A file added is one neither
/// side holds a leaf at.
fn measured_across(
    mirror: &Path,
    contract_base: &str,
    main_mb: &str,
    turn: &GitTree<'_>,
    cas: ContextAccess<'_>,
    deadline: Instant,
) -> Result<Result<Changes, String>, String> {
    let head = turn.commit.as_str();
    let objects = MergeObjects::beside(mirror)?;
    let merged = merge_tree(mirror, &objects, contract_base, main_mb, deadline)?;
    let mut touched = match touched(
        mirror,
        Some(&objects),
        &merged.tree,
        head,
        DIFF_TREE_BYTES_CAP,
        deadline,
    )? {
        Ok(paths) => paths,
        Err(why) => return Ok(Err(why)),
    };
    touched.extend(merged.conflicted);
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
/// - the return does not descend from the contract's base (an older
///   revision's work was dropped): from where the head meets main, as a
///   task whose contract names main's tip is measured anyway;
/// - no main newer than the contract's base was merged in: from that base;
/// - the contract's base was an older main commit and newer main came in:
///   from the main the head met, never the merge, which holds the task's
///   own earlier work;
/// - both have moved apart: from both ([`measured_across`]).
///
/// A mirror that does not hold the contract's base as a commit is an
/// error, never a measurement from main instead: measured from main, a
/// branch tip's own work would be read as this task's and refused
/// outside its leases, and a fetch this pass still owes would be taken
/// for a base the task never had. The seal waits for a later pass.
///
/// The local D6 seal reads the same two trees (`super::handoffs`: the
/// contract's base when unmerged, the merge's main side when merged).
pub(super) fn changes(
    mirror: &Path,
    contract_base: &str,
    turn: &GitTree<'_>,
    cas: ContextAccess<'_>,
    deadline: Instant,
) -> Result<Result<Changes, String>, String> {
    let head = turn.commit.as_str();
    let main_mb = meets_main(mirror, head, deadline)?;
    if !holds_commit(mirror, contract_base, deadline)? {
        return Err(format!(
            "mirror {} does not hold contract base {contract_base}",
            mirror.display()
        ));
    }
    let built_on = is_ancestor(mirror, contract_base, head, deadline)?;
    if !built_on || is_ancestor(mirror, &main_mb, contract_base, deadline)? {
        // Measured from main when the contract names a base this return
        // is not built on, and from that base when no newer main is in.
        let from = if built_on {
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
    Refused(RemoteRefusal),
}

/// Why a contracted return's handoff was refused for good: its draft
/// alone, or the work it hands back. Never the host's trouble (a store, a
/// mirror, git), which is an error a later pass tries again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemoteRefusal {
    /// Only `.spawn/handoff.json` is at fault (missing, malformed, citing
    /// what the commit does not hold as a file, over its bounds, or holding
    /// credential-shaped text), and only once the returned commit was proven
    /// new work on its base that keeps every invariant of a contract it
    /// still names: the work stands and only the draft is rewritten.
    DraftOnly { detail: String },
    /// The work itself: no new commit on its base, more changes than may be
    /// read, a broken invariant, a contract revised since, or a forged blob.
    WorkInvalid { detail: String },
}

impl RemoteRefusal {
    /// What a person and the agent are told.
    pub(crate) fn detail(&self) -> &str {
        match self {
            Self::DraftOnly { detail } | Self::WorkInvalid { detail } => detail,
        }
    }
}

/// [`RemoteRefusal::WorkInvalid`] for `detail`.
fn work_invalid(detail: String) -> RemoteReport {
    RemoteReport::Refused(RemoteRefusal::WorkInvalid { detail })
}

/// [`RemoteRefusal::DraftOnly`] for `detail`.
fn draft_only(detail: String) -> RemoteReport {
    RemoteReport::Refused(RemoteRefusal::DraftOnly { detail })
}

/// What the return of task `task`'s remote agent at `head` (in the source's
/// `mirror`, fetched), delivered on `base`, reports: prose when the task
/// has no contract; otherwise its `.spawn/handoff.json` in `head`, written
/// for this delivery (`fresh_draft`: never the one `base` held), sealed
/// under the task's latest contract against `head`'s tree, checked for
/// credential-shaped text, or why not. The work is judged before its draft:
/// a head that is no new work on `base`, or whose changes break the
/// contract's path-only invariants, is [`RemoteRefusal::WorkInvalid`]
/// whatever its draft holds, so a draft refusal
/// ([`RemoteRefusal::DraftOnly`]) always stands on work that kept its
/// contract. Only then are the sealed packet and the blobs it cites kept in
/// the context store of the host whose workspaces are under `root`, pinned
/// under `task`, when there is one. An error (the ledger, a base not known,
/// the mirror's hold until `deadline`, git, a store) is the host's: the
/// collection tries again on a later pass.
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
        return Ok(work_invalid(format!(
            "the returned commit {head} is its delivery's base: a contracted task commits a new \
             `{HANDOFF}` with its work for each delivery"
        )));
    }
    let opened = context_store(root);
    // A store this host could not open is the host's own failure, however
    // it failed: a mount that is gone, a path that is no store, one that
    // cannot be read. The protected lists read through it are then errors
    // a later pass tries again, never a violation its worker is refused
    // for — a return is never thrown away because the host lost its
    // store. Only a reader with no store to speak of
    // ([`ContextAccess::Absent`]: the base this return was delivered on,
    // a feature slice, a unit test's tree) reads every object as none.
    let cas = match &opened {
        Ok(cas) => ContextAccess::Open(cas),
        Err(why) => ContextAccess::Unopened(why.as_str()),
    };
    let _hold = crate::sources::hold_safe_mirror_within(mirror, deadline)
        .map_err(|error| error.to_string())?;
    // A return that does not descend from the base it was delivered on
    // commits no work of this delivery: the controller's own guard hands
    // back a conflicted merge's first parent as the head when its agent
    // returned the merge unchanged, and that parent's `.spawn/handoff.json`
    // is an earlier turn's however its blob differs from the merge's.
    if !is_ancestor(mirror, base, head, deadline)? {
        return Ok(work_invalid(format!(
            "the returned commit {head} does not descend from its delivery's base {base}: \
             an unchanged conflicted return commits no resolution"
        )));
    }
    let turn = GitTree::new(mirror, head, cas, deadline);
    let contract_base = contracted.contract.base.commit.as_str();
    let changed = match changes(mirror, contract_base, &turn, cas, deadline)? {
        Ok(changed) => changed,
        Err(why) => return Ok(work_invalid(why)),
    };
    // The work answers to its contract before its draft is read: a return
    // that breaks an invariant is refused as work, never as a draft.
    let violations = invariants::check(
        &contracted.contract,
        &changed.touched,
        &changed.added,
        &turn,
    )?;
    if !violations.is_empty() {
        return Ok(work_invalid(
            violations
                .iter()
                .map(Violation::describe)
                .collect::<Vec<_>>()
                .join("; "),
        ));
    }
    let delivered = GitTree::new(mirror, base, ContextAccess::Absent, deadline);
    let draft = match fresh_draft(&turn, &delivered)? {
        Ok(draft) => draft,
        Err(why) => return Ok(draft_only(why)),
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
        // Work under a contract revised since, or a blob the store does not
        // hold intact, is no draft a rewrite mends.
        Err(refusal @ (SealRefusal::StaleContract { .. } | SealRefusal::Forged { .. })) => {
            return Ok(work_invalid(refusal.describe()));
        }
        Err(
            refusal @ (SealRefusal::Draft(_)
            | SealRefusal::Missing(_)
            | SealRefusal::NotBlob { .. }
            | SealRefusal::TooLarge { .. }
            | SealRefusal::Packet(_)),
        ) => return Ok(draft_only(refusal.describe())),
    };
    // Refused before anything is kept: the store never holds such text.
    if let Err(error) = spawn_postgres::credential_free("handoff", &packet) {
        return Ok(draft_only(error.to_string()));
    }
    if let ContextAccess::Open(cas) = cas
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
    objects: Option<&MergeObjects>,
    from: &str,
    head: &str,
    cap: usize,
    deadline: Instant,
) -> Result<Result<BTreeSet<RepoPath>, String>, String> {
    let read = git_bytes(
        mirror,
        objects,
        &[
            "diff-tree",
            "-r",
            "-z",
            "--no-commit-id",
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
    let registry = GitTree::new(mirror, commit, ContextAccess::Absent, deadline)
        .read_file(&path)
        .ok()??;
    feature_slice(&registry, leases)
}
