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
use std::time::{Duration, Instant};

const MIB: u64 = 1_048_576;

use crate::test_scratch::TestScratch as Scratch;

fn answer() -> Map<String, Value> {
    Map::from_iter([
        (
            "transcripts".into(),
            json!({"bytes": 512, "files": 2, "unreadable": 0, "seconds": 0.1}),
        ),
        (
            "build_cache".into(),
            json!({"bytes": MIB, "files": 1, "unreadable": 0, "seconds": 0.1}),
        ),
        ("scratch".into(), json!({"not_measured": "no root to read"})),
        (
            "session_backups".into(),
            json!({"not_measured": "no status file is configured"}),
        ),
        ("test_databases".into(), json!({"bytes": 0, "databases": 0})),
    ])
}

struct Fake {
    newest_at: Option<i64>,
    db_now: i64,
    readings_error: Option<String>,
    holds: Result<Value, String>,
    settings: StorageBytesSettings,
    slow: Option<Receiver<()>>,
    started: usize,
    readings_read: usize,
    holds_read: usize,
    stops: Vec<Arc<AtomicBool>>,
    written: Vec<Value>,
    cancel_on_holds: Option<Cancel>,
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
        Ok(
            json!({"now_ms": self.db_now, "newest": self.newest_at.map(|at| json!({"at_ms": at, "sources": {}}))}),
        )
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
    fn prepare(&mut self, _: &StorageBytesSettings) -> Plan {
        self.prepared += 1;
        if let Some(cancel) = self.cancel_on_prepare.take() {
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
    fn start(&mut self, _: Plan) -> Flight {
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
        if record.get("type").is_some() {
            self.newest_at = Some(self.db_now);
        }
        Ok(1)
    }
}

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

fn fake(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).expect("fake script");
    path
}

fn rooted_three() -> [Source; 3] {
    let mk = |name| Source {
        name,
        roots: vec![PathBuf::from("/r")],
        exclude: Vec::new(),
    };
    [mk("transcripts"), mk("build_cache"), mk("scratch")]
}

fn env_of(vars: &[(&str, PathBuf)]) -> impl Fn(&str) -> Option<String> {
    let vars: Vec<(String, String)> = vars
        .iter()
        .map(|(k, p)| ((*k).to_string(), p.display().to_string()))
        .collect();
    move |name: &str| {
        vars.iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
    }
}

#[cfg(target_os = "linux")]
fn alive(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(')').is_some_and(|(_, rest)| {
            !matches!(
                rest.trim_start().as_bytes().first(),
                Some(b'Z' | b'X' | b'x')
            )
        })
    })
}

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

fn real_script() -> Option<PathBuf> {
    let s = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/storage-extents.py");
    s.is_file().then_some(s)
}

fn maps_extents(dir: &Path) -> bool {
    !matches!(crate::alerts::fs_type(dir), Ok(k) if k == crate::alerts::TMPFS_MAGIC)
}

