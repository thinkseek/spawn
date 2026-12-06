//! Agents' branches published to their mission's source for the integrator
//! to land (docs/storage.md, "Published for landing").
//!
//! A checkpoint marks its branch dirty; a background thread pushes the
//! branch's head as it is then, `refs/heads/<agent>` to the source's
//! `refs/heads/spawn/<agent>`, at most once per [`INTERVAL`] per branch, so a
//! burst of checkpoints costs one push and the Bridge's loop never waits on
//! the network. A push carries the head, so pushes that never happened in
//! between lose nothing. It is never forced: a rejection means
//! `spawn/<agent>` is not an ancestor of the head (a rewritten branch), which
//! is reported, not overwritten. A push
//! that failed (an unreachable source) is retried with a growing pause.
//!
//! **One pusher per source, for the life of the process** ([`shared`]).
//! Every store a process builds (the Bridge's, and the one-shot stores the
//! dispatcher and the integrator build for a merge of main or a set-aside)
//! queues its pushes on the same pusher, so a source has one queue and one
//! background thread per process however many merges it sees: a pusher per
//! merge left one parked thread behind per merge (issue #12). A change that
//! must be published before its caller goes on is pushed at once on the
//! caller's thread ([`Pusher::push_now`]), never beside a push of the same
//! branch on the background thread; one that fails stays queued and the
//! background thread retries it, with the same growing pause (issue #8).
//! Nothing is dropped from the queue but a push that succeeded or that the
//! source refused.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use crate::sources::MirrorHold;

/// Least time between two pushes of one branch.
pub(crate) const INTERVAL: Duration = Duration::from_secs(5);

/// Pause after a first failed push; it doubles per failure up to
/// [`MAX_RETRY`].
const RETRY: Duration = Duration::from_secs(5);

/// Longest pause between retries.
const MAX_RETRY: Duration = Duration::from_mins(5);

/// Longest wait for a push of the same branch already under way before
/// [`Pusher::push_now`] or [`Pusher::flush`] goes ahead anyway.
const IN_FLIGHT_WAIT: Duration = Duration::from_secs(30);

/// What one push did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Pushed {
    /// The source has the head (or already had it).
    Done,
    /// The source refused: `spawn/<agent>` is not an ancestor of the head.
    Rejected(String),
    /// The receiving side answered and refused the ref (`[remote
    /// rejected]`: a hook declined it, its lock was held, its pack did not
    /// unpack): this push is over, and may pass on a retry.
    RemoteRejected(String),
    /// The push could not run or reach the source, or ended with no answer
    /// for the ref (`[remote failure]`).
    Failed(String),
}

/// Ref an agent's branch is pushed to on the source.
pub(crate) fn pushed_ref(branch: &str) -> String {
    format!("refs/heads/spawn/{branch}")
}

/// Push one branch's head from a mirror to its source, without force.
pub(crate) fn push_branch(mirror: &Path, source: &str, branch: &str) -> Pushed {
    let refspec = format!("refs/heads/{branch}:{}", pushed_ref(branch));
    push_refspec(mirror, source, &refspec)
}

/// The longest a node's returned head is pushed for (AR-5C collection,
/// [`push_commit_bounded`]): past it the push and everything it started are
/// killed, and its outcome is read from the source's branch.
pub(crate) const REMOTE_RETURN_PUSH_TIMEOUT: Duration = Duration::from_mins(1);

/// The longest a bounded command's output is read for once the command
/// ended or was killed ([`output_within`]): a process that left its group
/// (a detached helper) may hold its pipes open, and is never waited for.
const PIPE_DRAIN: Duration = Duration::from_secs(5);

/// The longest one read of a source by a collector settling a return runs
/// for (AR-5C: the clone of a missing mirror, the fetch of `spawn/<agent>`,
/// its `ls-remote`, the fetch of a bundle's base; [`git_bounded`]): past it git and everything it
/// started are killed, and the read is an error, tried again on a later
/// pass, so an unanswering source never stalls a collection.
pub(crate) const REMOTE_RETURN_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a collector's reservation of a publication holds every other
/// collector off (AR-5C, `spawn_remote_return_locks`): the push's bound
/// and three reads of the source (the clone of a missing mirror, the two
/// reads of the branch after the push), each with its pipes' drain, and a
/// margin past them.
pub(crate) const REMOTE_RETURN_HOLD: Duration = Duration::from_mins(3);

const _: () = assert!(
    REMOTE_RETURN_HOLD.as_secs()
        >= REMOTE_RETURN_PUSH_TIMEOUT.as_secs()
            + PIPE_DRAIN.as_secs()
            + 3 * (REMOTE_RETURN_PROBE_TIMEOUT.as_secs() + PIPE_DRAIN.as_secs())
            + 30
);

/// Why [`git_bounded`] gave no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unanswered {
    /// It ran past its time: it and everything it started were killed and
    /// reaped. A source that does not answer one read is not asked again
    /// in the same pass.
    TimedOut(String),
    /// It could not run, or ended without success: what it said.
    Failed(String),
}

impl std::fmt::Display for Unanswered {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::TimedOut(why) | Self::Failed(why)) = self;
        formatter.write_str(why)
    }
}

