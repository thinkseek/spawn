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

mod herdr_global_observe_only {
    use std::io::{BufRead as _, Write as _};
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use serde_json::{Value, json};
    use spawn_core::tui::{KeyChord, KeyChordSequence, SendPolicy, TuiAction};
    use spawn_host::Scratch;
    use spawn_host::herdr_global::{GlobalErrorKind, HerdrGlobalClient};

    type MockSocket = (
        PathBuf,
        Arc<Mutex<Vec<String>>>,
        Arc<AtomicBool>,
        std::thread::JoinHandle<()>,
    );

    fn socket_scratch() -> Scratch {
        let base = std::env::temp_dir();
        let probe = base.join("ho-1234567-0/hc.sock");
        if probe.to_string_lossy().len() <= 100 {
            Scratch::new_in(&base, "ho")
        } else {
            Scratch::new_in(Path::new("/tmp"), "ho")
        }
    }

    fn mock_observe_only_socket(dir: &Path) -> MockSocket {
        let sock = dir.join("hc.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let methods = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (m, s) = (methods.clone(), stop.clone());
        let handle = std::thread::spawn(move || {
            while !s.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        let _ = reader.read_line(&mut line);
                        let req: Value = serde_json::from_str(line.trim()).unwrap_or(Value::Null);
                        let method = req["method"].as_str().unwrap_or_default().to_string();
                        m.lock().unwrap().push(method.clone());
                        let resp = if method == "terminal.get" {
                            json!({
                                "jsonrpc": "2.0",
                                "id": req["id"],
                                "result": {
                                    "address": "t1",
                                    "labels": {"spawn.control": "observe_only"}
                                }
                            })
                        } else {
                            json!({
                                "jsonrpc": "2.0",
                                "id": req["id"],
                                "error": {"message": "unexpected", "data": {"kind": "internal"}}
                            })
                        };
                        let mut out = stream;
                        let _ = writeln!(out, "{resp}");
                        let _ = out.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        (sock, methods, stop, handle)
    }

    #[test]
    fn execute_rejects_mutating_actions_on_observe_only_terminal() {
        let scratch = socket_scratch();
        let (sock, methods, stop, handle) = mock_observe_only_socket(scratch.path());
        let client = HerdrGlobalClient::at_socket(sock);
        let keys = KeyChordSequence::single(KeyChord::parse("enter").unwrap());
        let actions = [
            TuiAction::SendText {
                text: "hi".into(),
                policy: SendPolicy::default(),
                wait_timeout_ms: None,
            },
            TuiAction::SendKeys {
                keys,
                expected_guard: None,
            },
            TuiAction::Interrupt { timeout_ms: None },
        ];
        for action in actions {
            let err = client
                .execute("t1", &action)
                .expect_err("must reject mutation");
            assert_eq!(err.kind, GlobalErrorKind::StateConflict);
            assert!(err.message.contains("observe_only"));
        }
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
        assert_eq!(
            *methods.lock().unwrap(),
            vec!["terminal.get", "terminal.get", "terminal.get"]
        );
    }
}