#[test]
fn owner_holds_and_cancels_gate_readings() {
    let dir = Scratch(scratch("quiet"));
    let quiet = dir.join("owner-gate.state");
    let held = |settings: StorageBytesSettings, holds: Value| {
        let mut world = Fake::new(None, 10 * DAY_MS);
        world.settings = settings;
        world.holds = Ok(holds);
        let mut s = Sampler::default();
        (s.check_with(1000, &mut world), world.started)
    };
    let quiet_set = StorageBytesSettings {
        quiet_hold_file: Some(quiet.clone()),
        ..StorageBytesSettings::default()
    };
    let none = json!({"holds": []});
    for text in [None, Some("IN PROGRESS fd at 10:00\nENDED\n"), Some("")] {
        if let Some(t) = text {
            std::fs::write(&quiet, t).unwrap();
        }
        let (line, started) = held(quiet_set.clone(), none.clone());
        assert_eq!(started, 0, "{text:?}");
        assert!(
            line.unwrap()
                .unwrap()
                .starts_with("storage bytes: not measured (owner gate): the quiet-hold file")
        );
    }
    std::fs::write(&quiet, "ENDED fd at 10:05\n").unwrap();
    assert_eq!(quiet_hold(Some(&quiet)), None);
    assert_eq!(held(quiet_set.clone(), none.clone()).1, 1);
    assert_eq!(quiet_hold(None), None);
    assert_eq!(held(StorageBytesSettings::default(), none).1, 1);

    let holds = json!({"now_ms": 1, "holds": [{"source": "spawn", "hold": 3, "expires_ms": 9}]});
    assert_eq!(
        source_hold(&holds).as_deref(),
        Some("the owner holds spawn")
    );
    let (line, started) = held(quiet_set, holds);
    assert_eq!(started, 0);
    assert!(
        line.unwrap()
            .unwrap()
            .contains("(owner gate): the owner holds spawn")
    );

    // Retry cadence on hold + in-flight stop on new hold.
    let mut w = Fake::new(None, 10 * DAY_MS);
    w.holds = Ok(json!({"holds": [{"source": "spawn"}]}));
    let mut s = Sampler::default();
    assert!(s.check_with(0, &mut w).is_ok());
    assert_eq!(s.check_with(RETRY_MS - 1, &mut w), Ok(None));
    assert_eq!(w.readings_read, 1);
    w.holds = Ok(json!({"holds": []}));
    assert!(s.check_with(RETRY_MS, &mut w).is_ok());
    assert!(w.started == 1 && w.written.len() <= 1);

    let (release, wait) = mpsc::channel();
    let mut w = Fake::new(None, 10 * DAY_MS);
    w.slow = Some(wait);
    let mut s = Sampler::default();
    assert!(s.check_with(0, &mut w).is_ok());
    w.holds = Ok(json!({"holds": [{"source": "spawn"}]}));
    assert!(
        s.check_with(5_000, &mut w)
            .is_err_and(|l| l.contains("stopped the reading: (owner gate) the owner holds spawn"))
    );
    assert!(w.stops[0].load(Ordering::SeqCst) && w.written.is_empty());
    let _ = release.send(());

    // Cancel during gate or prepare starts no reading.
    for on_prepare in [false, true] {
        let mut w = Fake::new(None, 10 * DAY_MS);
        let mut s = Sampler::default();
        if on_prepare {
            w.cancel_on_prepare = Some(s.canceller());
        } else {
            w.cancel_on_holds = Some(s.canceller());
        }
        assert_eq!(s.check_with(0, &mut w), Ok(None));
        assert_eq!(if on_prepare { w.prepared } else { w.holds_read }, 1);
        assert_eq!(s.check_with(RETRY_MS, &mut w), Ok(None));
        assert_eq!(w.started, 0);
    }
}

