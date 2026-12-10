//! End-to-end contract for the `/api/scorecard` control-plane fallback.
//!
//! The live control plane runs `spawn serve` with no
//! `SPAWN_WORKSPACE_ROOT` (and no `.transcripts` archive): the strict
//! `spawn scorecard` CLI must keep failing with its root contract, while the
//! HTTP API degrades to HTTP 200 with an empty archive —
//! `tokens_short: "window"`, `tokens_from_ms: null`, `settling: false` and a
//! zero/null cost dimension — instead of the 500
//! `no transcript archive to read the cost from`.
//!
//! These tests drive the compiled `spawn` binary with an empty environment
//! (so the root variable is deterministically unset or set to the case's
//! directory) and a disposable Postgres schema via
//! `SPAWN_TEST_DATABASE_URL`, the same harness as `tests/help.rs`. The serve
//! child binds port `0`; its actual port is read from the startup line.

#![allow(clippy::disallowed_methods)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use spawn_postgres::testing::TestSchema;

const BIN: &str = env!("CARGO_BIN_EXE_spawn");

/// The schema's URL with its `search_path` pinned, exactly as `tests/help.rs`
/// builds it for the subprocess binary.
fn schema_url(schema: &TestSchema) -> String {
    let base = schema.url();
    let separator = if base.contains('?') { '&' } else { '?' };
    format!("{base}{separator}options=-csearch_path%3D{}", schema.name())
}

/// A per-test scratch directory under the system temp dir.
fn scratch_dir(case: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("scorecard-api-{}-{case}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch directory");
    dir
}

/// The tail of the serve log, for failure messages only.
fn log_tail(path: &Path) -> String {
    match std::fs::read_to_string(path) {
        Ok(text) => text
            .lines()
            .rev()
            .take(40)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n"),
        Err(error) => format!("<serve log unreadable: {error}>"),
    }
}

/// Extract the bound port from `serve: http://127.0.0.1:<port> ...`.
fn port_from_startup_log(text: &str) -> Option<u16> {
    let marker = "serve: http://127.0.0.1:";
    let after = text.find(marker)? + marker.len();
    let mut digits = String::new();
    for character in text[after..].chars() {
        if !character.is_ascii_digit() {
            break;
        }
        digits.push(character);
    }
    digits.parse::<u16>().ok()
}

/// A minimal parsed HTTP/1.1 reply: status code and the (de-chunked) body.
struct HttpReply {
    status: u16,
    body: String,
}

fn parse_http_reply(raw: &[u8]) -> Result<HttpReply, String> {
    let text = String::from_utf8_lossy(raw);
    let header_end = text.find("\r\n\r\n").ok_or_else(|| {
        format!(
            "response has no header/body separator ({} bytes)",
            raw.len()
        )
    })?;
    let header_block = &text[..header_end];
    let status_line = header_block
        .split("\r\n")
        .next()
        .ok_or_else(|| "response has no status line".to_string())?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("bad status line: {status_line:?}"))?;
    let chunked = header_block.lines().any(|line| {
        line.to_ascii_lowercase().starts_with("transfer-encoding:")
            && line.to_ascii_lowercase().contains("chunked")
    });
    let body_bytes = &raw[header_end + 4..];
    let body = if chunked {
        String::from_utf8_lossy(&dechunk(body_bytes)).into_owned()
    } else {
        String::from_utf8_lossy(body_bytes).into_owned()
    };
    Ok(HttpReply { status, body })
}