/// `git` with `arguments`, run as [`crate::sources::git`] runs it
/// ([`crate::sources::controller_git`]), for at most `timeout`
/// ([`output_within`]): its stdout, trimmed. Past `timeout` git and
/// everything it started (a transport helper, a local `upload-pack`) are
/// killed and reaped ([`Unanswered::TimedOut`]); a git that could not run
/// or ended without success is [`Unanswered::Failed`].
pub(crate) fn git_bounded(arguments: &[&str], timeout: Duration) -> Result<String, Unanswered> {
    let mut command = crate::sources::controller_git();
    command.args(arguments);
    let verb = git_verb(arguments);
    let output =
        output_within(command, timeout, PIPE_DRAIN).map_err(|unfinished| match unfinished {
            Unfinished::TimedOut(why) => Unanswered::TimedOut(format!("git {verb}: {why}")),
            Unfinished::NotRun(why) => Unanswered::Failed(format!("git {verb}: {why}")),
        })?;
    if !output.status.success() {
        return Err(Unanswered::Failed(format!(
            "git {verb}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// The subcommand `arguments` run (`fetch`, `ls-remote`), past a leading
/// `--git-dir <dir>`, for what a failure says.
fn git_verb<'a>(arguments: &[&'a str]) -> &'a str {
    match arguments {
        ["--git-dir", _, verb, ..] | [verb, ..] => verb,
        [] => "",
    }
}

/// A bounded push that ran past its time ([`push_commit_bounded`]): it and
/// everything it started on this host were killed and reaped, but a source
/// elsewhere (ssh, https) may still take what it was sent, so only the
/// source's branch tells whether it landed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TimedOut(pub(crate) String);

/// Push `commit` (a full id the mirror holds) from `mirror` to the source's
/// `spawn/<branch>`, without force, within `timeout`: [`Pushed::Rejected`]
/// when the branch is not an ancestor of it (AR-5C: a node's returned work
/// on a branch that moved meanwhile). Past `timeout` git and everything it
/// started (its process group: a local `receive-pack`, a hook, a transport
/// helper) are killed and reaped before [`TimedOut`] says so, so nothing of
/// the push runs on here once this returns.
pub(crate) fn push_commit_bounded(
    mirror: &Path,
    source: &str,
    commit: &str,
    branch: &str,
    timeout: Duration,
) -> Result<Pushed, TimedOut> {
    let refspec = format!("{commit}:{}", pushed_ref(branch));
    push_refspec_within(mirror, source, &refspec, Some(timeout), &[])
}

/// Whether `commit` is exactly one lowercase SHA-1 commit id, never a ref or
/// a refspec fragment handed to `git push`.
fn full_commit_id(commit: &str) -> bool {
    commit.len() == 40
        && commit
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Archive a replaced unrelated tip at `archive_ref`, without force, within
/// `timeout`. Only the dedicated unrelated-history archive namespace is
/// accepted; both the commit id and the complete ref are validated before a
/// refspec is built, so this can never be redirected at another source ref.
pub(crate) fn archive_commit_ref_bounded(
    mirror: &Path,
    source: &str,
    commit: &str,
    archive_ref: &str,
    timeout: Duration,
) -> Result<Pushed, TimedOut> {
    const PREFIX: &str = "refs/archive/unrelated-replaced/spawn/";
    if !archive_ref.starts_with(PREFIX) {
        return Ok(Pushed::Rejected(format!(
            "refusing to archive outside {PREFIX}: {archive_ref}"
        )));
    }
    if !full_commit_id(commit) {
        return Ok(Pushed::Rejected(format!(
            "refusing to archive an invalid commit id: {commit}"
        )));
    }
    let clean = crate::sources::controller_git()
        .args(["check-ref-format", archive_ref])
        .output();
    match clean {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            return Ok(Pushed::Rejected(format!(
                "refusing to archive at an invalid ref {archive_ref}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Err(error) => return Ok(Pushed::Failed(format!("run git check-ref-format: {error}"))),
    }
    let refspec = format!("{commit}:{archive_ref}");
    push_refspec_within(mirror, source, &refspec, Some(timeout), &[])
}

/// Replace `spawn/<branch>` with `commit` only if its remote tip is still
/// `expected_old_tip`, within `timeout`. The old tip must be an exact full
/// lowercase commit id; the lease makes a concurrent replacement a refusal,
/// never an overwrite. The caller archives an unrelated old tip before this.
pub(crate) fn push_commit_with_lease_bounded(
    mirror: &Path,
    source: &str,
    commit: &str,
    branch: &str,
    expected_old_tip: &str,
    timeout: Duration,
) -> Result<Pushed, TimedOut> {
    if !full_commit_id(expected_old_tip) {
        return Ok(Pushed::Rejected(format!(
            "refusing a force-with-lease whose expected tip is not 40 lowercase hex: \
             {expected_old_tip}"
        )));
    }
    let remote = pushed_ref(branch);
    let lease = format!("--force-with-lease={remote}:{expected_old_tip}");
    let refspec = format!("{commit}:{remote}");
    push_refspec_within(mirror, source, &refspec, Some(timeout), &[lease.as_str()])
}

/// Force-push a dedicated `refs/spawn/*` reference from `mirror` to `source`.
/// Refuses any target outside `refs/spawn/` so `refs/heads/*` is never overwritten.
pub(crate) fn push_ref(mirror: &Path, source: &str, local_ref: &str, remote_ref: &str) -> Pushed {
    if !remote_ref.starts_with("refs/spawn/") {
        return Pushed::Rejected(format!("refusing to push non-spawn ref {remote_ref}"));
    }
    let refspec = format!("+{local_ref}:{remote_ref}");
    push_refspec(mirror, source, &refspec)
}

/// Push `commit` (a full id the mirror holds) from a mirror its caller
/// holds (`hold`) to the source's `spawn/<branch>`, without force, as
/// [`push_commit_bounded`] does, unbounded: the commit its caller read
/// under that hold is the one pushed, never what the branch moved to since.
pub(crate) fn push_commit_held(
    hold: &MirrorHold,
    mirror: &Path,
    source: &str,
    commit: &str,
    branch: &str,
) -> Pushed {
    let refspec = format!("{commit}:{}", pushed_ref(branch));
    push_refspec_held(hold, mirror, source, &refspec, None, &[])
        .unwrap_or_else(|TimedOut(why)| Pushed::Failed(why))
}

fn push_refspec(mirror: &Path, source: &str, refspec: &str) -> Pushed {
    push_refspec_within(mirror, source, refspec, None, &[])
        .unwrap_or_else(|TimedOut(why)| Pushed::Failed(why))
}

/// `git push` of `refspec` from `mirror` to `source`, for at most
/// `timeout` when one is given ([`output_within`]): [`TimedOut`] past it.
/// Pushed from only while `mirror` is a mirror of its own, held so no
/// publication swaps it meanwhile ([`crate::sources::hold_safe_mirror`]):
/// a link, one inside it, or a lock that cannot be taken fails the push
/// before git runs. A bounded push waits for that lock within its bound
/// ([`crate::sources::hold_safe_mirror_within`]), and git has what is
/// left of it: a lock held past the bound, or one that took all of it, is
/// [`Pushed::Failed`] (git never ran, so nothing can have landed; the push
/// is tried again), never a wait past the bound.
fn push_refspec_within(
    mirror: &Path,
    source: &str,
    refspec: &str,
    timeout: Option<Duration>,
    extra_args: &[&str],
) -> Result<Pushed, TimedOut> {
    // Not a source git may be given: no push can ever succeed, so it is not
    // retried.
    if let Err(error) = crate::sources::MissionSource::parse(source) {
        return Ok(Pushed::Rejected(error));
    }
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    let taken = match deadline {
        Some(deadline) => crate::sources::hold_safe_mirror_within(mirror, deadline),
        None => crate::sources::hold_safe_mirror(mirror),
    };
    let hold = match taken {
        Ok(hold) => hold,
        Err(error) => return Ok(Pushed::Failed(error.to_string())),
    };
    let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
    if left == Some(Duration::ZERO) {
        return Ok(Pushed::Failed(
            "the wait for the mirror's lock took the push's whole bound: not pushed".to_string(),
        ));
    }
    push_refspec_held(&hold, mirror, source, refspec, left, extra_args)
}

/// [`push_refspec_within`] from a mirror its caller holds (`_hold`).
fn push_refspec_held(
    _hold: &MirrorHold,
    mirror: &Path,
    source: &str,
    refspec: &str,
    timeout: Option<Duration>,
    extra_args: &[&str],
) -> Result<Pushed, TimedOut> {
    if let Err(error) = crate::sources::MissionSource::parse(source) {
        return Ok(Pushed::Rejected(error));
    }
    let mut command = crate::sources::controller_git();
    command
        .arg("--git-dir")
        .arg(mirror)
        .args(["push", "--porcelain"])
        .args(extra_args)
        .args(["--", source, refspec]);
    let output = match timeout {
        Some(timeout) => output_within(command, timeout, PIPE_DRAIN),
        None => command
            .output()
            .map_err(|error| Unfinished::NotRun(format!("run git: {error}"))),
    };
    let output = match output {
        Ok(output) => output,
        Err(Unfinished::NotRun(why)) => return Ok(Pushed::Failed(why)),
        Err(Unfinished::TimedOut(why)) => return Err(TimedOut(why)),
    };
    Ok(porcelain(&output))
}

/// What an ended `git push --porcelain` (its `output`) did.
fn porcelain(output: &Output) -> Pushed {
    if output.status.success() {
        return Pushed::Done;
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    porcelain_refused(&String::from_utf8_lossy(&output.stdout), &stderr)
}

/// What a failed `git push --porcelain` said: its stdout and `stderr`.
/// `--porcelain` flags a ref that was not pushed with `!`, the line's
/// fields split by tabs (flag, `from:to`, summary), and the summary is
/// never translated; git runs in the C locale besides (`controller_git`),
/// so the stderr quoted with it is git's own English on any host. Only the
/// summary field is read, and only its bracketed word (a ref named like a
/// summary, or a reason in parentheses, decides nothing): `[rejected]` is
/// git's own refusal, `spawn/<agent>` not an ancestor of the head (a
/// rewritten branch); `[remote rejected]` the receiving side's answer
/// refusing the ref (a hook, a ref lock another push held), which may pass
/// on a retry (issue #8). Anything else (`[remote failure]`, a ref never
/// answered, no flagged line) is a failure.
fn porcelain_refused(stdout: &str, stderr: &str) -> Pushed {
    let Some(raw) = stdout.lines().find(|line| line.starts_with('!')) else {
        return Pushed::Failed(stderr.to_string());
    };
    let line = raw.replace('\t', " ").trim().to_string();
    let summary = raw.split('\t').nth(2).unwrap_or("").trim();
    let says = |word: &str| {
        summary
            .strip_prefix(word)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    };
    if says("[rejected]") {
        Pushed::Rejected(line)
    } else if says("[remote rejected]") {
        Pushed::RemoteRejected(format!("{line}: {stderr}"))
    } else {
        Pushed::Failed(format!("{line}: {stderr}"))
    }
}

/// Why a bounded command gave no output ([`output_within`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Unfinished {
    /// It could not be started or waited for.
    NotRun(String),
    /// It ran past its time and was killed with its process group.
    TimedOut(String),
}

/// `command`'s output, run in a process group of its own for at most
/// `timeout`: past it the whole group is killed and the child reaped before
/// [`Unfinished::TimedOut`] says so. The group is killed however the
/// command ends, so nothing it started in it outlives it. The child is
/// watched without being reaped (`waitid` with `WNOWAIT`) until its group
/// is killed: its pid, and so its group's id, stays its own meanwhile, so
/// the kill never reaches a process that took the id over. Its stdout and
/// stderr are read on threads of their own, so a full pipe never stalls
/// it, and for at most `drain` once it ended ([`gather`]): a process that
/// left the group may hold them open.
fn output_within(
    mut command: Command,
    timeout: Duration,
    drain: Duration,
) -> Result<Output, Unfinished> {
    use rustix::process::{WaitId, WaitIdOptions};
    use std::os::unix::process::CommandExt as _;
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|error| Unfinished::NotRun(format!("run git: {error}")))?;
    let group = rustix::process::Pid::from_child(&child);
    let (sender, pipes) = std::sync::mpsc::channel();
    read_pipe(child.stdout.take(), Stream::Stdout, sender.clone());
    read_pipe(child.stderr.take(), Stream::Stderr, sender);
    let deadline = Instant::now() + timeout;
    let watch = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    let stopped = loop {
        match rustix::process::waitid(WaitId::Pid(group), watch) {
            Ok(Some(_)) => break None,
            Ok(None) if Instant::now() >= deadline => {
                let why = format!("push timed out after {} s", timeout.as_secs());
                break Some(Unfinished::TimedOut(why));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => break Some(Unfinished::NotRun(format!("wait for git: {error}"))),
        }
    };
    let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    let _ = child.kill();
    let status = child.wait();
    let (stdout, stderr) = gather(&pipes, Instant::now() + drain);
    if let Some(stopped) = stopped {
        return Err(stopped);
    }
    let status = status.map_err(|error| Unfinished::NotRun(format!("wait for git: {error}")))?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Which of a command's pipes [`read_pipe`] read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stream {
    Stdout,
    Stderr,
}

/// Everything `pipe` gives until it closes, read on a thread of its own and
/// sent as `stream`'s once it closed.
fn read_pipe(
    pipe: Option<impl Read + Send + 'static>,
    stream: Stream,
    sender: std::sync::mpsc::Sender<(Stream, Vec<u8>)>,
) {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        let _ = sender.send((stream, bytes));
    });
}

/// The stdout and stderr [`read_pipe`] sends on `pipes`, each as much as
/// came before `deadline`: a pipe still open then (a process that left the
/// command's group holds it) is given up as empty, its thread left to end
/// whenever the pipe closes.
fn gather(
    pipes: &std::sync::mpsc::Receiver<(Stream, Vec<u8>)>,
    deadline: Instant,
) -> (Vec<u8>, Vec<u8>) {
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    for _ in 0..2 {
        let left = deadline.saturating_duration_since(Instant::now());
        match pipes.recv_timeout(left) {
            Ok((Stream::Stdout, bytes)) => stdout = bytes,
            Ok((Stream::Stderr, bytes)) => stderr = bytes,
            Err(_) => break,
        }
    }
    (stdout, stderr)
}

type PushFn = dyn Fn(&Path, &str, &str) -> Pushed + Send + Sync;

/// A branch of one mirror.
type Key = (PathBuf, String);

/// A branch waiting for its push.
struct Entry {
    source: String,
    due: Instant,
    failures: u32,
}

#[derive(Default)]
struct State {
    dirty: HashMap<Key, Entry>,
    /// When each branch was last pushed.
    last: HashMap<Key, Instant>,
    /// Branches whose rejection was reported, until a push succeeds.
    warned: HashSet<Key>,
    /// Branches being pushed now, on the background thread or a caller's:
    /// two pushes of one branch never race for its ref.
    pushing: HashSet<Key>,
    /// Background threads started: one per pusher, ever.
    threads: usize,
    started: bool,
}

#[cfg(test)]
impl State {
    /// Whether `key` is owed a push: queued, or being pushed now. A push
    /// leaves the queue when it starts and comes back only if it failed.
    fn owes(&self, key: &Key) -> bool {
        self.dirty.contains_key(key) || self.pushing.contains(key)
    }
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    push: Box<PushFn>,
    interval: Duration,
    retry: Duration,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Record what a push did: a failure comes back after a pause.
    fn settle(&self, key: Key, entry: &Entry, pushed: Pushed) {
        let mut state = self.lock();
        let (mirror, branch) = (&key.0, &key.1);
        match pushed {
            Pushed::Done => {
                state.warned.remove(&key);
            }
            Pushed::Rejected(why) => {
                if state.warned.insert(key.clone()) {
                    eprintln!(
                        "sources: {} refused {branch} from {}; another writer moved it, \
                         not overwritten: {why}",
                        entry.source,
                        mirror.display()
                    );
                }
            }
            Pushed::RemoteRejected(why) | Pushed::Failed(why) => {
                let failures = entry.failures + 1;
                let pause = self
                    .retry
                    .saturating_mul(1 << (failures - 1).min(10))
                    .min(MAX_RETRY.max(self.retry));
                if failures == 1 {
                    eprintln!(
                        "sources: could not push {branch} to {}, retrying: {why}",
                        entry.source
                    );
                }
                let due = Instant::now() + pause;
                state
                    .dirty
                    .entry(key)
                    .and_modify(|waiting| {
                        waiting.failures = waiting.failures.max(failures);
                        waiting.due = waiting.due.max(due);
                    })
                    .or_insert(Entry {
                        source: entry.source.clone(),
                        due,
                        failures,
                    });
            }
        }
    }

    /// The background thread: push what is due, sleep until the next.
    ///
    /// It never returns, by design: its pusher is the process's for its
    /// source ([`shared`]) and lives as long as the process, so there is
    /// one such thread per source, not one per store.
    fn run(&self) {
        loop {
            let batch: Vec<(Key, Entry)> = {
                let mut state = self.lock();
                loop {
                    let now = Instant::now();
                    // A branch a caller is pushing now waits for that push.
                    let due: Vec<Key> = state
                        .dirty
                        .iter()
                        .filter(|(key, entry)| entry.due <= now && !state.pushing.contains(*key))
                        .map(|(key, _)| key.clone())
                        .collect();
                    if !due.is_empty() {
                        let batch: Vec<(Key, Entry)> = due
                            .into_iter()
                            .filter_map(|key| state.dirty.remove_entry(&key))
                            .collect();
                        for (key, _) in &batch {
                            state.last.insert(key.clone(), now);
                            state.pushing.insert(key.clone());
                        }
                        break batch;
                    }
                    // A branch a caller is pushing is looked at again when
                    // that push ends: it wakes this thread.
                    let wait = state
                        .dirty
                        .iter()
                        .filter(|(key, _)| !state.pushing.contains(*key))
                        .map(|(_, entry)| entry.due.saturating_duration_since(now))
                        .min()
                        .unwrap_or(Duration::from_mins(1));
                    state = self
                        .wake
                        .wait_timeout(state, wait)
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .0;
                }
            };
            for (key, entry) in batch {
                let pushed = (self.push)(&key.0, &entry.source, &key.1);
                self.settle(key.clone(), &entry, pushed);
                self.lock().pushing.remove(&key);
                self.wake.notify_all();
            }
        }
    }
}

/// Coalescing background pusher of agents' branches.
pub(crate) struct Pusher {
    shared: Arc<Shared>,
}

/// The process's pusher for `source`, made on first use and kept until the
/// process ends. Every store of the process pushes `source`'s branches
/// through it (see the module documentation).
pub(crate) fn shared(source: &str) -> Arc<Pusher> {
    let mut pushers = pushers()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Arc::clone(
        pushers
            .entry(source.to_string())
            .or_insert_with(|| Arc::new(Pusher::new())),
    )
}

/// Push what waits on every pusher of the process ([`Pusher::flush`]): a
/// process that ends cleanly leaves nothing behind. How many pushes failed.
pub(crate) fn flush_shared() -> usize {
    let all: Vec<Arc<Pusher>> = pushers()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .cloned()
        .collect();
    all.iter().map(|pusher| pusher.flush()).sum()
}

fn pushers() -> &'static Mutex<HashMap<String, Arc<Pusher>>> {
    static PUSHERS: OnceLock<Mutex<HashMap<String, Arc<Pusher>>>> = OnceLock::new();
    PUSHERS.get_or_init(Mutex::default)
}

impl Pusher {
    /// Pusher that runs `git push`.
    pub(crate) fn new() -> Self {
        Self::with(Box::new(push_branch), INTERVAL, RETRY)
    }

    /// Pusher over another push function and timing, for tests.
    pub(crate) fn with(push: Box<PushFn>, interval: Duration, retry: Duration) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State::default()),
                wake: Condvar::new(),
                push,
                interval,
                retry,
            }),
        }
    }

    /// The branch moved: push its head soon. A branch pushed less than the
    /// interval ago waits for the rest of it; one already waiting keeps its
    /// time (and its retry pause).
    pub(crate) fn mark(&self, mirror: &Path, source: &str, branch: &str) {
        let key = (mirror.to_path_buf(), branch.to_string());
        let mut state = self.shared.lock();
        let now = Instant::now();
        let due = state
            .last
            .get(&key)
            .map_or(now, |at| (*at + self.shared.interval).max(now));
        state.dirty.entry(key).or_insert(Entry {
            source: source.to_string(),
            due,
            failures: 0,
        });
        self.start_thread(&mut state);
        drop(state);
        self.shared.wake.notify_all();
    }

    /// The background thread, started once, by the first push queued.
    fn start_thread(&self, state: &mut State) {
        if state.started {
            return;
        }
        state.started = true;
        let shared = Arc::clone(&self.shared);
        let spawned = std::thread::Builder::new()
            .name("spawn-push".to_string())
            .spawn(move || shared.run());
        match spawned {
            Ok(_) => state.threads += 1,
            Err(error) => {
                state.started = false;
                eprintln!("sources: no pusher thread: {error}");
            }
        }
    }

    /// Background threads this pusher started: at most one, however many
    /// pushes it was given.
    #[cfg(test)]
    pub(crate) fn threads(&self) -> usize {
        self.shared.lock().threads
    }

    /// Whether `branch` of `mirror` is still owed a push: one waits (a new
    /// one, or a failed one's retry) or one is under way. A retry the
    /// background thread is making has left the queue but is not done: it
    /// may fail and wait again.
    #[cfg(test)]
    pub(crate) fn waiting(&self, mirror: &Path, branch: &str) -> bool {
        self.shared
            .lock()
            .owes(&(mirror.to_path_buf(), branch.to_string()))
    }

    /// Wait until `branch` of `mirror` is owed no push ([`Self::waiting`]):
    /// its last push is done or refused. Woken by the end of every push,
    /// never by a clock; `false` when that has not happened within `limit`.
    #[cfg(test)]
    pub(crate) fn settled(&self, mirror: &Path, branch: &str, limit: Duration) -> bool {
        let key = (mirror.to_path_buf(), branch.to_string());
        let (state, _) = self
            .shared
            .wake
            .wait_timeout_while(self.shared.lock(), limit, |state| state.owes(&key))
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !state.owes(&key)
    }

    /// Push `branch`'s head now, on this thread, after a push of it already
    /// under way, and say what it did: a change its caller must have
    /// published (a merge of main) is not left to the interval. What waited
    /// for the branch is taken by this push. A push that failed is not
    /// dropped: the branch waits again, with its pause, and the background
    /// thread retries it until it is done or refused.
    pub(crate) fn push_now(&self, mirror: &Path, source: &str, branch: &str) -> Pushed {
        let key = (mirror.to_path_buf(), branch.to_string());
        let failures = {
            let mut state = self.shared.lock();
            let deadline = Instant::now() + IN_FLIGHT_WAIT;
            while state.pushing.contains(&key) && Instant::now() < deadline {
                state = self
                    .shared
                    .wake
                    .wait_timeout(state, Duration::from_millis(100))
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0;
            }
            let failures = state.dirty.remove(&key).map_or(0, |entry| entry.failures);
            state.pushing.insert(key.clone());
            state.last.insert(key.clone(), Instant::now());
            failures
        };
        let entry = Entry {
            source: source.to_string(),
            due: Instant::now(),
            failures,
        };
        let pushed = (self.shared.push)(mirror, source, branch);
        self.shared.settle(key.clone(), &entry, pushed.clone());
        {
            let mut state = self.shared.lock();
            state.pushing.remove(&key);
            if matches!(pushed, Pushed::RemoteRejected(_) | Pushed::Failed(_)) {
                self.start_thread(&mut state);
            }
        }
        self.shared.wake.notify_all();
        pushed
    }

    /// Push every waiting branch now, on this thread, after the pushes in
    /// flight: a process that exits (`spawn tick`) leaves nothing behind. A
    /// push that fails here waits again, like any failed push, for a
    /// process that goes on; how many failed.
    pub(crate) fn flush(&self) -> usize {
        let waiting: Vec<(Key, String)> = {
            let mut state = self.shared.lock();
            let deadline = Instant::now() + IN_FLIGHT_WAIT;
            while !state.pushing.is_empty() && Instant::now() < deadline {
                state = self
                    .shared
                    .wake
                    .wait_timeout(state, Duration::from_millis(100))
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .0;
            }
            state
                .dirty
                .iter()
                .map(|(key, entry)| (key.clone(), entry.source.clone()))
                .collect()
        };
        let mut failed = 0;
        for ((mirror, branch), source) in waiting {
            match self.push_now(&mirror, &source, &branch) {
                Pushed::Done => {}
                Pushed::Rejected(why) | Pushed::RemoteRejected(why) | Pushed::Failed(why) => {
                    failed += 1;
                    eprintln!("sources: push of {branch} to {source}: {why}");
                }
            }
        }
        failed
    }
}

