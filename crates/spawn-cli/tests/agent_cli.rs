//! Real E2E integration tests for `spawn agent`: spawns an un-owned external
//! interactive Python PTY under a real `spawn-hc` daemon and exercises `ls`,
//! `snapshot`, `keys`, `send`, `wait`, `interrupt`, and fail-closed flag checks.

#![allow(clippy::disallowed_methods)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;
use spawn_core::tui::{
    SnapshotFidelity, TerminalLiveState, TerminalOrigin, TuiActionOutcome, TuiSnapshot, WaitReason,
};
use spawn_host::herdr_global::HerdrGlobalClient;

static SEQ: AtomicU64 = AtomicU64::new(1);

fn run_spawn(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_spawn"))
        .args(args)
        .env_clear()
        .envs([
            ("PATH", std::env::var("PATH").unwrap_or_default().as_str()),
            ("TMPDIR", "/tmp"),
        ])
        .output()
        .expect("execute spawn")
}

fn find_sibling_spawn_hc() -> Option<String> {
    let bin = Path::new(env!("CARGO_BIN_EXE_spawn"));
    let exe = std::env::current_exe().ok();
    [
        bin.parent(),
        exe.as_ref().and_then(|p| p.parent()),
        exe.as_ref().and_then(|p| p.parent()).and_then(Path::parent),
    ]
    .into_iter()
    .flatten()
    .map(|d| d.join("spawn-hc"))
    .find(|p| p.is_file())
    .map(|p| p.display().to_string())
}

