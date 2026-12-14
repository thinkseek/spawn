//! End-to-end contract for `/api/scorecard` control-plane fallback vs strict `spawn scorecard` CLI.

#![allow(clippy::disallowed_methods)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use spawn_postgres::testing::TestSchema;

const BIN: &str = env!("CARGO_BIN_EXE_spawn");

struct Scratch(PathBuf);
impl Scratch {
    fn new(case: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "scorecard-api-{case}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn schema_url(s: &TestSchema) -> String {
    let b = s.url();
    format!(
        "{b}{}options=-csearch_path%3D{}",
        if b.contains('?') { '&' } else { '?' },
        s.name()
    )
}

struct ServeProcess {
    child: Child,
    log_path: PathBuf,
}
impl ServeProcess {
    fn start(url: &str, root: Option<&Path>, scratch: &Path) -> Self {
        let (home, xdg) = (scratch.join("home"), scratch.join("xdg"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&xdg).unwrap();
        let log_path = scratch.join("serve.log");
        let log = std::fs::File::create(&log_path).unwrap();
        let mut cmd = Command::new(BIN);
        cmd.arg("serve")
            .current_dir(scratch)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg)
            .env("SPAWN_SERVE_ADDRESS", "127.0.0.1:0")
            .env("SPAWN_SERVE_DATABASE_URL", url)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log));
        if let Some(r) = root {
            cmd.env("SPAWN_WORKSPACE_ROOT", r);
        }
        Self {
            child: cmd.spawn().unwrap(),
            log_path,
        }
    }

    fn scorecard(&mut self) -> (u16, String) {
        let dl = Instant::now() + Duration::from_secs(45);
        let port = loop {
            if let Ok(Some(st)) = self.child.try_wait() {
                panic!(
                    "serve exited ({st}): {}",
                    std::fs::read_to_string(&self.log_path).unwrap_or_default()
                );
            }
            if let Ok(txt) = std::fs::read_to_string(&self.log_path)
                && let Some(i) = txt.find("serve: http://127.0.0.1:")
            {
                let d: String = txt[i + 24..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect();
                if let Ok(p) = d.parse::<u16>() {
                    break p;
                }
            }
            assert!(Instant::now() < dl);
            std::thread::sleep(Duration::from_millis(40));
        };
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        for _ in 0..40 {
            if let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
                s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
                s.write_all(format!("GET /api/scorecard HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nAccept: application/json\r\n\r\n").as_bytes()).unwrap();
                let mut raw = Vec::new();
                s.read_to_end(&mut raw).unwrap();
                let txt = String::from_utf8_lossy(&raw);
                let end = txt.find("\r\n\r\n").unwrap();
                let hdr = &txt[..end];
                let status = hdr.split_whitespace().nth(1).unwrap().parse().unwrap();
                let body = if hdr
                    .to_ascii_lowercase()
                    .contains("transfer-encoding: chunked")
                {
                    let (mut out, mut rest) = (Vec::new(), &raw[end + 4..]);
                    while let Some(le) = rest.windows(2).position(|w| w == b"\r\n") {
                        let sz = usize::from_str_radix(
                            String::from_utf8_lossy(&rest[..le])
                                .split(';')
                                .next()
                                .unwrap_or("")
                                .trim(),
                            16,
                        )
                        .unwrap_or(0);
                        rest = &rest[le + 2..];
                        if sz == 0 {
                            break;
                        }
                        out.extend_from_slice(&rest[..sz.min(rest.len())]);
                        rest = rest.get(sz + 2..).unwrap_or(&[]);
                    }
                    String::from_utf8_lossy(&out).into_owned()
                } else {
                    String::from_utf8_lossy(&raw[end + 4..]).into_owned()
                };
                return (status, body);
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        panic!("GET /api/scorecard failed")
    }
}
impl Drop for ServeProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn scorecard_cli_strict_root_error_vs_api_200_degraded_window_matrix() {
    let schema = TestSchema::new("scorecard_api_matrix");
    let _migrated = schema.store();
    let url = schema_url(&schema);

    // 1. Strict CLI without --root or SPAWN_WORKSPACE_ROOT exits non-zero naming root contract.
    let cli_sc = Scratch::new("cli");
    let home = cli_sc.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let cli = Command::new(BIN)
        .args(["scorecard", "--json"])
        .current_dir(&cli_sc.0)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("SPAWN_DATABASE_URL", &url)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&cli.stderr);
    assert!(cli.status.code() != Some(0) && cli.stdout.is_empty());
    assert!(
        err.contains("no transcript archive to read the cost from")
            && err.contains("SPAWN_WORKSPACE_ROOT is not set"),
        "{err}"
    );

    // 2. HTTP /api/scorecard degrades to 200 empty-archive window across all 4 missing/empty root shapes.
    let cases_sc = Scratch::new("api-cases");
    let empty_ws = cases_sc.0.join("ws-empty");
    std::fs::create_dir_all(&empty_ws).unwrap();
    let absent_ws = cases_sc.0.join("ws-absent");
    for (label, root) in [
        ("unset", None),
        ("empty-dir", Some(empty_ws.as_path())),
        ("absent-dir", Some(absent_ws.as_path())),
        ("empty-string", Some(Path::new(""))),
    ] {
        let sub = Scratch::new(label);
        let mut srv = ServeProcess::start(&url, root, &sub.0);
        let (status, body) = srv.scorecard();
        assert_eq!(status, 200, "{label}: {body}");
        let card: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            (
                card.get("error"),
                card["tokens_short"].as_str(),
                card["tokens_from_ms"].is_null(),
                card["settling"].as_bool()
            ),
            (None, Some("window"), true, Some(false)),
            "{label}"
        );
        let fleet = card["scopes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["scope"] == "fleet")
            .unwrap();
        assert_eq!(
            (
                fleet["system_friction"]["incidents"].as_i64(),
                fleet["system_friction"]["judged_tasks"].as_i64(),
                fleet["system_friction"]["tax"].is_null(),
                fleet["dimensions"]["cost"]["tokens"].as_i64(),
                fleet["dimensions"]["cost"]["value"].is_null()
            ),
            (Some(0), Some(0), true, Some(0), true),
            "{label}"
        );
    }
}