/// Decode an HTTP/1.1 chunked body (the test server normally sends a
/// Content-Length, but this keeps the client honest either way).
fn dechunk(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = body;
    while let Some(line_end) = rest.windows(2).position(|window| window == b"\r\n") {
        let size_text = String::from_utf8_lossy(&rest[..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .unwrap_or(0);
        rest = &rest[line_end + 2..];
        if size == 0 {
            break;
        }
        out.extend_from_slice(&rest[..size.min(rest.len())]);
        rest = if rest.len() >= size + 2 {
            &rest[size + 2..]
        } else {
            &[]
        };
    }
    out
}

fn fetch_scorecard(port: u16) -> Result<HttpReply, String> {
    let address = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(5))
        .map_err(|error| format!("connect {address}: {error}"))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(|error| error.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|error| error.to_string())?;
    let request = format!(
        "GET /api/scorecard HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
         Connection: close\r\nAccept: application/json\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("write request: {error}"))?;
    let mut raw = Vec::with_capacity(4096);
    stream
        .read_to_end(&mut raw)
        .map_err(|error| format!("read response: {error}"))?;
    parse_http_reply(&raw)
}

/// A running `spawn serve` subprocess, killed and reaped on drop.
struct ServeProcess {
    child: Child,
    log_path: PathBuf,
}

impl ServeProcess {
    /// Start `spawn serve` with a clean environment. `root` is `None` to
    /// leave `SPAWN_WORKSPACE_ROOT` unset, or `Some(dir)` to point it at a
    /// directory (empty or not yet created).
    fn start(schema_url: &str, root: Option<&Path>, scratch: &Path) -> Self {
        let home = scratch.join("home");
        let xdg = scratch.join("xdg");
        std::fs::create_dir_all(&home).expect("create isolated HOME");
        std::fs::create_dir_all(&xdg).expect("create isolated XDG_CONFIG_HOME");
        let log_path = scratch.join("serve.log");
        let log = std::fs::File::create(&log_path).expect("create serve log");
        let stdout = log.try_clone().expect("clone serve log fd");
        let path = std::env::var("PATH").unwrap_or_default();

        let mut command = Command::new(BIN);
        command
            .arg("serve")
            .current_dir(scratch)
            .env_clear()
            .env("PATH", path)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg)
            // Port 0: the kernel picks a free port and the startup line names it.
            .env("SPAWN_SERVE_ADDRESS", "127.0.0.1:0")
            .env("SPAWN_SERVE_DATABASE_URL", schema_url)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(log));
        if let Some(root) = root {
            command.env("SPAWN_WORKSPACE_ROOT", root);
        }
        let child = command.spawn().expect("spawn `spawn serve`");
        Self { child, log_path }
    }

    /// Wait for the startup line and return the bound port.
    fn bound_port(&mut self) -> Result<u16, String> {
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Err(format!(
                    "`spawn serve` exited early with {status}; log:\n{}",
                    log_tail(&self.log_path)
                ));
            }
            if let Ok(text) = std::fs::read_to_string(&self.log_path)
                && let Some(port) = port_from_startup_log(&text)
            {
                return Ok(port);
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out waiting for the serve startup line; log:\n{}",
                    log_tail(&self.log_path)
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// GET /api/scorecard, retrying only transport-level failures while the
    /// accept loop comes up; an HTTP reply (any status) is returned.
    fn scorecard(&mut self) -> Result<HttpReply, String> {
        let port = self.bound_port()?;
        let mut last_error = String::new();
        for _ in 0..40 {
            match fetch_scorecard(port) {
                Ok(reply) => return Ok(reply),
                Err(error) => {
                    last_error = error;
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        Err(format!(
            "GET /api/scorecard never completed: {last_error}; log:\n{}",
            log_tail(&self.log_path)
        ))
    }
}

impl Drop for ServeProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Assert the 200 empty-archive window contract shared by all three root
/// cases, and return the parsed card for any further assertions.
fn assert_degraded_window(reply: &HttpReply, case: &str) -> serde_json::Value {
    assert_eq!(
        reply.status, 200,
        "{case}: expected HTTP 200, got {}; body: {}",
        reply.status, reply.body
    );
    let card: serde_json::Value = serde_json::from_str(&reply.body).unwrap_or_else(|error| {
        panic!(
            "{case}: scorecard body is not JSON ({error}): {}",
            reply.body
        )
    });
    assert!(
        card.get("error").is_none(),
        "{case}: scorecard carried an error: {}",
        reply.body
    );
    assert_eq!(
        card["tokens_short"].as_str(),
        Some("window"),
        "{case}: tokens_short must be \"window\": {}",
        reply.body
    );
    assert!(
        card["tokens_from_ms"].is_null(),
        "{case}: tokens_from_ms must be null: {}",
        reply.body
    );
    assert_eq!(
        card["settling"].as_bool(),
        Some(false),
        "{case}: settling must be false for an empty archive: {}",
        reply.body
    );
    let scopes = card["scopes"]
        .as_array()
        .unwrap_or_else(|| panic!("{case}: scopes must be an array: {}", reply.body));
    let fleet = scopes
        .iter()
        .find(|scope| scope["scope"].as_str() == Some("fleet"))
        .unwrap_or_else(|| panic!("{case}: no fleet scope: {}", reply.body));
    // Objective 680: the system friction book is strictly additive beside
    // the nine dimensions; an empty record has no incident and no tax.
    let friction = &fleet["system_friction"];
    assert_eq!(
        friction["incidents"].as_i64(),
        Some(0),
        "{case}: fleet system_friction incidents must be 0: {}",
        reply.body
    );
    assert_eq!(
        friction["judged_tasks"].as_i64(),
        Some(0),
        "{case}: fleet system_friction judged_tasks must be 0: {}",
        reply.body
    );
    assert!(
        friction["tax"].is_null(),
        "{case}: fleet system_friction tax must be null with no judged task: {}",
        reply.body
    );
    assert_eq!(
        friction["top"].as_array().map(Vec::len),
        Some(0),
        "{case}: fleet system_friction top must be empty: {}",
        reply.body
    );
    let cost = &fleet["dimensions"]["cost"];
    assert_eq!(
        cost["tokens"].as_i64(),
        Some(0),
        "{case}: fleet cost tokens must be 0: {}",
        reply.body
    );
    assert!(
        cost["value"].is_null(),
        "{case}: fleet cost value must be null with no landings/tokens: {}",
        reply.body
    );
    card
}

/// The CLI contract is unchanged: with neither `--root` nor
/// `SPAWN_WORKSPACE_ROOT`, `spawn scorecard --json` exits non-zero and names
/// the missing archive root (the exact message the API used to surface as a
/// 500). The store URL is valid and migrated so the failure is the root
/// contract, not a database error.
#[test]
fn scorecard_cli_without_root_keeps_strict_record_error() {
    let schema = TestSchema::new("scorecard_cli_strict");
    let _migrated = schema.store();
    let url = schema_url(&schema);
    let scratch = scratch_dir("cli-strict");
    let home = scratch.join("home");
    std::fs::create_dir_all(&home).expect("create HOME");
    let path = std::env::var("PATH").unwrap_or_default();

    let output = Command::new(BIN)
        .args(["scorecard", "--json"])
        .current_dir(&scratch)
        .env_clear()
        .env("PATH", path)
        .env("HOME", &home)
        .env("SPAWN_DATABASE_URL", &url)
        .output()
        .expect("execute `spawn scorecard --json`");

    assert_ne!(
        output.status.code(),
        Some(0),
        "strict CLI must fail without a root; stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("no transcript archive to read the cost from"),
        "stderr must name the archive root contract: {stderr}"
    );
    assert!(
        stderr.contains("SPAWN_WORKSPACE_ROOT is not set"),
        "stderr must name SPAWN_WORKSPACE_ROOT: {stderr}"
    );
    assert!(
        output.stdout.is_empty(),
        "no JSON card may be printed on the root error: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The reported live bug: `SPAWN_WORKSPACE_ROOT` unset on a control plane →
/// `GET /api/scorecard` is HTTP 200 with the empty-archive window.
#[test]
fn scorecard_api_without_workspace_root_returns_200_window() {
    let schema = TestSchema::new("scorecard_api_unset");
    let _migrated = schema.store();
    let scratch = scratch_dir("api-unset");
    let mut serve = ServeProcess::start(&schema_url(&schema), None, &scratch);
    let reply = serve.scorecard().expect("scorecard request");
    assert_degraded_window(&reply, "SPAWN_WORKSPACE_ROOT unset");
    drop(serve);
    let _ = std::fs::remove_dir_all(&scratch);
}

/// A configured root whose directory exists but holds no `.transcripts`
/// archive (a fresh control-plane workspace) degrades the same way.
#[test]
fn scorecard_api_empty_archive_root_returns_200_window() {
    let schema = TestSchema::new("scorecard_api_empty");
    let _migrated = schema.store();
    let scratch = scratch_dir("api-empty");
    let workspace = scratch.join("ws");
    std::fs::create_dir_all(&workspace).expect("create empty workspace root");
    let mut serve = ServeProcess::start(&schema_url(&schema), Some(&workspace), &scratch);
    let reply = serve.scorecard().expect("scorecard request");
    assert_degraded_window(&reply, "empty root without .transcripts");
    drop(serve);
    let _ = std::fs::remove_dir_all(&scratch);
}

/// A configured root path that does not exist yet (no archive directory at
/// all) also degrades to the empty window rather than a 500.
#[test]
fn scorecard_api_absent_root_returns_200_window() {
    let schema = TestSchema::new("scorecard_api_absent");
    let _migrated = schema.store();
    let scratch = scratch_dir("api-absent");
    let workspace = scratch.join("ws-does-not-exist");
    assert!(
        !workspace.exists(),
        "the absent-root case must name a path that does not exist"
    );
    let mut serve = ServeProcess::start(&schema_url(&schema), Some(&workspace), &scratch);
    let reply = serve.scorecard().expect("scorecard request");
    assert_degraded_window(&reply, "nonexistent root");
    drop(serve);
    let _ = std::fs::remove_dir_all(&scratch);
}

/// An explicitly EMPTY `SPAWN_WORKSPACE_ROOT=""` is the same fallback
/// contract as unset: `env_value` filters the empty string to `None`, so the
/// API answers 200 with the empty-archive window instead of a 500 (the
/// triage's missing 空串 contract case for #457).
#[test]
fn scorecard_api_empty_string_root_returns_200_window() {
    let schema = TestSchema::new("scorecard_api_empty_string");
    let _migrated = schema.store();
    let scratch = scratch_dir("api-empty-string");
    // `Some(Path::new(""))` makes ServeProcess set the variable to an empty
    // value (Command::env with an empty OsStr), distinct from leaving it
    // unset.
    let mut serve = ServeProcess::start(&schema_url(&schema), Some(Path::new("")), &scratch);
    let reply = serve.scorecard().expect("scorecard request");
    assert_degraded_window(&reply, "empty-string SPAWN_WORKSPACE_ROOT");
    drop(serve);
    let _ = std::fs::remove_dir_all(&scratch);
}
