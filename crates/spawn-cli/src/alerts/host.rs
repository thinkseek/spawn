//! Host readings with hysteresis: `memory_low`, `load_high`, `tmpfs_high`, and `disk_low`.

use std::path::Path;

use serde_json::{Value, json};

use super::state::{Event, Monitor};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Crossing {
    Fire,
    Clear,
    Nothing,
}

pub(crate) const TMPFS_MAGIC: u64 = 0x0102_1994;

pub(crate) fn fs_type(path: &Path) -> Result<u64, String> {
    let stat = rustix::fs::statfs(path).map_err(|e| format!("statfs {}: {e}", path.display()))?;
    fs_type_of(path, &stat)
}

#[cfg(target_os = "linux")]
fn fs_type_of(path: &Path, stat: &rustix::fs::StatFs) -> Result<u64, String> {
    u64::try_from(stat.f_type).map_err(|_| {
        format!(
            "statfs {}: type {} is not a magic number",
            path.display(),
            stat.f_type
        )
    })
}

#[cfg(not(target_os = "linux"))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "one signature with the Linux reading"
)]
fn fs_type_of(_path: &Path, stat: &rustix::fs::StatFs) -> Result<u64, String> {
    Ok(u64::from(stat.f_type))
}

pub(super) fn crossing(
    open: bool,
    measured: u64,
    turn_on: u64,
    turn_off: u64,
    under: bool,
) -> Crossing {
    let bad = if under {
        measured < turn_on
    } else {
        measured > turn_on
    };
    let good = if under {
        measured >= turn_off
    } else {
        measured < turn_off
    };
    match (open, bad, good) {
        (false, true, _) => Crossing::Fire,
        (true, _, true) => Crossing::Clear,
        _ => Crossing::Nothing,
    }
}

fn available_mb() -> Result<u64, String> {
    let text =
        std::fs::read_to_string("/proc/meminfo").map_err(|e| format!("/proc/meminfo: {e}"))?;
    let line = text
        .lines()
        .find(|l| l.starts_with("MemAvailable:"))
        .ok_or_else(|| "/proc/meminfo: no MemAvailable".to_string())?;
    let kb: u64 = line
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("/proc/meminfo: cannot read {line:?}"))?;
    Ok(kb / 1024)
}

fn parse_load_permille(text: &str, cores: u64) -> Result<u64, String> {
    let fifteen = text
        .split_whitespace()
        .nth(2)
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite() && (0.0..=1_000_000_000.0).contains(v))
        .ok_or_else(|| format!("/proc/loadavg: cannot read {text:?}"))?;
    let load_milli: u64 = format!("{:.0}", (fifteen * 1000.0).round())
        .parse()
        .map_err(|_| format!("/proc/loadavg: cannot read {text:?}"))?;
    Ok(load_milli / cores.max(1))
}

fn load_permille() -> Result<u64, String> {
    let text =
        std::fs::read_to_string("/proc/loadavg").map_err(|e| format!("/proc/loadavg: {e}"))?;
    let cores = u64::try_from(
        std::thread::available_parallelism()
            .map_err(|e| format!("the host's cores: {e}"))?
            .get(),
    )
    .unwrap_or(1);
    parse_load_permille(&text, cores)
}

fn used_mb(path: &Path) -> Result<u64, String> {
    let output = std::process::Command::new("df")
        .args(["-Pk", "--"])
        .arg(path)
        .output()
        .map_err(|e| format!("df {}: {e}", path.display()))?;
    if !output.status.success() {
        return Err(format!(
            "df {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text
        .lines()
        .nth(1)
        .ok_or_else(|| format!("df {}: no filesystem in its output", path.display()))?;
    let kb: u64 = line
        .split_whitespace()
        .nth(2)
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("df {}: cannot read {line:?}", path.display()))?;
    Ok(kb / 1024)
}

fn top_processes() -> Value {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Value::Array(Vec::new());
    };
    let mut processes: Vec<(u64, u64, String)> = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u64>().ok())
        else {
            continue;
        };
        let Ok(status) = std::fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        let (mut rss_kb, mut command) = (0, String::new());
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                rss_kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
            } else if let Some(rest) = line.strip_prefix("Name:") {
                command = rest.trim().to_string();
            }
        }
        processes.push((rss_kb, pid, command));
    }
    processes.sort_unstable_by(|a, b| b.cmp(a));
    Value::Array(
        processes
            .into_iter()
            .take(3)
            .map(|(rss_kb, pid, name)| json!({"pid": pid, "rss_mb": rss_kb / 1024, "name": name}))
            .collect(),
    )
}