#[test]
fn sampler_daily_cadence_and_error_retry_contracts() {
    let start = 5 * DAY_MS;
    let mut w = Fake::new(Some(start - 2 * DAY_MS), start);
    let mut s = Sampler::default();
    let mut now = 1_000;
    assert!(
        s.check_with(now, &mut w)
            .unwrap()
            .unwrap()
            .contains("reading")
    );
    assert!(
        until_written(&mut s, &mut w, &mut now)
            .unwrap()
            .unwrap()
            .starts_with("storage bytes: recorded")
    );
    assert_eq!(w.written.len(), 1);
    assert_eq!(w.written[0]["type"], "host.storage_bytes");
    assert_eq!(
        w.written[0]["sources"]
            .as_object()
            .unwrap()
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
    assert_eq!(
        w.written[0]["sources"]["live_database"],
        json!({"bytes": 300})
    );
    let reads = w.readings_read;
    assert_eq!(s.check_with(now + DAY_MS - 1, &mut w), Ok(None));
    assert_eq!(w.readings_read, reads);

    let mut restarted = Sampler::default();
    w.db_now = start + 3_600_000;
    assert_eq!(restarted.check_with(10, &mut w), Ok(None));
    assert_eq!(
        restarted.check_with(10 + DAY_MS - 3_600_000 - 1, &mut w),
        Ok(None)
    );
    assert_eq!((w.started, w.readings_read), (1, reads + 1));
    w.db_now = start + DAY_MS;
    assert!(
        restarted
            .check_with(10 + DAY_MS - 3_600_000, &mut w)
            .unwrap()
            .is_some()
    );
    assert_eq!(w.started, 2);

    let mut held = Fake::new(None, start);
    held.holds = Ok(json!({"holds": [{"source": "spawn"}]}));
    let mut hs = Sampler::default();
    for at in [0, RETRY_MS, 2 * RETRY_MS] {
        assert!(
            hs.check_with(at, &mut held)
                .unwrap()
                .unwrap()
                .contains("(owner gate)")
        );
    }
    assert!(held.started == 0 && held.written.is_empty());
}

#[test]
fn sampler_hold_and_store_read_error_retry_contract() {
    // Holds error stops in-flight reading and waits for it to finish before restarting.
    let (release, wait) = mpsc::channel();
    let mut w = Fake::new(None, 10 * DAY_MS);
    w.slow = Some(wait);
    let mut s = Sampler::default();
    assert!(s.check_with(0, &mut w).is_ok());
    w.holds = Err("the store is down".into());
    assert_eq!(
        s.check_with(5_000, &mut w),
        Err("storage bytes: stopped the reading: the holds could not be read: the store is down; trying again in 600 s".into())
    );
    assert!(w.stops[0].load(Ordering::SeqCst));
    w.holds = Ok(json!({"holds": []}));
    assert_eq!(s.check_with(5_000 + RETRY_MS, &mut w), Ok(None));
    assert_eq!(w.started, 1);
    let _ = release.send(());
    let mut t = 5_000 + RETRY_MS;
    for _ in 0..200 {
        t += 10;
        let _ = s.check_with(t, &mut w);
        if w.started == 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(w.started == 2 && w.written.len() <= 1);

    // Store read errors reported once per retry window.
    let mut w = Fake::new(None, 10 * DAY_MS);
    w.readings_error = Some("connection reset".into());
    let mut s = Sampler::default();
    assert_eq!(
        s.check_with(0, &mut w),
        Err("storage bytes: the readings could not be read: connection reset; trying again in 600 s".into())
    );
    for at in [1, 1000, RETRY_MS - 1] {
        assert_eq!(s.check_with(at, &mut w), Ok(None));
    }
    assert!(
        w.readings_read == 1 && s.check_with(RETRY_MS, &mut w).is_err() && w.readings_read == 2
    );
    w.readings_error = None;
    w.holds = Err("timeout".into());
    assert_eq!(
        s.check_with(2 * RETRY_MS, &mut w),
        Err("storage bytes: the holds could not be read: timeout; trying again in 600 s".into())
    );
    assert_eq!(s.check_with(3 * RETRY_MS - 1, &mut w), Ok(None));
    assert_eq!((w.holds_read, w.started), (1, 0));
}

#[test]
fn script_input_sources_reasons_and_databases_contract() {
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
            {"name": "build_cache", "roots": ["/home/a/.cache", "/home/a/.bun/install/cache"], "exclude": []},
            {"name": "scratch", "roots": ["/data/tmp"], "exclude": ["/data/tmp/ccd-pg"]},
        ]})
    );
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
        ["build_cache", "scratch", "transcripts"]
    );

    let three = rooted_three();
    let e = script_sources(
        &three,
        &Ok(json!({"sources": [
            {"name": "transcripts", "bytes": 9, "files": 3, "unreadable": 1, "seconds": 0.2},
            {"name": "scratch", "over_bound": true, "files": 75, "seconds": 1200.4},
        ]})),
    );
    assert_eq!(
        e["transcripts"],
        json!({"bytes": 9, "files": 3, "unreadable": 1, "seconds": 0.2})
    );
    assert_eq!(
        e["scratch"],
        json!({"not_measured": "over its bound of 1200 s (75 files read)"})
    );
    assert!(
        e["build_cache"]["not_measured"].is_string() && e["build_cache"].get("bytes").is_none()
    );

    let failed = script_sources(&three, &Err("stopped after its limit of 3600 s".into()));
    for name in ["transcripts", "build_cache", "scratch"] {
        assert_eq!(
            failed[name],
            json!({"not_measured": "the extents script: stopped after its limit of 3600 s"})
        );
    }

    assert!(session_backups(None)["not_measured"].is_string());
    let dir = Scratch(scratch("backups-status"));
    let status = dir.join("status.json");
    std::fs::write(&status, r#"{"estimated_bytes": 4096}"#).unwrap();
    assert_eq!(session_backups(Some(&status)), json!({"bytes": 4096}));
    std::fs::write(&status, "{").unwrap();
    assert!(session_backups(Some(&status))["not_measured"].is_string());
    assert_eq!(
        live_database(Ok(json!({"bytes": 77}))),
        json!({"bytes": 77})
    );
    assert!(
        live_database(Err("down".into()))["not_measured"]
            .as_str()
            .unwrap()
            .contains("down")
    );
}

