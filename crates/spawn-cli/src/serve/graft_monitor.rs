//! Long-term Graft monitoring, watchdog ingest, live primary probe & Guardian status
//! for `GET|HEAD|POST /api/graft/monitor`.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use spawn_core::redact::redact;
use spawn_postgres::PostgresStore;
use tiny_http::Request;

use super::auth_token::constant_time_eq;
use super::{BAD_REQUEST, answers, header, json_response, now_ms, open_optional_store, read_body};
use crate::config::{env_value, read_token_file};
use crate::integrate::remote::{GRAFT_CONFIG_ENV, load_graft_config, loopback_get_json};

const INGEST_TOKEN_FILE_ENV: &str = "SPAWN_GRAFT_MONITOR_TOKEN_FILE";
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

static WRITE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

pub(super) fn parse_window(query: &str) -> Result<(&'static str, i64), String> {
    let name = query
        .split('&')
        .filter_map(|p| p.split_once('='))
        .rfind(|(k, v)| *k == "window" && !v.is_empty())
        .map_or("24h", |(_, v)| v);
    match name {
        "1h" => Ok(("1h", 3_600_000)),
        "24h" => Ok(("24h", 86_400_000)),
        "7d" => Ok(("7d", 604_800_000)),
        _ => Err(format!("{BAD_REQUEST}invalid window {name:?}")),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct WatchdogSample {
    pub(super) host: String,
    pub(super) ts: String,
    pub(super) at_ms: i64,
    pub(super) commit: String,
    pub(super) active: bool,
    pub(super) health_ok: bool,
    pub(super) rss_mib: f64,
    pub(super) metrics_ms: f64,
    pub(super) unhealthy_peers: Vec<String>,
    pub(super) l1_actions: Vec<String>,
    pub(super) alerts: Vec<String>,
    #[serde(flatten)]
    pub(super) extra: Map<String, Value>,
}

fn env_nonempty(k: &str) -> Option<String> {
    env_value(k).filter(|v| !v.trim().is_empty())
}
fn r2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}
fn clean_str(s: &str, cap: usize) -> String {
    let t = redact(s).replace(['\r', '\n'], " ");
    t.chars().take(cap).collect()
}

fn monitor_dir() -> PathBuf {
    if let Some(d) = env_nonempty("SPAWN_GRAFT_MONITOR_DIR") {
        return PathBuf::from(d);
    }
    let base = env_nonempty("SPAWN_STATE_DIR")
        .or_else(|| env_nonempty("XDG_STATE_HOME").map(|p| format!("{p}/spawn")))
        .or_else(|| env_nonempty("HOME").map(|h| format!("{h}/.local/state/spawn")))
        .unwrap_or_else(|| "/tmp/spawn-state".into());
    PathBuf::from(base).join("graft-monitor")
}

/// Matches Bearer token against `SPAWN_GRAFT_MONITOR_TOKEN_FILE` (`O_NOFOLLOW`, `0400`/`0600`)
/// or `SPAWN_GRAFT_MONITOR_TOKEN` (write-only telemetry ingest scope).
pub(super) fn has_valid_ingest_token(request: &Request) -> bool {
    let exp = env_nonempty(INGEST_TOKEN_FILE_ENV).map_or_else(
        || {
            env_nonempty("SPAWN_GRAFT_MONITOR_TOKEN")
                .map(|v| zeroize::Zeroizing::new(v.trim().to_string()))
        },
        |r| {
            let p = Path::new(r.trim());
            p.is_absolute()
                .then(|| read_token_file(INGEST_TOKEN_FILE_ENV, p).ok())
                .flatten()
        },
    );
    let given = header(request, "Authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    matches!((exp, given), (Some(e), Some(g)) if constant_time_eq(g.as_bytes(), e.as_bytes()))
}

pub(super) fn trim_history_lines(lines: &mut Vec<String>, max_rows: usize, max_bytes: usize) {
    if lines.len() > max_rows {
        lines.drain(0..lines.len() - max_rows);
    }
    let mut total: usize = lines.iter().map(|l| l.len() + 1).sum();
    while total > max_bytes && lines.len() > 1 {
        total = total.saturating_sub(lines.remove(0).len() + 1);
    }
}

pub(super) fn map_live_repo(r: &Value) -> Value {
    let p = &r["peer"];
    let err = p["last_error"].as_str().map(redact).unwrap_or_default();
    json!({
        "repo": r["repo"], "mode": r["mode"], "open_changes": r["open_changes"],
        "peer_state": p["state"]["kind"], "relation": p["relation"]["kind"],
        "failures": p["consecutive_failures"], "last_synced_oid": p["last_synced_oid"],
        "staged_oid": p["staged_oid"], "staged_at": p["staged_at"],
        "last_error": err,
    })
}

pub(super) fn map_guardian_entry(
    node: &str,
    status: &str,
    last_beat_ms: Option<i64>,
    enabled: bool,
    g: Option<&Value>,
) -> Value {
    let s = |k| g.and_then(|x| x[k].as_str()).unwrap_or("");
    let rs = |k| {
        g.and_then(|x| x[k].as_str())
            .map(redact)
            .unwrap_or_default()
    };
    json!({
        "node": node, "node_status": status, "last_beat_ms": last_beat_ms, "enabled": enabled,
        "state": g.and_then(|x| x["state"].as_str()).unwrap_or("unknown"),
        "engine": s("engine"), "model": s("model"), "terminal": s("terminal_local"),
        "restarts": g.and_then(|x| x["restarts"].as_u64()).unwrap_or(0),
        "activity": rs("activity"), "error": rs("error"),
    })
}

pub(super) fn ingest_sample_into(
    dir: &Path,
    mut s: WatchdogSample,
    at_ms: i64,
) -> Result<usize, String> {
    s.host = s.host.trim().to_ascii_lowercase();
    let ok_b = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_');
    if s.host.is_empty() || s.host.len() > 32 || !s.host.bytes().all(ok_b) {
        return Err(format!("{BAD_REQUEST}invalid host {:?}", s.host));
    }
    if s.at_ms <= 0 {
        s.at_ms = at_ms;
    }
    s.commit = clean_str(s.commit.trim(), 40);
    s.ts = clean_str(s.ts.trim(), 40);
    let clean_v = |v: Vec<String>, n| v.into_iter().take(n).map(|x| clean_str(&x, 120)).collect();
    s.unhealthy_peers = clean_v(s.unhealthy_peers, 32);
    s.l1_actions = clean_v(s.l1_actions, 16);
    s.alerts = clean_v(s.alerts, 16);
    let mut kept = 0_usize;
    s.extra.retain(|_, v| {
        if matches!(v, Value::Array(_) | Value::Object(_)) || kept >= 40 {
            return false;
        }
        if let Value::String(t) = v {
            *t = clean_str(t, 160);
        }
        kept += 1;
        true
    });

    let _guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    fs::create_dir_all(dir).map_err(|e| format!("create dir: {e}"))?;
    let path = dir.join(format!("{}.jsonl", s.host));
    let mut lines: Vec<String> = fs::read_to_string(&path)
        .map(|raw| raw.lines().map(str::to_string).collect())
        .unwrap_or_default();
    lines.push(serde_json::to_string(&s).map_err(|e| format!("encode: {e}"))?);
    let cap = usize::try_from(MAX_FILE_BYTES).unwrap_or(usize::MAX);
    trim_history_lines(&mut lines, 2016, cap);
    let tmp = dir.join(format!(".{}.{}.{at_ms}.tmp", s.host, std::process::id()));
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true).mode(0o600);
    let mut f = opts.open(&tmp).map_err(|e| format!("open tmp: {e}"))?;
    f.write_all(format!("{}\n", lines.join("\n")).as_bytes())
        .map_err(|e| format!("write: {e}"))?;
    drop(f);
    fs::rename(&tmp, &path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("rename: {e}")
    })?;
    Ok(lines.len())
}