#[derive(Clone, Copy)]
struct HostCheck {
    kind: &'static str,
    measured: u64,
    turn_on: u64,
    turn_off: u64,
    under: bool,
}

impl Monitor {
    fn emit_host_crossing(
        &self,
        now: i64,
        check: HostCheck,
        fire: impl FnOnce() -> (Value, String),
        clear: impl FnOnce() -> Value,
        out: &mut Vec<Event>,
    ) {
        let open = self.open_keys(check.kind, "host");
        match crossing(
            !open.is_empty(),
            check.measured,
            check.turn_on,
            check.turn_off,
            check.under,
        ) {
            Crossing::Fire => {
                let (evidence, text) = fire();
                out.push(Event::fire(
                    format!("{}:{now}", check.kind),
                    check.kind,
                    "host",
                    evidence,
                    text,
                ));
            }
            Crossing::Clear => Self::clear_keys(open, &clear(), out),
            Crossing::Nothing => {}
        }
    }

    pub(super) fn read_load(&mut self, now: i64, out: &mut Vec<Event>, lines: &mut Vec<String>) {
        if self.settings.load_high_permille == 0 {
            return;
        }
        match load_permille() {
            Ok(measured) => self.load_reading(measured, now, out),
            Err(error) => lines.push(format!("alerts: {error}")),
        }
    }

    pub(super) fn load_reading(&mut self, measured: u64, now: i64, out: &mut Vec<Event>) {
        let (high, ok) = (
            self.settings.load_high_permille,
            self.settings.load_ok_permille,
        );
        self.emit_host_crossing(
            now,
            HostCheck {
                kind: "load_high",
                measured,
                turn_on: high,
                turn_off: ok,
                under: false,
            },
            || {
                (
                    json!({"measured_permille": measured, "threshold_permille": high, "reading_ms": now}),
                    format!("the 15-minute load is at {measured} per-mille of the host's cores, over {high}"),
                )
            },
            || json!({"measured_permille": measured, "threshold_permille": ok, "reading_ms": now}),
            out,
        );
    }

    pub(super) fn read_memory(&mut self, now: i64, out: &mut Vec<Event>, lines: &mut Vec<String>) {
        if self.settings.memory_low_mb == 0 {
            return;
        }
        let measured = match available_mb() {
            Ok(m) => m,
            Err(error) => {
                lines.push(format!("alerts: {error}"));
                return;
            }
        };
        let (low, ok) = (self.settings.memory_low_mb, self.settings.memory_ok_mb);
        self.emit_host_crossing(
            now,
            HostCheck {
                kind: "memory_low",
                measured,
                turn_on: low,
                turn_off: ok,
                under: true,
            },
            || {
                (
                    json!({
                        "measured_mb": measured, "threshold_mb": low,
                        "top": top_processes(), "reading_ms": now,
                    }),
                    format!("MemAvailable is {measured} MiB, under {low}"),
                )
            },
            || json!({"measured_mb": measured, "threshold_mb": ok, "reading_ms": now}),
            out,
        );
    }

    pub(super) fn read_tmpfs(&mut self, now: i64, out: &mut Vec<Event>, lines: &mut Vec<String>) {
        if self.settings.tmpfs_high_mb == 0 {
            return;
        }
        let path = self.settings.tmpfs_path.clone();
        match fs_type(&path) {
            Ok(kind) => self.tmpfs_reading(now, &path, kind, || used_mb(&path), out, lines),
            Err(error) => lines.push(format!("alerts: {error}")),
        }
    }