#[test]
fn not_walked_reasons_and_test_database_dedup_contract() {
    let three = rooted_three();
    // Not-walked reason sanitization + test DB deduplication.
    let reason = "not walked: build_cache, before it, was over its bound, so which extents it held first is unknown";
    let nw = script_sources(
        &three,
        &Ok(json!({"sources": [
            {"name": "transcripts", "bytes": 4096, "files": 2, "unreadable": 0, "seconds": 0.1},
            {"name": "build_cache", "over_bound": true, "files": 7, "seconds": 1200.3},
            {"name": "scratch", "not_measured": reason},
        ]})),
    );
    assert_eq!(nw["scratch"], json!({"not_measured": reason}));
    assert_eq!(
        nw["build_cache"],
        json!({"not_measured": "over its bound of 1200 s (7 files read)"})
    );
    let one = |why: &str| {
        script_sources(
            &three[2..],
            &Ok(json!({"sources": [{"name": "scratch", "not_measured": why}]})),
        )["scratch"]["not_measured"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(
        one("not walked:\n build\u{1b}_cache"),
        "not walked: build_cache"
    );
    assert_eq!(WHY_MAX_CHARS, 300);
    assert_eq!(
        one(&"é".repeat(WHY_MAX_CHARS + 50)),
        "é".repeat(WHY_MAX_CHARS)
    );
    for blank in ["", "  ", "\n\t\u{7}"] {
        assert_eq!(
            one(blank),
            "the extents script's answer for it has no bytes"
        );
    }

    let read = |url: &str| match url {
        "u1" | "u1-again" => Ok(json!({"name": "spawn_test", "bytes": 100, "schemas": 3})),
        "u2" => Ok(json!({"name": "spawn_fleet_test", "bytes": 40, "schemas": 1})),
        _ => Err("could not connect".into()),
    };
    let dbs = |l: &[(&str, &str)]| {
        l.iter()
            .map(|(r, u)| ((*r).into(), (*u).into()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        test_databases(
            &dbs(&[("test", "u1"), ("fleet_test", "u2"), ("gate", "u1-again")]),
            read
        ),
        json!({"bytes": 140, "databases": 2})
    );
    assert_eq!(
        test_databases(&[], read),
        json!({"bytes": 0, "databases": 0})
    );
    let unread = test_databases(
        &dbs(&[("test", "u1"), ("fleet_test", "postgres://secret@x/y")]),
        read,
    );
    let why = unread["not_measured"].as_str().unwrap();
    assert!(
        why.contains("fleet_test") && why.contains("could not connect") && !why.contains("secret")
    );
}

#[cfg(unix)]
#[test]
fn script_beside_and_build_cache_root_dedup_contract() {
    let dir = Scratch(scratch("extents-beside"));
    let (release, live) = (dir.join("releases/7/bin"), dir.join("live/bin"));
    std::fs::create_dir_all(&release).unwrap();
    std::fs::create_dir_all(&live).unwrap();
    std::fs::write(release.join("spawn"), "").unwrap();
    std::os::unix::fs::symlink(release.join("spawn"), live.join("spawn")).unwrap();
    let (binary, started) = (release.join("spawn"), live.join("spawn"));
    let (exe, argv0) = (Some(binary.as_path()), Some(started.as_path()));
    std::fs::write(live.join(SCRIPT), "").unwrap();
    assert_eq!(script_beside(exe, argv0), live.join(SCRIPT));
    std::fs::write(release.join(SCRIPT), "").unwrap();
    assert_eq!(script_beside(exe, argv0), release.join(SCRIPT));
    std::fs::remove_file(release.join(SCRIPT)).unwrap();
    std::fs::remove_file(live.join(SCRIPT)).unwrap();
    assert_eq!(script_beside(exe, argv0), release.join(SCRIPT));

    let home = Scratch(scratch("cache-home"));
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
            home.join(".local/share/pnpm/store")
        ]
    );
    let elsewhere = Scratch(scratch("cache-elsewhere"));
    for sub in ["xdg", "bun", "pnpm/store"] {
        std::fs::create_dir_all(elsewhere.join(sub)).unwrap();
    }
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
            elsewhere.join("pnpm/store")
        ]
    );
    assert_eq!(
        build_cache_roots(env_of(&[
            ("HOME", home.to_path_buf()),
            ("XDG_CACHE_HOME", PathBuf::new()),
            ("BUN_INSTALL_CACHE_DIR", elsewhere.join("no-bun")),
            ("PNPM_HOME", elsewhere.join("no-pnpm")),
        ])),
        [home.join(".cache")]
    );
    assert!(build_cache_roots(env_of(&[])).is_empty());

    // Symlink / duplicate path dedup keeps the first way reached.
    let dup = Scratch(scratch("cache-twice"));
    file(&dup.join(".cache/bun/react@19/index.js"), 1);
    file(&dup.join(".local/share/pnpm/store/v10/a"), 1);
    for sub in [
        ".bun/install",
        "pnpm",
        "bun-cache",
        "pnpm-to-bun",
        "pnpm-to-xdg",
    ] {
        std::fs::create_dir_all(dup.join(sub)).unwrap();
    }
    std::os::unix::fs::symlink(dup.join(".cache"), dup.join(".bun/install/cache")).unwrap();
    std::os::unix::fs::symlink(dup.join(".local/share/pnpm/store"), dup.join("pnpm/store"))
        .unwrap();
    std::os::unix::fs::symlink(dup.join("bun-cache"), dup.join("pnpm-to-bun/store")).unwrap();
    std::os::unix::fs::symlink(dup.join(".cache"), dup.join("pnpm-to-xdg/store")).unwrap();
    assert_eq!(
        build_cache_roots(env_of(&[
            ("HOME", dup.to_path_buf()),
            ("PNPM_HOME", dup.join("pnpm"))
        ])),
        [dup.join(".cache"), dup.join("pnpm/store")]
    );
    assert_eq!(
        build_cache_roots(env_of(&[
            ("HOME", dup.to_path_buf()),
            ("XDG_CACHE_HOME", dup.join(".cache")),
            ("BUN_INSTALL_CACHE_DIR", dup.join(".cache/")),
        ])),
        [dup.join(".cache"), dup.join(".local/share/pnpm/store")]
    );
    for pnpm in ["pnpm-to-bun", "pnpm-to-xdg"] {
        assert_eq!(
            build_cache_roots(env_of(&[
                ("HOME", dup.to_path_buf()),
                ("BUN_INSTALL_CACHE_DIR", dup.join("bun-cache")),
                ("PNPM_HOME", dup.join(pnpm)),
            ])),
            [dup.join(".cache"), dup.join("bun-cache")]
        );
    }
}