pub(super) fn respond_ingest(mut req: Request) -> Result<(), String> {
    let (code, val) = match (|| -> Result<Value, (u16, String)> {
        let body = read_body(&mut req)?;
        let sample: WatchdogSample = serde_json::from_slice(&body)
            .map_err(|e| (400, format!("{BAD_REQUEST}invalid sample: {e}")))?;
        let host = sample.host.trim().to_ascii_lowercase();
        let dir = monitor_dir();
        let ts_ms = now_ms();
        let stored = ingest_sample_into(&dir, sample, ts_ms)
            .map_err(|e| (if e.starts_with(BAD_REQUEST) { 400 } else { 500 }, e))?;
        if let Ok(Some(store)) = open_optional_store() {
            sync_monitor_alerts_in(&store, &dir, ts_ms, &expected_monitor_hosts());
        }
        Ok(json!({"ok": true, "host": host, "stored": stored}))
    })() {
        Ok(v) => (200, v),
        Err((c, msg)) => (c, json!({"error": msg})),
    };
    req.respond(json_response(code, &val))
        .map_err(|e| e.to_string())
}

const WATCHDOG_STALE_MS: i64 = 900_000;
const GUARDIAN_RETIRED_MS: i64 = 86_400_000;
const MONITOR_ALERT_KINDS: &[&str] = &["graft_watchdog_stale", "graft_host_alert"];

