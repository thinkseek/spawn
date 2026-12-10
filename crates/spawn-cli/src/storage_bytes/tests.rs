use super::{
    BOUND_SECS, Cancel, DAY_MS, Flight, GATHERING, Plan, RETRY_MS, SCRIPT, Sampler, Source,
    WHY_MAX_CHARS, World, build_cache_roots, live_database, quiet_hold, run_script, script_beside,
    script_input, script_sources, session_backups, source_hold, sources, test_databases,
};
use crate::core_lines_sample::Reading;
use crate::serve::core_lines::StorageBytesSettings;
use crate::storage::tests::{file, scratch};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

const MIB: u64 = 1_048_576;

/// A test's scratch directory, removed with everything in it when the test
/// ends, passing or not (check-tests: a passing run leaves nothing in its
/// TMPDIR).
struct Scratch(PathBuf);

impl std::ops::Deref for Scratch {
    type Target = PathBuf;

    fn deref(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The sources a reading's thread would give, the live database aside.
fn answer() -> Map<String, Value> {
    let mut sources = Map::new();
    sources.insert(
        "transcripts".into(),
        json!({"bytes": 512, "files": 2, "unreadable": 0, "seconds": 0.1}),
    );
    sources.insert(
        "build_cache".into(),
        json!({"bytes": MIB, "files": 1, "unreadable": 0, "seconds": 0.1}),
    );
    sources.insert("scratch".into(), json!({"not_measured": "no root to read"}));
    sources.insert(
        "session_backups".into(),
        json!({"not_measured": "no status file is configured"}),
    );
    sources.insert("test_databases".into(), json!({"bytes": 0, "databases": 0}));
    sources
}

/// A made-up world: the newest reading's time and the database's clock,
/// the holds, the settings, and what a started reading does.
struct Fake {
    newest_at: Option<i64>,
    db_now: i64,
    readings_error: Option<String>,
    holds: Result<Value, String>,
    settings: StorageBytesSettings,
    /// A started reading waits for this before it answers (none: at once).
    slow: Option<Receiver<()>>,
    started: usize,
    readings_read: usize,
    holds_read: usize,
    stops: Vec<Arc<AtomicBool>>,
    written: Vec<Value>,
    /// Cancelled as the holds are read (the loop stops during the gate).
    cancel_on_holds: Option<Cancel>,
    /// Cancelled from another thread while the plan is made (the loop stops
    /// while the disk is read).
    cancel_on_prepare: Option<Cancel>,
    prepared: usize,
}

impl Fake {
    fn new(newest_at: Option<i64>, db_now: i64) -> Self {
        Self {
            newest_at,
            db_now,
            readings_error: None,
            holds: Ok(json!({"now_ms": db_now, "holds": []})),
            settings: StorageBytesSettings::default(),
            slow: None,
            started: 0,
            readings_read: 0,
            holds_read: 0,
            stops: Vec::new(),
            written: Vec::new(),
            cancel_on_holds: None,
            cancel_on_prepare: None,
            prepared: 0,
        }
    }
}

impl World for Fake {
    fn readings(&mut self) -> Result<Value, String> {
        self.readings_read += 1;
        if let Some(error) = &self.readings_error {
            return Err(error.clone());
        }
        Ok(json!({"now_ms": self.db_now,
                  "newest": self.newest_at.map(|at| json!({"at_ms": at, "sources": {}}))}))
    }

    fn holds(&mut self) -> Result<Value, String> {
        self.holds_read += 1;
        if let Some(cancel) = &self.cancel_on_holds {
            cancel.cancel();
        }
        self.holds.clone()
    }

    fn settings(&mut self) -> Result<StorageBytesSettings, String> {
        Ok(self.settings.clone())
    }

    fn prepare(&mut self, _settings: &StorageBytesSettings) -> Plan {
        self.prepared += 1;
        if let Some(cancel) = self.cancel_on_prepare.take() {
            // The cancel must not wait on the plan: it comes from another
            // thread and is answered while the plan is still being made.
            let (done, finished) = mpsc::channel();
            std::thread::spawn(move || {
                cancel.cancel();
                let _ = done.send(());
            });
            assert!(
                finished.recv_timeout(Duration::from_secs(5)).is_ok(),
                "a cancel waited on a plan being made"
            );
        }
        Plan {
            sources: Vec::new(),
            session_status: None,
            test_databases: Vec::new(),
            script: PathBuf::new(),
        }
    }

    fn start(&mut self, _plan: Plan) -> Flight {
        self.started += 1;
        let stop = Arc::new(AtomicBool::new(false));
        self.stops.push(Arc::clone(&stop));
        let reading = match self.slow.take() {
            Some(wait) => Reading::spawn(move || {
                let _ = wait.recv();
                Ok(answer())
            }),
            None => Reading::done(Ok(answer())),
        };
        Flight { reading, stop }
    }

    fn live_database(&mut self) -> Value {
        json!({"bytes": 300})
    }

    fn write(&mut self, record: &Value) -> Result<i64, String> {
        self.written.push(record.clone());
        if let Some(at) = record.get("type").and(Some(self.db_now)) {
            self.newest_at = Some(at);
        }
        Ok(1)
    }
}

/// Passes from `now` until the reading in flight is written or 2 s pass.
fn until_written(
    sampler: &mut Sampler,
    world: &mut Fake,
    now: &mut i64,
) -> Result<Option<String>, String> {
    for _ in 0..200 {
        let line = sampler.check_with(*now, world);
        if !world.written.is_empty() || line.is_err() {
            return line;
        }
        std::thread::sleep(Duration::from_millis(10));
        *now += 10;
    }
    Ok(None)
}

#[test]
fn a_reading_waits_for_every_owner_hold() {
    let dir = Scratch(scratch("quiet"));
    let quiet = dir.join("owner-gate.state");
    let held = |settings: StorageBytesSettings, holds: Value| {
        let mut world = Fake::new(None, 10 * DAY_MS);
        world.settings = settings;
        world.holds = Ok(holds);
        let mut sampler = Sampler::default();
        let line = sampler.check_with(1000, &mut world);
        (line, world.started)
    };
    let quiet_set = StorageBytesSettings {
        quiet_hold_file: Some(quiet.clone()),
        ..StorageBytesSettings::default()
    };
    let none = json!({"holds": []});
    // The quiet-hold file set but not there, then not saying ENDED.
    for text in [None, Some("IN PROGRESS fd at 10:00\nENDED\n"), Some("")] {
        if let Some(text) = text {
            std::fs::write(&quiet, text).expect("the quiet-hold file");
        }
        let (line, started) = held(quiet_set.clone(), none.clone());
        assert_eq!(started, 0, "{text:?}");
        let line = line.expect("a line, not an error").expect("said");
        assert!(
            line.starts_with("storage bytes: not measured (owner gate): the quiet-hold file"),
            "{line}"
        );
    }
    // ENDED on its first line: no hold from the file.
    std::fs::write(&quiet, "ENDED fd at 10:05\n").expect("the quiet-hold file");
    assert_eq!(quiet_hold(Some(&quiet)), None);
    assert_eq!(held(quiet_set.clone(), none.clone()).1, 1);
    // No file set: no such check.
    assert_eq!(quiet_hold(None), None);
    assert_eq!(held(StorageBytesSettings::default(), none.clone()).1, 1);
    // Any owner's hold on any source.
    let holds = json!({"now_ms": 1, "holds": [{"source": "spawn", "hold": 3, "expires_ms": 9}]});
    assert_eq!(
        source_hold(&holds).as_deref(),
        Some("the owner holds spawn")
    );
    let (line, started) = held(quiet_set, holds);
    assert_eq!(started, 0);
    assert!(
        line.expect("a line")
            .expect("said")
            .contains("(owner gate): the owner holds spawn")
    );

    // Held: nothing is read again for ten minutes, then it looks again.
    let mut world = Fake::new(None, 10 * DAY_MS);
    world.holds = Ok(json!({"holds": [{"source": "spawn"}]}));
    let mut sampler = Sampler::default();
    assert!(sampler.check_with(0, &mut world).is_ok());
    assert_eq!(sampler.check_with(RETRY_MS - 1, &mut world), Ok(None));
    assert_eq!(world.readings_read, 1);
    world.holds = Ok(json!({"holds": []}));
    assert!(sampler.check_with(RETRY_MS, &mut world).is_ok());
    assert_eq!(world.started, 1);
    assert!(world.written.len() <= 1);

    // A hold that begins while the script runs stops it; nothing is recorded.
    let (release, wait) = std::sync::mpsc::channel();
    let mut world = Fake::new(None, 10 * DAY_MS);
    world.slow = Some(wait);
    let mut sampler = Sampler::default();
    assert!(sampler.check_with(0, &mut world).is_ok());
    assert_eq!(world.started, 1);
    world.holds = Ok(json!({"holds": [{"source": "spawn"}]}));
    let stopped = sampler.check_with(5_000, &mut world);
    assert!(
        stopped.as_ref().is_err_and(
            |line| line.contains("stopped the reading: (owner gate) the owner holds spawn")
        ),
        "{stopped:?}"
    );
    assert!(
        world.stops[0].load(Ordering::SeqCst),
        "its script told to stop"
    );
    let _ = release.send(());
    assert!(world.written.is_empty());
}

#[test]
fn the_scripts_input_lists_the_sources_in_their_counting_order() {
    let settings = StorageBytesSettings {
        scratch_roots: vec![PathBuf::from("/data/tmp")],
        scratch_exclude: vec![PathBuf::from("/data/tmp/ccd-pg")],
        ..StorageBytesSettings::default()
    };
    let all = sources(
        Some(Path::new("/ws")),
        PathBuf::from("/home/a/.claude/projects"),
        vec![
            PathBuf::from("/home/a/.cache"),
            PathBuf::from("/home/a/.bun/install/cache"),
        ],
        &settings,
    );
    assert_eq!(
        script_input(&all, BOUND_SECS),
        json!({"bound_secs": 1200, "sources": [
            {"name": "transcripts", "roots": ["/ws/.transcripts", "/home/a/.claude/projects"], "exclude": []},
            {"name": "build_cache", "roots": ["/home/a/.cache", "/home/a/.bun/install/cache"],
             "exclude": []},
            {"name": "scratch", "roots": ["/data/tmp"], "exclude": ["/data/tmp/ccd-pg"]},
        ]})
    );
    // No build cache and no scratch roots: neither is sent, each says why.
    let some = sources(
        None,
        PathBuf::from("/p"),
        Vec::new(),
        &StorageBytesSettings::default(),
    );
    assert_eq!(
        script_input(&some, 7),
        json!({"bound_secs": 7, "sources": [{"name": "transcripts", "roots": ["/p"], "exclude": []}]})
    );
    let entries = script_sources(
        &some,
        &Ok(
            json!({"sources": [{"name": "transcripts", "bytes": 5, "files": 1, "unreadable": 0, "seconds": 0.5}]}),
        ),
    );
    assert_eq!(entries["transcripts"]["bytes"], 5);
    assert_eq!(
        entries["build_cache"],
        json!({"not_measured": "no root to read"})
    );
    assert_eq!(
        entries["scratch"],
        json!({"not_measured": "no root to read"})
    );
    assert_eq!(
        entries.keys().collect::<Vec<_>>(),
        ["build_cache", "scratch", "transcripts"],
        "the three, by name"
    );
}

#[test]
fn a_source_over_its_bound_or_unread_is_not_measured() {
    let rooted = |name: &'static str| Source {
        name,
        roots: vec![PathBuf::from("/r")],
        exclude: Vec::new(),
    };
    let three = [
        rooted("transcripts"),
        rooted("build_cache"),
        rooted("scratch"),
    ];
    let entries = script_sources(
        &three,
        &Ok(json!({"sources": [
            {"name": "transcripts", "bytes": 9, "files": 3, "unreadable": 1, "seconds": 0.2},
            {"name": "scratch", "over_bound": true, "files": 75, "seconds": 1200.4},
        ]})),
    );
    assert_eq!(
        entries["transcripts"],
        json!({"bytes": 9, "files": 3, "unreadable": 1, "seconds": 0.2})
    );
    assert_eq!(
        entries["scratch"],
        json!({"not_measured": "over its bound of 1200 s (75 files read)"}),
        "never a partial count"
    );
    assert!(entries["build_cache"]["not_measured"].is_string());
    assert!(entries["build_cache"].get("bytes").is_none());
    // The script failed: every source it reads is not measured, with why.
    let failed = script_sources(
        &three,
        &Err("stopped after its limit of 3600 s".to_string()),
    );
    for name in ["transcripts", "build_cache", "scratch"] {
        assert_eq!(
            failed[name],
            json!({"not_measured": "the extents script: stopped after its limit of 3600 s"})
        );
    }
    // The session backups: their status file's estimated bytes, or why not.
    assert!(session_backups(None)["not_measured"].is_string());
    let dir = Scratch(scratch("backups-status"));
    let status = dir.join("status.json");
    std::fs::write(&status, r#"{"estimated_bytes": 4096}"#).expect("status");
    assert_eq!(session_backups(Some(&status)), json!({"bytes": 4096}));
    std::fs::write(&status, "{").expect("status");
    assert!(session_backups(Some(&status))["not_measured"].is_string());
    // The live database.
    assert_eq!(
        live_database(Ok(json!({"bytes": 77}))),
        json!({"bytes": 77})
    );
    assert!(
        live_database(Err("down".to_string()))["not_measured"]
            .as_str()
            .is_some_and(|why| why.contains("down"))
    );
}

#[test]
fn a_source_the_script_did_not_walk_keeps_the_scripts_reason() {
    let rooted = |name: &'static str| Source {
        name,
        roots: vec![PathBuf::from("/r")],
        exclude: Vec::new(),
    };
    let three = [
        rooted("transcripts"),
        rooted("build_cache"),
        rooted("scratch"),
    ];
    let reason = "not walked: build_cache, before it, was over its bound, so which extents \
                  it held first is unknown";
    // The real script's shapes (cc-astra A82): measured, over its bound, not walked.
    let entries = script_sources(
        &three,
        &Ok(json!({"sources": [
            {"name": "transcripts", "bytes": 4096, "files": 2, "unreadable": 0, "seconds": 0.1},
            {"name": "build_cache", "over_bound": true, "files": 7, "seconds": 1200.3},
            {"name": "scratch", "not_measured": reason},
        ]})),
    );
    assert_eq!(entries["scratch"], json!({"not_measured": reason}));
    assert_eq!(
        entries["build_cache"],
        json!({"not_measured": "over its bound of 1200 s (7 files read)"})
    );
    assert_eq!(
        entries["transcripts"],
        json!({"bytes": 4096, "files": 2, "unreadable": 0, "seconds": 0.1})
    );
    let one = |why: &str| {
        script_sources(
            &three[2..],
            &Ok(json!({"sources": [{"name": "scratch", "not_measured": why}]})),
        )["scratch"]["not_measured"]
            .as_str()
            .expect("a reason")
            .to_string()
    };
    // A control character is dropped.
    assert_eq!(
        one("not walked:\n build\u{1b}_cache"),
        "not walked: build_cache"
    );
    // A long reason is cut at WHY_MAX_CHARS characters.
    let long = "é".repeat(WHY_MAX_CHARS + 50);
    assert_eq!(WHY_MAX_CHARS, 300);
    assert_eq!(one(&long), "é".repeat(WHY_MAX_CHARS));
    // A blank reason is no reason: the generic one stands.
    for blank in ["", "  ", "\n\t\u{7}"] {
        assert_eq!(
            one(blank),
            "the extents script's answer for it has no bytes"
        );
    }
}

#[test]
fn the_test_databases_count_each_database_once() {
    let read = |url: &str| -> Result<Value, String> {
        match url {
            "u1" | "u1-again" => Ok(json!({"name": "spawn_test", "bytes": 100, "schemas": 3})),
            "u2" => Ok(json!({"name": "spawn_fleet_test", "bytes": 40, "schemas": 1})),
            _ => Err("could not connect".to_string()),
        }
    };
    let databases = |list: &[(&str, &str)]| -> Vec<(String, String)> {
        list.iter()
            .map(|(role, url)| ((*role).to_string(), (*url).to_string()))
            .collect()
    };
    assert_eq!(
        test_databases(
            &databases(&[("test", "u1"), ("fleet_test", "u2"), ("gate", "u1-again")]),
            read
        ),
        json!({"bytes": 140, "databases": 2})
    );
    assert_eq!(
        test_databases(&[], read),
        json!({"bytes": 0, "databases": 0})
    );
    let unread = test_databases(
        &databases(&[("test", "u1"), ("fleet_test", "postgres://secret@x/y")]),
        read,
    );
    let why = unread["not_measured"].as_str().expect("not measured");
    assert!(
        why.contains("fleet_test") && why.contains("could not connect"),
        "{why}"
    );
    assert!(!why.contains("secret"), "never its URL: {why}");
}

#[cfg(unix)]
#[test]
fn the_script_beside_the_started_symlink_is_found_when_the_release_has_none() {
    let dir = Scratch(scratch("extents-beside"));
    let release = dir.join("releases/7/bin");
    let live = dir.join("live/bin");
    std::fs::create_dir_all(&release).expect("release dir");
    std::fs::create_dir_all(&live).expect("live dir");
    std::fs::write(release.join("spawn"), "").expect("binary");
    std::os::unix::fs::symlink(release.join("spawn"), live.join("spawn")).expect("symlink");
    let (binary, started) = (release.join("spawn"), live.join("spawn"));
    let (exe, argv0) = (Some(binary.as_path()), Some(started.as_path()));
    // The release has no script: the one beside the started symlink.
    std::fs::write(live.join(SCRIPT), "").expect("live script");
    assert_eq!(script_beside(exe, argv0), live.join(SCRIPT));
    // The release's own script wins once there.
    std::fs::write(release.join(SCRIPT), "").expect("release script");
    assert_eq!(script_beside(exe, argv0), release.join(SCRIPT));
    // Neither: the resolved binary's sibling path, as before.
    std::fs::remove_file(release.join(SCRIPT)).expect("unlink");
    std::fs::remove_file(live.join(SCRIPT)).expect("unlink");
    assert_eq!(script_beside(exe, argv0), release.join(SCRIPT));
}

/// A fake extents script under `dir` with `body`.
fn fake(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).expect("a fake script");
    path
}