#[cfg(test)]
mod tests {
    use super::{Pushed, Pusher};
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// A pusher whose pushes are counted and answered by `answer(n)`.
    fn counting(
        answer: impl Fn(usize) -> Pushed + Send + Sync + 'static,
        interval: Duration,
    ) -> (Pusher, Arc<AtomicUsize>) {
        let count = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        let pusher = Pusher::with(
            Box::new(move |_: &Path, _: &str, _: &str| answer(seen.fetch_add(1, Ordering::SeqCst))),
            interval,
            Duration::from_millis(20),
        );
        (pusher, count)
    }

    fn wait_for(count: &AtomicUsize, at_least: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while count.load(Ordering::SeqCst) < at_least && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_burst_of_checkpoints_costs_at_most_two_pushes() {
        let (pusher, count) = counting(|_| Pushed::Done, Duration::from_millis(200));
        let mirror = Path::new("/m");
        for _ in 0..20 {
            pusher.mark(mirror, "/s", "agent_a");
        }
        wait_for(&count, 1);
        for _ in 0..20 {
            pusher.mark(mirror, "/s", "agent_a");
        }
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(
            count.load(Ordering::SeqCst),
            2,
            "the first at once, the rest after the interval"
        );
        pusher.mark(mirror, "/s", "agent_b");
        wait_for(&count, 3);
        assert_eq!(
            count.load(Ordering::SeqCst),
            3,
            "another branch is not held back"
        );
    }

    #[test]
    fn a_failed_push_is_retried_and_a_rejected_one_is_not() {
        let (pusher, count) = counting(
            |n| {
                if n < 2 {
                    Pushed::Failed("unreachable".to_string())
                } else {
                    Pushed::Done
                }
            },
            Duration::from_millis(1),
        );
        pusher.mark(Path::new("/m"), "/s", "agent_a");
        wait_for(&count, 3);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(count.load(Ordering::SeqCst), 3, "two failures, then done");

        let (pusher, count) = counting(
            |_| Pushed::Rejected("! non-fast-forward".to_string()),
            Duration::from_millis(1),
        );
        pusher.mark(Path::new("/m"), "/s", "agent_a");
        wait_for(&count, 1);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "a rejection is not retried"
        );
    }