#[test]
fn script_execution_bounds_stops_and_pipes_contract() {
    let dir = Scratch(scratch("fake-extents"));
    let go = AtomicBool::new(false);
    let limit = Duration::from_mins(1);
    let input =
        json!({"bound_secs": 5, "sources": [{"name": "scratch", "roots": ["/x"], "exclude": []}]});
    let answering = fake(
        &dir,
        "answer.py",
        "import json, sys\nc = json.load(sys.stdin)\nprint(json.dumps({\"sources\": [{\"name\": s[\"name\"], \"bytes\": 1} for s in c[\"sources\"]]}))\n",
    );
    assert_eq!(
        run_script(&answering, &input, limit, &go),
        Ok(json!({"sources": [{"name": "scratch", "bytes": 1}]}))
    );
    let failing = fake(
        &dir,
        "fail.py",
        "import sys\nprint('the walk broke', file=sys.stderr)\nsys.exit(3)\n",
    );
    assert!(run_script(&failing, &input, limit, &go).is_err_and(|w| w.contains("the walk broke")));
    let chatty = fake(&dir, "chatty.py", "print('hello')\n");
    assert_eq!(
        run_script(&chatty, &input, limit, &go),
        Err("it gave no JSON answer".into())
    );

    let sleeping = fake(&dir, "sleep.py", "import time\ntime.sleep(60)\n");
    let t0 = Instant::now();
    assert!(
        run_script(&sleeping, &input, Duration::from_millis(500), &go)
            .is_err_and(|w| w.contains("limit"))
    );
    assert!(t0.elapsed() < Duration::from_secs(20));

    // Stop both normal sleeping script and deaf script with 8 MiB stdin.
    let big_input = json!({"bound_secs": 5, "padding": "x".repeat(8 * 1024 * 1024), "sources": []});
    for inp in [&input, &big_input] {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let setter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            flag.store(true, Ordering::SeqCst);
        });
        let t0 = Instant::now();
        assert_eq!(
            run_script(&sleeping, inp, limit, &stop),
            Err("stopped by a hold".into())
        );
        let _ = setter.join();
        assert!(t0.elapsed() < Duration::from_secs(15));
    }

    // Script with forked child holding stdin is killed with its child.
    let pid_file = dir.join("child.pid");
    let forks = fake(
        &dir,
        "forks.py",
        &format!(
            "import os, subprocess\nc = subprocess.Popen(['sleep', '30'])\nopen({:?}, 'w').write(str(c.pid))\nos.wait()\n",
            pid_file.display().to_string()
        ),
    );
    let stop = Arc::new(AtomicBool::new(false));
    let (flag, written) = (Arc::clone(&stop), pid_file.clone());
    let setter = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(10);
        while !written.exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(100));
        flag.store(true, Ordering::SeqCst);
    });
    let t0 = Instant::now();
    assert_eq!(
        run_script(&forks, &big_input, limit, &stop),
        Err("stopped by a hold".into())
    );
    let _ = setter.join();
    assert!(t0.elapsed() < Duration::from_secs(15));
    let child: i32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while alive(child) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!alive(child), "child {child} killed with script");
}