#[test]
fn the_script_is_run_bounded_and_stoppable() {
    let dir = Scratch(scratch("fake-extents"));
    let go = AtomicBool::new(false);
    let limit = Duration::from_mins(1);
    let answering = fake(
        &dir,
        "answer.py",
        "import json, sys\nconfig = json.load(sys.stdin)\nprint(json.dumps({\"sources\": [{\"name\": s[\"name\"], \"bytes\": 1} for s in config[\"sources\"]]}))\n",
    );
    let input =
        json!({"bound_secs": 5, "sources": [{"name": "scratch", "roots": ["/x"], "exclude": []}]});
    assert_eq!(
        run_script(&answering, &input, limit, &go),
        Ok(json!({"sources": [{"name": "scratch", "bytes": 1}]}))
    );
    let failing = fake(
        &dir,
        "fail.py",
        "import sys\nprint('the walk broke', file=sys.stderr)\nsys.exit(3)\n",
    );
    let failed = run_script(&failing, &input, limit, &go);
    assert!(
        failed
            .as_ref()
            .is_err_and(|why| why.contains("the walk broke")),
        "{failed:?}"
    );
    let chatty = fake(&dir, "chatty.py", "print('hello')\n");
    assert_eq!(
        run_script(&chatty, &input, limit, &go),
        Err("it gave no JSON answer".to_string())
    );
    // Its limit: stopped, and the pass's thread never waits past it.
    let sleeping = fake(&dir, "sleep.py", "import time\ntime.sleep(60)\n");
    let begun = std::time::Instant::now();
    let over = run_script(&sleeping, &input, Duration::from_millis(500), &go);
    assert!(
        over.as_ref().is_err_and(|why| why.contains("limit")),
        "{over:?}"
    );
    assert!(begun.elapsed() < Duration::from_secs(20));
    // A stop (a hold began): stopped at once.
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let setter = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        flag.store(true, Ordering::SeqCst);
    });
    let begun = std::time::Instant::now();
    let stopped = run_script(&sleeping, &input, limit, &stop);
    let _ = setter.join();
    assert_eq!(stopped, Err("stopped by a hold".to_string()));
    assert!(begun.elapsed() < Duration::from_secs(20));
}