fn expected_monitor_hosts() -> Vec<String> {
    env_nonempty("SPAWN_GRAFT_MONITOR_HOSTS")
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Evaluate disk-persisted `graft-monitor/*.jsonl` samples into desired open
/// PG alert keys `(key, kind, subject, text)`.
pub(super) fn desired_monitor_alerts(
    dir: &Path,
    at_ms: i64,
    expected_hosts: &[String],
) -> Vec<(String, &'static str, String, String)> {
    let mut out = Vec::new();
    let mut seen_hosts = std::collections::BTreeSet::new();
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|s| s == "jsonl"))
        .collect();
    paths.sort();
    paths.truncate(16);
    for path in paths {
        let Some(latest) = fs::read_to_string(&path).ok().and_then(|raw| {
            raw.lines()
                .rev()
                .find_map(|l| serde_json::from_str::<WatchdogSample>(l).ok())
        }) else {
            continue;
        };
        let host = latest.host.trim().to_ascii_lowercase();
        if host.is_empty() {
            continue;
        }
        seen_hosts.insert(host.clone());
        let age_ms = at_ms.saturating_sub(latest.at_ms);
        if age_ms > WATCHDOG_STALE_MS {
            out.push((
                format!("graft_watchdog_stale:{host}"),
                "graft_watchdog_stale",
                host.clone(),
                format!(
                    "graft watchdog on {host} stale for {}m (last sample {})",
                    age_ms / 60_000,
                    latest.ts
                ),
            ));
        }
        if !latest.alerts.is_empty() || !latest.health_ok || !latest.active {
            let codes = if latest.alerts.is_empty() {
                "graftd_unhealthy".to_string()
            } else {
                latest.alerts.join(",")
            };
            out.push((
                format!("graft_host_alert:{host}"),
                "graft_host_alert",
                host,
                format!("graft host alert: {codes}"),
            ));
        }
    }
    for host in expected_hosts {
        if !seen_hosts.contains(host) {
            out.push((
                format!("graft_watchdog_stale:{host}"),
                "graft_watchdog_stale",
                host.clone(),
                format!("graft watchdog on expected host {host} has never reported"),
            ));
        }
    }
    out
}

pub(super) fn sync_monitor_alerts_in(
    store: &PostgresStore,
    dir: &Path,
    at_ms: i64,
    expected_hosts: &[String],
) {
    let desired = desired_monitor_alerts(dir, at_ms, expected_hosts);
    let open = store
        .open_alert_rows_of(MONITOR_ALERT_KINDS)
        .unwrap_or_default();
    let open_map: std::collections::BTreeMap<String, String> = open
        .iter()
        .filter_map(|r| {
            Some((
                r["key"].as_str()?.to_string(),
                r["kind"].as_str()?.to_string(),
            ))
        })
        .collect();
    let mut want_keys = std::collections::BTreeSet::new();
    for (key, kind, subject, text) in desired {
        want_keys.insert(key.clone());
        if !open_map.contains_key(&key) {
            let rec = json!({
                "type": "alert.fired", "key": key, "kind": kind, "subject": subject,
                "evidence": {"source": "graft_monitor"}, "text": redact(&text), "notice": false,
            });
            let _ = store.alert_record(&rec);
        }
    }
    for (key, kind) in open_map {
        if !want_keys.contains(&key) {
            let rec = json!({
                "type": "alert.cleared", "key": key, "kind": kind,
                "evidence": {"source": "graft_monitor"},
            });
            let _ = store.alert_record(&rec);
        }
    }
}

/// Periodic dead-man's switch called by `alerts::Monitor::check` on the control plane.
pub(crate) fn sync_monitor_alerts(store: &PostgresStore, at_ms: i64) {
    let dir = monitor_dir();
    let expected = expected_monitor_hosts();
    if dir.is_dir() || !expected.is_empty() {
        sync_monitor_alerts_in(store, &dir, at_ms, &expected);
    }
}