    #[test]
    fn flush_pushes_what_waits_at_once() {
        let branches: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = Arc::clone(&branches);
        let pusher = Pusher::with(
            Box::new(move |_: &Path, _: &str, branch: &str| {
                seen.lock().expect("lock").push(branch.to_string());
                Pushed::Done
            }),
            Duration::from_mins(1),
            Duration::from_mins(1),
        );
        pusher.mark(Path::new("/m"), "/s", "agent_a");
        let deadline = Instant::now() + Duration::from_secs(10);
        while branches.lock().expect("lock").is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        // Inside the interval: only a flush pushes it now.
        pusher.mark(Path::new("/m"), "/s", "agent_a");
        pusher.flush();
        assert_eq!(*branches.lock().expect("lock"), vec!["agent_a", "agent_a"]);
    }

    /// Issue #8: a push made at once for a change that must be published
    /// (a merge of main) and failing once is not dropped: the branch waits
    /// again and the pusher's thread pushes it.
    #[test]
    fn a_push_now_that_fails_once_is_retried_not_dropped() {
        let (pusher, count) = counting(
            |n| {
                if n == 0 {
                    Pushed::Failed("unreachable".to_string())
                } else {
                    Pushed::Done
                }
            },
            Duration::from_millis(1),
        );
        let mirror = Path::new("/m");
        assert_eq!(
            pusher.push_now(mirror, "/s", "agent_a"),
            Pushed::Failed("unreachable".to_string())
        );
        assert!(pusher.waiting(mirror, "agent_a"), "it waits for its retry");
        wait_for(&count, 2);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(count.load(Ordering::SeqCst), 2, "failed once, then done");
        assert!(pusher.settled(mirror, "agent_a", Duration::from_mins(1)));

        // A refusal is not retried: the branch was rewritten, and a person
        // must look.
        let (pusher, count) = counting(
            |_| Pushed::Rejected("! non-fast-forward".to_string()),
            Duration::from_millis(1),
        );
        assert!(matches!(
            pusher.push_now(mirror, "/s", "agent_a"),
            Pushed::Rejected(_)
        ));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(!pusher.waiting(mirror, "agent_a"));
    }

