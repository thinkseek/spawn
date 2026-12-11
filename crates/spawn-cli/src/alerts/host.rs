//! The host's readings: MemAvailable (`memory_low`), the 15-minute load
//! (`load_high`), the tmpfs's used space
//! (`tmpfs_high`) and the workspace root's free space (`disk_low`), each
//! crossing in and out past a margin.

use std::path::Path;

use serde_json::{Value, json};

use super::state::{Event, Monitor};

/// What one reading of a condition does: the crossing in, the crossing out
/// past the margin, or nothing (a reading between the two thresholds does
/// neither, so a host hovering at the threshold does not flap).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Crossing {
    Fire,
    Clear,
    Nothing,
}

/// The statfs type of a tmpfs (`TMPFS_MAGIC`, linux/magic.h).
pub(crate) const TMPFS_MAGIC: u64 = 0x0102_1994;

/// The statfs type of the filesystem holding `path`.
pub(crate) fn fs_type(path: &Path) -> Result<u64, String> {
    let stat =
        rustix::fs::statfs(path).map_err(|error| format!("statfs {}: {error}", path.display()))?;
    fs_type_of(path, &stat)
}

/// Linux's `f_type` is a signed word; the magic numbers are positive.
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

/// macOS's `f_type` is a `u32`: every value widens to a type.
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

/// MemAvailable of `/proc/meminfo`, in MiB.
fn available_mb() -> Result<u64, String> {
    let text = std::fs::read_to_string("/proc/meminfo")
        .map_err(|error| format!("/proc/meminfo: {error}"))?;
    let line = text
        .lines()
        .find(|line| line.starts_with("MemAvailable:"))
        .ok_or_else(|| "/proc/meminfo: no MemAvailable".to_string())?;
    let kb: u64 = line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| format!("/proc/meminfo: cannot read {line:?}"))?;
    Ok(kb / 1024)
}

fn parse_load_permille(text: &str, cores: u64) -> Result<u64, String> {
    let fifteen = text
        .split_whitespace()
        .nth(2)
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && (0.0..=1_000_000_000.0).contains(value))
        .ok_or_else(|| format!("/proc/loadavg: cannot read {text:?}"))?;
    let load_milli: u64 = format!("{:.0}", (fifteen * 1000.0).round())
        .parse()
        .map_err(|_| format!("/proc/loadavg: cannot read {text:?}"))?;
    Ok(load_milli / cores.max(1))
}

/// The host's 15-minute load as a share of one of its cores, in per-mille:
/// 1000 is every core busy. `/proc/loadavg`'s third number, over the cores
/// the host has, so the same thresholds read alike on a laptop and on a
/// 32-core server. The 15-minute load, not the 1-minute one: a build fills
/// the cores for minutes and is no alert, where the 2026-12-10 host sat at
/// 96% for 23 hours behind eight orphaned test engines.
fn load_permille() -> Result<u64, String> {
    let text = std::fs::read_to_string("/proc/loadavg")
        .map_err(|error| format!("/proc/loadavg: {error}"))?;
    let cores = u64::try_from(
        std::thread::available_parallelism()
            .map_err(|error| format!("the host's cores: {error}"))?
            .get(),
    )
    .unwrap_or(1);
    parse_load_permille(&text, cores)
}

impl Monitor {
    /// `load_high`: the host's 15-minute load over
    /// `SPAWN_ALERT_LOAD_HIGH_PERMILLE` of its cores (0: not read); clears
    /// under `SPAWN_ALERT_LOAD_OK_PERMILLE`.
    pub(super) fn read_load(&mut self, now: i64, out: &mut Vec<Event>, lines: &mut Vec<String>) {
        if self.settings.load_high_permille == 0 {
            return;
        }
        match load_permille() {
            Ok(measured) => self.load_reading(measured, now, out),
            Err(error) => lines.push(format!("alerts: {error}")),
        }
    }

