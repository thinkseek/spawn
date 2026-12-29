//! Coalescing non-force background pusher for agent branches (`refs/heads/spawn/<agent>`)
//! and bounded git push/read helpers.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use crate::sources::MirrorHold;

pub(crate) const INTERVAL: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_secs(5);
const MAX_RETRY: Duration = Duration::from_mins(5);
const IN_FLIGHT_WAIT: Duration = Duration::from_secs(30);

pub(crate) const REMOTE_RETURN_PUSH_TIMEOUT: Duration = Duration::from_mins(1);
const PIPE_DRAIN: Duration = Duration::from_secs(5);
pub(crate) const REMOTE_RETURN_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
pub(crate) const REMOTE_RETURN_HOLD: Duration = Duration::from_mins(3);

const _: () = assert!(
    REMOTE_RETURN_HOLD.as_secs()
        >= REMOTE_RETURN_PUSH_TIMEOUT.as_secs()
            + PIPE_DRAIN.as_secs()
            + 3 * (REMOTE_RETURN_PROBE_TIMEOUT.as_secs() + PIPE_DRAIN.as_secs())
            + 30
);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Pushed {
    Done,
    Rejected(String),
    RemoteRejected(String),
    Failed(String),
}

pub(crate) fn pushed_ref(branch: &str) -> String {
    format!("refs/heads/spawn/{branch}")
}

pub(crate) fn push_branch(mirror: &Path, source: &str, branch: &str) -> Pushed {
    push_refspec(
        mirror,
        source,
        &format!("refs/heads/{branch}:{}", pushed_ref(branch)),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unanswered {
    TimedOut(String),
    Failed(String),
}

impl std::fmt::Display for Unanswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::TimedOut(why) | Self::Failed(why)) = self;
        f.write_str(why)
    }
}

pub(crate) fn git_bounded(arguments: &[&str], timeout: Duration) -> Result<String, Unanswered> {
    let mut command = crate::sources::controller_git();
    command.args(arguments);
    let verb = match arguments {
        ["--git-dir", _, verb, ..] | [verb, ..] => *verb,
        [] => "",
    };
    let output = output_within(command, timeout, PIPE_DRAIN, false).map_err(|u| match u {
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TimedOut(pub(crate) String);

pub(crate) fn push_commit_bounded(
    mirror: &Path,
    source: &str,
    commit: &str,
    branch: &str,
    timeout: Duration,
) -> Result<Pushed, TimedOut> {
    push_refspec_within(
        mirror,
        source,
        &format!("{commit}:{}", pushed_ref(branch)),
        Some(timeout),
        &[],
    )
}

fn full_commit_id(commit: &str) -> bool {
    commit.len() == 40
        && commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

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
    match crate::sources::controller_git()
        .args(["check-ref-format", archive_ref])
        .output()
    {
        Ok(out) if out.status.success() => {}
        Ok(out) => {
            return Ok(Pushed::Rejected(format!(
                "refusing to archive at an invalid ref {archive_ref}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Err(e) => return Ok(Pushed::Failed(format!("run git check-ref-format: {e}"))),
    }
    push_refspec_within(
        mirror,
        source,
        &format!("{commit}:{archive_ref}"),
        Some(timeout),
        &[],
    )
}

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
            "refusing a force-with-lease whose expected tip is not 40 lowercase hex: {expected_old_tip}"
        )));
    }
    let remote = pushed_ref(branch);
    let lease = format!("--force-with-lease={remote}:{expected_old_tip}");
    push_refspec_within(
        mirror,
        source,
        &format!("{commit}:{remote}"),
        Some(timeout),
        &[lease.as_str()],
    )
}

pub(crate) fn push_ref(mirror: &Path, source: &str, local_ref: &str, remote_ref: &str) -> Pushed {
    if !remote_ref.starts_with("refs/spawn/") {
        return Pushed::Rejected(format!("refusing to push non-spawn ref {remote_ref}"));
    }
    push_refspec(mirror, source, &format!("+{local_ref}:{remote_ref}"))
}

pub(crate) fn push_commit_held(
    hold: &MirrorHold,
    mirror: &Path,
    source: &str,
    commit: &str,
    branch: &str,
) -> Pushed {
    push_refspec_held(
        hold,
        mirror,
        source,
        &format!("{commit}:{}", pushed_ref(branch)),
        None,
        &[],
    )
    .unwrap_or_else(|TimedOut(why)| Pushed::Failed(why))
}

fn push_refspec(mirror: &Path, source: &str, refspec: &str) -> Pushed {
    push_refspec_within(mirror, source, refspec, None, &[])
        .unwrap_or_else(|TimedOut(why)| Pushed::Failed(why))
}

fn push_refspec_within(
    mirror: &Path,
    source: &str,
    refspec: &str,
    timeout: Option<Duration>,
    extra_args: &[&str],
) -> Result<Pushed, TimedOut> {
    if let Err(error) = crate::sources::MissionSource::parse(source) {
        return Ok(Pushed::Rejected(error));
    }
    let deadline = timeout.map(|t| Instant::now() + t);
    let taken = match deadline {
        Some(d) => crate::sources::hold_safe_mirror_within(mirror, d),
        None => crate::sources::hold_safe_mirror(mirror),
    };
    let hold = match taken {
        Ok(h) => h,
        Err(e) => return Ok(Pushed::Failed(e.to_string())),
    };
    let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
    if left == Some(Duration::ZERO) {
        return Ok(Pushed::Failed(
            "the wait for the mirror's lock took the push's whole bound: not pushed".into(),
        ));
    }
    push_refspec_held(&hold, mirror, source, refspec, left, extra_args)
}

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
    if let Err(error) = crate::sources::reject_local_push_hooks(source) {
        return Ok(Pushed::Rejected(error));
    }
    let mut command = crate::sources::controller_git();
    command
        .arg("--git-dir")
        .arg(mirror)
        .args(["push", "--no-verify", "--porcelain"])
        .args(extra_args)
        .args(["--", source, refspec]);
    let output = match timeout {
        Some(t) => output_within(command, t, PIPE_DRAIN, false),
        None => command
            .output()
            .map_err(|e| Unfinished::NotRun(format!("run git: {e}"))),
    };
    match output {
        Ok(out) if out.status.success() => Ok(Pushed::Done),
        Ok(out) => Ok(porcelain_refused(
            &String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr).trim(),
        )),
        Err(Unfinished::NotRun(why)) => Ok(Pushed::Failed(why)),
        Err(Unfinished::TimedOut(why)) => Err(TimedOut(why)),
    }
}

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unfinished {
    NotRun(String),
    TimedOut(String),
}

