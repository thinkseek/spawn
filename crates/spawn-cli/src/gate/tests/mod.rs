#![cfg(test)]
#![allow(clippy::disallowed_methods)]
//! Gate execution, load-shedding, room/env guards, runner/unit lifecycle, and verdict/fault matrix.

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use spawn_core::coord::{Acceptance, Text};
use spawn_postgres::ProbeFailure;

use super::bounded::{Run, run_bounded};
use super::control::{Halt, STOPPED, halt_with, stop_with};
use super::cpu::{
    Cpu, host_cores, load_domain_cores, on_shared_server, parse_loadavg, parse_online_cpus,
};
use super::decision::decide;
use super::disagree::{BaseDisagrees, base_disagrees};
use super::entry::{judge, judge_in, judge_with_load};
use super::env::{gate_env, withhold_owners_cluster, write_gate_env};
use super::failing::extract_failing_tests;
use super::failure::{GateFailure, RedFailure, SandboxTree};
use super::pg_url::{server_of, without_password};
use super::policy::{GateHost, GateRequest, LoadPolicy};
use super::private_dir::PrivateDirectory;
use super::room::{DiskSpaceKb, Room, available_mb, disk_room_short};
use super::runner::status_from;
use super::shortfall::{RoomFailure, Shortfall};
use super::unit::{UnitRun, now_ms, stop_unit, unit_name, units_available, wait_unit};

const CANNOT_JUDGE_FACT: &str = r#"{"cannot_judge":true,"scenario":"029.sh","runs":"6"}"#;
const HOST_FAULT_FACT: &str = r#"{"host_fault":true,"scenario":"012.sh","on":"base","runs":"1, then 0","reason":"012.sh exited 1, then 0 on the base"}"#;
const NO_ROOM_FACT: &str = r#"{"no_room":true,"free_kb":2097152,"min_gb":10,"tmpdir":"/data/tmp"}"#;
const DISAGREES_PAIR: &str = "| == base: 011.sh\n| 011.sh exited 1, then 0 on the base: a harness error, not a verdict; the gate aborts\n| stage gate aborted 66871ms base: 011.sh again (unsolved needs two runs that agree)\n";
const GATE_TIME: &str = "| gate time: base 141 s (2 scenario runs, 19 results from the cache), candidate 0 s, setup 244 s (exports), total 385 s\n";