    /// What one reading of the load does, as [`Self::read_memory`] does for
    /// the memory: the crossing in over the high share, the crossing out
    /// under the ok share, nothing between them.
    pub(super) fn load_reading(&mut self, measured: u64, now: i64, out: &mut Vec<Event>) {
        let open = self.open_keys("load_high", "host");
        let (high, ok) = (
            self.settings.load_high_permille,
            self.settings.load_ok_permille,
        );
        match crossing(!open.is_empty(), measured, high, ok, false) {
            Crossing::Fire => out.push(Event::Fire {
                key: format!("load_high:{now}"),
                kind: "load_high",
                subject: "host".to_string(),
                evidence: json!({
                    "measured_permille": measured, "threshold_permille": high, "reading_ms": now,
                }),
                text: format!(
                    "the 15-minute load is at {measured} per-mille of the host's cores, over {high}"
                ),
                notice: false,
            }),
            Crossing::Clear => {
                for key in open {
                    out.push(Event::Clear {
                        key,
                        evidence: json!({
                            "measured_permille": measured, "threshold_permille": ok, "reading_ms": now,
                        }),
                    });
                }
            }
            Crossing::Nothing => {}
        }
    }
}

/// The used MiB of the filesystem that holds `path`, as `df -Pk` reports it.
fn used_mb(path: &Path) -> Result<u64, String> {
    let output = std::process::Command::new("df")
        .arg("-Pk")
        .arg("--")
        .arg(path)
        .output()
        .map_err(|error| format!("df {}: {error}", path.display()))?;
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
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| format!("df {}: cannot read {line:?}", path.display()))?;
    Ok(kb / 1024)
}

/// The three largest processes by RSS: `pid`, `rss_mb`, and the command name
/// only (never its arguments).
fn top_processes() -> Value {
    let mut processes: Vec<(u64, u64, String)> = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Value::Array(Vec::new());
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.parse::<u64>().ok()) else {
            continue;
        };
        let Ok(status) = std::fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        let mut rss_kb = 0;
        let mut command = String::new();
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                rss_kb = rest
                    .split_whitespace()
                    .next()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0);
            } else if let Some(rest) = line.strip_prefix("Name:") {
                command = rest.trim().to_string();
            }
        }
        processes.push((rss_kb, pid, command));
    }
    processes.sort_unstable_by(|left, right| right.cmp(left));
    Value::Array(
        processes
            .into_iter()
            .take(3)
            .map(|(rss_kb, pid, name)| json!({"pid": pid, "rss_mb": rss_kb / 1024, "name": name}))
            .collect(),
    )
}

impl Monitor {
    pub(super) fn read_memory(&mut self, now: i64, out: &mut Vec<Event>, lines: &mut Vec<String>) {
        if self.settings.memory_low_mb == 0 {
            return;
        }
        let measured = match available_mb() {
            Ok(measured) => measured,
            Err(error) => {
                lines.push(format!("alerts: {error}"));
                return;
            }
        };
        let open = self.open_keys("memory_low", "host");
        let (low, ok) = (self.settings.memory_low_mb, self.settings.memory_ok_mb);
        match crossing(!open.is_empty(), measured, low, ok, true) {
            Crossing::Fire => out.push(Event::Fire {
                key: format!("memory_low:{now}"),
                kind: "memory_low",
                subject: "host".to_string(),
                evidence: json!({
                    "measured_mb": measured, "threshold_mb": low, "top": top_processes(),
                    "reading_ms": now,
                }),
                text: format!("MemAvailable is {measured} MiB, under {low}"),
                notice: false,
            }),
            Crossing::Clear => {
                for key in open {
                    out.push(Event::Clear {
                        key,
                        evidence: json!({
                            "measured_mb": measured, "threshold_mb": ok, "reading_ms": now,
                        }),
                    });
                }
            }
            Crossing::Nothing => {}
        }
    }

    /// The tmpfs at `SPAWN_ALERT_TMPFS_PATH` (`tmpfs_high`): read only when
    /// the path's filesystem is a tmpfs (objective 215); a statfs that fails
    /// is a line in the loop's log.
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