fn build_host_card(path: &Path, cutoff: i64, at_ms: i64) -> Option<Value> {
    if fs::metadata(path).map_or(true, |m| m.len() > MAX_FILE_BYTES) {
        return None;
    }
    let all: Vec<WatchdogSample> = fs::read_to_string(path)
        .ok()?
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let latest = all.last()?.clone();
    let in_win: Vec<WatchdogSample> = all.into_iter().filter(|s| s.at_ms >= cutoff).collect();
    let slice = if in_win.is_empty() {
        std::slice::from_ref(&latest)
    } else {
        &in_win
    };
    let step = slice.len().div_ceil(240).max(1);
    let (mut rmin, mut rmax, mut rsum, mut lmax, mut lsum) =
        (f64::INFINITY, 0.0_f64, 0.0, 0.0_f64, 0.0);
    let (mut alerts, mut heals, mut series, mut events) =
        (0_usize, 0_usize, Vec::new(), Vec::new());
    for (i, s) in slice.iter().enumerate() {
        let (ha, hh) = (!s.alerts.is_empty(), !s.l1_actions.is_empty());
        (rmin, rmax, rsum) = (rmin.min(s.rss_mib), rmax.max(s.rss_mib), rsum + s.rss_mib);
        (lmax, lsum) = (lmax.max(s.metrics_ms), lsum + s.metrics_ms);
        (alerts, heals) = (alerts + usize::from(ha), heals + usize::from(hh));
        if i == 0 || i + 1 == slice.len() || i % step == 0 || ha || hh {
            let cp = s
                .extra
                .get("cp_state_mib")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            series.push(json!({"at_ms": s.at_ms, "ts": s.ts, "rss_mib": s.rss_mib, "metrics_ms": s.metrics_ms, "cp_state_mib": cp, "alerts": s.alerts, "l1_actions": s.l1_actions}));
        }
        if ha || hh {
            events.push(json!({"at_ms": s.at_ms, "ts": s.ts, "alerts": s.alerts, "l1_actions": s.l1_actions, "rss_mib": s.rss_mib}));
        }
    }
    events.reverse();
    events.truncate(10);
    let n = f64::from(u32::try_from(slice.len()).unwrap_or(u32::MAX)).max(1.0);
    let age_ms = at_ms.saturating_sub(latest.at_ms);
    Some(json!({
        "host": latest.host, "stale": age_ms > 900_000, "age_ms": age_ms, "latest": latest,
        "stats": {
            "samples": slice.len(), "rss_min_mib": r2(rmin), "rss_avg_mib": r2(rsum / n),
            "rss_max_mib": r2(rmax), "metrics_avg_ms": r2(lsum / n), "metrics_max_ms": r2(lmax),
            "alert_ticks": alerts, "l1_heal_ticks": heals,
        },
        "series": series, "recent_events": events,
    }))
}

fn probe_live_primary() -> Value {
    let Some(cfg_path) = env_nonempty(GRAFT_CONFIG_ENV) else {
        return json!({"configured": false});
    };
    let cfg = match load_graft_config(&cfg_path) {
        Ok(c) => c,
        Err(e) => return json!({"configured": true, "healthy": false, "error": redact(&e)}),
    };
    let get = |p: &str, tok: Option<&str>| {
        let raw = loopback_get_json(&cfg.url, GRAFT_CONFIG_ENV, p, tok)?;
        serde_json::from_slice::<Value>(&raw).map_err(|e| format!("parse {p}: {e}"))
    };
    match (
        get("/healthz", None),
        get("/api/v1/metrics", cfg.token.as_ref().map(|t| t.as_str())),
    ) {
        (Ok(h), Ok(m)) => {
            let bad = m["unhealthy_peers"].as_array().cloned().unwrap_or_default();
            let repos: Vec<Value> = m["repos"]
                .as_array()
                .map_or_else(Vec::new, |a| a.iter().map(map_live_repo).collect());
            json!({
                "configured": true, "healthy": h["ok"] == true && bad.is_empty(),
                "commit": h["commit"], "version": m["version"], "uptime_secs": m["uptime_secs"],
                "unhealthy_peers": bad, "staged_peers": m["staged_peers"],
                "runtime": m["runtime"], "totals": m["totals"], "repos": repos,
            })
        }
        (Err(e), _) | (_, Err(e)) => {
            json!({"configured": true, "healthy": false, "error": redact(&e)})
        }
    }
}