pub(crate) fn output_within(
    mut command: Command,
    timeout: Duration,
    drain: Duration,
    require_eof: bool,
) -> Result<Output, Unfinished> {
    if timeout.is_zero() {
        return Err(Unfinished::TimedOut("timed out after 0 ms".into()));
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|e| Unfinished::NotRun(format!("spawn: {e}")))?;
    let (sender, pipes) = std::sync::mpsc::channel();
    read_pipe(child.stdout.take(), Stream::Stdout, sender.clone());
    read_pipe(child.stderr.take(), Stream::Stderr, sender);
    let stopped = wait_bounded(&mut child, timeout);
    let status = child.wait();
    let gathered = gather(&pipes, Instant::now() + drain, require_eof);
    if let Some(stopped) = stopped {
        return Err(stopped);
    }
    let status = status.map_err(|e| Unfinished::NotRun(format!("wait: {e}")))?;
    let (stdout, stderr) = gathered.map_err(Unfinished::NotRun)?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(unix)]
fn wait_bounded(child: &mut std::process::Child, timeout: Duration) -> Option<Unfinished> {
    use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
    let group = Pid::from_child(child);
    let deadline = Instant::now() + timeout;
    let watch = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    let stopped = loop {
        match waitid(WaitId::Pid(group), watch) {
            Ok(Some(_)) => break None,
            Ok(None) if Instant::now() >= deadline => {
                break Some(Unfinished::TimedOut(format!(
                    "timed out after {} ms",
                    timeout.as_millis()
                )));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(rustix::io::Errno::INTR) => {}
            Err(e) => break Some(Unfinished::NotRun(format!("wait: {e}"))),
        }
    };
    let _ = kill_process_group(group, Signal::KILL);
    let _ = child.kill();
    stopped
}

#[cfg(not(unix))]
fn wait_bounded(child: &mut std::process::Child, timeout: Duration) -> Option<Unfinished> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                return Some(Unfinished::TimedOut(format!(
                    "timed out after {} ms",
                    timeout.as_millis()
                )));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                let _ = child.kill();
                return Some(Unfinished::NotRun(format!("wait: {e}")));
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stream {
    Stdout,
    Stderr,
}

type PipeMsg = (Stream, Result<Vec<u8>, String>);

fn read_pipe(
    pipe: Option<impl Read + Send + 'static>,
    stream: Stream,
    sender: std::sync::mpsc::Sender<PipeMsg>,
) {
    std::thread::spawn(move || {
        let outcome = pipe.map_or(Ok(Vec::new()), |mut p| {
            let mut bytes = Vec::new();
            p.read_to_end(&mut bytes)
                .map(|_| bytes)
                .map_err(|e| e.to_string())
        });
        let _ = sender.send((stream, outcome));
    });
}

fn gather(
    pipes: &std::sync::mpsc::Receiver<PipeMsg>,
    deadline: Instant,
    require_eof: bool,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    let (mut stdout, mut stderr) = (None, None);
    for _ in 0..2 {
        let left = deadline.saturating_duration_since(Instant::now());
        match pipes.recv_timeout(left) {
            Ok((Stream::Stdout, Ok(b))) => stdout = Some(b),
            Ok((Stream::Stderr, Ok(b))) => stderr = Some(b),
            Ok((Stream::Stdout, Err(e))) if require_eof => {
                return Err(format!("incomplete command output: read stdout: {e}"));
            }
            Ok((Stream::Stderr, Err(e))) if require_eof => {
                return Err(format!("incomplete command output: read stderr: {e}"));
            }
            Ok(_) => {}
            Err(_) if require_eof => {
                return Err(
                    "incomplete command output: child pipe did not reach EOF before drain timeout"
                        .into(),
                );
            }
            Err(_) => break,
        }
    }
    Ok((stdout.unwrap_or_default(), stderr.unwrap_or_default()))
}

type PushFn = dyn Fn(&Path, &str, &str) -> Pushed + Send + Sync;
type Key = (PathBuf, String);

struct Entry {
    source: String,
    due: Instant,
    failures: u32,
}

#[derive(Default)]
struct State {
    dirty: HashMap<Key, Entry>,
    last: HashMap<Key, Instant>,
    warned: HashSet<Key>,
    pushing: HashSet<Key>,
    threads: usize,
    started: bool,
}

#[cfg(test)]
impl State {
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

    fn wait_while<'a>(
        &'a self,
        mut state: MutexGuard<'a, State>,
        deadline: Instant,
        mut pred: impl FnMut(&State) -> bool,
    ) -> MutexGuard<'a, State> {
        while pred(&state) && Instant::now() < deadline {
            state = self
                .wake
                .wait_timeout(state, Duration::from_millis(100))
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        state
    }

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
                        "sources: {} refused {branch} from {}; another writer moved it, not overwritten: {why}",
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
                    .and_modify(|w| {
                        w.failures = w.failures.max(failures);
                        w.due = w.due.max(due);
                    })
                    .or_insert(Entry {
                        source: entry.source.clone(),
                        due,
                        failures,
                    });
            }
        }
    }

    fn run(&self) {
        loop {
            let batch: Vec<(Key, Entry)> = {
                let mut state = self.lock();
                loop {
                    let now = Instant::now();
                    let due: Vec<Key> = state
                        .dirty
                        .iter()
                        .filter(|(k, e)| e.due <= now && !state.pushing.contains(*k))
                        .map(|(k, _)| k.clone())
                        .collect();
                    if !due.is_empty() {
                        let batch: Vec<_> = due
                            .into_iter()
                            .filter_map(|k| state.dirty.remove_entry(&k))
                            .collect();
                        for (k, _) in &batch {
                            state.last.insert(k.clone(), now);
                            state.pushing.insert(k.clone());
                        }
                        break batch;
                    }
                    let wait = state
                        .dirty
                        .iter()
                        .filter(|(k, _)| !state.pushing.contains(*k))
                        .map(|(_, e)| e.due.saturating_duration_since(now))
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

pub(crate) struct Pusher {
    shared: Arc<Shared>,
}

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

pub(crate) fn flush_shared() -> usize {
    let all: Vec<Arc<Pusher>> = pushers()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .values()
        .cloned()
        .collect();
    all.iter().map(|p| p.flush()).sum()
}

fn pushers() -> &'static Mutex<HashMap<String, Arc<Pusher>>> {
    static PUSHERS: OnceLock<Mutex<HashMap<String, Arc<Pusher>>>> = OnceLock::new();
    PUSHERS.get_or_init(Mutex::default)
}

impl Pusher {
    pub(crate) fn new() -> Self {
        Self::with(Box::new(push_branch), INTERVAL, RETRY)
    }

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

    fn start_thread(&self, state: &mut State) {
        if state.started {
            return;
        }
        state.started = true;
        let shared = Arc::clone(&self.shared);
        match std::thread::Builder::new()
            .name("spawn-push".into())
            .spawn(move || shared.run())
        {
            Ok(_) => state.threads += 1,
            Err(error) => {
                state.started = false;
                eprintln!("sources: no pusher thread: {error}");
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn threads(&self) -> usize {
        self.shared.lock().threads
    }

    #[cfg(test)]
    pub(crate) fn waiting(&self, mirror: &Path, branch: &str) -> bool {
        self.shared
            .lock()
            .owes(&(mirror.to_path_buf(), branch.to_string()))
    }

    #[cfg(test)]
    pub(crate) fn settled(&self, mirror: &Path, branch: &str, limit: Duration) -> bool {
        let key = (mirror.to_path_buf(), branch.to_string());
        let (state, _) = self
            .shared
            .wake
            .wait_timeout_while(self.shared.lock(), limit, |s| s.owes(&key))
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !state.owes(&key)
    }

    pub(crate) fn push_now(&self, mirror: &Path, source: &str, branch: &str) -> Pushed {
        let key = (mirror.to_path_buf(), branch.to_string());
        let failures = {
            let mut state =
                self.shared
                    .wait_while(self.shared.lock(), Instant::now() + IN_FLIGHT_WAIT, |s| {
                        s.pushing.contains(&key)
                    });
            let failures = state.dirty.remove(&key).map_or(0, |e| e.failures);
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

    pub(crate) fn flush(&self) -> usize {
        let waiting: Vec<(Key, String)> = {
            let state =
                self.shared
                    .wait_while(self.shared.lock(), Instant::now() + IN_FLIGHT_WAIT, |s| {
                        !s.pushing.is_empty()
                    });
            state
                .dirty
                .iter()
                .map(|(k, e)| (k.clone(), e.source.clone()))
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
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    fn setup_hook_repo(
        tag: &str,
        hook_script: &str,
    ) -> (PathBuf, PathBuf, String, String, PathBuf) {
        let dir = std::env::temp_dir().join(format!("spawn-push-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |a: &[&str]| crate::sources::test_git(a).unwrap();
        let seed = dir.join("seed").to_string_lossy().to_string();
        git(&["init", "-q", "--initial-branch=main", &seed]);
        std::fs::write(dir.join("seed/a"), "a\n").unwrap();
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
        std::fs::write(&hook, hook_script).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        (
            dir.clone(),
            dir.join("seed").join(".git"),
            source,
            head,
            hook,
        )
    }

    #[test]
    fn pusher_coalescing_retry_flush_serialization_and_shared_contract() {
        let mirror = Path::new("/m");
        let (p, c) = counting(|_| Pushed::Done, Duration::from_millis(200));
        for _ in 0..20 {
            p.mark(mirror, "/s", "agent_a");
        }
        wait_for(&c, 1);
        for _ in 0..20 {
            p.mark(mirror, "/s", "agent_a");
        }
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(c.load(Ordering::SeqCst), 2);
        p.mark(mirror, "/s", "agent_b");
        wait_for(&c, 3);
        assert_eq!(c.load(Ordering::SeqCst), 3);

        for (make_err, retries) in [
            (Pushed::Failed("unreachable".into()), true),
            (
                Pushed::RemoteRejected("! [remote rejected] (failed to lock)".into()),
                true,
            ),
            (Pushed::Rejected("! non-fast-forward".into()), false),
        ] {
            let err = make_err.clone();
            let (p, c) = counting(
                move |n| {
                    if retries && n >= 2 {
                        Pushed::Done
                    } else {
                        err.clone()
                    }
                },
                Duration::from_millis(1),
            );
            p.mark(mirror, "/s", "agent_a");
            let want = if retries { 3 } else { 1 };
            wait_for(&c, want);
            std::thread::sleep(Duration::from_millis(200));
            assert_eq!(c.load(Ordering::SeqCst), want);
        }

        let (p, c) = counting(
            |n| {
                if n == 0 {
                    Pushed::Failed("unreachable".into())
                } else {
                    Pushed::Done
                }
            },
            Duration::from_millis(1),
        );
        assert_eq!(
            p.push_now(mirror, "/s", "agent_a"),
            Pushed::Failed("unreachable".into())
        );
        assert!(p.waiting(mirror, "agent_a"));
        wait_for(&c, 2);
        assert!(p.settled(mirror, "agent_a", Duration::from_mins(1)));

        let (p_rej, c_rej) = counting(
            |_| Pushed::Rejected("! non-fast-forward".into()),
            Duration::from_millis(1),
        );
        assert!(matches!(
            p_rej.push_now(mirror, "/s", "agent_a"),
            Pushed::Rejected(_)
        ));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(c_rej.load(Ordering::SeqCst), 1);
        assert!(!p_rej.waiting(mirror, "agent_a"));

        let (remote_p, _) = counting(
            |_| Pushed::RemoteRejected("! [remote rejected]".into()),
            Duration::from_millis(1),
        );
        assert!(matches!(
            remote_p.push_now(mirror, "/s", "agent_a"),
            Pushed::RemoteRejected(_)
        ));
        assert!(remote_p.waiting(mirror, "agent_a"));
    }

    #[test]
    fn pusher_flush_serialization_and_shared_contract() {
        let mirror = Path::new("/m");
        let (p_fl, c_fl) = counting(
            |n| {
                if n == 1 {
                    Pushed::Failed("ref lock".into())
                } else {
                    Pushed::Done
                }
            },
            Duration::from_mins(1),
        );
        assert_eq!(p_fl.push_now(mirror, "/s", "agent_a"), Pushed::Done);
        p_fl.mark(mirror, "/s", "agent_a");
        assert_eq!(p_fl.flush(), 1);
        assert!(p_fl.settled(mirror, "agent_a", Duration::from_mins(1)));
        assert_eq!(c_fl.load(Ordering::SeqCst), 3);

        let (running, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (sr, sm) = (Arc::clone(&running), Arc::clone(&most));
        let p_ser = Pusher::with(
            Box::new(move |_: &Path, _: &str, _: &str| {
                let now = sr.fetch_add(1, Ordering::SeqCst) + 1;
                sm.fetch_max(now, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(50));
                sr.fetch_sub(1, Ordering::SeqCst);
                Pushed::Done
            }),
            Duration::from_millis(1),
            Duration::from_millis(1),
        );
        for _ in 0..5 {
            p_ser.mark(mirror, "/s", "agent_a");
            std::thread::sleep(Duration::from_millis(10));
            assert_eq!(p_ser.push_now(mirror, "/s", "agent_a"), Pushed::Done);
        }
        assert_eq!(most.load(Ordering::SeqCst), 1);

        let src = format!("/spawn-push-shared-{}", std::process::id());
        let first = shared(&src);
        let others: Vec<_> = (0..8)
            .map(|_| {
                let s = src.clone();
                std::thread::spawn(move || shared(&s)).join().unwrap()
            })
            .collect();
        assert!(others.iter().all(|o| Arc::ptr_eq(&first, o)));
        assert!(!Arc::ptr_eq(&first, &shared("/another-source")));
        assert_eq!(first.threads(), 0);
    }

    #[test]
    fn porcelain_parsing_push_ref_guard_and_pipe_drain_contract() {
        use std::io::Write as _;
        let line = |from: &str, summary: &str| {
            format!("To /s\n!\t{from}:refs/heads/spawn/a\t{summary}\nDone\n")
        };
        for (stdout, expected) in [
            (
                line("refs/heads/a", "[rejected] (non-fast-forward)"),
                "rejected",
            ),
            (line("refs/heads/a", "[rejected]"), "rejected"),
            (
                line(
                    "refs/heads/a",
                    "[remote rejected] (pre-receive hook declined)",
                ),
                "remote",
            ),
            (
                line(
                    "refs/heads/a",
                    "[remote failure] (remote failed to report status)",
                ),
                "failed",
            ),
            (line("refs/heads/a", "[rejected]x"), "failed"),
            (line("refs/heads/[rejected]", "[remote failure]"), "failed"),
            (
                line("refs/heads/a", "[remote failure] ([remote rejected])"),
                "failed",
            ),
            (
                line(
                    "refs/heads/[remote rejected]",
                    "[remote failure] ([rejected])",
                ),
                "failed",
            ),
            ("To /s\nDone\n".to_string(), "failed"),
        ] {
            let p = porcelain_refused(&stdout, "error: failed to push some refs");
            assert!(
                match expected {
                    "rejected" => matches!(p, Pushed::Rejected(_)),
                    "remote" => matches!(p, Pushed::RemoteRejected(_)),
                    _ => matches!(p, Pushed::Failed(_)),
                },
                "{stdout}: {p:?}"
            );
        }

        let rej = push_ref(
            Path::new("/tmp/m.git"),
            "/tmp/s.git",
            "refs/spawn/w/a/head",
            "refs/heads/main",
        );
        assert!(matches!(rej, Pushed::Rejected(ref why) if why.contains("non-spawn")));

        let (held, _keep) = std::io::pipe().unwrap();
        let (closed, mut writer) = std::io::pipe().unwrap();
        writer.write_all(b"said").unwrap();
        drop(writer);
        let (tx, rx) = std::sync::mpsc::channel();
        read_pipe(Some(closed), Stream::Stderr, tx.clone());
        read_pipe(Some(held), Stream::Stdout, tx);
        let started = Instant::now();
        let (stdout, stderr) = gather(&rx, started + Duration::from_millis(300), false).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2) && stderr == b"said" && stdout.is_empty()
        );

        let mut cmd = Command::new("perl");
        cmd.args([
            "-e",
            "if (fork) { print \"done\\n\"; exit 0 } setpgrp(0, 0); sleep 5",
        ]);
        let started = Instant::now();
        let out = output_within(
            cmd,
            Duration::from_secs(10),
            Duration::from_millis(300),
            false,
        )
        .unwrap();
        assert!(out.status.success() && started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn local_push_refuses_target_hooks_and_hooks_path() {
        let landed = std::env::temp_dir().join(format!("spawn-push-landed-{}", std::process::id()));
        let _ = std::fs::remove_file(&landed);
        let (dir, mirror, source, head, hook) = setup_hook_repo(
            "bounded",
            &format!("#!/bin/sh\ntouch '{}'\n", landed.display()),
        );
        let pushed =
            push_commit_bounded(&mirror, &source, &head, "agent_a", Duration::from_secs(30));
        assert!(
            matches!(&pushed, Ok(Pushed::Rejected(why)) if why.contains("executable hook")),
            "{pushed:?}"
        );
        assert!(!landed.exists(), "target pre-receive hook ran");
        std::fs::remove_file(&hook).unwrap();
        assert_eq!(
            push_commit_bounded(&mirror, &source, &head, "agent_a", Duration::from_secs(30)),
            Ok(Pushed::Done)
        );
        let evil_hooks = dir.join("evil-hooks");
        std::fs::create_dir_all(&evil_hooks).unwrap();
        let evil_hook = evil_hooks.join("pre-receive");
        std::fs::write(
            &evil_hook,
            format!("#!/bin/sh\ntouch '{}'\n", landed.display()),
        )
        .unwrap();
        std::fs::set_permissions(&evil_hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::sources::test_git(&[
            "--git-dir",
            &source,
            "config",
            "--local",
            "core.hooksPath",
            evil_hooks.to_str().unwrap(),
        ])
        .unwrap();
        let pushed =
            push_commit_bounded(&mirror, &source, &head, "agent_a", Duration::from_secs(30));
        assert!(
            matches!(&pushed, Ok(Pushed::Rejected(why)) if why.contains("core.hooksPath")),
            "{pushed:?}"
        );
        assert!(!landed.exists(), "core.hooksPath hook ran");
        let mut slow = Command::new("perl");
        slow.args(["-e", "sleep 5"]);
        let started = Instant::now();
        assert!(matches!(
            output_within(
                slow,
                Duration::from_secs(1),
                Duration::from_millis(300),
                false
            ),
            Err(Unfinished::TimedOut(_))
        ));
        assert!(started.elapsed() < Duration::from_secs(3));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