fn require_spawn_hc_binary() -> String {
    if let Some(p) = std::env::var_os("SPAWN_HERDR_CORE_PROGRAM")
        .map(|v| v.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
    {
        if p.contains(std::path::MAIN_SEPARATOR) {
            assert!(Path::new(&p).is_file(), "{p}");
        }
        return p;
    }
    if let Some(f) = find_sibling_spawn_hc() {
        return f;
    }
    let profile = Path::new(env!("CARGO_BIN_EXE_spawn")).parent();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let mut b = Command::new(env!("CARGO"));
    b.current_dir(&root)
        .args(["build", "--locked", "-p", "spawn-hc"]);
    if std::env::var("CARGO_NET_OFFLINE").is_ok_and(|v| v.eq_ignore_ascii_case("true")) {
        b.arg("--offline");
    }
    if profile.and_then(Path::file_name).and_then(|s| s.to_str()) == Some("release") {
        b.arg("--release");
    }
    if let Some(td) = profile.and_then(Path::parent) {
        b.env("CARGO_TARGET_DIR", td);
    }
    let out = b.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    find_sibling_spawn_hc().expect("spawn-hc built")
}

struct HcEnvGuard {
    root: PathBuf,
    socket: PathBuf,
    state_home: PathBuf,
    config_home: PathBuf,
    runtime_dir: PathBuf,
    program: String,
}
impl HcEnvGuard {
    fn new(program: String) -> Self {
        let root = Path::new("/tmp").join(format!(
            "spawn-agent-cli-e2e-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let (state_home, config_home, runtime_dir) =
            (root.join("st"), root.join("cfg"), root.join("run"));
        for d in [&root, &state_home, &config_home, &runtime_dir] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let socket = runtime_dir.join("hc.sock");
        Self {
            root,
            socket,
            state_home,
            config_home,
            runtime_dir,
            program,
        }
    }
}
impl Drop for HcEnvGuard {
    fn drop(&mut self) {
        let _ = HerdrGlobalClient::at_socket(&self.socket).execute(
            "t1",
            &spawn_core::tui::TuiAction::Interrupt {
                timeout_ms: Some(500),
            },
        );
        let _ = Command::new(&self.program)
            .stdin(Stdio::null())
            .env("HC_SOCKET", &self.socket)
            .env("XDG_STATE_HOME", &self.state_home)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .args(["server", "stop"])
            .output();
        std::thread::sleep(Duration::from_millis(120));
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

const INTERACTIVE_PTY_SCRIPT: &str = r#"import sys, termios, tty, time, signal
def on_sigint(_s, _f):
    sys.stdout.write("\r\nINTERRUPTED_OK\r\n"); sys.stdout.flush(); sys.exit(0)
signal.signal(signal.SIGINT, on_sigint)
fd = sys.stdin.fileno(); old = termios.tcgetattr(fd); sel = 0; items = ["Allow action", "Deny action"]
def draw():
    sys.stdout.write("\x1b[2J\x1b[1;1HSelect action:\r\n")
    for i, lbl in enumerate(items):
        sys.stdout.write(f"  \x1b[7m{i+1}. {lbl}\x1b[0m\r\n" if i == sel else f"  {i+1}. {lbl}\r\n")
    sys.stdout.flush()
try:
    tty.setraw(fd); draw()
    while True:
        ch = sys.stdin.read(1)
        if ch == "\x1b":
            seq = sys.stdin.read(2)
            if seq == "[B": sel = min(1, sel + 1); draw()
            elif seq == "[A": sel = max(0, sel - 1); draw()
        elif ch in ("\r", "\n"):
            time.sleep(0.15); sys.stdout.write(f"\r\nPICKED_{sel+1}\r\nREADY_FOR_INPUT\r\n"); sys.stdout.flush(); break
finally:
    termios.tcsetattr(fd, termios.TCSADRAIN, old)
line = sys.stdin.readline().rstrip("\r\n").replace("\x1b[200~", "").replace("\x1b[201~", "")
sys.stdout.write(f"\r\nRECEIVED:{line}\r\n"); sys.stdout.flush(); time.sleep(30)
"#;

fn await_snap(sock: &str, addr: &str, mut pred: impl FnMut(&TuiSnapshot) -> bool) -> TuiSnapshot {
    for _ in 0..80 {
        let out = run_spawn(&["agent", "snapshot", addr, "--socket", sock, "--json"]);
        if out.status.success()
            && let Ok(s) = serde_json::from_slice::<TuiSnapshot>(&out.stdout)
            && pred(&s)
        {
            return s;
        }
        std::thread::sleep(Duration::from_millis(60));
    }
    panic!("snapshot condition never met on {addr}")
}

#[test]
fn agent_cli_validates_flags_fail_closed_without_herdr() {
    let help = run_spawn(&["agent", "--help"]);
    let h = String::from_utf8_lossy(&help.stdout);
    assert_eq!(help.status.code(), Some(0));
    for sub in ["ls", "snapshot", "send", "keys", "interrupt", "wait"] {
        assert!(h.contains(&format!("spawn agent {sub}")));
    }
    for bad in [
        &[
            "agent",
            "send",
            "t1",
            "hi",
            "--if-guard",
            "0x1234",
            "--force",
        ][..],
        &["agent", "send", "t1", "hi", "--submit"],
        &["agent", "keys", "t1", "not_a_key"],
        &["agent", "keys", "t1"],
        &["agent", "keys", "t1", "enter", "--if-guard", "not-hex"],
        &["agent", "wait", "t1", "--timeout", "0s"],
        &["agent", "snapshot"],
        &["agent", "snapshot", ".."],
    ] {
        assert_ne!(run_spawn(bad).status.code(), Some(0), "{bad:?}");
    }
}

fn start_pty_agent(env: &HcEnvGuard) -> String {
    let script = env.root.join("pty_agent.py");
    std::fs::write(&script, INTERACTIVE_PTY_SCRIPT).unwrap();
    let mut cmd = Command::new(&env.program);
    for (k, _) in std::env::vars_os() {
        if k.to_str()
            .is_some_and(|n| n.starts_with("HERDR_") || n.starts_with("HC_"))
        {
            cmd.env_remove(k);
        }
    }
    let run = cmd
        .stdin(Stdio::null())
        .env("HC_SOCKET", &env.socket)
        .env("HC_SESSION", "ar2cli")
        .env("XDG_STATE_HOME", &env.state_home)
        .env("XDG_CONFIG_HOME", &env.config_home)
        .env("XDG_RUNTIME_DIR", &env.runtime_dir)
        .args([
            "--json",
            "run",
            "--bg",
            "--",
            "python3",
            &script.to_string_lossy(),
        ])
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    serde_json::from_slice::<Value>(&run.stdout).unwrap()["address"]
        .as_str()
        .unwrap()
        .to_string()
}

fn verify_discovery_and_guard_shift(sock: &str, addr: &str) -> (String, String) {
    let ls: Value =
        serde_json::from_slice(&run_spawn(&["agent", "ls", "--socket", sock, "--json"]).stdout)
            .unwrap();
    let item = ls["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["address"] == addr)
        .unwrap();
    assert_eq!(
        serde_json::from_value::<TerminalOrigin>(item["origin"].clone()).unwrap(),
        TerminalOrigin::External {}
    );
    assert!(matches!(
        serde_json::from_value::<TerminalLiveState>(item["state"].clone()).unwrap(),
        TerminalLiveState::Live { pid: Some(_) }
    ));

    let snap1 = await_snap(sock, addr, |s| {
        s.choices().len() == 2 && s.choices()[0].selected && !s.choices()[1].selected
    });
    assert!(matches!(
        snap1.fidelity(),
        SnapshotFidelity::StyledVt {
            alt_screen: false,
            ..
        }
    ));
    let guard1 = snap1.guard().to_string();
    let down = run_spawn(&[
        "agent",
        "keys",
        addr,
        "down",
        "--if-guard",
        &guard1,
        "--socket",
        sock,
        "--json",
    ]);
    assert!(matches!(
        serde_json::from_slice::<TuiActionOutcome>(&down.stdout).unwrap(),
        TuiActionOutcome::KeysSent { .. }
    ));
    let snap2 = await_snap(sock, addr, |s| {
        s.choices().len() == 2 && s.choices()[1].selected && !s.choices()[0].selected
    });
    let guard2 = snap2.guard().to_string();
    assert_ne!(guard2, guard1);
    let stale = run_spawn(&[
        "agent",
        "keys",
        addr,
        "enter",
        "--if-guard",
        &guard1,
        "--socket",
        sock,
        "--json",
    ]);
    assert!(
        stale.status.code() != Some(0)
            && String::from_utf8_lossy(&stale.stderr).contains("guard_mismatch")
    );
    (guard1, guard2)
}

fn verify_send_interrupt_and_turn_wait(sock: &str, addr: &str, stale_guard: &str) {
    assert!(
        String::from_utf8_lossy(
            &run_spawn(&[
                "agent",
                "send",
                addr,
                "no",
                "--if-guard",
                stale_guard,
                "--socket",
                sock,
                "--json"
            ])
            .stderr
        )
        .contains("guard_mismatch")
    );
    let send = run_spawn(&[
        "agent",
        "send",
        addr,
        "hello-ar2",
        "--socket",
        sock,
        "--json",
    ]);
    assert!(matches!(
        serde_json::from_slice::<TuiActionOutcome>(&send.stdout).unwrap(),
        TuiActionOutcome::TextSent { .. }
    ));
    await_snap(sock, addr, |s| {
        s.plain_lines()
            .iter()
            .any(|l| l.contains("RECEIVED:hello-ar2"))
    });
    let int = run_spawn(&[
        "agent",
        "interrupt",
        addr,
        "--timeout",
        "5s",
        "--socket",
        sock,
        "--json",
    ]);
    assert!(matches!(
        serde_json::from_slice::<TuiActionOutcome>(&int.stdout).unwrap(),
        TuiActionOutcome::Interrupted(_)
    ));
    let turn = run_spawn(&[
        "agent",
        "wait",
        addr,
        "--after-turn",
        "0",
        "--timeout",
        "500ms",
        "--socket",
        sock,
        "--json",
    ]);
    assert!(matches!(
        serde_json::from_slice::<TuiActionOutcome>(&turn.stdout).unwrap(),
        TuiActionOutcome::Waited(_)
    ));
}

#[test]
fn real_spawn_hc_agent_cli_end_to_end_discovery_guard_send_interrupt_wait() {
    let env = HcEnvGuard::new(require_spawn_hc_binary());
    let addr = start_pty_agent(&env);
    let sock = env.socket.to_string_lossy().into_owned();
    let (guard1, guard2) = verify_discovery_and_guard_shift(&sock, &addr);

    let (sw, aw) = (sock.clone(), addr.clone());
    let wt = std::thread::spawn(move || {
        run_spawn(&[
            "agent",
            "wait",
            &aw,
            "--output",
            "PICKED_2",
            "--timeout",
            "8s",
            "--socket",
            &sw,
            "--json",
        ])
    });
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        run_spawn(&[
            "agent",
            "keys",
            &addr,
            "enter",
            "--if-guard",
            &guard2,
            "--socket",
            &sock,
            "--json"
        ])
        .status
        .code(),
        Some(0)
    );
    let wout: TuiActionOutcome = serde_json::from_slice(&wt.join().unwrap().stdout).unwrap();
    assert!(
        matches!(wout, TuiActionOutcome::Waited(ref w) if w.ended() && w.reason == WaitReason::Output {})
    );
    await_snap(&sock, &addr, |s| {
        s.plain_lines()
            .iter()
            .any(|l| l.contains("READY_FOR_INPUT"))
    });
    verify_send_interrupt_and_turn_wait(&sock, &addr, &guard1);
}