/// Review round 3 of #391: a script that starts a process of its own (which
/// inherits its input pipe) and waits for it, given more than a pipe holds,
/// is stopped at once with everything it started.
#[test]
fn a_script_with_a_child_holding_its_input_is_still_stopped_at_once() {
    let dir = Scratch(scratch("fake-extents-forks"));
    let pid_file = dir.join("child.pid");
    let forks = fake(
        &dir,
        "forks.py",
        &format!(
            "import os, subprocess\n\
             child = subprocess.Popen(['sleep', '30'])\n\
             open({:?}, 'w').write(str(child.pid))\n\
             os.wait()\n",
            pid_file.display().to_string()
        ),
    );
    let input = json!({"bound_secs": 5, "padding": "x".repeat(8 * 1024 * 1024), "sources": []});
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let written = pid_file.clone();
    let setter = std::thread::spawn(move || {
        // Stopped once its child runs (it says its id), or after 10 s.
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while !written.exists() && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(100));
        flag.store(true, Ordering::SeqCst);
    });
    let begun = std::time::Instant::now();
    let stopped = run_script(&forks, &input, Duration::from_mins(1), &stop);
    let _ = setter.join();
    assert_eq!(stopped, Err("stopped by a hold".to_string()));
    assert!(
        begun.elapsed() < Duration::from_secs(15),
        "stopped well under its limit: {:?}",
        begun.elapsed()
    );
    let child: i32 = std::fs::read_to_string(&pid_file)
        .expect("the child's id")
        .trim()
        .parse()
        .expect("an id");
    let until = std::time::Instant::now() + Duration::from_secs(5);
    while alive(child) && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !alive(child),
        "the script's child {child} was killed with it"
    );
}