pub(super) fn build_monitor_payload(
    dir: &Path,
    query: &str,
    at_ms: i64,
    store: Option<&PostgresStore>,
    include_live: bool,
) -> Result<Value, String> {
    let (win, dur_ms) = parse_window(query)?;
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|s| s == "jsonl"))
        .collect();
    paths.sort();
    paths.truncate(16);
    let cutoff = at_ms.saturating_sub(dur_ms);
    let hosts: Vec<Value> = paths
        .iter()
        .filter_map(|p| build_host_card(p, cutoff, at_ms))
        .collect();
    let live = if include_live {
        probe_live_primary()
    } else {
        json!({"configured": false})
    };

    let (mut guardians, mut alerts) = (Vec::new(), Vec::new());
    if let Some(st) = store {
        for n in st.nodes_v1().unwrap_or_default() {
            let g = n.guardian.as_ref();
            let on = g.is_some_and(|x| x["enabled"] == true);
            let recently_seen = n
                .last_beat_ms
                .is_some_and(|b| at_ms.saturating_sub(b) <= GUARDIAN_RETIRED_MS);
            if (on || g.is_some()) && n.status.as_str() == "active" && recently_seen {
                guardians.push(map_guardian_entry(
                    &n.name,
                    n.status.as_str(),
                    n.last_beat_ms,
                    on,
                    g,
                ));
            }
        }
        guardians.sort_by(|a, b| a["node"].as_str().cmp(&b["node"].as_str()));
        if let Ok(Value::Array(mut rows)) = st.alert_rows() {
            rows.retain(|r| r["kind"].as_str().is_some_and(|k| k.starts_with("graft_")));
            rows.sort_by_key(|a| std::cmp::Reverse(a["fired_at_ms"].as_i64().unwrap_or(0)));
            rows.truncate(20);
            for r in rows {
                let text = r["text"].as_str().map(redact).unwrap_or_default();
                alerts.push(json!({"key": r["key"], "kind": r["kind"], "state": r["state"], "subject": r["subject"], "text": text, "fired_at_ms": r["fired_at_ms"], "cleared_at_ms": r["cleared_at_ms"]}));
            }
        }
    }

    let (mut stale, mut healthy, mut bad_p, mut h_alerts, mut heals, mut rss) =
        (0, 0, 0, 0, 0_u64, 0.0);
    for h in &hosts {
        let (st, lat) = (h["stale"] == true, &h["latest"]);
        let al = lat["alerts"].as_array().map_or(0, Vec::len);
        (stale, h_alerts) = (stale + usize::from(st), h_alerts + al);
        healthy += usize::from(!st && lat["active"] == true && lat["health_ok"] == true && al == 0);
        rss += lat["rss_mib"].as_f64().unwrap_or(0.0);
        bad_p += lat["unhealthy_peers"].as_array().map_or(0, Vec::len);
        heals += h["stats"]["l1_heal_ticks"].as_u64().unwrap_or(0);
    }
    let unhealthy = bad_p.max(live["unhealthy_peers"].as_array().map_or(0, Vec::len));
    let open_alerts = alerts.iter().filter(|a| a["state"] == "open").count() + h_alerts;
    let g_live = guardians.iter().filter(|g| g["state"] == "live").count();
    let status = if (live["configured"] == true && live["healthy"] == false)
        || unhealthy > 0
        || open_alerts > 0
    {
        "degraded"
    } else if stale > 0 || (!guardians.is_empty() && g_live < guardians.len()) {
        "attention"
    } else {
        "healthy"
    };
    Ok(json!({
        "generated_at_ms": at_ms, "window": win,
        "summary": {
            "status": status, "hosts_total": hosts.len(), "hosts_healthy": healthy,
            "hosts_stale": stale, "total_rss_mib": r2(rss), "unhealthy_peers": unhealthy,
            "open_alerts": open_alerts, "guardians_live": g_live,
            "guardians_total": guardians.len(), "l1_heals_window": heals, "console_url": "/graft/",
        },
        "thresholds": { "rss_warn_mib": 256, "rss_heal_mib": 512, "cp_state_warn_mib": 64, "metrics_ms_warn": 150, "shadow_ms_warn": 30000 },
        "live_primary": live, "hosts": hosts, "guardians": guardians, "alerts": alerts,
    }))
}

pub(in crate::serve) fn monitor_answer(query: &str) -> answers::Answer {
    let read = open_optional_store()
        .and_then(|pg| build_monitor_payload(&monitor_dir(), query, now_ms(), pg.as_deref(), true));
    answers::answer("/api/graft/monitor", read, BAD_REQUEST)
}

#[cfg(test)]
#[path = "graft_monitor_tests.rs"]
mod tests;