#[test]
fn script_leftover_and_real_extents_script_contracts() {
    let dir = Scratch(scratch("fake-extents-leftover"));
    let pid_file = dir.join("leftover.pid");
    let leaves = fake(
        &dir,
        "leaves.py",
        &format!(
            "import subprocess\nc = subprocess.Popen(['sleep', '30'])\nopen({:?}, 'w').write(str(c.pid))\nprint('{{}}')\n",
            pid_file.display().to_string()
        ),
    );
    // The held-open pipe is detected against the limit the harness is given;
    // production uses SCRIPT_LIMIT (1 h), so the test only needs a short
    // limit to observe the same deadline and cleanup path.
    let limit = Duration::from_secs(2);
    let input = json!({"bound_secs": 2, "sources": []});
    let end_leftover = || {
        if let Some(pid) = std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|t| t.trim().parse::<i32>().ok())
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    };
    let go = AtomicBool::new(false);
    let t0 = Instant::now();
    assert_eq!(
        run_script(&leaves, &input, limit, &go),
        Err(format!(
            "output stayed open past its limit of {} s",
            limit.as_secs()
        ))
    );
    assert!(t0.elapsed() < Duration::from_secs(8));
    end_leftover();

    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    GATHERING
        .with(|h| *h.borrow_mut() = Some(Box::new(move || flag.store(true, Ordering::SeqCst))));
    let t0 = Instant::now();
    let stopped = run_script(&leaves, &input, Duration::from_mins(1), &stop);
    GATHERING.with(|h| *h.borrow_mut() = None);
    assert_eq!(stopped, Err("output stayed open after stop".into()));
    assert!(t0.elapsed() < Duration::from_secs(10));
    end_leftover();
}