/// Whether process `pid` runs, by `/proc` (a zombie waiting to be reaped
/// has ended).
#[cfg(target_os = "linux")]
fn alive(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(')')
            .is_some_and(|(_, rest)| !rest.trim_start().starts_with('Z'))
    })
}

/// Whether process `pid` exists, by signal 0 (no such process: ended).
#[cfg(all(unix, not(target_os = "linux")))]
fn alive(pid: i32) -> bool {
    let Some(pid) = rustix::process::Pid::from_raw(pid) else {
        return false;
    };
    !matches!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH)
    )
}

/// Review rounds 5 and 6 of #391: a script that ends at once but leaves a
/// process holding its output open is answered within its stop and its
/// limit, not when that process lets the pipe go; the answer says it was
/// the output, after the script ended, that the stop or the limit cut.
#[test]
fn a_script_whose_leftover_holds_its_output_is_answered_within_its_bounds() {
    let dir = Scratch(scratch("fake-extents-leftover"));
    let pid_file = dir.join("leftover.pid");
    let leaves = fake(
        &dir,
        "leaves.py",
        &format!(
            "import subprocess\n\
             child = subprocess.Popen(['sleep', '30'])\n\
             open({:?}, 'w').write(str(child.pid))\n\
             print('{{}}')\n",
            pid_file.display().to_string()
        ),
    );
    let input = json!({"bound_secs": 5, "sources": []});
    // Each run's leftover is the test's to end.
    let end_leftover = || {
        if let Some(pid) = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok())
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    };
    // Its limit: the script ends well before it, its output does not; the
    // wait for that output ends at the limit.
    let go = AtomicBool::new(false);
    let begun = std::time::Instant::now();
    let over = run_script(&leaves, &input, Duration::from_secs(5), &go);
    assert_eq!(
        over,
        Err("output stayed open past its limit of 5 s".to_string())
    );
    assert!(
        begun.elapsed() < Duration::from_secs(10),
        "{:?}",
        begun.elapsed()
    );
    end_leftover();
    // A stop, set the moment the wait for its output begins (the script
    // has ended and is reaped): what it cuts is that wait.
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    GATHERING.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || flag.store(true, Ordering::SeqCst)));
    });
    let begun = std::time::Instant::now();
    let stopped = run_script(&leaves, &input, Duration::from_mins(1), &stop);
    GATHERING.with(|hook| *hook.borrow_mut() = None);
    assert_eq!(
        stopped,
        Err("output stayed open after stop".to_string()),
        "the wait for its output was what the stop ended"
    );
    assert!(
        begun.elapsed() < Duration::from_secs(10),
        "{:?}",
        begun.elapsed()
    );
    end_leftover();
}

