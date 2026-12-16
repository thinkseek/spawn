//! Host health alerts (load, memory, tmpfs, disk, and consecutive `host_fault` streaks).

use super::state::{Event, Monitor};
use super::util::{idle_words, time_text};
use serde_json::{Value, json};
use spawn_postgres::PostgresStore;
use std::collections::BTreeSet;
use std::path::Path;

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

impl Monitor {
    pub(super) fn read_host_fault_streaks(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        match store.alert_host_fault_streaks() {
            Ok(reading) => self.host_fault_streaks(now, &reading, out),
            Err(error) => lines.push(format!("alerts: the host-fault streaks: {error}")),
        }
    }

    pub(super) fn host_fault_streaks(&mut self, now: i64, reading: &Value, out: &mut Vec<Event>) {
        const KIND: &str = "host_fault_streak";
        let threshold = self.settings.host_fault_streak.max(1);
        let mut qualified = BTreeSet::new();
        for streak in reading["streaks"].as_array().into_iter().flatten() {
            let Some(mission) = streak["mission"].as_i64() else {
                continue;
            };
            if streak["count"].as_i64().unwrap_or_default() < i64::from(threshold) {
                continue;
            }
            let first_event = streak["first_event"].as_i64().unwrap_or_default();
            let key = format!("{KIND}:{mission}:{first_event}");
            qualified.insert(key.clone());
            self.push_fire_or_update(
                Event::fire(
                    key,
                    KIND,
                    format!("mission #{mission}"),
                    streak_evidence(now, threshold, streak),
                    streak_text(now, streak),
                ),
                |a, b| streak_signature(a) == streak_signature(b),
                out,
            );
        }
        for (key, row) in &self.known {
            if row.open() && row.kind == KIND && !qualified.contains(key) {
                out.push(Event::clear(
                    key.clone(),
                    json!({"streak": false, "reading_ms": now}),
                ));
            }
        }
    }

    pub(super) fn read_gate_toolchain(
        &mut self,
        store: &PostgresStore,
        now: i64,
        out: &mut Vec<Event>,
        lines: &mut Vec<String>,
    ) {
        let target = match store.get_node_gate_toolchain() {
            Ok(t) => t,
            Err(error) => {
                lines.push(format!("alerts: gate toolchain: {error}"));
                return;
            }
        };
        let has_open = self
            .known
            .values()
            .any(|row| row.open() && row.kind == GATE_TOOLCHAIN_ALERT_KIND);
        if target.is_none() && !has_open {
            return;
        }
        match store.nodes_v1() {
            Ok(nodes) => self.gate_toolchain_health(now, target.as_ref(), &nodes, out),
            Err(error) => lines.push(format!("alerts: gate toolchain nodes: {error}")),
        }
    }

    pub(super) fn gate_toolchain_health(
        &mut self,
        now: i64,
        target: Option<&spawn_postgres::NodeGateToolchain>,
        nodes: &[spawn_postgres::NodeV1],
        out: &mut Vec<Event>,
    ) {
        const ATTEMPT_THRESHOLD: u64 = 3;
        let mut unhealthy = BTreeSet::new();
        if let Some(tc) = target {
            for node in nodes {
                if node.status != spawn_postgres::NodeStatus::Active || !node.is_gate_capable() {
                    continue;
                }
                let Some(bt) = node.gate_toolchain.as_ref() else {
                    continue;
                };
                if bt.state != spawn_postgres::NodeGateToolchainState::Failed
                    || bt.attempts < ATTEMPT_THRESHOLD
                {
                    continue;
                }
                let key = format!("{GATE_TOOLCHAIN_ALERT_KIND}:{}", node.name);
                unhealthy.insert(key.clone());
                let reason = bt.reason.map_or("unknown", |r| r.as_wire());
                let evidence = json!({
                    "node": node.name,
                    "target_version": tc.version,
                    "target_seq": tc.seq,
                    "reported_version": bt.version,
                    "state": bt.state.as_wire(),
                    "reason": reason,
                    "attempts": bt.attempts,
                    "unready_reasons": node.unready_reasons,
                    "reading_ms": now,
                });
                let text = format!(
                    "gate node {} failed to sync gate toolchain {} (seq {}) after {} attempts (reason: {}); check `spawn node toolchain status`",
                    node.name, tc.version, tc.seq, bt.attempts, reason
                );
                self.push_fire_or_update(
                    Event::fire(
                        key,
                        GATE_TOOLCHAIN_ALERT_KIND,
                        format!("node {}", node.name),
                        evidence,
                        text,
                    ),
                    |a, b| {
                        (
                            a["target_seq"].as_i64(),
                            a["reason"].as_str(),
                            a["attempts"].as_u64(),
                        ) == (
                            b["target_seq"].as_i64(),
                            b["reason"].as_str(),
                            b["attempts"].as_u64(),
                        )
                    },
                    out,
                );
            }
        }
        for (key, row) in &self.known {
            if !row.open() || row.kind != GATE_TOOLCHAIN_ALERT_KIND || unhealthy.contains(key) {
                continue;
            }
            if target.is_none() {
                out.push(Event::clear(
                    key.clone(),
                    json!({"armed": false, "reading_ms": now}),
                ));
                continue;
            }
            let Some(name) = key.strip_prefix(&format!("{GATE_TOOLCHAIN_ALERT_KIND}:")) else {
                continue;
            };
            let node = nodes.iter().find(|n| n.name == name);
            match node {
                None => out.push(Event::clear(
                    key.clone(),
                    json!({"node_active": false, "reading_ms": now}),
                )),
                Some(n) if n.status != spawn_postgres::NodeStatus::Active => {
                    out.push(Event::clear(
                        key.clone(),
                        json!({"node_active": false, "reading_ms": now}),
                    ))
                }
                Some(n)
                    if n.gate_toolchain.as_ref().is_some_and(|bt| {
                        bt.state == spawn_postgres::NodeGateToolchainState::Ready
                    }) =>
                {
                    let bt = n.gate_toolchain.as_ref();
                    out.push(Event::clear(
                        key.clone(),
                        json!({
                            "state": "ready",
                            "version": bt.and_then(|b| b.version.as_deref()),
                            "probe_sha256": bt.and_then(|b| b.probe_sha256.as_deref()),
                            "reading_ms": now,
                        }),
                    ));
                }
                Some(_) => {}
            }
        }
    }
}

