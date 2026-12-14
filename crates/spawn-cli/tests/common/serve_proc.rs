//! Shared `spawn serve` child process harness for integration tests.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub struct ServeProcess {
    child: Child,
    log_path: PathBuf,
}

impl ServeProcess {
    pub fn start(
        bin: &str,
        cwd: &Path,
        scratch: &Path,
        tag: &str,
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        let (home, xdg, log_name) = if tag.is_empty() {
            (
                scratch.join("home"),
                scratch.join("xdg"),
                "serve.log".to_string(),
            )
        } else {
            (
                scratch.join(format!("h-{tag}")),
                scratch.join(format!("x-{tag}")),
                format!("serve-{tag}.log"),
            )
        };
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&xdg).unwrap();
        let log_path = scratch.join(log_name);
        let log = std::fs::File::create(&log_path).unwrap();
        let mut cmd = Command::new(bin);
        cmd.arg("serve")
            .current_dir(cwd)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &xdg)
            .env("SPAWN_SERVE_ADDRESS", "127.0.0.1:0")
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log));
        configure(&mut cmd);
        Self {
            child: cmd.spawn().unwrap(),
            log_path,
        }
    }

    pub fn get(&mut self, pq: &str, extra_headers: &str) -> (u16, String) {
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
                && let Ok(p) = txt[i + 24..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse::<u16>()
            {
                break p;
            }
            assert!(Instant::now() < dl, "serve timeout");
            std::thread::sleep(Duration::from_millis(40));
        };
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        for _ in 0..40 {
            if let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_secs(5)) {
                s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
                let req = format!(
                    "GET {pq} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n{extra_headers}\r\n"
                );
                s.write_all(req.as_bytes()).unwrap();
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
                    decode_chunked(&raw[end + 4..])
                } else {
                    String::from_utf8_lossy(&raw[end + 4..]).into_owned()
                };
                return (status, body);
            }
            std::thread::sleep(Duration::from_millis(80));
        }
        panic!("GET {pq} failed")
    }
}

fn decode_chunked(mut rest: &[u8]) -> String {
    let mut out = Vec::new();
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
}

impl Drop for ServeProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