#[test]
fn real_extents_script_bound_and_unlisted_contract() {
    use std::os::unix::fs::PermissionsExt;
    let go = AtomicBool::new(false);
    // Real scripts/storage-extents.py: bound enforcement, empty root, unlisted dir.
    let Some(script) = real_script() else {
        return;
    };
    let rdir = Scratch(scratch("extents-real"));
    file(&rdir.join("full/a.bin"), 64 * 1024);
    file(&rdir.join("full/b/c.bin"), 64 * 1024);
    std::fs::create_dir_all(rdir.join("empty")).unwrap();
    let mk = |name, p: PathBuf| Source {
        name,
        roots: vec![p],
        exclude: Vec::new(),
    };
    let full = [mk("scratch", rdir.join("full"))];
    let mut neg = script_input(&full, 0);
    neg["bound_secs"] = json!(-1);
    let over = run_script(&script, &neg, Duration::from_mins(1), &go).unwrap();
    assert_eq!(over["sources"][0]["over_bound"], true);
    assert!(over["sources"][0].get("bytes").is_none());
    assert!(script_sources(&full, &Ok(over))["scratch"]["not_measured"].is_string());

    let empty = [mk("scratch", rdir.join("empty"))];
    let read = run_script(
        &script,
        &script_input(&empty, BOUND_SECS),
        Duration::from_mins(1),
        &go,
    )
    .unwrap();
    assert_eq!(
        (&read["sources"][0]["bytes"], &read["sources"][0]["files"]),
        (&json!(0), &json!(0))
    );
    let read = run_script(
        &script,
        &script_input(&full, BOUND_SECS),
        Duration::from_mins(1),
        &go,
    )
    .unwrap();
    if maps_extents(&rdir) {
        assert_eq!(read["sources"][0]["files"], 2);
    }
    assert!(!read.to_string().contains(&*rdir.display().to_string()));

    file(&rdir.join("root/a.bin"), 4096);
    file(&rdir.join("root/locked/b.bin"), 4096);
    let locked = rdir.join("root/locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let listable = std::fs::read_dir(&locked).is_ok();
    let srcs = [
        mk("scratch", rdir.join("root")),
        mk("build_cache", rdir.join("absent")),
    ];
    let read = run_script(
        &script,
        &script_input(&srcs, BOUND_SECS),
        Duration::from_mins(1),
        &go,
    );
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let read = read.unwrap();
    if !listable && maps_extents(&rdir) {
        assert_eq!(
            (
                &read["sources"][0]["unreadable"],
                &read["sources"][0]["files"]
            ),
            (&json!(1), &json!(1))
        );
    }
    assert_eq!(
        read["sources"][1],
        json!({"name": "build_cache", "bytes": 0, "files": 0, "unreadable": 0, "seconds": read["sources"][1]["seconds"]})
    );

    // Thin control-plane / self-upgraded release directories without storage-extents.py
    // on disk fall back to the compile-time embedded script cleanly; other missing paths fail.
    let missing_default = rdir.join("pruned-release").join(SCRIPT);
    let embedded = run_script(
        &missing_default,
        &script_input(&empty, BOUND_SECS),
        Duration::from_mins(1),
        &go,
    )
    .unwrap();
    assert_eq!(
        (
            &embedded["sources"][0]["bytes"],
            &embedded["sources"][0]["files"]
        ),
        (&json!(0), &json!(0))
    );
    let missing_other = rdir.join("pruned-release").join("other.py");
    assert!(
        run_script(
            &missing_other,
            &script_input(&empty, BOUND_SECS),
            Duration::from_mins(1),
            &go
        )
        .is_err()
    );
}