    pub(super) fn tmpfs_reading(
        &mut self,
        now: i64,
        path: &Path,
        kind: u64,
        measure: impl FnOnce() -> Result<u64, String>,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        let shown = path.display().to_string();
        if kind != TMPFS_MAGIC {
            self.clear_open(
                "tmpfs_high",
                "host",
                &json!({
                    "path": shown, "not_tmpfs": true,
                    "fs_type": format!("{kind:#x}"), "reading_ms": now,
                }),
                out,
            );
            return;
        }
        let measured = match measure() {
            Ok(m) => m,
            Err(error) => {
                lines.push(format!("alerts: {error}"));
                return;
            }
        };
        let (high, ok) = (self.settings.tmpfs_high_mb, self.settings.tmpfs_ok_mb);
        self.emit_host_crossing(
            now,
            HostCheck {
                kind: "tmpfs_high",
                measured,
                turn_on: high,
                turn_off: ok,
                under: false,
            },
            || {
                (
                    json!({"path": shown, "measured_mb": measured, "threshold_mb": high, "reading_ms": now}),
                    format!("{shown} holds {measured} MiB, over {high}"),
                )
            },
            || json!({"path": shown, "measured_mb": measured, "threshold_mb": ok, "reading_ms": now}),
            out,
        );
    }

    pub(super) fn read_disk(&mut self, now: i64, out: &mut Vec<Event>, lines: &mut Vec<String>) {
        if self.settings.disk_low_gb == 0 {
            return;
        }
        let Some(path) = self.settings.disk_root.clone() else {
            return;
        };
        match crate::disk::free_bytes(&path) {
            Ok(free) => self.disk_reading(now, &path, free, out),
            Err(error) => lines.push(format!("alerts: {error}")),
        }
    }

    pub(super) fn disk_reading(&mut self, now: i64, path: &Path, free: u64, out: &mut Vec<Event>) {
        const GIB: u64 = 1 << 30;
        let (low, ok) = (self.settings.disk_low_gb, self.settings.disk_ok_gb);
        let (low_bytes, ok_bytes) = (low.saturating_mul(GIB), ok.saturating_mul(GIB));
        let shown = path.display().to_string();
        self.emit_host_crossing(
            now,
            HostCheck {
                kind: "disk_low",
                measured: free,
                turn_on: low_bytes,
                turn_off: ok_bytes,
                under: true,
            },
            || {
                let tenths = free / (GIB / 10);
                (
                    json!({"path": shown, "free_bytes": free, "threshold_bytes": low_bytes, "reading_ms": now}),
                    format!("{shown} has {}.{} GiB free, under {low} GiB", tenths / 10, tenths % 10),
                )
            },
            || json!({"path": shown, "free_bytes": free, "threshold_bytes": ok_bytes, "reading_ms": now}),
            out,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::parse_load_permille;

    #[test]
    fn parse_load_permille_handles_kernel_floats_and_rejects_invalid() {
        assert_eq!(
            parse_load_permille("0.12 0.15 0.10 1/234 5678\n", 1),
            Ok(100)
        );
        assert_eq!(
            parse_load_permille("9.60 9.60 9.60 10/500 99\n", 10),
            Ok(960)
        );
        assert_eq!(parse_load_permille("0.00 0.00 0.00", 8), Ok(0));
        assert_eq!(parse_load_permille("1.00 1.00 1.5005", 1), Ok(1501));
        assert!(parse_load_permille("0.10 0.10 abc", 4).is_err());
        assert!(parse_load_permille("0.10 0.10 -0.10", 4).is_err());
        assert!(parse_load_permille("0.10 0.10 NaN", 4).is_err());
        assert!(parse_load_permille("0.10 0.10 inf", 4).is_err());
        assert!(parse_load_permille("0.10 0.20", 4).is_err());
        assert!(parse_load_permille("", 4).is_err());
    }
}