/// Review round 7 of #391: a loop stopped while the gate is read starts no
/// reading.
#[test]
fn a_stop_during_the_gate_starts_no_reading() {
    let mut world = Fake::new(None, 10 * DAY_MS);
    let mut sampler = Sampler::default();
    world.cancel_on_holds = Some(sampler.canceller());
    assert_eq!(sampler.check_with(0, &mut world), Ok(None));
    assert_eq!(world.holds_read, 1, "the gate was read");
    assert_eq!(world.started, 0, "no reading started after the stop");
    assert_eq!(sampler.check_with(RETRY_MS, &mut world), Ok(None));
    assert_eq!(world.started, 0, "nor later");
}

/// Review round 8 of PR #391: the plan reads the disk outside the cancel's
/// lock, so a stop while it is made is answered at once (not after the
/// disk), and the reading it was made for never starts.
#[test]
fn a_stop_while_the_plan_is_made_waits_on_no_disk_and_starts_no_reading() {
    let mut world = Fake::new(None, 10 * DAY_MS);
    let mut sampler = Sampler::default();
    world.cancel_on_prepare = Some(sampler.canceller());
    assert_eq!(sampler.check_with(0, &mut world), Ok(None));
    assert_eq!(world.prepared, 1, "the plan was made");
    assert_eq!(world.started, 0, "no reading started after the stop");
    assert_eq!(sampler.check_with(RETRY_MS, &mut world), Ok(None));
    assert_eq!(world.started, 0, "nor later");
}

