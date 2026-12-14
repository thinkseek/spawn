//! Background `gate.sh --base-only` warming after each landing, with pid-file takeover.

use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub(super) const ABANDON_GRACE: Duration = Duration::from_secs(10);
pub(super) const PID_FILE: &str = "warm.pid";
const LOG_DAYS: u64 = 7;
const LOST_TRIES: u32 = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Want {
    pub(super) source: String,
    pub(super) commit: String,
    pub(super) scenarios: PathBuf,
}

struct Warm {
    want: Want,
    child: Child,
    started: Instant,
    log: PathBuf,
}

pub(super) struct Warms {
    gate: PathBuf,
    env: Vec<(String, String)>,
    dir: PathBuf,
    wanted: Vec<Want>,
    running: Option<Warm>,
    done: Vec<Want>,
    lost: Option<Lost>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Lost {
    pub(super) source: String,
    pub(super) commit: String,
    pub(super) scenarios: PathBuf,
    tries: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Taken {
    Nothing,
    NotAWarm,
    NoSource { commit: String },
    Again { lost: Lost, stopped: bool },
}

impl Warms {
    pub(super) fn new(gate: PathBuf, env: Vec<(String, String)>, dir: PathBuf) -> Self {
        Self {
            gate,
            env,
            dir,
            wanted: Vec::new(),
            running: None,
            done: Vec::new(),
            lost: None,
        }
    }

    pub(super) fn lost_source(&self) -> Option<&str> {
        self.lost.as_ref().map(|l| l.source.as_str())
    }

    pub(super) fn want_lost(&mut self, live: bool, main: &dyn Fn(&str) -> Result<String, String>) {
        let Some(lost) = self.lost.clone() else {
            return;
        };
        if !live {
            self.lost = None;
            println!(
                "integrate: the base warm of {} a previous integrator started was cut off: \
                 every mission on {} is halted, so it is not warmed again",
                lost.commit, lost.source
            );
            return;
        }
        if !self.wanted.is_empty() || self.running.is_some() {
            return;
        }
        match main(&lost.source) {
            Ok(commit) => {
                self.lost = None;
                let suffix = if commit == lost.commit {
                    ""
                } else {
                    " (main has moved since)"
                };
                println!(
                    "integrate: the base warm of {} a previous integrator started was cut off: \
                     warming {}'s main {commit}{suffix}",
                    lost.commit, lost.source
                );
                self.want(Want {
                    source: lost.source,
                    commit,
                    scenarios: lost.scenarios,
                });
            }
            Err(error) => {
                let tries = lost.tries + 1;
                if tries >= LOST_TRIES {
                    self.lost = None;
                    eprintln!(
                        "integrate: the base warm of {} a previous integrator started was cut \
                         off, but {}'s main cannot be read ({error}), {tries} times: not warmed \
                         again",
                        lost.commit, lost.source
                    );
                } else {
                    self.lost = Some(Lost { tries, ..lost });
                }
            }
        }
    }

    pub(super) fn want(&mut self, want: Want) {
        if let Some(slot) = self.wanted.iter_mut().find(|w| w.source == want.source) {
            *slot = want;
        } else {
            self.wanted.push(want);
        }
    }

    pub(super) fn poll(&mut self, mirror: &dyn Fn(&Want) -> Option<PathBuf>) {
        self.reap();
        let (done, running) = (&self.done, self.running.as_ref());
        self.wanted
            .retain(|w| !done.contains(w) && running.is_none_or(|r| r.want != *w));
        if let Some(warm) = &self.running {
            let source = warm.want.source.clone();
            if !self.wanted.iter().any(|w| w.source == source) {
                return;
            }
            self.abandon(&format!("{source}'s main moved on"));
        }
        let Some((at, repo)) = self
            .wanted
            .iter()
            .enumerate()
            .find_map(|(at, w)| mirror(w).map(|r| (at, r)))
        else {
            return;
        };
        let want = self.wanted.remove(at);
        match self.start(&want, &repo) {
            Ok(warm) => {
                println!(
                    "integrate: base warm of {} on {}: started (pid {}), log {}",
                    want.commit,
                    want.source,
                    warm.child.id(),
                    warm.log.display()
                );
                self.running = Some(warm);
            }
            Err(error) => eprintln!(
                "integrate: base warm of {} on {}: not started: {error}",
                want.commit, want.source
            ),
        }
    }

    fn reap(&mut self) {
        let Some(warm) = self.running.as_mut() else {
            return;
        };
        match warm.child.try_wait() {
            Ok(None) => {}
            Ok(Some(status)) => {
                println!(
                    "integrate: base warm of {}: {status} after {} s (log {})",
                    warm.want.commit,
                    warm.started.elapsed().as_secs(),
                    warm.log.display()
                );
                if let Some(warm) = self.running.take() {
                    self.done.retain(|d| d.source != warm.want.source);
                    self.done.push(warm.want);
                }
                let _ = std::fs::remove_file(self.dir.join(PID_FILE));
            }
            Err(error) => {
                eprintln!(
                    "integrate: base warm of {}: cannot wait for it: {error}",
                    warm.want.commit
                );
                self.abandon("cannot wait for it");
            }
        }
    }

    pub(super) fn abandon(&mut self, why: &str) {
        let Some(mut warm) = self.running.take() else {
            return;
        };
        let group = warm.child.id();
        signal_group(group, "TERM");
        let deadline = Instant::now() + ABANDON_GRACE;
        while !exited_unreaped(group) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        signal_group(group, "KILL");
        let _ = warm.child.wait();
        let _ = std::fs::remove_file(self.dir.join(PID_FILE));
        println!(
            "integrate: base warm of {} abandoned after {} s: {why}; the results it \
             finished stay in the base cache",
            warm.want.commit,
            warm.started.elapsed().as_secs()
        );
    }

    fn start(&self, want: &Want, repo: &Path) -> Result<Warm, String> {
        std::fs::create_dir_all(&self.dir)
            .map_err(|error| format!("{}: {error}", self.dir.display()))?;
        clean_logs(&self.dir, LOG_DAYS);
        let log = self.dir.join(format!("{}.log", want.commit));
        let out = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .map_err(|error| format!("{}: {error}", log.display()))?;
        let err = out
            .try_clone()
            .map_err(|error| format!("{}: {error}", log.display()))?;
        let mut command = if setpriv_available() {
            let mut c = Command::new("setpriv");
            c.args(["--pdeathsig", "TERM", "sh"]);
            c
        } else {
            Command::new("sh")
        };
        command
            .arg(&self.gate)
            .arg("--base-only")
            .arg(repo)
            .arg(&want.commit)
            .arg(&want.scenarios)
            .env_clear()
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .process_group(0);
        let child = command
            .spawn()
            .map_err(|error| format!("cannot run {}: {error}", self.gate.display()))?;
        let started = Instant::now();
        let pid = child.id();
        match start_ticks(pid) {
            Some(ticks) => {
                if let Err(error) =
                    std::fs::write(self.dir.join(PID_FILE), record(pid, ticks, want))
                {
                    eprintln!(
                        "integrate: base warm of {}: {}: {error}; a crash of this integrator \
                         leaves it to its parent-death signal",
                        want.commit,
                        self.dir.join(PID_FILE).display()
                    );
                }
            }
            None => eprintln!(
                "integrate: base warm of {}: cannot read its start time; no pid file",
                want.commit
            ),
        }
        Ok(Warm {
            want: want.clone(),
            child,
            started,
            log,
        })
    }

    pub(super) fn take_over(&mut self) -> Taken {
        let path = self.dir.join(PID_FILE);
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Taken::Nothing;
        };
        let _ = std::fs::remove_file(&path);
        let Some(left) = Left::parse(&text) else {
            eprintln!(
                "integrate: {}: not a warm's pid file; nothing stopped",
                path.display()
            );
            return Taken::NotAWarm;
        };
        let stopped = match left.still_running(&self.gate) {
            Ok(()) => {
                signal_group(left.pid, "TERM");
                let deadline = Instant::now() + ABANDON_GRACE;
                let mut alive = true;
                while Instant::now() < deadline {
                    if left.still_running(&self.gate).is_err() {
                        alive = false;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                if alive && left.still_running(&self.gate).is_ok() {
                    signal_group(left.pid, "KILL");
                }
                let killed = if alive {
                    " (killed: it outlived TERM)"
                } else {
                    ""
                };
                println!(
                    "integrate: stopped the base warm of {} (pid {}) a previous integrator \
                     started{killed}",
                    left.commit, left.pid
                );
                true
            }
            Err(why) => {
                println!(
                    "integrate: the base warm of {} (pid {}) a previous integrator started is \
                     gone ({why}); nothing stopped",
                    left.commit, left.pid
                );
                false
            }
        };
        let (Some(source), Some(scenarios)) = (left.source, left.scenarios) else {
            println!(
                "integrate: the base warm of {} a previous integrator started was cut off, but \
                 its pid file names no source (an older integrator's): nothing is warmed again",
                left.commit
            );
            return Taken::NoSource {
                commit: left.commit,
            };
        };
        println!(
            "integrate: the base warm of {} on {source} a previous integrator started was cut \
             off: its source's main is warmed again at the first passes",
            left.commit
        );
        let lost = Lost {
            source,
            commit: left.commit,
            scenarios,
            tries: 0,
        };
        self.lost = Some(lost.clone());
        Taken::Again { lost, stopped }
    }

    #[cfg(test)]
    pub(super) fn running_pid(&self) -> Option<u32> {
        self.running.as_ref().map(|w| w.child.id())
    }
}

fn record(pid: u32, ticks: u64, want: &Want) -> String {
    let base = format!("pid {pid}\nstart {ticks}\ncommit {}\n", want.commit);
    let scenarios = want.scenarios.to_str().unwrap_or_default();
    let ok = |s: &str| !s.is_empty() && !s.contains('\n') && s.trim() == s;
    if ok(&want.source) && ok(scenarios) {
        return format!("{base}source {}\nscenarios {scenarios}\n", want.source);
    }
    base
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Left {
    pid: u32,
    start: u64,
    commit: String,
    source: Option<String>,
    scenarios: Option<PathBuf>,
}

impl Left {
    pub(super) fn parse(text: &str) -> Option<Self> {
        let field = |name: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(name)?.strip_prefix(' '))
                .map(str::trim)
        };
        let pid = field("pid")?.parse().ok().filter(|p| *p > 1)?;
        let start = field("start")?.parse().ok()?;
        let commit = field("commit")?;
        let (source, scenarios) = match (
            field("source").filter(|s| !s.is_empty()),
            field("scenarios").filter(|s| !s.is_empty()),
        ) {
            (Some(s), Some(sc)) => (Some(s.to_string()), Some(PathBuf::from(sc))),
            _ => (None, None),
        };
        (!commit.is_empty() && commit.chars().all(|c| c.is_ascii_hexdigit())).then(|| Self {
            pid,
            start,
            commit: commit.to_string(),
            source,
            scenarios,
        })
    }

    pub(super) fn still_running(&self, gate: &Path) -> Result<(), String> {
        let proc_dir = PathBuf::from(format!("/proc/{}", self.pid));
        let owner = std::fs::metadata(&proc_dir)
            .map_err(|_| "no such process".to_string())?
            .uid();
        let me = std::fs::metadata("/proc/self")
            .map_err(|e| e.to_string())?
            .uid();
        if owner != me {
            return Err(format!("pid {} is another user's", self.pid));
        }
        if start_ticks(self.pid) != Some(self.start) {
            return Err(format!("pid {} is another process now", self.pid));
        }
        let cmdline = std::fs::read(proc_dir.join("cmdline")).map_err(|e| e.to_string())?;
        let words: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
        let Some(at) = words.iter().position(|w| {
            std::str::from_utf8(w).is_ok_and(|s| {
                Path::new(s).file_name() == gate.file_name() && s.ends_with("gate.sh")
            })
        }) else {
            return Err(format!("pid {} runs no gate.sh", self.pid));
        };
        let rest = &words[at + 1..];
        if rest.first() != Some(&b"--base-only".as_slice()) {
            return Err(format!("pid {} is a gate, not a warm", self.pid));
        }
        if rest.get(2) != Some(&self.commit.as_bytes()) {
            return Err(format!("pid {} warms another commit", self.pid));
        }
        Ok(())
    }
}

pub(super) fn start_ticks(pid: u32) -> Option<u64> {
    stat_start_ticks(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

pub(super) fn stat_start_ticks(stat: &str) -> Option<u64> {
    stat[stat.rfind(')')? + 1..]
        .split_whitespace()
        .nth(22 - 3)?
        .parse()
        .ok()
}

pub(super) fn exited_unreaped(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return true;
    };
    stat.rfind(')')
        .and_then(|end| stat[end + 1..].split_whitespace().next())
        .is_none_or(|s| s == "Z" || s == "X")
}

pub(super) fn signal_group(group: u32, signal: &str) {
    let _ = Command::new("kill")
        .args([&format!("-{signal}"), "--", &format!("-{group}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

pub(super) fn setpriv_available() -> bool {
    Command::new("setpriv")
        .arg("--help")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn clean_logs(dir: &Path, days: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let limit = Duration::from_secs(days * 24 * 3600);
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "log")
            && entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > limit)
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)]
    use super::{Left, Lost, PID_FILE, Taken, Want, Warms, stat_start_ticks};

    use std::path::{Path, PathBuf};

    use std::time::{Duration, Instant};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(case: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "spawn-warm-test-{case}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).expect("scratch");
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A fake gate.sh: writes its arguments, then sleeps `secs`.
    fn fake_gate(dir: &Path, secs: u32) -> PathBuf {
        let gate = dir.join("gate.sh");
        std::fs::write(
            &gate,
            // Written whole, then named: a test that sees the file reads
            // all of it.
            format!(
                "printf '%s\\n' \"$@\" >\"$WARM_ARGS.$3.tmp\"\n\
                 mv \"$WARM_ARGS.$3.tmp\" \"$WARM_ARGS.$3\"\nsleep {secs}\n"
            ),
        )
        .expect("gate");
        gate
    }

    fn warms(scratch: &Scratch, secs: u32) -> Warms {
        let gate = fake_gate(&scratch.0, secs);
        let env = vec![
            (
                "PATH".to_string(),
                std::env::var("PATH").unwrap_or_default(),
            ),
            (
                "WARM_ARGS".to_string(),
                scratch.0.join("args").display().to_string(),
            ),
        ];
        Warms::new(gate, env, scratch.0.join("warm"))
    }

    fn want(commit: &str) -> Want {
        Want {
            source: "/src/spawn".to_string(),
            commit: commit.to_string(),
            scenarios: PathBuf::from("/live/rsi/scenarios"),
        }
    }

    fn until(what: &str, check: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !check() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn alive(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|stat| !stat.contains(") Z "))
    }

    /// A landing's commit is warmed in the background with `--base-only`
    /// on the mirror, the commit and the scenarios; the pass does not wait.
    #[test]
    fn a_wanted_commit_is_warmed_in_the_background_with_base_only() {
        let scratch = Scratch::new("start");
        let mut warms = warms(&scratch, 30);
        warms.want(want("abc123"));
        let begun = Instant::now();
        warms.poll(&|_| Some(PathBuf::from("/mirror.git")));
        assert!(begun.elapsed() < Duration::from_secs(5), "poll never waits");
        let pid = warms.running_pid().expect("a warm runs");
        let args = scratch.0.join("args.abc123");
        until("the gate's arguments", || args.exists());
        let said = std::fs::read_to_string(&args).expect("args");
        assert_eq!(
            said.lines().collect::<Vec<_>>(),
            [
                "--base-only",
                "/mirror.git",
                "abc123",
                "/live/rsi/scenarios"
            ]
        );
        let file = std::fs::read_to_string(scratch.0.join("warm").join(PID_FILE)).expect("pid");
        assert!(file.contains(&format!("pid {pid}\n")), "{file}");
        assert!(file.contains("commit abc123\n"), "{file}");
        assert!(file.contains("source /src/spawn\n"), "{file}");
        assert!(file.contains("scenarios /live/rsi/scenarios\n"), "{file}");
        warms.abandon("test over");
        assert!(!alive(pid));
    }

    /// Main moved again: the warm of the old commit is abandoned (its
    /// group gone) and the new commit warmed; a commit already warming is
    /// not started twice.
    #[test]
    fn a_warm_main_moved_past_is_abandoned_for_the_new_commit() {
        let scratch = Scratch::new("supersede");
        let mut warms = warms(&scratch, 30);
        warms.want(want("aaa111"));
        warms.poll(&|_| Some(PathBuf::from("/mirror.git")));
        let first = warms.running_pid().expect("first");
        warms.want(want("aaa111"));
        warms.poll(&|_| Some(PathBuf::from("/mirror.git")));
        assert_eq!(warms.running_pid(), Some(first), "the same commit: kept");
        warms.want(want("bbb222"));
        warms.poll(&|_| Some(PathBuf::from("/mirror.git")));
        let second = warms.running_pid().expect("second");
        assert_ne!(first, second);
        assert!(!alive(first), "the abandoned warm's group is gone");
        warms.abandon("test over");
    }

    /// The takeover stops a predecessor's warm only when the pid file still
    /// names it: same user, same start time, `gate.sh --base-only` of the
    /// same commit. A pid used again, or another program, is left alone.
    #[test]
    fn a_predecessors_warm_is_stopped_only_when_the_pid_file_still_names_it() {
        let scratch = Scratch::new("takeover");
        let mut old = warms(&scratch, 30);
        old.want(want("fff666"));
        old.poll(&|_| Some(PathBuf::from("/mirror.git")));
        let pid = old.running_pid().expect("the predecessor's warm");
        // Until the child has exec'd gate.sh it runs no gate.sh, and every
        // take_over below would find it "gone" for that reason alone.
        until("the warm to start its gate", || {
            scratch.0.join("args.fff666").exists()
        });
        let record = std::fs::read_to_string(scratch.0.join("warm").join(PID_FILE)).expect("pid");
        // Another commit in the file: not this warm, nothing stopped.
        std::fs::write(
            scratch.0.join("warm").join(PID_FILE),
            record.replace("fff666", "0000aa"),
        )
        .expect("edit");
        let mut new = warms(&scratch, 30);
        new.take_over();
        assert!(alive(pid), "a file naming another commit stops nothing");
        // Another start time: a pid used again.
        let start = Left::parse(&record).expect("parsed").start;
        std::fs::write(
            scratch.0.join("warm").join(PID_FILE),
            record.replace(&format!("start {start}"), &format!("start {}", start + 1)),
        )
        .expect("edit");
        new.take_over();
        assert!(alive(pid), "another start time stops nothing");
        // The file as written: stopped.
        std::fs::write(scratch.0.join("warm").join(PID_FILE), &record).expect("restore");
        new.take_over();
        until("the predecessor's warm to stop", || !alive(pid));
        assert!(!scratch.0.join("warm").join(PID_FILE).exists());
        old.abandon("test over");
    }

    #[test]
    fn a_pid_file_says_pid_start_and_commit_or_is_refused() {
        assert_eq!(
            Left::parse(
                "pid 4242\nstart 98765\ncommit abc123\nsource /src/my spawn\n\
                 scenarios /live/rsi/scenarios\n"
            ),
            Some(Left {
                pid: 4242,
                start: 98765,
                commit: "abc123".to_string(),
                source: Some("/src/my spawn".to_string()),
                scenarios: Some(PathBuf::from("/live/rsi/scenarios")),
            })
        );
        // An older integrator's file: no source, no scenarios.
        assert_eq!(
            Left::parse("pid 4242\nstart 98765\ncommit abc123\n"),
            Some(Left {
                pid: 4242,
                start: 98765,
                commit: "abc123".to_string(),
                source: None,
                scenarios: None,
            })
        );
        // A source without scenarios cannot be warmed as it was: neither.
        assert_eq!(
            Left::parse("pid 4242\nstart 98765\ncommit abc123\nsource /src/spawn\n")
                .and_then(|left| left.source),
            None
        );
        for wrong in [
            "",
            "pid 1\nstart 5\ncommit abc\n",
            "pid x\nstart 5\ncommit abc\n",
            "pid 7\ncommit abc\n",
            "pid 7\nstart 5\ncommit not-hex\n",
        ] {
            assert_eq!(Left::parse(wrong), None, "{wrong:?}");
        }
        // What a warm writes is what a take-over reads.
        let written = super::record(77, 88, &want("abc123"));
        assert_eq!(
            Left::parse(&written),
            Some(Left {
                pid: 77,
                start: 88,
                commit: "abc123".to_string(),
                source: Some("/src/spawn".to_string()),
                scenarios: Some(PathBuf::from("/live/rsi/scenarios")),
            })
        );
    }

    /// A pid that names no process any more: one that ran and was reaped.
    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("true").spawn().expect("true");
        let pid = child.id();
        child.wait().expect("reaped");
        pid
    }

    fn write_pid_file(scratch: &Scratch, text: &str) {
        std::fs::create_dir_all(scratch.0.join("warm")).expect("warm dir");
        std::fs::write(scratch.0.join("warm").join(PID_FILE), text).expect("pid file");
    }

    fn lost(commit: &str) -> Lost {
        Lost {
            source: "/src/spawn".to_string(),
            commit: commit.to_string(),
            scenarios: PathBuf::from("/live/rsi/scenarios"),
            tries: 0,
        }
    }

    fn warmed_args(scratch: &Scratch, commit: &str) -> Vec<String> {
        let args = scratch.0.join(format!("args.{commit}"));
        until("the gate's arguments", || args.exists());
        std::fs::read_to_string(&args)
            .expect("args")
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// A warm its integrator's restart cut off (gone: its parent-death
    /// signal ended it) is warmed again by the next integrator, for its
    /// source's main as it is, with its scenarios.
    #[test]
    fn a_gone_warm_with_a_source_is_warmed_again() {
        let scratch = Scratch::new("again-gone");
        write_pid_file(
            &scratch,
            &format!(
                "pid {}\nstart 1\ncommit aaa111\nsource /src/spawn\nscenarios \
                 /live/rsi/scenarios\n",
                dead_pid()
            ),
        );
        let mut new = warms(&scratch, 30);
        assert_eq!(
            new.take_over(),
            Taken::Again {
                lost: lost("aaa111"),
                stopped: false
            }
        );
        assert!(!scratch.0.join("warm").join(PID_FILE).exists());
        assert_eq!(new.lost_source(), Some("/src/spawn"));
        new.want_lost(true, &|source| {
            assert_eq!(source, "/src/spawn");
            Ok("aaa111".to_string())
        });
        assert_eq!(new.lost_source(), None, "wanted once");
        new.poll(&|_| Some(PathBuf::from("/mirror.git")));
        assert!(new.running_pid().is_some());
        assert_eq!(
            warmed_args(&scratch, "aaa111"),
            [
                "--base-only",
                "/mirror.git",
                "aaa111",
                "/live/rsi/scenarios"
            ]
        );
        new.abandon("test over");
    }

    /// Main moved between the two integrators by a move neither saw: the
    /// new main is warmed, never the commit the lost warm had.
    #[test]
    fn a_lost_warm_whose_main_moved_warms_the_new_main() {
        let scratch = Scratch::new("again-moved");
        write_pid_file(
            &scratch,
            &format!(
                "pid {}\nstart 1\ncommit ccc333\nsource /src/spawn\nscenarios \
                 /live/rsi/scenarios\n",
                dead_pid()
            ),
        );
        let mut new = warms(&scratch, 30);
        assert!(matches!(new.take_over(), Taken::Again { .. }));
        new.want_lost(true, &|_| Ok("ddd444".to_string()));
        new.poll(&|_| Some(PathBuf::from("/mirror.git")));
        assert_eq!(warmed_args(&scratch, "ddd444")[2], "ddd444");
        new.abandon("test over");
        assert!(
            !scratch.0.join("args.ccc333").exists(),
            "the old main is never warmed"
        );
        new.poll(&|_| Some(PathBuf::from("/mirror.git")));
        assert_eq!(new.running_pid(), None, "nothing more is wanted");
    }

    /// The start time is field 22 of /proc/<pid>/stat, read after a command
    /// name that may hold spaces and parentheses.
    #[test]
    fn the_start_time_is_read_past_a_command_name_with_parentheses() {
        let stat = "4242 (sh (x) y) S 1 4242 4242 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 \
                    123456 2000000 300 18446744073709551615";
        assert_eq!(stat_start_ticks(stat), Some(123_456));
        assert_eq!(stat_start_ticks("garbage"), None);
    }
}
