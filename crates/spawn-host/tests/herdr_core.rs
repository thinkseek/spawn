//! Black-box contract matrix for `HerdrCoreHost` lifecycle, `env_file`,
//! `systemd`, `watch`, `transcripts`, `root`, and `process` lock safety.

#![allow(clippy::disallowed_methods)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use spawn_core::id::{TerminalName, WorkspaceId};
use spawn_core::port::{FileWatch, Launch, Runner, TerminalHost};
use spawn_host::{
    HerdrCoreHost, InotifyWatch, LocalTranscriptArchive, Scratch, TerminalHostEnv, canonical_root,
    env_file, systemd,
};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn spawn_hc_program() -> Option<String> {
    if let Some(p) = std::env::var_os("SPAWN_HERDR_CORE_PROGRAM")
        .map(|v| v.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
    {
        return Some(p);
    }
    if let Ok(exe) = std::env::current_exe() {
        for dir in [exe.parent(), exe.parent().and_then(Path::parent)]
            .into_iter()
            .flatten()
        {
            let cand = dir.join("spawn-hc");
            if cand.is_file() {
                return Some(cand.display().to_string());
            }
        }
    }
    assert!(
        !std::env::var("SPAWN_REQUIRE_HERDR").is_ok_and(|v| v == "1"),
        "SPAWN_REQUIRE_HERDR=1 and sibling spawn-hc binary missing"
    );
    None
}

#[test]
fn herdr_core_launch_capture_and_terminate_contract() {
    let Some(program) = spawn_hc_program() else {
        return;
    };
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let scratch = Scratch::new_in(Path::new("/var/tmp"), &format!("shc-{n}"));
    let runtime = scratch.join("run");
    let cwd = scratch.join("ws");
    std::fs::create_dir_all(&runtime).unwrap();
    std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();

    let host_env = TerminalHostEnv {
        home: std::env::var_os("HOME").map(PathBuf::from),
        runtime_base: Some(runtime),
        scrubbed_env_keys: TerminalHostEnv::collect_scrubbed_keys(
            std::env::vars_os().map(|(k, _)| k),
        ),
        ..TerminalHostEnv::default()
    };
    let host = HerdrCoreHost::on_session(
        &program,
        &format!("hc-{}-{n}", std::process::id()),
        host_env,
    )
    .unwrap()
    .with_terminate_waits(Duration::from_secs(3), Duration::from_secs(2));

    let term = TerminalName::new("spawn-smoke-1").unwrap();
    let ws = WorkspaceId::new(format!("agent:{}", cwd.display())).unwrap();
    host.start(&Launch {
        terminal: term.clone(),
        workspace: ws.clone(),
        cwd: cwd.display().to_string(),
        program: "/bin/sh".into(),
        arguments: vec!["-c".into(), "echo HERDR_OK; sleep 30".into()],
        environment: vec![],
    })
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw = false;
    while Instant::now() < deadline {
        if let Ok(cap) = host.capture_tail(&term, &ws, 40)
            && cap.contains("HERDR_OK")
        {
            saw = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(saw, "expected HERDR_OK in terminal capture");
    assert!(matches!(host.runner(&term, &ws).unwrap(), Runner::Running));
    host.terminate(&term, &ws).unwrap();
    assert!(matches!(host.runner(&term, &ws).unwrap(), Runner::Gone));
}

#[test]
fn host_utilities_env_file_watch_transcripts_root_and_systemd_contract() {
    let s = Scratch::new("host-utils");

    let parsed = env_file::parse("# comment\nFOO=bar\nBAZ=\"a b\"\nSINGLE='c'\n").unwrap();
    assert_eq!(parsed.get("FOO").map(String::as_str), Some("bar"));
    assert_eq!(parsed.get("BAZ").map(String::as_str), Some("a b"));
    assert_eq!(parsed.get("SINGLE").map(String::as_str), Some("c"));
    assert!(env_file::parse("export BAZ=1\n").is_err());
    assert!(env_file::parse("NO_EQUALS").is_err());

    let real = s.join("real");
    let link = s.join("link");
    std::fs::create_dir_all(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert_eq!(canonical_root(&link), std::fs::canonicalize(&real).unwrap());

    let wdir = s.join("watch");
    std::fs::create_dir_all(&wdir).unwrap();
    let watch = InotifyWatch::new().unwrap();
    watch.watch("k1", wdir.to_str().unwrap()).unwrap();
    std::fs::write(wdir.join("evt.txt"), "hi").unwrap();
    assert_eq!(watch.wait(Duration::from_millis(500)).unwrap(), Some(true));

    let archive_root = s.join("archive");
    let _archive = LocalTranscriptArchive::new(&archive_root);

    let n = systemd::Notify::off();
    n.tell(systemd::Notice::Ready("ok"));
    let real_lock = s.join("real.lock");
    std::fs::write(&real_lock, "").unwrap();
    let sym_lock = s.join("sym.lock");
    std::os::unix::fs::symlink(&real_lock, &sym_lock).unwrap();
    assert!(spawn_host::open_lock_nofollow(&sym_lock).is_err());
    assert!(spawn_host::open_lock_nofollow(&real_lock).is_ok());
}