/// Review M4 of PR #391: a script that never reads its input, given more
/// than a pipe holds, is still stopped at once: its input is written beside
/// the watch of its stop, never before it.
#[test]
fn a_script_that_reads_no_input_is_still_stopped_at_once() {
    let dir = Scratch(scratch("fake-extents-deaf"));
    let deaf = fake(&dir, "deaf.py", "import time\ntime.sleep(60)\n");
    // Far more than a pipe's buffer (64 KiB on Linux).
    let input = json!({"bound_secs": 5, "padding": "x".repeat(8 * 1024 * 1024), "sources": []});
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let setter = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        flag.store(true, Ordering::SeqCst);
    });
    let begun = std::time::Instant::now();
    let stopped = run_script(&deaf, &input, Duration::from_mins(1), &stop);
    let _ = setter.join();
    assert_eq!(stopped, Err("stopped by a hold".to_string()));
    assert!(
        begun.elapsed() < Duration::from_secs(10),
        "stopped well under its limit: {:?}",
        begun.elapsed()
    );
}

/// The real script, as the loop runs it: the tree's
/// scripts/storage-extents.py, which is the owner's (180-owner.diff). A tree
/// without it yet says so and checks nothing of it.
fn real_script() -> Option<PathBuf> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/storage-extents.py");
    if script.is_file() {
        Some(script)
    } else {
        eprintln!(
            "no {}: the owner's script is not in this tree yet; not checked",
            script.display()
        );
        None
    }
}

/// Whether the filesystem holding `dir` maps a file's extents for the
/// script (FIEMAP). A tmpfs does not (the ioctl fails with `EOPNOTSUPP`), so
/// the script counts every file there as unreadable: a `TMPDIR` on tmpfs
/// says so and skips the counts that need extents. Any other filesystem,
/// or one statfs cannot read, checks them all.
fn maps_extents(dir: &Path) -> bool {
    match crate::alerts::fs_type(dir) {
        Ok(kind) if kind == crate::alerts::TMPFS_MAGIC => {
            eprintln!(
                "{} is on a tmpfs, which maps no extents (FIEMAP): the script's file counts \
                 there are not checked; run with TMPDIR on an extent filesystem (btrfs, ext4) \
                 to check them",
                dir.display()
            );
            false
        }
        _ => true,
    }
}

#[test]
fn the_extents_script_gives_no_partial_count_past_its_bound() {
    let Some(script) = real_script() else {
        return;
    };
    let dir = Scratch(scratch("extents-bound"));
    file(&dir.join("full/a.bin"), 64 * 1024);
    file(&dir.join("full/b/c.bin"), 64 * 1024);
    std::fs::create_dir_all(dir.join("empty")).expect("an empty root");
    let go = AtomicBool::new(false);
    let limit = Duration::from_mins(1);
    let source = |root: &Path| Source {
        name: "scratch",
        roots: vec![root.to_path_buf()],
        exclude: Vec::new(),
    };
    let full = [source(&dir.join("full"))];
    let over = run_script(
        &script,
        &script_input(&full, 0)
            .as_object()
            .map(|object| {
                let mut object = object.clone();
                object.insert("bound_secs".into(), json!(-1));
                Value::Object(object)
            })
            .expect("an object"),
        limit,
        &go,
    )
    .expect("the script's answer");
    let entry = &over["sources"][0];
    assert_eq!(entry["over_bound"], true, "{over}");
    assert!(entry.get("bytes").is_none(), "no partial count: {over}");
    assert!(script_sources(&full, &Ok(over.clone()))["scratch"]["not_measured"].is_string());
    let empty = [source(&dir.join("empty"))];
    let read =
        run_script(&script, &script_input(&empty, BOUND_SECS), limit, &go).expect("the answer");
    assert_eq!(read["sources"][0]["bytes"], 0, "{read}");
    assert_eq!(read["sources"][0]["files"], 0, "{read}");
    // Within its bound, the files are counted (each extent once).
    let read =
        run_script(&script, &script_input(&full, BOUND_SECS), limit, &go).expect("the answer");
    if maps_extents(&dir) {
        assert_eq!(read["sources"][0]["files"], 2, "{read}");
    }
    assert!(
        !read.to_string().contains(&*dir.display().to_string()),
        "never a path: {read}"
    );
}