struct FakeGate {
    directory: PrivateDirectory,
}
impl FakeGate {
    fn new(body: &str) -> Self {
        let directory = PrivateDirectory::create().expect("dir");
        std::fs::write(directory.path().join("gate.sh"), body).expect("gate");
        Self { directory }
    }
    fn script(&self) -> PathBuf {
        self.directory.path().join("gate.sh")
    }
    fn judge(&self, env: &[(String, String)]) -> Result<super::Verdict, GateFailure> {
        self.judge_full("base", "candidate", env, Duration::from_secs(20))
            .0
    }
    fn judge_revs(&self, base: &str, cand: &str) -> Result<super::Verdict, GateFailure> {
        self.judge_full(base, cand, &path_only(), Duration::from_secs(20))
            .0
    }
    fn judge_seeing(
        &self,
        limit: Duration,
    ) -> (Result<super::Verdict, GateFailure>, Option<String>) {
        self.judge_full("base", "candidate", &path_only(), limit)
    }
    fn judge_full(
        &self,
        base: &str,
        candidate: &str,
        env: &[(String, String)],
        limit: Duration,
    ) -> (Result<super::Verdict, GateFailure>, Option<String>) {
        let load = crate::config::GateLoadEnv::default();
        self.with_req(base, candidate, |req| judge(req, env, limit, &load))
    }
    fn judge_room(
        &self,
        env: &[(String, String)],
        parent: &Path,
        space: Option<DiskSpaceKb>,
    ) -> Result<super::Verdict, GateFailure> {
        let (load, limit) = (
            crate::config::GateLoadEnv::default(),
            Duration::from_secs(20),
        );
        self.with_req("base", "candidate", |req| {
            judge_in(parent, &|_| space, req, env, limit, &load, &mut None)
        })
    }
    fn with_req<T>(&self, base: &str, candidate: &str, f: impl FnOnce(&GateRequest<'_>) -> T) -> T {
        let (gate, scenarios) = (self.script(), self.directory.path().join("scenarios"));
        f(&GateRequest {
            gate: &gate,
            repo: Path::new("/nonexistent/repo.git"),
            base,
            candidate,
            scenarios: &scenarios,
            scenario: None,
        })
    }
}

fn path_only() -> Vec<(String, String)> {
    vec![("PATH".into(), "/usr/bin:/bin".into())]
}
fn shell(script: &str) -> Command {
    let mut c = Command::new("sh");
    c.arg("-c").arg(script);
    c
}
fn bounded(script: &str, limit: Duration) -> Result<Run, GateFailure> {
    let d = PrivateDirectory::create().expect("dir");
    run_bounded(shell(script), limit, d.path())
}

#[test]
fn bounded_timeout_halt_and_stop_process_group_matrix() {
    // 1. Inside deadline separates stdout/stderr/code; timeout kills leader + background child.
    let run = bounded(
        "echo accepted; echo forged >&2; exit 3",
        Duration::from_secs(10),
    )
    .expect("ok");
    assert!(
        run.stdout.contains("accepted")
            && !run.stdout.contains("forged")
            && run.stderr.contains("forged")
            && run.status.code() == Some(3)
    );
    let m_to = std::env::temp_dir().join(format!("spawn-grp-{}", std::process::id()));
    let _ = std::fs::remove_file(&m_to);
    assert!(matches!(
        bounded(
            &format!("(sleep 1; touch {}) & sleep 30", m_to.display()),
            Duration::from_millis(250)
        ),
        Err(GateFailure::Timeout)
    ));
    std::thread::sleep(Duration::from_millis(1200));
    assert!(!m_to.exists());

    // 2. Halt kills running group, removes private dir, and never returns; pre-halted starts nothing & removes dir.
    let dir = std::env::temp_dir().join(format!("spawn-halt-stop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mk");
    let (h_mark, h_ret) = (dir.join("h_mark"), dir.join("h_ret"));
    let halt = Arc::new(Halt::default());
    let (th, hm, hr) = (Arc::clone(&halt), h_mark.clone(), h_ret.clone());
    let (tx, rx) = std::sync::mpsc::channel();
    let _t = std::thread::spawn(move || {
        halt_with(th);
        let pdir = PrivateDirectory::create().expect("pd");
        let started = pdir.path().join("started");
        tx.send(pdir.path().to_path_buf()).expect("tx");
        let _ = run_bounded(
            shell(&format!(
                "(sleep 1; touch {}) & touch {}; sleep 60",
                hm.display(),
                started.display()
            )),
            Duration::from_mins(5),
            pdir.path(),
        );
        let _ = std::fs::write(hr, "");
    });
    let ppath = rx.recv().expect("rx");
    let dl = Instant::now() + Duration::from_secs(10);
    while !ppath.join("started").exists() && Instant::now() < dl {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ppath.join("started").exists());
    halt.halt();
    let dl = Instant::now() + Duration::from_secs(10);
    while ppath.exists() && Instant::now() < dl {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!ppath.exists());
    std::thread::sleep(Duration::from_millis(1200));
    assert!(!h_mark.exists() && !h_ret.exists());

    let early = Arc::new(Halt::default());
    early.halt();
    let (tx2, rx2) = std::sync::mpsc::channel();
    let _t2 = std::thread::spawn(move || {
        halt_with(early);
        let pdir = PrivateDirectory::create().expect("pd");
        tx2.send(pdir.path().to_path_buf()).expect("tx");
        let _ = run_bounded(shell("true"), Duration::from_mins(5), pdir.path());
    });
    let p2 = rx2.recv().expect("rx");
    let dl = Instant::now() + Duration::from_secs(10);
    while p2.exists() && Instant::now() < dl {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!p2.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bounded_stop_process_group_contract() {
    let dir = std::env::temp_dir().join(format!("spawn-stop-only-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mk");
    let (s_run, s_mark, s_after) = (dir.join("s_run"), dir.join("s_mark"), dir.join("s_after"));
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (tf, sc1, sc2) = (
        Arc::clone(&flag),
        format!(
            "(sleep 1; touch {}) & touch {}; sleep 60",
            s_mark.display(),
            s_run.display()
        ),
        format!("touch {}", s_after.display()),
    );
    let jt = std::thread::spawn(move || {
        stop_with(tf);
        (
            bounded(&sc1, Duration::from_mins(5)),
            bounded(&sc2, Duration::from_mins(5)),
        )
    });
    let dl = Instant::now() + Duration::from_secs(10);
    while !s_run.exists() && Instant::now() < dl {
        std::thread::sleep(Duration::from_millis(20));
    }
    flag.store(true, std::sync::atomic::Ordering::SeqCst);
    let (r1, r2) = jt.join().expect("join");
    assert!(matches!(&r1, Err(GateFailure::Aborted { reason, .. }) if reason == STOPPED));
    assert!(matches!(r2, Err(GateFailure::Aborted { .. })) && !s_after.exists());
    std::thread::sleep(Duration::from_millis(1200));
    assert!(!s_mark.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cpu_env_room_and_scripts_contract_matrix() {
    // 1. Cpu settings, jobs_for, fits, load_domain_cores, parse_loadavg, parse_online_cpus, jobs_under_load.
    let cpu = |ps: &[(&str, &str)], c: usize| {
        Cpu::from_env(
            |k| {
                ps.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| (*v).to_string())
            },
            c,
        )
    };
    let host = cpu(&[], 9).unwrap();
    assert_eq!(
        (
            host.clone(),
            host.jobs_for(false, 1),
            host.jobs_for(false, 2),
            host.jobs_for(true, 1)
        ),
        (
            Cpu {
                cores: 9,
                reserved: 2,
                jobs: None
            },
            7,
            3,
            1
        )
    );
    assert!(
        host.fits(3, 4)
            && !host.fits(3, 5)
            && host.fits(0, 20)
            && cpu(&[], 64).unwrap().jobs_for(false, 1) == 8
    );
    assert_eq!(
        (
            cpu(&[], 2).unwrap().reserved,
            cpu(&[], 1).unwrap().reserved,
            cpu(&[("SPAWN_GATE_JOBS", " 2 ")], 9).unwrap().jobs
        ),
        (1, 0, Some(2))
    );
    for bad in ["0", "-1", "01", "two"] {
        assert!(
            cpu(&[("SPAWN_GATE_JOBS", bad)], 9)
                .unwrap_err()
                .contains("SPAWN_GATE_JOBS")
        );
    }
    for bad in ["9", "12", "-1", "03"] {
        assert!(
            cpu(&[("SPAWN_GATE_WORKER_CORES", bad)], 9)
                .unwrap_err()
                .contains("SPAWN_GATE_WORKER_CORES")
        );
    }
    assert!(on_shared_server(&[(
        "SPAWN_TEST_DATABASE_URL".into(),
        "postgres://x".into()
    )]));
    assert!(!on_shared_server(&[
        ("SPAWN_TEST_DATABASE_URL".into(), "postgres://x".into()),
        ("SPAWN_GATE_PG_BIN".into(), "/p".into())
    ]));
    assert_eq!(
        (
            parse_loadavg("25.4 18.1 12.0 4/1920 99\n"),
            parse_loadavg("-1 1 1"),
            parse_loadavg("1 2")
        ),
        (Some((25.4, 18.1, 12.0)), None, None)
    );
    assert_eq!(
        (
            parse_online_cpus("0-8,10-11"),
            parse_online_cpus("0"),
            parse_online_cpus("8-0"),
            parse_online_cpus("")
        ),
        (Some(11), Some(1), None, None)
    );
    assert!(load_domain_cores() >= host_cores().max(1));
    if let Ok(t) = std::fs::read_to_string("/sys/devices/system/cpu/online")
        && let Some(on) = parse_online_cpus(&t)
    {
        assert_eq!(load_domain_cores(), on);
    }
    let h16 = cpu(&[], 16).unwrap();
    assert_eq!(
        (
            h16.jobs_under_load(false, 2, 10.0, 32.0),
            h16.jobs_under_load(false, 2, 24.0, 32.0),
            h16.jobs_under_load(false, 2, 32.0, 32.0),
            h16.jobs_under_load(false, 2, 100.0, 0.0)
        ),
        (6, 3, 1, 6)
    );
}

#[test]
fn gate_env_and_owner_cluster_contract() {
    let env = gate_env(|n| match n {
        "PATH" => Some("/usr/bin:/bin".into()),
        "HOME" => Some("/home/o".into()),
        "SPAWN_GATE_PG_BIN" => Some("/usr/lib/postgresql/16/bin".into()),
        "SPAWN_GATE_BIN" => Some("/tmp/pin/spawn-gate".into()),
        "SPAWN_GATE_JOBS" => Some(String::new()),
        "SPAWN_TEST_DATABASE_URL" => {
            Some("postgres://gate:p%40ss@%2Fvar%2Frun%2Fpg:5433/spawn_test".into())
        }
        "SPAWN_DATABASE_URL" => Some("postgres://spawn:pw@127.0.0.1:15433/spawn".into()),
        "SPAWN_SERVE_TOKEN" => Some("secret".into()),
        _ => None,
    });
    assert!(
        env.iter().any(|(k, _)| k == "SPAWN_GATE_BIN")
            && env.iter().all(|(k, _)| k != "SPAWN_DATABASE_URL"
                && k != "SPAWN_SERVE_TOKEN"
                && k != "SPAWN_GATE_JOBS")
    );
    let pdir = PrivateDirectory::create().expect("pd");
    let gf = pdir.path().join("gate-env");
    write_gate_env(&gf, 4242, &env).expect("w");
    assert_eq!(
        std::fs::metadata(&gf).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let helper = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/gate-env.sh");
    let sh_out = Command::new("bash").args(["-c", r#"set -eu; . "$1"; keep=(); own=""; test_url=""; home=""; gate_env_read "$2"; printf '%s\0' "${keep[@]}" "own=$own" "test_url=$test_url" "home=$home""#, "bash"]).arg(&helper).arg(&gf).output().expect("bash");
    assert!(sh_out.status.success());
    let read_env: Vec<_> = String::from_utf8(sh_out.stdout)
        .unwrap()
        .split_terminator('\0')
        .map(str::to_string)
        .collect();
    assert!(
        read_env.contains(&"own=/usr/lib/postgresql/16/bin".into())
            && read_env.contains(&"home=/home/o".into())
            && !read_env.iter().any(|s| s == "SPAWN_GATE_JOBS=")
    );

    let passed = |o: &str, t: &str| {
        gate_env(|n| match n {
            "SPAWN_DATABASE_URL" => Some(o.into()),
            "SPAWN_TEST_DATABASE_URL" => Some(t.into()),
            _ => None,
        })
        .iter()
        .any(|(k, _)| k == "SPAWN_TEST_DATABASE_URL")
    };
    assert!(!passed(
        "postgres://o:pw@127.0.0.1:15433/spawn",
        "postgres://p:pw@localhost:15433/spawn_test"
    ));
    assert!(!passed(
        "postgres://o:pw@%2Fhome%2Fu%2Fsock/spawn",
        "postgres://p:pw@%2fhome%2fu%2fsock%2F/x"
    ));
    assert!(passed(
        "postgres://o:pw@127.0.0.1:15433/spawn",
        "postgres://p:pw@127.0.0.1:15434/spawn_test"
    ));
    let probe_id = |u: &str| match u {
        "postgres://o:pw@127.0.0.1:15433/spawn" | "postgres://t:pw@127.0.0.2:15433/spawn_test" => {
            Ok("7703".into())
        }
        "postgres://t:pw@%2Ftest/spawn_test" => Ok("7704".into()),
        _ => Err("down".into()),
    };
    let (kept_ok, w_ok) = withhold_owners_cluster(
        &[(
            "SPAWN_TEST_DATABASE_URL".into(),
            "postgres://t:pw@%2Ftest/spawn_test".into(),
        )],
        Some("postgres://o:pw@127.0.0.1:15433/spawn"),
        probe_id,
    );
    assert!(kept_ok.len() == 1 && w_ok.is_none());
    let (kept_same, w_same) = withhold_owners_cluster(
        &[(
            "SPAWN_TEST_DATABASE_URL".into(),
            "postgres://t:pw@127.0.0.2:15433/spawn_test".into(),
        )],
        Some("postgres://o:pw@127.0.0.1:15433/spawn"),
        probe_id,
    );
    assert!(kept_same.is_empty() && w_same.unwrap().contains("owner's server"));
    assert!(
        withhold_owners_cluster(
            &[(
                "SPAWN_TEST_DATABASE_URL".into(),
                "postgres://t:pw@%2Fdown/spawn_test".into()
            )],
            Some("postgres://o:pw@127.0.0.1:15433/spawn"),
            probe_id
        )
        .0
        .is_empty()
    );
}

fn mk_room(
    ie: &[(&str, &str)],
    f: Option<u64>,
    m: Option<u64>,
    p: Result<(), ProbeFailure>,
    log: &Arc<Mutex<Vec<String>>>,
) -> Room {
    let (d, mem, db) = (Arc::clone(log), Arc::clone(log), Arc::clone(log));
    let ie: Vec<_> = ie
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    Room::from_env(move |n| ie.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone())).measured_by(
        move |pt| {
            d.lock().unwrap().push(format!("disk {}", pt.display()));
            f
        },
        move || {
            mem.lock().unwrap().push("memory".into());
            m
        },
        move |u| {
            db.lock().unwrap().push(format!("db {u}"));
            p.clone()
        },
    )
}

/// Like [`mk_room`], but injects both free and total KiB for the TMPDIR probe.
fn mk_room_space(
    ie: &[(&str, &str)],
    space: Option<DiskSpaceKb>,
    m: Option<u64>,
    p: Result<(), ProbeFailure>,
    log: &Arc<Mutex<Vec<String>>>,
) -> Room {
    let (d, mem, db) = (Arc::clone(log), Arc::clone(log), Arc::clone(log));
    let ie: Vec<_> = ie
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();
    Room::from_env(move |n| ie.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone()))
        .measured_space_by(
            move |pt| {
                d.lock().unwrap().push(format!("disk {}", pt.display()));
                space
            },
            move || {
                mem.lock().unwrap().push("memory".into());
                m
            },
            move |u| {
                db.lock().unwrap().push(format!("db {u}"));
                p.clone()
            },
        )
}

#[test]
fn room_checks_contract() {
    let url = "postgres://gate:hun%40ter2@db.internal:5434/spawn_test";
    let shm_err = || ProbeFailure {
        probe: "a parallel query within 10 s".into(),
        error: format!("failed for gate:hun@ter2 ({url}): could not resize shared memory segment"),
    };
    let ge = |ps: &[(&str, &str)]| {
        let mut v = vec![
            ("PATH".into(), "/bin".into()),
            ("TMPDIR".into(), "/data/tmp".into()),
        ];
        v.extend(ps.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())));
        v
    };
    let plenty = Some(u64::MAX / 2);
    let seen = Arc::new(Mutex::new(Vec::new()));
    assert!(matches!(
        mk_room(&[], Some(3 * 1_048_576), plenty, Ok(()), &seen).check(&ge(&[])),
        Err(RoomFailure::Short {
            short: Shortfall::Disk { min_gb: 10, .. },
            ..
        })
    ));
    assert_eq!(*seen.lock().unwrap(), ["disk /data/tmp"]);
    let empty_log = || Arc::new(Mutex::new(vec![]));
    assert!(matches!(
        mk_room(&[], plenty, Some(1500), Ok(()), &empty_log()).check(&ge(&[])),
        Err(RoomFailure::Short {
            short: Shortfall::Memory { min_mb: 2048, .. },
            ..
        })
    ));
    let Err(RoomFailure::Short {
        short: db_s,
        log: db_l,
    }) = mk_room(
        &[("SPAWN_TEST_DATABASE_URL", url)],
        plenty,
        plenty,
        Err(shm_err()),
        &empty_log(),
    )
    .check(&ge(&[]))
    else {
        panic!("db short")
    };
    assert!(
        !format!("{db_s:?} {db_l}").contains("hun@ter2")
            && !format!("{db_s:?} {db_l}").contains("hun%40ter2")
    );
    assert!(
        mk_room(
            &[("SPAWN_GATE_MIN_FREE_MEMORY_MB", "0")],
            Some(0),
            Some(0),
            Ok(()),
            &empty_log()
        )
        .check(&ge(&[("SPAWN_GATE_MIN_FREE_GB", "0")]))
        .is_ok()
    );
    assert!(
        mk_room(
            &[("SPAWN_TEST_DATABASE_URL", url)],
            plenty,
            plenty,
            Err(shm_err()),
            &empty_log()
        )
        .without_test_database()
        .check(&ge(&[]))
        .is_ok()
    );
    assert!(matches!(
        mk_room(
            &[("SPAWN_GATE_MIN_FREE_MEMORY_MB", "-1")],
            Some(0),
            Some(0),
            Ok(()),
            &empty_log()
        )
        .check(&ge(&[])),
        Err(RoomFailure::Bad(_))
    ));
}

#[test]
fn tmpdir_floor_sized_volume_with_setup_headroom_is_room() {
    // RSI controller_host_fault: a dedicated TMPDIR provisioned at the 4 GiB
    // floor loses a small, deterministic slice to wrapper/bwrap setup before
    // the gate starts. The naive `free < floor` check aborted every attempt
    // (n252: 4_178_856 KiB free vs 4_194_304 KiB floor). A volume sized at or
    // just above the floor must therefore pass, while genuinely under-sized
    // or genuinely full volumes still short.
    const GIB: u64 = 1_048_576;
    const FLOOR_KB: u64 = 4 * GIB;
    const SETUP_KB: u64 = 15_448; // observed deficit: 4_194_304 - 4_178_856
    let ge = || {
        vec![
            ("PATH".to_string(), "/usr/bin:/bin".to_string()),
            (
                "TMPDIR".to_string(),
                "/data/spawn-node/work/w/g00/t".to_string(),
            ),
            ("SPAWN_GATE_MIN_FREE_GB".to_string(), "4".to_string()),
        ]
    };

    // Pure volume-aware predicate: the exact fleet reading passes.
    assert!(!disk_room_short(4_178_856, Some(FLOOR_KB), 4));
    assert!(!disk_room_short(FLOOR_KB - SETUP_KB, Some(FLOOR_KB), 4));
    // Sizing "just above" the floor with the same setup slice also passes.
    for slack_kb in [1u64, 1024, GIB / 4, GIB] {
        let total = FLOOR_KB + slack_kb;
        let free = total.saturating_sub(SETUP_KB);
        assert!(
            !disk_room_short(free, Some(total), 4),
            "floor+{slack_kb} KiB provisioning should pass"
        );
    }
    // Exactly at/above the floor with no setup usage passes outright.
    assert!(!disk_room_short(FLOOR_KB, Some(FLOOR_KB), 4));
    assert!(!disk_room_short(FLOOR_KB + 1, Some(FLOOR_KB + 1), 4));

    // Guard: a volume provisioned below the floor is no room, even when empty.
    assert!(disk_room_short(FLOOR_KB - 1, Some(FLOOR_KB - 1), 4));
    assert!(disk_room_short(0, Some(2 * GIB), 4));
    assert!(disk_room_short(2 * GIB, Some(2 * GIB), 4));
    // Guard: a large shared volume with genuinely low free still shorts.
    assert!(disk_room_short(GIB, Some(100 * GIB), 4));
    assert!(disk_room_short(FLOOR_KB - 512 * 1024, Some(100 * GIB), 4));

    // Guard: without a total reading we keep the strict historical comparison.
    assert!(disk_room_short(FLOOR_KB - SETUP_KB, None, 4));
    assert!(!disk_room_short(FLOOR_KB, None, 4));

    // End-to-end through Room::check with an injected total-aware probe.
    let seen = Arc::new(Mutex::new(Vec::new()));
    let at_floor = DiskSpaceKb {
        free_kb: FLOOR_KB - SETUP_KB,
        total_kb: Some(FLOOR_KB),
    };
    let ok_room = mk_room_space(&[], Some(at_floor), Some(100 * GIB), Ok(()), &seen);
    assert!(
        ok_room.check(&ge()).is_ok(),
        "floor-sized TMPDIR with wrapper setup must not short"
    );
    assert_eq!(
        seen.lock().unwrap().first().map(String::as_str),
        Some("disk /data/spawn-node/work/w/g00/t")
    );

    let below_floor = DiskSpaceKb {
        free_kb: 2 * GIB,
        total_kb: Some(2 * GIB),
    };
    let short_room = mk_room_space(
        &[],
        Some(below_floor),
        Some(100 * GIB),
        Ok(()),
        &Arc::new(Mutex::new(vec![])),
    );
    assert!(matches!(
        short_room.check(&ge()),
        Err(RoomFailure::Short {
            short: Shortfall::Disk {
                min_gb: 4,
                free_kb: 2_097_152,
                ..
            },
            ..
        })
    ));

    let full_shared = DiskSpaceKb {
        free_kb: GIB,
        total_kb: Some(100 * GIB),
    };
    let full_room = mk_room_space(
        &[],
        Some(full_shared),
        Some(100 * GIB),
        Ok(()),
        &Arc::new(Mutex::new(vec![])),
    );
    assert!(matches!(
        full_room.check(&ge()),
        Err(RoomFailure::Short {
            short: Shortfall::Disk { min_gb: 4, .. },
            ..
        })
    ));
}

#[test]
fn room_parsers_and_missing_script_contract() {
    assert_eq!(
        (
            available_mb("MemAvailable: 20293592 kB\n"),
            available_mb("MemTotal: 1 kB\n")
        ),
        (Some(19_817), None)
    );
    assert_eq!(
        (
            server_of("postgres://u:p@%2Fhome%2Fu%2Fsock/spawn_test"),
            without_password(
                "x postgres://u:pw@h/d?password=other y other",
                "postgres://u:pw@h/d?password=other"
            )
        ),
        (
            "/home/u/sock:5432/spawn_test".into(),
            "x postgres://u:***@h/d?password=*** y ***".into()
        )
    );

    let sdir = PrivateDirectory::create().expect("s");
    let sc = Acceptance::Scenario {
        name: Text::new("103").unwrap(),
    };
    let ck = Acceptance::Check {
        name: Text::new("clippy").unwrap(),
    };
    let nt = Acceptance::Test {
        name: Text::new("a::b").unwrap(),
    };
    assert_eq!(
        (
            super::missing_script(sdir.path(), &sc).as_deref(),
            super::missing_script(sdir.path(), &ck).as_deref(),
            super::missing_script(sdir.path(), &nt).as_deref(),
            super::missing_script(sdir.path(), &Acceptance::Review {})
        ),
        (
            Some("103.sh"),
            Some("check-clippy.sh"),
            Some("check-tests.sh"),
            None
        )
    );
    for f in ["103.sh", "clippy.sh", "check-tests.sh"] {
        std::fs::write(sdir.path().join(f), "#!/bin/sh\n").unwrap();
    }
    assert!(
        super::missing_script(sdir.path(), &sc).is_none()
            && super::missing_script(sdir.path(), &ck).is_none()
            && super::missing_script(Path::new("/no/such"), &sc).is_none()
    );
    let py_out = Command::new("sh")
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../scripts/rsi/test-check-tests-python.sh"),
        )
        .env("TMPDIR", sdir.path())
        .output()
        .expect("sh");
    assert!(
        py_out.status.success()
            && String::from_utf8_lossy(&py_out.stdout).contains("test-check-tests-python: ok")
    );
}

#[test]
fn verdicts_disagree_host_fault_and_no_room_matrix() {
    // 1. Parameter guard (empty/whitespace base/candidate), verdict metadata, verified_tests (3000 + spoof immunity), status/version guards.
    let marker = FakeGate::new("").directory.path().join("ran");
    let pgate = FakeGate::new(&format!("touch '{}'\nexit 3\n", marker.display()));
    for (b, c, who) in [
        ("", "c", "base"),
        (" \t\u{3000}", "c", "base"),
        ("b", "", "candidate"),
        ("b", "\n", "candidate"),
    ] {
        assert!(
            matches!(pgate.judge_revs(b, c), Err(GateFailure::Parameter(ref r)) if r.contains(who))
        );
    }
    assert!(
        !marker.exists()
            && matches!(
                pgate.judge_revs("base", "no-ref"),
                Err(GateFailure::Aborted { .. })
            )
    );

    let v = FakeGate::new("echo '{\"v\":1,\"verdict\":\"accepted\",\"metric\":\"METRIC x=1\",\"flakes\":[\"check-e2e.sh\",\"../x.sh\",\"007.sh\"],\"main_red_scenarios\":[\"046.sh\",\"check-tests.sh\"],\"validator_defects\":[\"028.sh\",\"../x.sh\"],\"quarantined\":[\"check-web.sh\",\"031.sh\"]}' >\"$SPAWN_GATE_VERDICT\"\n").judge(&path_only()).unwrap();
    assert!(
        v.accepted
            && v.metric.as_deref() == Some("METRIC x=1")
            && v.flakes == ["check-e2e.sh"]
            && v.main_red_scenarios == ["046.sh"]
            && v.validator_defects == ["028.sh"]
            && v.quarantined == ["check-web.sh", "031.sh"]
    );
    let v_file = FakeGate::new("echo '{\"verdict\":\"rejected\",\"reason\":\"a \\\"q\\\" r\"}' >\"$SPAWN_GATE_VERDICT\"\necho '{\"verdict\":\"accepted\"}'\n").judge(&path_only()).unwrap();
    assert!(!v_file.accepted && v_file.reason == "a \"q\" r");
    for bad in [
        "echo '{\"verdict\":\"accepted\"}'\n",
        "echo '{\"verdict\":\"accepted\"}' >\"$SPAWN_GATE_VERDICT\"\nkill -9 $$\n",
        "echo '{\"verdict\":\"accepted\"}' >\"$SPAWN_GATE_VERDICT\"\nexit 1\n",
        "echo '{\"v\":2,\"verdict\":\"accepted\"}' >\"$SPAWN_GATE_VERDICT\"\n",
    ] {
        assert!(matches!(
            FakeGate::new(bad).judge(&path_only()),
            Err(GateFailure::Aborted { .. })
        ));
    }
    let big = FakeGate::new("");
    let exp: Vec<_> = (0..3000).map(|i| format!("pkg::m::t_{i:04}")).collect();
    let vlines = exp.chunks(40).fold(String::new(), |mut acc, c| {
        acc.push_str("VERIFIED_TESTS ");
        acc.push_str(&c.join(" "));
        acc.push('\n');
        acc
    });
    std::fs::write(big.directory.path().join("vl"), vlines).unwrap();
    std::fs::write(big.script(), format!("echo '| VERIFIED_TESTS spoof::a'\necho 'VERIFIED_TESTS spoof::b' >&2\ncat '{}'\necho '{{\"v\":1,\"verdict\":\"accepted\"}}' >\"$SPAWN_GATE_VERDICT\"\n", big.directory.path().join("vl").display())).unwrap();
    assert_eq!(big.judge(&path_only()).unwrap().verified_tests, exp);
}

#[test]
fn base_disagrees_and_host_fault_contract() {
    let Err(GateFailure::BaseDisagrees {
        scenario, setup_s, ..
    }) = FakeGate::new(&format!(
        "cat <<'G'\n{DISAGREES_PAIR}{GATE_TIME}G\nexit 4\n"
    ))
    .judge(&path_only())
    else {
        panic!("disagrees")
    };
    assert_eq!((scenario.as_str(), setup_s), ("011.sh", Some(244)));
    assert_eq!(
        base_disagrees(&format!(
            "| | 102.sh exited 1, then 0 on the base: a harness error, not a verdict; the gate aborts\n| | stage gate aborted 5ms base: 102.sh again (unsolved needs two runs that agree)\n{DISAGREES_PAIR}"
        )),
        Some(BaseDisagrees {
            scenario: "011.sh".into(),
            setup_s: None
        })
    );
    assert_eq!(
        base_disagrees(&format!("{DISAGREES_PAIR}| == candidate: build\n")),
        None
    );
    assert_eq!(
        base_disagrees(
            "| == base: 011.sh\n| 011.sh exited 2 on the base: a harness error, not a verdict; the gate aborts\n| stage gate aborted 5ms base: 011.sh again (unsolved needs two runs that agree)\n"
        ),
        None
    );
    assert!(matches!(
        FakeGate::new(&format!(
            "cat <<'G'\n{DISAGREES_PAIR}G\necho '{NO_ROOM_FACT}' >\"$SPAWN_GATE_VERDICT\"\nexit 5\n"
        ))
        .judge(&path_only()),
        Err(GateFailure::NoRoom { .. })
    ));
}

fn verdict_exit(fact: &str, code: u8) -> Result<super::Verdict, GateFailure> {
    FakeGate::new(&format!(
        "echo '{fact}' >\"$SPAWN_GATE_VERDICT\"\nexit {code}\n"
    ))
    .judge(&path_only())
}

#[test]
fn host_fault_and_cannot_judge_contract() {
    // 3. MainRed, ValidatorDefect, HostFault (base/sandbox/test_server), CannotJudge (+ load_sensitive), judge_seeing base_check.
    let mr_fact = r#"{"host_fault":true,"scenario":"check-tests.sh","on":"main","runs":"1,1","reason":"r","failures":[{"test":"api::one","message":"boom"},{"test":"","message":"x"}]}"#;
    let Err(GateFailure::MainRed {
        scenario, failures, ..
    }) = verdict_exit(mr_fact, 6)
    else {
        panic!("main red")
    };
    assert_eq!(
        (scenario.as_str(), failures),
        (
            "check-tests.sh",
            vec![RedFailure {
                test: "api::one".into(),
                message: "boom".into()
            }]
        )
    );
    let vd_fact = r#"{"v":1,"host_fault":true,"scenario":"028.sh","on":"candidate and base","runs":"1,1","reason":"r","evidence":"validator_defect","validator_defects":["028.sh"]}"#;
    assert!(matches!(
        verdict_exit(vd_fact, 6),
        Err(GateFailure::ValidatorDefect { defects, .. }) if defects == ["028.sh"]
    ));
    let sb_fact = HOST_FAULT_FACT
        .replace("\"on\":\"base\"", "\"on\":\"sandbox\"")
        .replace("\"runs\":\"1, then 0\"", "\"runs\":\"never started\"")
        .replace(
            '}',
            ",\"evidence\":\"sandbox_never_started\",\"tree\":\"base\"}",
        );
    assert!(matches!(
        verdict_exit(&sb_fact, 6),
        Err(GateFailure::HostFault {
            tree: Some(SandboxTree::Base),
            ..
        })
    ));
    let ts_fact = HOST_FAULT_FACT
        .replace("\"scenario\":\"012.sh\"", "\"scenario\":\"test server\"")
        .replace("\"on\":\"base\"", "\"on\":\"test server\"")
        .replace("\"runs\":\"1, then 0\"", "\"runs\":\"never started\"")
        .replace(
            '}',
            ",\"evidence\":\"test_server_never_started\",\"tree\":\"gate\"}",
        );
    assert!(matches!(
        verdict_exit(&ts_fact, 6),
        Err(GateFailure::HostFault {
            tree: Some(SandboxTree::Gate),
            ..
        })
    ));
    assert!(matches!(
        verdict_exit(HOST_FAULT_FACT, 4),
        Err(GateFailure::Aborted { .. })
    ));
    assert!(matches!(
        verdict_exit(CANNOT_JUDGE_FACT, 6),
        Err(GateFailure::CannotJudge { scenario, .. }) if scenario == "029.sh"
    ));
    let ls_fact = r#"{"v":1,"cannot_judge":true,"scenario":"099.sh","runs":"r","load_sensitive":[{"scenario":"099.sh"},{"scenario":"bad name"}]}"#;
    assert!(matches!(
        verdict_exit(ls_fact, 6),
        Err(GateFailure::CannotJudge { load_sensitive, .. }) if load_sensitive == ["099.sh"]
    ));
    let (res_to, seen_bc) = FakeGate::new(
        "echo '{\"base_check\":\"check-tests.sh\"}' >\"$SPAWN_GATE_VERDICT\"\nexec sleep 30\n",
    )
    .judge_seeing(Duration::from_millis(350));
    assert!(
        matches!(res_to, Err(GateFailure::Timeout)) && seen_bc.as_deref() == Some("check-tests.sh")
    );
}

#[test]
fn offline_registry_gap_is_base_host_fault_naming_crate() {
    // Regression: a stale gate CARGO_HOME missing a crate the locked graph needs
    // (anstream v1.0.0 after the clap_builder bump) used to surface as a bare
    // dependencies cannot_judge, which the remote-required control plane maps to
    // Aborted and counts toward the mission halt streak. The verdict contract
    // accepts an explicit base host_fault fact naming the crate and the cargo
    // fetch remediation; decision.rs also reclassifies the bare fact from the
    // captured cargo signature (see bare_cannot_judge_offline_gap... below).
    let gap_fact = r#"{"v":1,"host_fault":true,"scenario":"dependencies","on":"base","runs":"1","reason":"the gate cargo registry is missing anstream v1.0.0 required by the locked dependency graph (cargo metadata --offline failed to download it); this is host toolchain registry drift, not a verdict on the candidate - refresh the gate CARGO_HOME with cargo fetch --locked for this source repo"}"#;
    let Err(GateFailure::HostFault {
        scenario,
        on,
        reason,
        ..
    }) = verdict_exit(gap_fact, 6)
    else {
        panic!("registry gap must classify as a base host fault")
    };
    assert_eq!(scenario, "dependencies");
    assert_eq!(on, "base");
    assert!(
        reason.contains("anstream v1.0.0"),
        "reason names crate/version: {reason}"
    );
    assert!(
        reason.contains("cargo fetch --locked"),
        "reason gives refresh step: {reason}"
    );

    // The same bare fact without the offline download signature stays a
    // dependencies cannot_judge (the contract that preserves the old behavior
    // for genuinely unresolvable graphs).
    let cj_fact = r#"{"v":1,"cannot_judge":true,"scenario":"dependencies","runs":"1"}"#;
    assert!(matches!(
        verdict_exit(cj_fact, 6),
        Err(GateFailure::CannotJudge { scenario, .. }) if scenario == "dependencies"
    ));
}

#[test]
fn bare_cannot_judge_with_offline_gap_log_reclassifies_as_base_host_fault() {
    // The deployed gate (the one already running on gate nodes) emits only a
    // bare dependencies cannot_judge fact; the cargo signature is in the
    // captured gate output with the shell `bar` prefix. The control plane must
    // reclassify it from that log so the new binary repairs the fleet without
    // needing a gate.sh redeploy.
    let body = r#"cat <<'GATELOG'
| metadata: error: failed to download `anstream v1.0.0`
| metadata:
| metadata: Caused by:
| metadata:   attempting to make an HTTP request, but --offline was specified
GATELOG
echo '{"v":1,"cannot_judge":true,"scenario":"dependencies","runs":"1"}' >"$SPAWN_GATE_VERDICT"
exit 6
"#;
    let Err(GateFailure::HostFault {
        scenario,
        on,
        runs,
        reason,
        log,
        ..
    }) = FakeGate::new(body).judge(&path_only())
    else {
        panic!("bare cannot_judge with the offline gap signature must reclassify")
    };
    assert_eq!(scenario, "dependencies");
    assert_eq!(on, "base");
    assert_eq!(runs, "1");
    assert!(reason.contains("anstream v1.0.0"), "reason: {reason}");
    assert!(reason.contains("cargo fetch --locked"), "reason: {reason}");
    assert!(log.contains("failed to download `anstream v1.0.0`"));
}

#[test]
fn bare_cannot_judge_with_offline_locked_version_selection_gap_reclassifies_as_base_host_fault() {
    let body = r#"cat <<'GATELOG'
| metadata: error: failed to select a version for the requirement `flate2 = "^1"` (locked to 1.2.0)
| metadata: candidate versions found which didn't match: 1.1.11
| metadata: location searched: crates.io index
| metadata: required by package `spawn-node-proto v0.1.0 (/tmp/candidate/crates/spawn-node-proto)`
| metadata: As a reminder, you're using offline mode (--offline) which can sometimes cause surprising resolution failures, if this error is too confusing you may wish to retry without `--offline`.
GATELOG
echo '{"v":1,"cannot_judge":true,"scenario":"dependencies","runs":"1"}' >"$SPAWN_GATE_VERDICT"
exit 6
"#;
    let Err(GateFailure::HostFault {
        scenario,
        on,
        runs,
        reason,
        log,
        ..
    }) = FakeGate::new(body).judge(&path_only())
    else {
        panic!("bare cannot_judge with offline locked-version selection gap must reclassify")
    };
    assert_eq!(scenario, "dependencies");
    assert_eq!(on, "base");
    assert_eq!(runs, "1");
    assert!(reason.contains("flate2 v1.2.0"), "reason: {reason}");
    assert!(reason.contains("cargo fetch --locked"), "reason: {reason}");
    assert!(log.contains("locked to 1.2.0"));

    // Also classify when cargo omits `(locked to ...)` but reports candidate version
    // mismatch while running in `--offline` mode.
    let unlocked_body = r#"cat <<'GATELOG'
| metadata: error: failed to select a version for the requirement `flate2 = "^1.2.0"`
| metadata: candidate versions found which didn't match: 1.1.11
| metadata: location searched: crates.io index
| metadata: As a reminder, you're using offline mode (--offline) which can sometimes cause surprising resolution failures, if this error is too confusing you may wish to retry without `--offline`.
GATELOG
echo '{"v":1,"cannot_judge":true,"scenario":"dependencies","runs":"1"}' >"$SPAWN_GATE_VERDICT"
exit 6
"#;
    let Err(GateFailure::HostFault {
        scenario: s2,
        on: o2,
        reason: r2,
        ..
    }) = FakeGate::new(unlocked_body).judge(&path_only())
    else {
        panic!("offline version selection mismatch must reclassify as HostFault")
    };
    assert_eq!((s2.as_str(), o2.as_str()), ("dependencies", "base"));
    assert!(r2.contains("flate2 v1.2.0"), "reason: {r2}");
}

#[test]
fn bare_cannot_judge_with_unrelated_offline_output_stays_cannot_judge() {
    // An offline cargo failure that does not name a missing downloaded crate
    // (e.g. a malformed manifest) must keep the conservative cannot_judge
    // verdict rather than being mislabeled as registry drift.
    let body = r#"cat <<'GATELOG'
| metadata: error: failed to parse manifest at `/repo/Cargo.toml`
| metadata: Caused by: this is not valid TOML
GATELOG
echo '{"v":1,"cannot_judge":true,"scenario":"dependencies","runs":"1"}' >"$SPAWN_GATE_VERDICT"
exit 6
"#;
    assert!(matches!(
        FakeGate::new(body).judge(&path_only()),
        Err(GateFailure::CannotJudge { scenario, .. }) if scenario == "dependencies"
    ));

    // The signature in a different scenario is not reclassified.
    let body_other = r#"echo '| metadata: error: failed to download `anstream v1.0.0`'
echo '| metadata: --offline was specified'
echo '{"v":1,"cannot_judge":true,"scenario":"check-tests.sh","runs":"1"}' >"$SPAWN_GATE_VERDICT"
exit 6
"#;
    assert!(matches!(
        FakeGate::new(body_other).judge(&path_only()),
        Err(GateFailure::CannotJudge { scenario, .. }) if scenario == "check-tests.sh"
    ));
}

#[test]
fn no_room_verdict_contract() {
    assert!(matches!(
        verdict_exit(NO_ROOM_FACT, 5),
        Err(GateFailure::NoRoom {
            short: Shortfall::Disk {
                free_kb: 2_097_152,
                min_gb: 10,
                ..
            },
            ..
        })
    ));
    assert!(matches!(FakeGate::new("echo '{\"no_room\":true,\"check\":\"host scenario slot\",\"waited_ms\":2000,\"budget\":1}'\nexit 5\n").judge_room(&path_only(), &std::env::temp_dir(), Some(DiskSpaceKb { free_kb: u64::MAX, total_kb: None })), Err(GateFailure::NoRoom { short: Shortfall::Slot { waited_ms: 2000, budget: 1 }, .. })));
    assert!(matches!(
        FakeGate::new("exit 0\n").judge_room(
            &path_only(),
            Path::new("/nonexistent/full-tmp"),
            Some(DiskSpaceKb {
                free_kb: 0,
                total_kb: None
            })
        ),
        Err(GateFailure::NoRoom {
            short: Shortfall::Disk {
                free_kb: 0,
                min_gb: 10,
                ..
            },
            ..
        })
    ));
    let mut env_full = path_only();
    env_full.extend([
        ("TMPDIR".into(), "/data/full".into()),
        ("SPAWN_GATE_MIN_FREE_GB".into(), "4".into()),
    ]);
    assert!(matches!(
        FakeGate::new("exit 5\n").judge_room(
            &env_full,
            &std::env::temp_dir(),
            Some(DiskSpaceKb {
                free_kb: 0,
                total_kb: None
            })
        ),
        Err(GateFailure::NoRoom {
            short: Shortfall::Disk {
                free_kb: 0,
                min_gb: 4,
                ..
            },
            ..
        })
    ));
    assert!(matches!(
        FakeGate::new("exit 5\n").judge_room(
            &env_full,
            &std::env::temp_dir(),
            Some(DiskSpaceKb {
                free_kb: 4 * 1_048_576,
                total_kb: None
            })
        ),
        Err(GateFailure::Aborted { .. })
    ));
    // RSI regression: a TMPDIR sized at the 4 GiB floor with ~15 MiB of
    // wrapper setup (free 4_178_856) must not be reclassified as no_room by
    // the runner's exit-5 fallback check; it stays an ordinary Aborted.
    let floor_kb = 4 * 1_048_576;
    assert!(matches!(
        FakeGate::new("exit 5\n").judge_room(
            &env_full,
            &std::env::temp_dir(),
            Some(DiskSpaceKb {
                free_kb: 4_178_856,
                total_kb: Some(floor_kb)
            })
        ),
        Err(GateFailure::Aborted { .. })
    ));
    // ...but a 2 GiB TMPDIR (below the 4 GiB floor) still shorts.
    assert!(matches!(
        FakeGate::new("exit 5\n").judge_room(
            &env_full,
            &std::env::temp_dir(),
            Some(DiskSpaceKb {
                free_kb: 2 * 1_048_576,
                total_kb: Some(2 * 1_048_576)
            })
        ),
        Err(GateFailure::NoRoom {
            short: Shortfall::Disk { min_gb: 4, .. },
            ..
        })
    ));
    assert!(matches!(
        verdict_exit(NO_ROOM_FACT, 3),
        Err(GateFailure::Aborted { .. })
    ));
}

fn mk_req(g: &Path) -> GateRequest<'_> {
    GateRequest {
        gate: g,
        repo: Path::new("/tmp"),
        base: "base",
        candidate: "cand",
        scenarios: Path::new("/tmp"),
        scenario: None,
    }
}

#[test]
fn load_policy_retries_and_runner_units_contract_matrix() {
    // 1. `extract_failing_tests` + `decide` strips gate/stderr prefixes & keeps regression reason intact.
    let run = Run {
        status: std::process::ExitStatus::from_raw(0),
        stdout: "| FAILED api::one: boom\n| | test nested_fail ... FAILED\n| not ok 3 - tap_fail\n"
            .into(),
        stderr: "| FAILED stderr_two: bang\n".into(),
    };
    assert_eq!(
        extract_failing_tests(&format!("{}\n! | FAILED stderr_two: bang\n", run.stdout)),
        ["api::one", "nested_fail", "tap_fail", "stderr_two"]
    );
    let dec = decide(
        &run,
        Some(r#"{"verdict":"rejected","reason":"check-tests.sh failed"}"#),
    )
    .unwrap();
    assert!(!dec.accepted && dec.reason.contains("api::one") && dec.reason.contains("stderr_two"));
    let reg = decide(&run, Some(r#"{"verdict":"rejected","reason":"regression: check-tests.sh fails on the candidate"}"#)).unwrap();
    assert_eq!(
        reg.reason,
        "regression: check-tests.sh fails on the candidate"
    );

    // 2. `judge_with_load`: deterministic vs diverging flake, serial retry recovery, sustained timeout CannotJudge, preflight drop, LOAD-SCOPE-01 (192->384).
    let pdir = PrivateDirectory::create().expect("p");
    let pol = LoadPolicy {
        max_load: Some(8.0),
        backoff_ms: 5,
        max_backoff_attempts: 1,
        max_load_retries: 1,
    };
    let hi_host = GateHost {
        parent: pdir.path(),
        disk_space: &|_| {
            Some(DiskSpaceKb {
                free_kb: 100 * 1_048_576,
                total_kb: None,
            })
        },
        load_1m: &|| Some(28.0),
        sleep: &|_| {},
        policy: pol,
    };

    let det_g = FakeGate::new(
        "echo '| FAILED det_test: assert'\necho '{\"verdict\":\"rejected\",\"reason\":\"check-tests.sh failed\"}' >\"$SPAWN_GATE_VERDICT\"\n",
    );
    let det_v = judge_with_load(
        &hi_host,
        &mk_req(&det_g.script()),
        &path_only(),
        Duration::from_secs(20),
        &mut None,
    )
    .unwrap();
    assert!(!det_v.accepted && det_v.reason.contains("det_test"));

    let c1 = pdir.path().join("c1");
    let flk_g = FakeGate::new(&format!(
        "n=0; [ -f \"{0}\" ] && n=$(cat \"{0}\"); n=$((n+1)); echo $n >\"{0}\"; [ $n -eq 1 ] && echo '| FAILED flk_a: x' || echo '| FAILED flk_b: x'; echo '{{\"verdict\":\"rejected\",\"reason\":\"check-tests.sh failed\"}}' >\"$SPAWN_GATE_VERDICT\"\n",
        c1.display()
    ));
    assert!(matches!(
        judge_with_load(
            &hi_host,
            &mk_req(&flk_g.script()),
            &path_only(),
            Duration::from_secs(20),
            &mut None
        ),
        Err(GateFailure::CannotJudge { .. })
    ));

    let c2 = pdir.path().join("c2");
    let rec_g = FakeGate::new(&format!(
        "n=0; [ -f \"{0}\" ] && n=$(cat \"{0}\"); n=$((n+1)); echo $n >\"{0}\"; if [ $n -eq 1 ]; then echo 'Test timed out in 5000ms'; echo '{{\"verdict\":\"rejected\",\"reason\":\"check-tests.sh failed\"}}' >\"$SPAWN_GATE_VERDICT\"; else [ \"$SPAWN_GATE_JOBS\" = \"1\" ] || exit 1; echo '{{\"verdict\":\"accepted\"}}' >\"$SPAWN_GATE_VERDICT\"; fi\n",
        c2.display()
    ));
    let mut env4 = path_only();
    env4.push(("SPAWN_GATE_JOBS".into(), "4".into()));
    let rec_v = judge_with_load(
        &hi_host,
        &mk_req(&rec_g.script()),
        &env4,
        Duration::from_secs(20),
        &mut None,
    )
    .unwrap();
    assert!(rec_v.accepted && rec_v.flakes == ["check-tests.sh"]);

    let sus_g = FakeGate::new(
        "echo 'Test timed out in 5000ms'\necho '{\"verdict\":\"rejected\",\"reason\":\"scenario 023.sh failed: timed out\"}' >\"$SPAWN_GATE_VERDICT\"\n",
    );
    assert!(
        matches!(judge_with_load(&hi_host, &mk_req(&sus_g.script()), &path_only(), Duration::from_secs(20), &mut None), Err(GateFailure::CannotJudge { scenario, load_sensitive, .. }) if scenario == "023.sh" && load_sensitive == ["023.sh"])
    );
}

#[test]
fn load_scope_runner_env_and_unit_runner_contract() {
    let pdir = PrivateDirectory::create().expect("p");
    // LOAD-SCOPE-01: machine domain 192 -> max_load 384 -> load 254 runs once with zero sleep.
    let mpol = LoadPolicy::from_env(|_| None, 192);
    assert_eq!(
        (
            mpol.max_load,
            mpol.is_high(Some(254.0)),
            LoadPolicy::from_env(|_| None, 9).is_high(Some(254.0))
        ),
        (Some(384.0), false, true)
    );
    let c3 = pdir.path().join("c3");
    let once_g = FakeGate::new(&format!(
        "n=0; [ -f \"{0}\" ] && n=$(cat \"{0}\"); echo $((n+1)) >\"{0}\"; echo '| FAILED det_once: x'; echo '{{\"verdict\":\"rejected\",\"reason\":\"check-tests.sh failed\"}}' >\"$SPAWN_GATE_VERDICT\"\n",
        c3.display()
    ));
    let scope_host = GateHost {
        parent: pdir.path(),
        disk_space: &|_| {
            Some(DiskSpaceKb {
                free_kb: 100 * 1_048_576,
                total_kb: None,
            })
        },
        load_1m: &|| Some(254.0),
        sleep: &|_| panic!("no sleep"),
        policy: mpol,
    };
    assert!(
        !judge_with_load(
            &scope_host,
            &mk_req(&once_g.script()),
            &path_only(),
            Duration::from_secs(20),
            &mut None
        )
        .unwrap()
        .accepted
    );
    assert_eq!(std::fs::read_to_string(&c3).unwrap().trim(), "1");
}

#[test]
fn runner_env_isolation_and_unit_runner_contract() {
    let pdir = PrivateDirectory::create().expect("p");
    // 3. Runner env isolation (tricky chars, deleted env file, lowercase allowed, reserved refused, killed runner) & status_from.
    let tricky = "it's \"q\" $HOME a\\b";
    let mut tenv = path_only();
    tenv.extend([
        ("TRICKY".into(), tricky.into()),
        ("EXPECTED".into(), tricky.into()),
        ("d".into(), "/nowhere".into()),
    ]);
    assert!(FakeGate::new("[ \"$TRICKY\" = \"$EXPECTED\" ] && [ \"$d\" = /nowhere ] && [ ! -e \"$(dirname \"$SPAWN_GATE_VERDICT\")/env\" ] || exit 3\necho '{\"v\":1,\"verdict\":\"accepted\"}' >\"$SPAWN_GATE_VERDICT\"\n").judge(&tenv).unwrap().accepted);
    assert!(
        matches!(FakeGate::new("echo 'last'\nkill -KILL $PPID\nsleep 0.2\n").judge(&path_only()), Err(GateFailure::Aborted { log, .. }) if log.contains("the gate's status was not written"))
    );
    let mut bad_env = path_only();
    bad_env.push(("spawn_runner_dir".into(), "/x".into()));
    assert!(
        matches!(FakeGate::new("exit 0\n").judge(&bad_env), Err(GateFailure::Aborted { reason, .. }) if reason.contains("one of the runner's own names"))
    );
    assert_eq!(
        (
            status_from("0\n").and_then(|s| s.code()),
            status_from("137").and_then(|s| s.signal()),
            status_from("300")
        ),
        (Some(0), Some(9), None)
    );

    // 4. Unit runner: gone runner -> abandoned vs reaped; live systemd-run unit when available.
    let udir = pdir.path().join("unit-reap");
    std::fs::create_dir_all(&udir).unwrap();
    let urun = UnitRun {
        unit: format!("spawn-gate-never-{}.service", std::process::id()),
        runner: None,
        started_ms: now_ms(),
        limit_s: 60,
    };
    assert!(
        matches!(wait_unit(&urun, &udir), Err(GateFailure::HostFault { on, .. }) if on == "runner")
    );
    std::fs::remove_dir_all(&udir).unwrap();
    assert!(matches!(wait_unit(&urun, &udir), Err(GateFailure::Reaped)));
    if units_available() {
        let u2 = pdir.path().join("unit-live");
        std::fs::create_dir_all(&u2).unwrap();
        let uname = unit_name(&u2);
        let ok = Command::new("systemd-run")
            .args([
                "--user",
                "--quiet",
                "--collect",
                &format!("--unit={uname}"),
                "--",
                "/bin/sh",
                "-c",
                "sleep 0.5; echo 0 >\"$0/status.tmp\"; mv \"$0/status.tmp\" \"$0/status\"",
            ])
            .arg(&u2)
            .status()
            .unwrap();
        assert!(ok.success());
        let res = wait_unit(
            &UnitRun {
                unit: uname.clone(),
                runner: None,
                started_ms: now_ms(),
                limit_s: 30,
            },
            &u2,
        );
        stop_unit(&uname);
        assert!(res.is_ok() && u2.join("status").exists());
    }
}