    /// One reading of the filesystem of type `kind` at `path`, its used MiB
    /// from `measure` (df) when it is a tmpfs. A filesystem that is not a
    /// tmpfs (a `/tmp` on the root disk, whose "used" is the whole disk's)
    /// has no reading of a tmpfs: nothing fires, and an open `tmpfs_high`
    /// clears, naming the type. Free disk is `disk_low`'s (objective 204).
    pub(super) fn tmpfs_reading(
        &mut self,
        now: i64,
        path: &Path,
        kind: u64,
        measure: impl FnOnce() -> Result<u64, String>,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        if kind != TMPFS_MAGIC {
            for key in self.open_keys("tmpfs_high", "host") {
                out.push(Event::Clear {
                    key,
                    evidence: json!({
                        "path": path.display().to_string(), "not_tmpfs": true,
                        "fs_type": format!("{kind:#x}"), "reading_ms": now,
                    }),
                });
            }
            return;
        }
        let path = path.to_path_buf();
        let measured = match measure() {
            Ok(measured) => measured,
            Err(error) => {
                lines.push(format!("alerts: {error}"));
                return;
            }
        };
        let open = self.open_keys("tmpfs_high", "host");
        let (high, ok) = (self.settings.tmpfs_high_mb, self.settings.tmpfs_ok_mb);
        match crossing(!open.is_empty(), measured, high, ok, false) {
            Crossing::Fire => out.push(Event::Fire {
                key: format!("tmpfs_high:{now}"),
                kind: "tmpfs_high",
                subject: "host".to_string(),
                evidence: json!({
                    "path": path.display().to_string(),
                    "measured_mb": measured, "threshold_mb": high, "reading_ms": now,
                }),
                text: format!("{} holds {measured} MiB, over {high}", path.display()),
                notice: false,
            }),
            Crossing::Clear => {
                for key in open {
                    out.push(Event::Clear {
                        key,
                        evidence: json!({
                            "path": path.display().to_string(),
                            "measured_mb": measured, "threshold_mb": ok, "reading_ms": now,
                        }),
                    });
                }
            }
            Crossing::Nothing => {}
        }
    }

    /// The free space under the workspace root (`disk_low`): read with
    /// `df` when the threshold is set and there is a root; a `df` that
    /// fails is a line in the loop's log.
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

    /// One reading of `free` bytes under `path`: fires under the threshold,
    /// one open at a time; clears at or above the margin; between the two,
    /// nothing either way.
    pub(super) fn disk_reading(&mut self, now: i64, path: &Path, free: u64, out: &mut Vec<Event>) {
        const GIB: u64 = 1 << 30;
        let (low, ok) = (self.settings.disk_low_gb, self.settings.disk_ok_gb);
        let (low_bytes, ok_bytes) = (low.saturating_mul(GIB), ok.saturating_mul(GIB));
        let open = self.open_keys("disk_low", "host");
        let shown = path.display().to_string();
        match crossing(!open.is_empty(), free, low_bytes, ok_bytes, true) {
            Crossing::Fire => {
                // Tenths of a GiB, rounded down, as whole numbers.
                let tenths = free / (GIB / 10);
                out.push(Event::Fire {
                    key: format!("disk_low:{now}"),
                    kind: "disk_low",
                    subject: "host".to_string(),
                    evidence: json!({
                        "path": shown, "free_bytes": free, "threshold_bytes": low_bytes,
                        "reading_ms": now,
                    }),
                    text: format!(
                        "{shown} has {}.{} GiB free, under {low} GiB",
                        tenths / 10,
                        tenths % 10
                    ),
                    notice: false,
                });
            }
            Crossing::Clear => {
                for key in open {
                    out.push(Event::Clear {
                        key,
                        evidence: json!({
                            "path": shown, "free_bytes": free, "threshold_bytes": ok_bytes,
                            "reading_ms": now,
                        }),
                    });
                }
            }
            Crossing::Nothing => {}
        }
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