#[test]
fn the_extents_script_counts_a_directory_it_cannot_list() {
    use std::os::unix::fs::PermissionsExt;
    let Some(script) = real_script() else {
        return;
    };
    let dir = Scratch(scratch("extents-unlisted"));
    file(&dir.join("root/a.bin"), 4096);
    file(&dir.join("root/locked/b.bin"), 4096);
    let locked = dir.join("root/locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("chmod 000");
    let listable = std::fs::read_dir(&locked).is_ok();
    let go = AtomicBool::new(false);
    let sources = [
        Source {
            name: "scratch",
            roots: vec![dir.join("root")],
            exclude: Vec::new(),
        },
        Source {
            name: "build_cache",
            roots: vec![dir.join("absent")],
            exclude: Vec::new(),
        },
    ];
    let read = run_script(
        &script,
        &script_input(&sources, BOUND_SECS),
        Duration::from_mins(1),
        &go,
    );
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("chmod back");
    let read = read.expect("the answer");
    if !listable && maps_extents(&dir) {
        // Never measured low with no sign.
        assert_eq!(read["sources"][0]["unreadable"], 1, "{read}");
        assert_eq!(read["sources"][0]["files"], 1, "{read}");
    }
    // A root that does not exist counts nowhere.
    assert_eq!(
        read["sources"][1],
        json!({"name": "build_cache", "bytes": 0, "files": 0, "unreadable": 0,
               "seconds": read["sources"][1]["seconds"]})
    );
}

#[test]
fn a_reading_is_taken_daily_outside_every_hold() {
    let start = 5 * DAY_MS;
    // The newest reading is two days old: one is due at the first pass.
    let mut world = Fake::new(Some(start - 2 * DAY_MS), start);
    let mut sampler = Sampler::default();
    let mut now = 1_000;
    let begun = sampler.check_with(now, &mut world);
    assert!(
        begun
            .as_ref()
            .is_ok_and(|line| line.as_deref().is_some_and(|line| line.contains("reading"))),
        "{begun:?}"
    );
    let written = until_written(&mut sampler, &mut world, &mut now);
    assert!(
        written.as_ref().is_ok_and(|line| line
            .as_deref()
            .is_some_and(|line| line.starts_with("storage bytes: recorded"))),
        "{written:?}"
    );
    assert_eq!(world.written.len(), 1);
    let record = &world.written[0];
    assert_eq!(record["type"], "host.storage_bytes");
    assert_eq!(
        record["sources"]
            .as_object()
            .expect("sources")
            .keys()
            .collect::<Vec<_>>(),
        [
            "build_cache",
            "live_database",
            "scratch",
            "session_backups",
            "test_databases",
            "transcripts"
        ]
    );
    assert_eq!(record["sources"]["live_database"], json!({"bytes": 300}));
    // Not again within the day: no read of the store at all until then.
    let reads = world.readings_read;
    assert_eq!(sampler.check_with(now + DAY_MS - 1, &mut world), Ok(None));
    assert_eq!(world.readings_read, reads);
    // A loop started again within the day reads the newest and waits.
    let mut restarted = Sampler::default();
    world.db_now = start + 3_600_000;
    assert_eq!(restarted.check_with(10, &mut world), Ok(None));
    assert_eq!(world.started, 1, "no second reading");
    assert_eq!(
        restarted.check_with(10 + DAY_MS - 3_600_000 - 1, &mut world),
        Ok(None)
    );
    assert_eq!(
        world.readings_read,
        reads + 1,
        "looked once, then waits for the day's end"
    );
    // A day after the newest, by the database's clock: due again.
    world.db_now = start + DAY_MS;
    let again = restarted.check_with(10 + DAY_MS - 3_600_000, &mut world);
    assert!(again.is_ok_and(|line| line.is_some()));
    assert_eq!(world.started, 2);
    // During a hold, never: and nothing recorded.
    let mut held = Fake::new(None, start);
    held.holds = Ok(json!({"holds": [{"source": "spawn"}]}));
    let mut sampler = Sampler::default();
    for at in [0, RETRY_MS, 2 * RETRY_MS] {
        let line = sampler.check_with(at, &mut held);
        assert!(line.is_ok_and(|line| line.is_some_and(|line| line.contains("(owner gate)"))));
    }
    assert_eq!(held.started, 0);
    assert!(held.written.is_empty());
}

#[test]
fn a_reading_in_flight_stops_when_the_holds_cannot_be_read() {
    let (release, wait) = std::sync::mpsc::channel();
    let mut world = Fake::new(None, 10 * DAY_MS);
    world.slow = Some(wait);
    let mut sampler = Sampler::default();
    assert!(sampler.check_with(0, &mut world).is_ok());
    world.holds = Err("the store is down".to_string());
    let stopped = sampler.check_with(5_000, &mut world);
    assert_eq!(
        stopped,
        Err("storage bytes: stopped the reading: the holds could not be read: the store is down; trying again in 600 s".to_string())
    );
    assert!(
        world.stops[0].load(Ordering::SeqCst),
        "its script told to stop"
    );
    // The holds read again: no second reading beside the one still running.
    world.holds = Ok(json!({"holds": []}));
    assert_eq!(sampler.check_with(5_000 + RETRY_MS, &mut world), Ok(None));
    assert_eq!(world.started, 1);
    let _ = release.send(());
    let mut now = 5_000 + RETRY_MS;
    let mut started = false;
    for _ in 0..200 {
        now += 10;
        let _ = sampler.check_with(now, &mut world);
        if world.started == 2 {
            started = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(started, "a new reading once the old one ended");
    assert!(world.written.len() <= 1);
}

#[test]
fn a_store_that_cannot_be_read_is_said_once_per_retry() {
    let mut world = Fake::new(None, 10 * DAY_MS);
    world.readings_error = Some("connection reset".to_string());
    let mut sampler = Sampler::default();
    assert_eq!(
        sampler.check_with(0, &mut world),
        Err("storage bytes: the readings could not be read: connection reset; trying again in 600 s".to_string())
    );
    for at in [1, 1000, RETRY_MS - 1] {
        assert_eq!(sampler.check_with(at, &mut world), Ok(None));
    }
    assert_eq!(world.readings_read, 1);
    assert!(sampler.check_with(RETRY_MS, &mut world).is_err());
    assert_eq!(world.readings_read, 2);
    // The holds, the same way.
    world.readings_error = None;
    world.holds = Err("timeout".to_string());
    assert_eq!(
        sampler.check_with(2 * RETRY_MS, &mut world),
        Err(
            "storage bytes: the holds could not be read: timeout; trying again in 600 s"
                .to_string()
        )
    );
    assert_eq!(sampler.check_with(3 * RETRY_MS - 1, &mut world), Ok(None));
    assert_eq!(world.holds_read, 1);
    assert_eq!(world.started, 0);
}

/// The environment `vars` names, as `crate::env_value` reads it: an unset
/// or empty variable is none.
fn env_of(vars: &[(&str, PathBuf)]) -> impl Fn(&str) -> Option<String> {
    let vars: Vec<(String, String)> = vars
        .iter()
        .map(|(name, path)| ((*name).to_string(), path.display().to_string()))
        .collect();
    move |name: &str| {
        vars.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .filter(|value| !value.is_empty())
    }
}

#[test]
fn the_build_cache_counts_the_xdg_cache_and_bun_and_pnpm_when_present() {
    let home = Scratch(scratch("cache-home"));
    // Nothing there yet: the XDG cache alone, as before (its root counted
    // whether or not it is there); neither Bun's nor pnpm's.
    assert_eq!(
        build_cache_roots(env_of(&[("HOME", home.to_path_buf())])),
        [home.join(".cache")]
    );
    file(&home.join(".cache/pip/a"), 1);
    file(&home.join(".bun/install/cache/react@19/index.js"), 1);
    file(&home.join(".local/share/pnpm/store/v10/files/00/a"), 1);
    assert_eq!(
        build_cache_roots(env_of(&[("HOME", home.to_path_buf())])),
        [
            home.join(".cache"),
            home.join(".bun/install/cache"),
            home.join(".local/share/pnpm/store"),
        ]
    );
    // The variables win over the places under HOME.
    let elsewhere = Scratch(scratch("cache-elsewhere"));
    std::fs::create_dir_all(elsewhere.join("xdg")).expect("xdg");
    std::fs::create_dir_all(elsewhere.join("bun")).expect("bun");
    std::fs::create_dir_all(elsewhere.join("pnpm/store")).expect("pnpm");
    assert_eq!(
        build_cache_roots(env_of(&[
            ("HOME", home.to_path_buf()),
            ("XDG_CACHE_HOME", elsewhere.join("xdg")),
            ("BUN_INSTALL_CACHE_DIR", elsewhere.join("bun")),
            ("PNPM_HOME", elsewhere.join("pnpm")),
        ])),
        [
            elsewhere.join("xdg"),
            elsewhere.join("bun"),
            elsewhere.join("pnpm/store"),
        ]
    );
    // A named Bun or pnpm cache that is not there is not counted; an empty
    // variable is no variable.
    assert_eq!(
        build_cache_roots(env_of(&[
            ("HOME", home.to_path_buf()),
            ("XDG_CACHE_HOME", PathBuf::new()),
            ("BUN_INSTALL_CACHE_DIR", elsewhere.join("no-bun")),
            ("PNPM_HOME", elsewhere.join("no-pnpm")),
        ])),
        [home.join(".cache")]
    );
    // No HOME and no variables: no root, so the source is not measured.
    assert!(build_cache_roots(env_of(&[])).is_empty());
}

#[test]
fn a_build_cache_reached_two_ways_is_counted_once() {
    let home = Scratch(scratch("cache-twice"));
    file(&home.join(".cache/bun/react@19/index.js"), 1);
    file(&home.join(".local/share/pnpm/store/v10/a"), 1);
    // Bun's cache named as the XDG cache itself, and pnpm's store through a
    // symlink to it: each counted once, the first way it is reached kept.
    std::fs::create_dir_all(home.join(".bun/install")).expect("bun parent");
    std::os::unix::fs::symlink(home.join(".cache"), home.join(".bun/install/cache"))
        .expect("symlink");
    std::fs::create_dir_all(home.join("pnpm")).expect("pnpm home");
    std::os::unix::fs::symlink(
        home.join(".local/share/pnpm/store"),
        home.join("pnpm/store"),
    )
    .expect("symlink");
    assert_eq!(
        build_cache_roots(env_of(&[
            ("HOME", home.to_path_buf()),
            ("PNPM_HOME", home.join("pnpm")),
        ])),
        [home.join(".cache"), home.join("pnpm/store")]
    );
    assert_eq!(
        build_cache_roots(env_of(&[
            ("HOME", home.to_path_buf()),
            ("XDG_CACHE_HOME", home.join(".cache")),
            ("BUN_INSTALL_CACHE_DIR", home.join(".cache/")),
        ])),
        [home.join(".cache"), home.join(".local/share/pnpm/store")]
    );
    // pnpm's store reached as Bun's cache is (through a symlink) and as the
    // XDG cache itself (a variable): pnpm's way is the one dropped.
    std::fs::create_dir_all(home.join("bun-cache")).expect("bun cache");
    std::fs::create_dir_all(home.join("pnpm-to-bun")).expect("pnpm home");
    std::os::unix::fs::symlink(home.join("bun-cache"), home.join("pnpm-to-bun/store"))
        .expect("symlink");
    assert_eq!(
        build_cache_roots(env_of(&[
            ("HOME", home.to_path_buf()),
            ("BUN_INSTALL_CACHE_DIR", home.join("bun-cache")),
            ("PNPM_HOME", home.join("pnpm-to-bun")),
        ])),
        [home.join(".cache"), home.join("bun-cache")]
    );
    std::fs::create_dir_all(home.join("pnpm-to-xdg")).expect("pnpm home");
    std::os::unix::fs::symlink(home.join(".cache"), home.join("pnpm-to-xdg/store"))
        .expect("symlink");
    assert_eq!(
        build_cache_roots(env_of(&[
            ("HOME", home.to_path_buf()),
            ("BUN_INSTALL_CACHE_DIR", home.join("bun-cache")),
            ("PNPM_HOME", home.join("pnpm-to-xdg")),
        ])),
        [home.join(".cache"), home.join("bun-cache")]
    );
}