    /// Issue #8: a flush whose push fails leaves the branch waiting, and the
    /// pusher's thread pushes it; it used to be dropped, and a merge commit
    /// then never reached the source.
    #[test]
    fn a_flush_whose_push_fails_leaves_the_branch_waiting() {
        let (pusher, count) = counting(
            |n| {
                if n == 1 {
                    Pushed::Failed("ref lock".to_string())
                } else {
                    Pushed::Done
                }
            },
            Duration::from_mins(1),
        );
        let mirror = Path::new("/m");
        assert_eq!(pusher.push_now(mirror, "/s", "agent_a"), Pushed::Done);
        // Inside the interval: only the flush pushes it, and that fails.
        pusher.mark(mirror, "/s", "agent_a");
        assert_eq!(pusher.flush(), 1);
        assert!(pusher.waiting(mirror, "agent_a"), "still owed its push");
        assert!(pusher.settled(mirror, "agent_a", Duration::from_mins(1)));
        assert_eq!(count.load(Ordering::SeqCst), 3, "the retry pushed it");
    }

    /// A push made at once never runs beside the thread's push of the same
    /// branch: two pushes of one ref race for its lock (issue #8's lost
    /// merge push).
    #[test]
    fn a_push_now_waits_for_the_threads_push_of_the_same_branch() {
        let running = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let (seen_running, seen_most) = (Arc::clone(&running), Arc::clone(&most));
        let pusher = Pusher::with(
            Box::new(move |_: &Path, _: &str, _: &str| {
                let now = seen_running.fetch_add(1, Ordering::SeqCst) + 1;
                seen_most.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(50));
                seen_running.fetch_sub(1, Ordering::SeqCst);
                Pushed::Done
            }),
            Duration::from_millis(1),
            Duration::from_millis(1),
        );
        let mirror = Path::new("/m");
        for _ in 0..5 {
            pusher.mark(mirror, "/s", "agent_a");
            std::thread::sleep(Duration::from_millis(10));
            assert_eq!(pusher.push_now(mirror, "/s", "agent_a"), Pushed::Done);
        }
        assert_eq!(most.load(Ordering::SeqCst), 1, "never two at once");
    }

    /// Issue #12: a source has one pusher per process, whatever asks for it
    /// and however often, and that pusher one thread.
    #[test]
    fn a_source_has_one_pusher_and_one_thread_per_process() {
        let source = format!("/spawn-push-shared-{}", std::process::id());
        let first = super::shared(&source);
        let others: Vec<Arc<Pusher>> = (0..8)
            .map(|_| {
                let source = source.clone();
                std::thread::spawn(move || super::shared(&source))
                    .join()
                    .expect("joined")
            })
            .collect();
        assert!(others.iter().all(|other| Arc::ptr_eq(&first, other)));
        assert!(!Arc::ptr_eq(&first, &super::shared("/another-source")));
        assert_eq!(first.threads(), 0, "no thread before the first push");
    }

    /// A bounded push past its time is killed with everything it started
    /// (here the source's `pre-receive` hook, which would write a file
    /// after the limit) and reaped before it fails, and the source's branch
    /// does not move; one within its time lands.
    #[test]
    fn a_bounded_push_past_its_time_is_killed_with_its_hook() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("spawn-push-bounded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let git = |arguments: &[&str]| crate::sources::test_git(arguments).expect("git");
        let seed = dir.join("seed").to_string_lossy().to_string();
        git(&["init", "-q", "--initial-branch=main", &seed]);
        std::fs::write(dir.join("seed/a"), "a\n").expect("write");
        git(&["-C", &seed, "add", "-A"]);
        git(&[
            "-C",
            &seed,
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--no-gpg-sign",
            "-qm",
            "a",
        ]);
        let head = git(&["-C", &seed, "rev-parse", "HEAD"]);
        let source = dir.join("source.git").to_string_lossy().to_string();
        git(&["init", "-q", "--bare", &source]);
        let landed = dir.join("landed");
        let hook = Path::new(&source).join("hooks").join("pre-receive");
        std::fs::write(
            &hook,
            format!("#!/bin/sh\nsleep 3\ntouch '{}'\n", landed.display()),
        )
        .expect("a hook");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let mirror = dir.join("seed").join(".git");
        let started = Instant::now();
        let pushed =
            super::push_commit_bounded(&mirror, &source, &head, "agent_a", Duration::from_secs(1));
        assert!(
            matches!(&pushed, Err(super::TimedOut(why)) if why.contains("timed out")),
            "{pushed:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "ended at its time: {:?}",
            started.elapsed()
        );
        std::thread::sleep(Duration::from_secs(4));
        assert!(!landed.exists(), "the hook died with the push");
        let branch = "refs/heads/spawn/agent_a";
        assert_eq!(git(&["ls-remote", &source, branch]), "", "nothing pushed");
        std::fs::remove_file(&hook).expect("the hook goes");
        let pushed =
            super::push_commit_bounded(&mirror, &source, &head, "agent_a", Duration::from_secs(30));
        assert_eq!(pushed, Ok(Pushed::Done));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A command's pipe held open past its end (by a process that left
    /// its group) is read for at most the drain bound: a pipe that closed
    /// is read whole, one still open is given up, and nothing waits for it.
    #[test]
    fn a_pipe_held_open_past_its_command_is_read_for_at_most_its_bound() {
        use std::io::Write as _;
        let (held, _held_open) = std::io::pipe().expect("a pipe");
        let (closed, mut writer) = std::io::pipe().expect("a pipe");
        writer.write_all(b"said").expect("written");
        drop(writer);
        let (sender, pipes) = std::sync::mpsc::channel();
        super::read_pipe(Some(closed), super::Stream::Stderr, sender.clone());
        super::read_pipe(Some(held), super::Stream::Stdout, sender);
        let started = Instant::now();
        let (stdout, stderr) = super::gather(&pipes, started + Duration::from_millis(300));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(stderr, b"said");
        assert!(stdout.is_empty(), "{stdout:?}");
    }

    /// A bounded command whose helper left its process group and holds its
    /// stdout open ends at its own exit, its output read for at most the
    /// drain bound, never until the helper ends.
    #[test]
    fn a_bounded_command_ends_though_a_detached_helper_holds_its_pipe() {
        let mut command = std::process::Command::new("perl");
        command.args([
            "-e",
            "if (fork) { print \"done\\n\"; exit 0 } setpgrp(0, 0); sleep 5",
        ]);
        let started = Instant::now();
        let output =
            super::output_within(command, Duration::from_secs(10), Duration::from_millis(300))
                .expect("ended");
        assert!(output.status.success(), "{output:?}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
    }

    /// What a failed push said decides by its flagged line's summary field
    /// alone: `[rejected]` is git's refusal, `[remote rejected]` the
    /// receiving side's, and anything else a failure: `[remote failure]`,
    /// a summary with more after its word, and either word met elsewhere
    /// (in the ref's name, in the reason in parentheses).
    #[test]
    fn only_a_flagged_lines_summary_says_who_refused() {
        use super::porcelain_refused;
        let line = |from: &str, summary: &str| {
            format!("To /s\n!\t{from}:refs/heads/spawn/a\t{summary}\nDone\n")
        };
        let rejected = |pushed: &Pushed| matches!(pushed, Pushed::Rejected(_));
        let remote = |pushed: &Pushed| matches!(pushed, Pushed::RemoteRejected(_));
        let failed = |pushed: &Pushed| matches!(pushed, Pushed::Failed(_));
        for (stdout, expected, what) in [
            (
                line("refs/heads/a", "[rejected] (non-fast-forward)"),
                "rejected",
                "git's refusal",
            ),
            (
                line("refs/heads/a", "[rejected]"),
                "rejected",
                "a bare refusal",
            ),
            (
                line(
                    "refs/heads/a",
                    "[remote rejected] (pre-receive hook declined)",
                ),
                "remote",
                "the receiving side's",
            ),
            (
                line(
                    "refs/heads/a",
                    "[remote failure] (remote failed to report status)",
                ),
                "failed",
                "no answer",
            ),
            (
                line("refs/heads/a", "[rejected]x"),
                "failed",
                "more after the word",
            ),
            (
                line("refs/heads/[rejected]", "[remote failure]"),
                "failed",
                "the word in the ref's name",
            ),
            (
                line("refs/heads/a", "[remote failure] ([remote rejected])"),
                "failed",
                "the word in the reason",
            ),
            (
                line(
                    "refs/heads/[remote rejected]",
                    "[remote failure] ([rejected])",
                ),
                "failed",
                "both words elsewhere",
            ),
            ("To /s\nDone\n".to_string(), "failed", "no flagged line"),
        ] {
            let pushed = porcelain_refused(&stdout, "error: failed to push some refs");
            let says = match expected {
                "rejected" => rejected(&pushed),
                "remote" => remote(&pushed),
                _ => failed(&pushed),
            };
            assert!(says, "{what}: {pushed:?}");
        }
    }

    /// A push a source's `pre-receive` hook declines is the receiving
    /// side's refusal ([`Pushed::RemoteRejected`]), within its bound, and
    /// nothing lands.
    #[test]
    fn a_push_a_hook_declines_is_the_receiving_sides_refusal() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("spawn-push-declined-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch directory");
        let git = |arguments: &[&str]| crate::sources::test_git(arguments).expect("git");
        let seed = dir.join("seed").to_string_lossy().to_string();
        git(&["init", "-q", "--initial-branch=main", &seed]);
        std::fs::write(dir.join("seed/a"), "a\n").expect("write");
        git(&["-C", &seed, "add", "-A"]);
        git(&[
            "-C",
            &seed,
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--no-gpg-sign",
            "-qm",
            "a",
        ]);
        let head = git(&["-C", &seed, "rev-parse", "HEAD"]);
        let source = dir.join("source.git").to_string_lossy().to_string();
        git(&["init", "-q", "--bare", &source]);
        let hook = Path::new(&source).join("hooks").join("pre-receive");
        std::fs::write(&hook, "#!/bin/sh\necho declined >&2\nexit 1\n").expect("a hook");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let mirror = dir.join("seed").join(".git");
        let pushed =
            super::push_commit_bounded(&mirror, &source, &head, "agent_a", Duration::from_secs(30));
        assert!(
            matches!(&pushed, Ok(Pushed::RemoteRejected(why)) if why.contains("[remote rejected]")),
            "{pushed:?}"
        );
        let branch = "refs/heads/spawn/agent_a";
        assert_eq!(git(&["ls-remote", &source, branch]), "", "nothing landed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A push the receiving side refused is retried as a failure is, with
    /// its pause (issue #8), and its branch waits meanwhile, never dropped.
    #[test]
    fn a_push_the_receiving_side_refused_is_retried() {
        let (pusher, count) = counting(
            |n| {
                if n < 2 {
                    Pushed::RemoteRejected("! [remote rejected] (failed to lock)".to_string())
                } else {
                    Pushed::Done
                }
            },
            Duration::from_millis(1),
        );
        pusher.mark(Path::new("/m"), "/s", "agent_a");
        wait_for(&count, 3);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(count.load(Ordering::SeqCst), 3, "two refusals, then done");

        let (pusher, _) = counting(
            |_| Pushed::RemoteRejected("! [remote rejected] (hook declined)".to_string()),
            Duration::from_millis(1),
        );
        assert!(matches!(
            pusher.push_now(Path::new("/m"), "/s", "agent_a"),
            Pushed::RemoteRejected(_)
        ));
        assert!(
            pusher.waiting(Path::new("/m"), "agent_a"),
            "its branch waits for a retry"
        );
    }

    #[test]
    fn push_ref_only_pushes_spawn_namespace_refs() {
        let mirror = Path::new("/tmp/nonexistent-mirror.git");
        let rejected = super::push_ref(
            mirror,
            "/tmp/nonexistent-source.git",
            "refs/spawn/workers/a/head",
            "refs/heads/main",
        );
        assert!(matches!(rejected, Pushed::Rejected(ref why) if why.contains("non-spawn")));
    }
}
