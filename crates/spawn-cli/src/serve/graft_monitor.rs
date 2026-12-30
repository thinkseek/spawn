//! Long-term Graft monitoring, watchdog ingest, live primary probe & Guardian status
//! for `GET|HEAD|POST /api/graft/monitor`.

use std::collections::HashMap;
use std::fs;
use std::io::Read as _;
#[cfg(test)]
use std::io::Write as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use rustix::fs::OFlags;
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
const MONITOR_CACHE_TTL: Duration = Duration::from_secs(15);
const LIVE_PRIMARY_TTL: Duration = Duration::from_secs(15);
const HOST_CACHE_CAP: usize = 32;
const EPOCH_CACHE_CAP: usize = 64;

type FileSig = (u128, u64, u64);
type HostFileCache = HashMap<PathBuf, (FileSig, Arc<Vec<WatchdogSample>>)>;

static WRITE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
static DIR_INGEST_EPOCHS: LazyLock<Mutex<HashMap<PathBuf, u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static HOST_FILE_CACHE: LazyLock<Mutex<HostFileCache>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static LIVE_PRIMARY_CACHE: LazyLock<Mutex<Option<(Instant, Value)>>> =
    LazyLock::new(|| Mutex::new(None));

fn bump_ingest_epoch(dir: &Path) -> u64 {
    let mut epochs = DIR_INGEST_EPOCHS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if epochs.len() >= EPOCH_CACHE_CAP && !epochs.contains_key(dir) {
        epochs.clear();
    }
    let entry = epochs.entry(dir.to_path_buf()).or_insert(0);
    *entry = entry.saturating_add(1);
    *entry
}

fn ingest_epoch_for(dir: &Path) -> u64 {
    DIR_INGEST_EPOCHS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(dir)
        .copied()
        .unwrap_or(0)
}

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) peer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) local_oid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) peer_oid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) reason: Option<String>,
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
    crate::alerts::graft_monitor_dir()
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
    let err = g
        .and_then(|x| x["last_error"].as_str().or_else(|| x["error"].as_str()))
        .map(redact)
        .unwrap_or_default();
    json!({
        "node": node, "node_status": status, "last_beat_ms": last_beat_ms, "enabled": enabled,
        "state": g.and_then(|x| x["state"].as_str()).unwrap_or("unknown"),
        "engine": s("engine"), "model": s("model"), "terminal": s("terminal_local"),
        "fallback": g.is_some_and(|x| x["fallback"] == true),
        "fallback_reason": s("fallback_reason"),
        "restarts": g.and_then(|x| x["restarts"].as_u64()).unwrap_or(0),
        "activity": rs("activity"), "error": err,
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
    let clean_opt = |v: Option<String>, cap| {
        v.map(|x| clean_str(x.trim(), cap))
            .filter(|x| !x.is_empty())
    };
    s.repo = clean_opt(s.repo, 160);
    s.peer = clean_opt(s.peer, 160);
    s.local_oid = clean_opt(s.local_oid, 64);
    s.peer_oid = clean_opt(s.peer_oid, 64);
    s.reason = clean_opt(s.reason, 400);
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
    let path = dir.join(format!("{}.jsonl", s.host));
    let mut lines: Vec<String> = fs::read_to_string(&path)
        .map(|raw| raw.lines().map(str::to_string).collect())
        .unwrap_or_default();
    lines.push(serde_json::to_string(&s).map_err(|e| format!("encode: {e}"))?);
    let cap = usize::try_from(MAX_FILE_BYTES).unwrap_or(usize::MAX);
    trim_history_lines(&mut lines, 2016, cap);
    let body = format!("{}\n", lines.join("\n"));
    super::hardware::ensure_owned_private_dir(dir)
        .map_err(|e| format!("prepare {}: {e}", dir.display()))?;
    super::hardware::write_atomic_0600(&path, body.as_bytes())
        .map_err(|e| format!("write {}: {e}", path.display()))?;
    bump_ingest_epoch(dir);
    Ok(lines.len())
}

pub(super) fn parse_watchdog_sample(body: &[u8]) -> Result<WatchdogSample, String> {
    let raw: Value =
        serde_json::from_slice(body).map_err(|e| format!("{BAD_REQUEST}invalid sample: {e}"))?;
    let mut sample: WatchdogSample = serde_json::from_value(raw.clone())
        .map_err(|e| format!("{BAD_REQUEST}invalid sample: {e}"))?;
    let extracted = crate::alerts::extract_graft_evidence_fields(&raw);
    if sample.repo.is_none() {
        sample.repo = extracted.repo;
    }
    if sample.peer.is_none() {
        sample.peer = extracted.peer;
    }
    if sample.local_oid.is_none() {
        sample.local_oid = extracted.local_oid;
    }
    if sample.peer_oid.is_none() {
        sample.peer_oid = extracted.peer_oid;
    }
    if sample.reason.is_none() {
        sample.reason = extracted.reason;
    }
    Ok(sample)
}

pub(super) fn respond_ingest(mut req: Request) -> Result<(), String> {
    let (code, val) = match (|| -> Result<Value, (u16, String)> {
        let body = read_body(&mut req)?;
        let sample = parse_watchdog_sample(&body).map_err(|e| (400, e))?;
        let host = sample.host.trim().to_ascii_lowercase();
        let dir = monitor_dir();
        let ts_ms = now_ms();
        let stored = ingest_sample_into(&dir, sample, ts_ms)
            .map_err(|e| (if e.starts_with(BAD_REQUEST) { 400 } else { 500 }, e))?;
        Ok(json!({"ok": true, "host": host, "stored": stored}))
    })() {
        Ok(v) => (200, v),
        Err((c, msg)) => (c, json!({"error": msg})),
    };
    req.respond(json_response(code, &val))
        .map_err(|e| e.to_string())
}

const GUARDIAN_RETIRED_MS: i64 = 86_400_000;

fn load_host_samples(path: &Path) -> Option<Arc<Vec<WatchdogSample>>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let sig: FileSig = (mtime_ns, meta.len(), meta.ino());
    {
        let cache = HOST_FILE_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((cached_sig, samples)) = cache.get(path)
            && *cached_sig == sig
        {
            return Some(Arc::clone(samples));
        }
    }
    let flags = (OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC)
        .bits()
        .cast_signed();
    let mut raw = String::new();
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .ok()?
        .read_to_string(&mut raw)
        .ok()?;
    let parsed: Vec<WatchdogSample> = raw
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let samples = Arc::new(parsed);
    let mut cache = HOST_FILE_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if cache.len() >= HOST_CACHE_CAP && !cache.contains_key(path) {
        cache.clear();
    }
    cache.insert(path.to_path_buf(), (sig, Arc::clone(&samples)));
    Some(samples)
}