pub(super) const GATE_TOOLCHAIN_ALERT_KIND: &str = "gate_toolchain_unhealthy";

fn streak_signature(ev: &Value) -> Value {
    json!({
        "mission": ev["mission"], "count": ev["count"], "first_event": ev["first_event"],
        "last_event": ev["last_event"], "main_reds": ev["main_reds"],
        "other_host_faults": ev["other_host_faults"], "task_ids": ev["task_ids"],
    })
}

fn streak_evidence(now: i64, threshold: u32, s: &Value) -> Value {
    let first_ms = s["first_ms"].as_i64().unwrap_or(now);
    json!({
        "mission": s["mission"], "count": s["count"], "threshold": threshold,
        "first_event": s["first_event"], "last_event": s["last_event"],
        "first_ms": first_ms, "last_ms": s["last_ms"],
        "streak_ms": now.saturating_sub(first_ms), "first_text_utc": time_text(first_ms),
        "main_reds": s["main_reds"], "other_host_faults": s["other_host_faults"],
        "task_ids": s["task_ids"], "reading_ms": now,
    })
}

fn streak_text(now: i64, s: &Value) -> String {
    let mission = s["mission"].as_i64().unwrap_or_default();
    let count = s["count"].as_i64().unwrap_or_default();
    let main_reds = s["main_reds"].as_i64().unwrap_or_default();
    let other = s["other_host_faults"].as_i64().unwrap_or_default();
    let first_ms = s["first_ms"].as_i64().unwrap_or_default();
    let task_count = s["task_ids"].as_array().map_or(0, Vec::len);
    let breakdown = if main_reds > 0 && other > 0 {
        format!("{main_reds} on a red source main and {other} other host faults")
    } else if main_reds > 0 {
        format!("all {count} on a red source main")
    } else {
        format!("{count} host-fault verdicts")
    };
    let tasks = if task_count > 0 {
        format!(
            " across {task_count} task{}",
            if task_count == 1 { "" } else { "s" }
        )
    } else {
        String::new()
    };
    let pointer = if main_reds > 0 {
        "; the source_main_red alert names the red scenario and its failing tests"
    } else {
        "; no source main is red on a gate scenario — inspect the gate logs and the \
         host-fault verdict records for the underlying host or database fault"
    };
    format!(
        "mission #{mission} has {count} consecutive host-fault gate verdicts ({breakdown}{tasks}) \
         since {} UTC ({}): the factory is running but no candidate can be judged{pointer}",
        time_text(first_ms),
        idle_words(now.saturating_sub(first_ms)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn the_text_splits_the_main_red_run_from_other_faults() {
        let streak = json!({
            "mission": 3, "count": 19, "first_event": 9001, "last_event": 9190,
            "first_ms": 1_733_000_000_000_i64, "last_ms": 1_733_250_200_000_i64,
            "main_reds": 19, "other_host_faults": 0,
            "task_ids": ["t1", "t2"],
        });
        let text = streak_text(1_733_250_200_000, &streak);
        assert!(
            text.contains("mission #3 has 19 consecutive host-fault gate verdicts"),
            "{text}"
        );
        assert!(text.contains("all 19 on a red source main"), "{text}");
        assert!(text.contains("across 2 tasks"), "{text}");
        assert!(text.contains("source_main_red"), "{text}");

        let mixed = json!({
            "mission": 4, "count": 5, "first_ms": 0, "last_ms": 0,
            "main_reds": 3, "other_host_faults": 2, "task_ids": [],
        });
        let mixed_text = streak_text(60_000, &mixed);
        assert!(
            mixed_text.contains("3 on a red source main and 2 other host faults"),
            "{mixed_text}"
        );
        assert!(!mixed_text.contains("across"), "{mixed_text}");
        assert!(mixed_text.contains("source_main_red"), "{mixed_text}");
    }

    #[test]
    fn the_text_without_main_reds_points_at_gate_logs_not_a_red_main_alert() {
        let zero = json!({
            "mission": 5, "count": 5, "first_event": 9500, "last_event": 9504,
            "first_ms": 1_733_000_000_000_i64, "last_ms": 1_733_018_000_000_i64,
            "main_reds": 0, "other_host_faults": 5,
            "task_ids": ["task-1"],
        });
        let text = streak_text(1_733_018_000_000, &zero);
        assert!(
            text.contains("mission #5 has 5 consecutive host-fault gate verdicts"),
            "{text}"
        );
        assert!(
            text.contains("(5 host-fault verdicts across 1 task)"),
            "{text}"
        );
        assert!(text.contains("gate logs"), "{text}");
        assert!(text.contains("host-fault verdict records"), "{text}");
        assert!(
            !text.contains("source_main_red"),
            "no red-main alert exists for a zero-main-red run: {text}"
        );
        assert!(
            !text.contains("red scenario and its failing tests"),
            "{text}"
        );
    }
}