fn build_host_card(path: &Path, cutoff: i64, at_ms: i64) -> Option<Value> {
    let all = load_host_samples(path)?;
    let latest = all.last()?.clone();
    let in_win: Vec<WatchdogSample> = all.iter().filter(|s| s.at_ms >= cutoff).cloned().collect();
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
    {
        let cache = LIVE_PRIMARY_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((at, val)) = cache.as_ref()
            && at.elapsed() <= LIVE_PRIMARY_TTL
        {
            return val.clone();
        }
    }
    let cfg = match load_graft_config(&cfg_path) {
        Ok(c) => c,
        Err(e) => return json!({"configured": true, "healthy": false, "error": redact(&e)}),
    };
    let get = |p: &str, tok: Option<&str>| {
        let raw = loopback_get_json(&cfg.url, GRAFT_CONFIG_ENV, p, tok)?;
        serde_json::from_slice::<Value>(&raw).map_err(|e| format!("parse {p}: {e}"))
    };
    let payload = match get("/api/v1/metrics", cfg.token.as_ref().map(|t| t.as_str())) {
        Ok(m) => {
            let (healthy, commit) = if m["commit"].is_null() {
                match get("/healthz", None) {
                    Ok(h) => (h["ok"] == true, h["commit"].clone()),
                    Err(e) => {
                        return json!({"configured": true, "healthy": false, "error": redact(&e)});
                    }
                }
            } else {
                (m["version"].is_string(), m["commit"].clone())
            };
            let bad = m["unhealthy_peers"].as_array().cloned().unwrap_or_default();
            let repos: Vec<Value> = m["repos"]
                .as_array()
                .map_or_else(Vec::new, |a| a.iter().map(map_live_repo).collect());
            json!({
                "configured": true, "healthy": healthy && bad.is_empty(),
                "commit": commit, "version": m["version"], "uptime_secs": m["uptime_secs"],
                "unhealthy_peers": bad, "staged_peers": m["staged_peers"],
                "runtime": m["runtime"], "totals": m["totals"], "repos": repos,
            })
        }
        Err(e) => {
            return json!({"configured": true, "healthy": false, "error": redact(&e)});
        }
    };
    let mut cache = LIVE_PRIMARY_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *cache = Some((Instant::now(), payload.clone()));
    payload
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
            if on && n.status.as_str() == "active" && recently_seen {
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
    let g_ready = guardians
        .iter()
        .filter(|g| matches!(g["state"].as_str(), Some("live" | "standby")))
        .count();
    let status = if (live["configured"] == true && live["healthy"] == false)
        || unhealthy > 0
        || open_alerts > 0
    {
        "degraded"
    } else if stale > 0 || (!guardians.is_empty() && g_ready < guardians.len()) {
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

/// Authenticated monitor route: POST ingest (session write) or cached GET/HEAD answer.
pub(super) fn answer(
    guarded: super::GuardedRequest,
    query: &str,
    access: &super::AuthPrincipal,
    shared: &super::Shared,
) -> Result<Option<super::GuardedRequest>, String> {
    if guarded.request().method() == &tiny_http::Method::Post {
        if let Err((status, message)) =
            super::authorize_mutation_request(guarded.request(), access, shared, "a monitor sample")
        {
            return super::finish(guarded, |req| super::respond_error(req, status, &message));
        }
        return super::finish(guarded, respond_ingest);
    }
    if !super::is_read_method(guarded.request()) {
        return super::finish(guarded, |req| super::respond_not_allowed(req, "GET"));
    }
    let accepted = monitor_cache_age(header(guarded.request(), "Cache-Control"));
    let answer = cached_monitor_answer(query, accepted, super::reader_pool(shared));
    super::finish(guarded, |req| super::respond_answer(req, &answer))
}

pub(in crate::serve) fn cached_monitor_answer(
    query: &str,
    accepted: Duration,
    pool: Option<&Arc<super::ipc::RoleConnPool>>,
) -> Arc<answers::Answer> {
    let ttl_ms = i64::try_from(MONITOR_CACHE_TTL.as_millis()).unwrap_or(15_000);
    cached_monitor_answer_at(
        &monitor_dir(),
        query,
        accepted,
        pool,
        true,
        now_ms() / ttl_ms,
    )
}

pub(in crate::serve) fn monitor_cache_age(cache_control: Option<&str>) -> Duration {
    match cache_control {
        None => Duration::from_nanos(1),
        Some(_) => answers::accepted_age(cache_control),
    }
}

fn expire_on_server_error(ans: answers::Answer) -> answers::Answer {
    if ans.status >= 500 {
        answers::Answer::new_with_deadline(ans.status, ans.body, ans.etag, Some(0))
    } else {
        ans
    }
}

fn cached_monitor_answer_at(
    dir: &Path,
    query: &str,
    accepted: Duration,
    pool: Option<&Arc<super::ipc::RoleConnPool>>,
    include_live: bool,
    time_bucket: i64,
) -> Arc<answers::Answer> {
    let stamp = || {
        let control = super::serve_watermark(pool).map_or(0, |m| m.control_seq);
        let epoch = i64::try_from(ingest_epoch_for(dir)).unwrap_or(i64::MAX);
        Some(answers::AnswerStamp::from_raw([
            control,
            epoch,
            time_bucket,
            0,
            0,
        ]))
    };
    let cache_key = if include_live {
        answers::key("/api/graft/monitor", query)
    } else {
        answers::key(&format!("/api/graft/monitor/{}", dir.display()), query)
    };
    let compute = || {
        let ans = super::with_reader(
            pool,
            || {
                let read = open_optional_store().and_then(|pg| {
                    build_monitor_payload(dir, query, now_ms(), pg.as_deref(), include_live)
                });
                answers::answer("/api/graft/monitor", read, BAD_REQUEST)
            },
            |a| a.status == 500,
            super::busy_answer,
        );
        expire_on_server_error(ans)
    };
    answers::ANSWERS.get_validated(&cache_key, accepted, MONITOR_CACHE_TTL, stamp, compute)
}

#[cfg(test)]
#[path = "graft_monitor_tests.rs"]
mod tests;

#[cfg(test)]
mod audit131_tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    #[test]
    fn ingest_rejects_symlinked_log_and_ignores_preplanted_temp_symlink() {
        let dir = std::env::temp_dir().join(format!(
            "spawn-gm-symlink-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let victim = dir.join("victim");
        fs::write(&victim, b"keep").unwrap();
        let (at_ms, host) = (1_798_000_000_000_i64, "n252");
        let tmp = dir.join(format!(".{host}.{}.{at_ms}.tmp", std::process::id()));
        symlink(&victim, &tmp).unwrap();
        let sample = WatchdogSample {
            host: host.into(),
            ts: "2026-12-22T15:30:00Z".into(),
            at_ms,
            commit: "0efd521623c0".into(),
            active: true,
            health_ok: true,
            rss_mib: 27.5,
            metrics_ms: 0.8,
            unhealthy_peers: Vec::new(),
            l1_actions: Vec::new(),
            alerts: Vec::new(),
            repo: None,
            peer: None,
            local_oid: None,
            peer_oid: None,
            reason: None,
            extra: Map::new(),
        };
        assert_eq!(ingest_sample_into(&dir, sample.clone(), at_ms).unwrap(), 1);
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
        let log = dir.join(format!("{host}.jsonl"));
        assert!(fs::metadata(&log).unwrap().is_file());
        fs::remove_file(&log).unwrap();
        symlink(&victim, &log).unwrap();
        assert!(ingest_sample_into(&dir, sample, at_ms).is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
        let _ = fs::remove_dir_all(&dir);
    }
}
