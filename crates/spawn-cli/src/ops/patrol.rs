//! `spawn ops patrol [--snapshot-only]`: host snapshot & debounced ops wake.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Map, Value, json};
use spawn_core::command::{CommandAction, Submission};
use spawn_core::control::{EpisodeOutcome, TaskEpisode};
use spawn_core::grading::friction_analyst::{FrictionAnalystConfig, plan_patrol_friction_wakes};
use spawn_core::grading::{FrictionBucket, FrictionBucketTotal, FrictionSummary};
use spawn_core::id::{AgentId, IdempotencyKey, Principal, SessionId};
use spawn_core::port::CommandQueue;
use spawn_core::redact::redact;
use spawn_postgres::{
    GateDegradationRow, PostgresStore, RemoteJobKind, RemoteJobState, TaskFriction,
};

use crate::alerts::time_text;
use crate::config::{env_value, open_store};
use crate::disk::{gib, statvfs};
use crate::integrate::remote::{GRAFT_CONFIG_ENV, load_graft_config, loopback_get_json};

use super::{atomic_write, cmd_out, env_path, home, ls, nm};

const UNITS: &str =
    "spawn-loop spawn-integrate spawn-node spawn-model-relay spawn-jev-relay spawn-hc";

#[derive(Debug, Clone)]
pub(super) struct RunawayProc {
    pub(super) pct: f64,
    pub(super) pid: u32,
    pub(super) flags: String,
    pub(super) comm: String,
}

#[derive(Debug, Clone)]
pub(super) struct HostLoad {
    pub(super) load: [f64; 3],
    pub(super) cores: usize,
    pub(super) mem_avail_gib: f64,
    pub(super) suspects: Vec<RunawayProc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResidentState {
    Offline,
    Working,
    Idle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WakeDecision {
    Wake(&'static str),
    Skip(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PendingWakeOutcome {
    Confirmed { at: i64 },
    StillPending {},
    Expired { age_secs: i64 },
}

pub(super) fn evaluate_pending_wake(
    now: i64,
    submitted_at: i64,
    taken_at: Option<i64>,
    ttl_secs: i64,
) -> PendingWakeOutcome {
    if let Some(at) = taken_at {
        return PendingWakeOutcome::Confirmed { at };
    }
    let age = now.saturating_sub(submitted_at);
    if ttl_secs > 0 && (submitted_at <= 0 || age >= ttl_secs) {
        return PendingWakeOutcome::Expired {
            age_secs: age.max(0),
        };
    }
    PendingWakeOutcome::StillPending {}
}

fn env_or(a: &str, b: &str, def: &str) -> String {
    env_value(a)
        .or_else(|| env_value(b))
        .unwrap_or_else(|| def.into())
}

fn env_i64(a: &str, b: &str, def: i64) -> i64 {
    env_value(a)
        .or_else(|| env_value(b))
        .and_then(|v| v.parse().ok())
        .unwrap_or(def)
}

pub(super) fn decide_wake(
    now: i64,
    last: i64,
    fps: (&str, &str),
    has_alerts: bool,
    timing: (i64, i64, i64),
    res: ResidentState,
    confirmed: bool,
) -> WakeDecision {
    let ((lfp, fp), (cd, per, retry)) = (fps, timing);
    let elapsed = now.saturating_sub(last);
    match res {
        ResidentState::Offline => WakeDecision::Skip("offline"),
        ResidentState::Working => WakeDecision::Skip("working"),
        ResidentState::Idle if retry > now => WakeDecision::Skip("retry_after"),
        ResidentState::Idle if has_alerts && (fp != lfp || (!confirmed && elapsed >= cd)) => {
            WakeDecision::Wake("anomaly")
        }
        ResidentState::Idle if per > 0 && !confirmed && elapsed >= per => {
            WakeDecision::Wake("periodic")
        }
        ResidentState::Idle => WakeDecision::Skip("debounced"),
    }
}

fn parse_proc(dir: &Path, up: f64, tck: f64) -> Option<RunawayProc> {
    let pid: u32 = nm(dir).parse().ok()?;
    let raw = fs::read_to_string(dir.join("stat")).ok()?;
    let cols: Vec<_> = raw.rsplit_once(')')?.1.split_whitespace().collect();
    let pf = |idx: usize| cols.get(idx)?.parse::<f64>().ok();
    let alive = up - pf(19)? / tck;
    let pct = if alive >= 1800.0 {
        100.0 * (pf(11)? + pf(12)?) / tck / alive
    } else {
        0.0
    };
    if pct < 90.0 {
        return None;
    }
    let comm: String = fs::read_to_string(dir.join("comm"))
        .unwrap_or_default()
        .trim()
        .into();
    let cwd = fs::read_link(dir.join("cwd"));
    let del = cwd.is_ok_and(|p| p.to_string_lossy().ends_with(" (deleted)"));
    let flags = match (cols.get(1) == Some(&"1"), del) {
        (true, true) => "orphan,cwd-deleted",
        (true, false) => "orphan",
        (false, true) => "cwd-deleted",
        _ => "-",
    };
    Some(RunawayProc {
        pct,
        pid,
        flags: flags.into(),
        comm,
    })
}

#[allow(clippy::cast_precision_loss)]
pub(super) fn read_host_load(root: &Path) -> Option<HostLoad> {
    let la = fs::read_to_string(root.join("loadavg")).ok()?;
    let mut lv = la.split_whitespace().filter_map(|s| s.parse::<f64>().ok());
    let load = [lv.next()?, lv.next()?, lv.next()?];
    let up_s = fs::read_to_string(root.join("uptime")).ok()?;
    let up: f64 = up_s.split_whitespace().next()?.parse().ok()?;
    let cores = std::thread::available_parallelism().map_or(0, std::num::NonZeroUsize::get);
    let tck = rustix::param::clock_ticks_per_second().max(1) as f64;
    let mem_s = fs::read_to_string(root.join("meminfo")).unwrap_or_default();
    let mut mem_avail_gib = 0.0;
    for l in mem_s.lines() {
        let Some(rest) = l.strip_prefix("MemAvailable:") else {
            continue;
        };
        if let Some(kb) = rest
            .split_whitespace()
            .next()
            .and_then(|v| v.parse::<f64>().ok())
        {
            mem_avail_gib = kb / 1_048_576.0;
        }
    }
    let mut suspects: Vec<_> = ls(root)
        .iter()
        .filter_map(|d| parse_proc(d, up, tck))
        .collect();
    suspects.sort_by(|a, b| b.pct.total_cmp(&a.pct));
    suspects.truncate(8);
    Some(HostLoad {
        load,
        cores,
        mem_avail_gib,
        suspects,
    })
}

const GRAFT_ALERT_KIND: &str = "graft_unhealthy";
const GRAFT_ALERT_SUBJECT: &str = "graftd";
const GRAFT_ALERT_PREFIX: &str = "graft_unhealthy:graftd:";
const GRAFT_UNHEALTHY_MIN_STREAK: u64 = 2;
/// Optional override for the graftd reconcile log used to enrich peer alerts.
const GRAFT_LOG_ENV: &str = "SPAWN_GRAFT_LOG";
const GRAFT_LOG_FALLBACK_ENV: &str = "GRAFT_LOG";
const GRAFT_LOG_DEFAULT_PATH: &str = "/data/graft/logs/graftd.log";
/// Only the last tail of an (possibly huge) graftd log is read.
const GRAFT_LOG_TAIL_BYTES: u64 = 256 * 1024;
/// Per-peer reconcile reason cap in characters (the truncation ellipsis included).
const GRAFT_PEER_REASON_MAX_CHARS: usize = 400;
/// Per-peer details rendered inline in alert text; evidence keeps every peer.
const GRAFT_PEER_TEXT_DETAIL_MAX: usize = 8;
const GATE_DEG_ALERT_KIND: &str = "gate_degradation";
const GATE_DEG_ALERT_PREFIX: &str = "gate_degradation:";
const GATE_DEG_WINDOW_MS: i64 = 3_600_000;
const GATE_SPILL_ALERT_MIN: i64 = 2;
const GATE_FALLBACK_ALERT_MIN: i64 = 3;

/// Alert kinds owned by humans/product policy rather than `agent_resident_ops`;
/// still recorded in the patrol snapshot text, never used to trigger ops anomaly wakes.
const NON_OPS_WAKE_ALERT_KINDS: &[&str] = &[
    "unverified_landings",
    "mission_idle",
    "admission_wait",
    "guardrail_out_of_range",
    "source_away",
];

/// Whether an open alert should wake `agent_resident_ops` as an anomaly.
pub(super) fn is_patrol_wake_alert(kind: &str, subject: &str, ops_session: &str) -> bool {
    if kind == "message_not_taken" && subject == ops_session {
        return false;
    }
    !NON_OPS_WAKE_ALERT_KINDS.contains(&kind)
}

/// Action to take on `graft_unhealthy` alerts after applying consecutive-probe debounce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GraftAlertAction {
    Noop {},
    Clear {},
    Defer { streak: u64, required: u64 },
    Fire { reason: String },
}

/// Require `min_streak` consecutive unhealthy probes before firing `graft_unhealthy`,
/// while clearing immediately on the first healthy probe.
pub(super) fn evaluate_graft_alert_transition(
    health: &GraftHealth,
    prev_streak: u64,
    min_streak: u64,
) -> (u64, GraftAlertAction) {
    let required = min_streak.max(1);
    match health {
        GraftHealth::Unconfigured {} => (0, GraftAlertAction::Noop {}),
        GraftHealth::Healthy { .. } => (0, GraftAlertAction::Clear {}),
        GraftHealth::Unhealthy { reason, .. } => {
            let streak = prev_streak.saturating_add(1);
            if streak >= required {
                (
                    streak,
                    GraftAlertAction::Fire {
                        reason: reason.clone(),
                    },
                )
            } else {
                (streak, GraftAlertAction::Defer { streak, required })
            }
        }
    }
}

/// Health of the local graft daemon and its peer-sync counters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GraftHealth {
    /// No `SPAWN_GRAFT_CONFIG` is configured: no probe is made.
    Unconfigured {},
    /// Probed healthy (or an older graftd without the metrics endpoint).
    Healthy { summary: String },
    /// Health check failed, metrics failed, or peers are unhealthy.
    Unhealthy { reason: String, summary: String },
}

fn metric_u64(totals: &Value, key: &str) -> u64 {
    totals.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// Pure classification of the `/healthz` and `/api/v1/metrics` responses.
pub(super) fn evaluate_graft_responses(
    health_res: Result<&Value, &str>,
    metrics_res: Result<&Value, &str>,
) -> GraftHealth {
    let commit = health_res
        .ok()
        .and_then(|h| h["commit"].as_str())
        .unwrap_or("-");
    let health_ok = health_res.is_ok_and(|h| h["ok"].as_bool() == Some(true));
    if !health_ok {
        let reason = match health_res {
            Err(err) => format!("graft health check failed: {}", redact(err)),
            Ok(_) => "graft health reported ok=false".to_string(),
        };
        return GraftHealth::Unhealthy {
            reason,
            summary: format!("degraded commit={commit} health=bad"),
        };
    }
    let Ok(metrics) = metrics_res else {
        let err = metrics_res.err().unwrap_or("unknown error");
        if err.contains("404") {
            return GraftHealth::Healthy {
                summary: format!("ok commit={commit} metrics=unsupported"),
            };
        }
        return GraftHealth::Unhealthy {
            reason: format!("graft metrics failed: {}", redact(err)),
            summary: format!("degraded commit={commit} metrics_err"),
        };
    };
    let repos = metrics["repos"].as_array().map_or(0, Vec::len);
    let totals = &metrics["totals"];
    let (fetches, pushes) = (
        metric_u64(totals, "git_fetches"),
        metric_u64(totals, "git_pushes"),
    );
    let (lands_ok, lands_failed) = (
        metric_u64(totals, "lands_ok"),
        metric_u64(totals, "lands_failed"),
    );
    let (peer_pushes, diverged) = (
        metric_u64(totals, "peer_pushes"),
        metric_u64(totals, "peer_diverged"),
    );
    let quarantine_rejected = metric_u64(totals, "quarantine_rejected");
    let staged_peers = metrics["staged_peers"].as_array().map_or(0, Vec::len);
    let unhealthy_peers: Vec<&str> = metrics["unhealthy_peers"]
        .as_array()
        .map_or(Vec::new(), |peers| {
            peers.iter().filter_map(Value::as_str).collect()
        });
    let mut summary = format!(
        "commit={commit} repos={repos} fetches={fetches} pushes={pushes} \
         lands={lands_ok}/{lands_failed} quarantine_rej={quarantine_rejected} \
         peer_pushes={peer_pushes} staged={staged_peers} \
         diverged={diverged} unhealthy={}",
        unhealthy_peers.len()
    );
    if !unhealthy_peers.is_empty() {
        let _ = write!(summary, " [{}]", unhealthy_peers.join(", "));
        return GraftHealth::Unhealthy {
            reason: format!("unhealthy graft peers: {}", unhealthy_peers.join(", ")),
            summary: format!("degraded {summary}"),
        };
    }
    GraftHealth::Healthy {
        summary: format!("ok {summary}"),
    }
}

fn probe_graft(cfg_path: &str) -> GraftHealth {
    let cfg = match load_graft_config(cfg_path) {
        Ok(cfg) => cfg,
        Err(err) => {
            let reason = redact(&err);
            return GraftHealth::Unhealthy {
                summary: format!("degraded graft config: {reason}"),
                reason,
            };
        }
    };
    let health =
        loopback_get_json(&cfg.url, GRAFT_CONFIG_ENV, "/healthz", None).and_then(|bytes| {
            serde_json::from_slice::<Value>(&bytes).map_err(|e| format!("parse /healthz: {e}"))
        });
    let metrics = loopback_get_json(
        &cfg.url,
        GRAFT_CONFIG_ENV,
        "/api/v1/metrics",
        cfg.token.as_ref().map(|token| token.as_str()),
    )
    .and_then(|bytes| {
        serde_json::from_slice::<Value>(&bytes).map_err(|e| format!("parse /api/v1/metrics: {e}"))
    });
    evaluate_graft_responses(
        health.as_ref().map_err(String::as_str),
        metrics.as_ref().map_err(String::as_str),
    )
}

/// Whether an open graft-monitor host alert already owns the unhealthy-peers
/// incident. The monitor samples fire immediately on the watchdog cadence,
/// while this patrol probe is debounced and runs every 5m, so the monitor row
/// is the canonical alert for the shared peers condition. Other host codes
/// (e.g. `graft_rss_warn`, `graft_watchdog_stale`) do not match and the patrol
/// alert still fires for them; health/metrics/config failures are distinct
/// conditions and are not correlated either.
fn graft_peers_duplicate_open(store: &PostgresStore, reason: &str) -> bool {
    if !crate::alerts::graft_reason_reports_unhealthy_peers(reason) {
        return false;
    }
    crate::alerts::open_graft_host_peers_alert(store)
}

/// Peer names named by the unhealthy-peers reason. The classifier emits the
/// current wording `unhealthy graft peers: a, b`; the older fixture phrasing
/// `graft peer sync unhealthy: [a, b]` is accepted as well.
pub(super) fn unhealthy_peer_names(reason: &str) -> Vec<String> {
    let rest = reason
        .strip_prefix("unhealthy graft peers:")
        .or_else(|| reason.strip_prefix("graft peer sync unhealthy:"))
        .unwrap_or("")
        .trim();
    let rest = rest
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(rest);
    rest.split([',', ';'])
        .map(str::trim)
        .filter(|peer| !peer.is_empty())
        .map(str::to_owned)
        .collect()
}

fn graft_log_path() -> PathBuf {
    resolve_graft_log_path(env_value(GRAFT_LOG_ENV), env_value(GRAFT_LOG_FALLBACK_ENV))
}

pub(super) fn resolve_graft_log_path(primary: Option<String>, fallback: Option<String>) -> PathBuf {
    let configured = primary
        .or(fallback)
        .map(|path| path.trim().to_owned())
        .filter(|path| !path.is_empty());
    configured.map_or_else(|| PathBuf::from(GRAFT_LOG_DEFAULT_PATH), PathBuf::from)
}

/// Read at most the last [`GRAFT_LOG_TAIL_BYTES`] of `path`. Missing,
/// unreadable or unseekable files yield an empty string so the probe never
/// fails because of the optional log enrichment. The partial first line left
/// by seeking into the middle of the file is discarded.
pub(super) fn read_graft_log_tail(path: &Path) -> String {
    let Ok(mut file) = fs::File::open(path) else {
        return String::new();
    };
    let Ok(len) = file.metadata().map(|meta| meta.len()) else {
        return String::new();
    };
    let start = len.saturating_sub(GRAFT_LOG_TAIL_BYTES);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = Vec::with_capacity(usize::try_from(GRAFT_LOG_TAIL_BYTES).unwrap_or_default());
    if file
        .take(GRAFT_LOG_TAIL_BYTES)
        .read_to_end(&mut buf)
        .is_err()
    {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buf);
    if start == 0 {
        return text.into_owned();
    }
    match text.find('\n') {
        Some(idx) => text[idx + 1..].to_owned(),
        None => String::new(),
    }
}

/// Value of a whitespace-boundary `key=...` field. For a final free-text field
/// such as `err=<message with spaces>`, the value runs to end of line.
fn reconcile_field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("{key}=");
    let mut from = 0usize;
    loop {
        let at = from + text[from..].find(&needle)?;
        let boundary_ok = at == 0
            || text
                .as_bytes()
                .get(at - 1)
                .is_some_and(u8::is_ascii_whitespace);
        if boundary_ok {
            return Some(text[at + needle.len()..].trim());
        }
        from = at + needle.len();
    }
}

/// Summarize one `peer reconcile <peer> ... state=... err=...` record, preferring
/// the error text and prefixing a non-ok state (e.g. `failed: ...`).
fn reconcile_reason(rest: &str) -> Option<String> {
    let state = reconcile_field(rest, "state")
        .and_then(|value| value.split_whitespace().next())
        .filter(|value| !value.is_empty());
    let err = reconcile_field(rest, "err").filter(|value| !value.is_empty());
    let raw = match (state, err) {
        (Some(state), Some(err)) if state != "ok" => format!("{state}: {err}"),
        (Some(_) | None, Some(err)) => err.to_owned(),
        (Some(state), None) if state != "ok" => format!("state={state}"),
        _ => return None,
    };
    let redacted = redact(&raw);
    Some(crate::text_util::one_line(
        &redacted,
        GRAFT_PEER_REASON_MAX_CHARS.saturating_sub(1),
    ))
}

/// Parse the latest reconcile summary for each requested peer from a graftd
/// log tail. Lines for other peers are ignored; the last line per peer wins,
/// and a later line without an error/non-ok state clears that peer's summary.
pub(super) fn parse_peer_reconcile_errors(
    log_text: &str,
    peers: &[String],
) -> BTreeMap<String, String> {
    let wanted: BTreeSet<&str> = peers.iter().map(String::as_str).collect();
    let mut errors = BTreeMap::new();
    for line in log_text.lines() {
        let Some(pos) = line.find("peer reconcile ") else {
            continue;
        };
        let rest = &line[pos + "peer reconcile ".len()..];
        let Some(peer) = rest.split_whitespace().next() else {
            continue;
        };
        if !wanted.contains(peer) {
            continue;
        }
        // The last line per peer wins; a later line without an error/non-ok
        // state clears any earlier summary.
        match reconcile_reason(rest) {
            Some(reason) => {
                errors.insert(peer.to_owned(), reason);
            }
            None => {
                errors.remove(peer);
            }
        }
    }
    errors
}

/// Assemble the alert `text` and `evidence` for an unhealthy-peers reason,
/// appending the latest per-peer reconcile errors when available. Without
/// errors the text and evidence are byte-for-byte the historical shape.
pub(super) fn build_graft_peer_alert(
    reason: &str,
    peer_errors: &BTreeMap<String, String>,
) -> (String, Value) {
    let mut evidence = Map::new();
    evidence.insert("source".to_owned(), Value::String("ops_patrol".to_owned()));
    if peer_errors.is_empty() {
        return (reason.to_owned(), Value::Object(evidence));
    }
    let mut order = unhealthy_peer_names(reason);
    for peer in peer_errors.keys() {
        if !order.contains(peer) {
            order.push(peer.clone());
        }
    }
    let details: Vec<(&String, &String)> = order
        .iter()
        .filter_map(|peer| peer_errors.get(peer).map(|err| (peer, err)))
        .collect();
    if details.is_empty() {
        return (reason.to_owned(), Value::Object(evidence));
    }
    let error_fields: Map<String, Value> = details
        .iter()
        .map(|(peer, err)| {
            (
                peer.as_str().to_owned(),
                Value::String(err.as_str().to_owned()),
            )
        })
        .collect();
    evidence.insert("peer_errors".to_owned(), Value::Object(error_fields));

    let text = if details.len() == 1 {
        format!("{reason} (peer reconcile {})", details[0].1)
    } else {
        let shown: Vec<String> = details
            .iter()
            .take(GRAFT_PEER_TEXT_DETAIL_MAX)
            .map(|(peer, err)| format!("{peer}: {err}"))
            .collect();
        let mut suffix = shown.join("; ");
        let omitted = details.len().saturating_sub(GRAFT_PEER_TEXT_DETAIL_MAX);
        if omitted > 0 {
            let _ = write!(suffix, "; +{omitted} more");
        }
        format!("{reason} (peer reconcile errors: {suffix})")
    };
    (text, Value::Object(evidence))
}

/// Enrich an unhealthy-peers alert with the tail of the configured graftd log.
/// Non-peers reasons and unreadable/missing logs degrade to the old shape.
fn enrich_graft_peer_alert(reason: &str) -> (String, Value) {
    if !crate::alerts::graft_reason_reports_unhealthy_peers(reason) {
        return (reason.to_owned(), json!({"source": "ops_patrol"}));
    }
    let tail = read_graft_log_tail(&graft_log_path());
    enrich_graft_peer_alert_with_log(reason, &tail)
}

/// Same enrichment as [`enrich_graft_peer_alert`] with an explicit log tail,
/// kept pure for tests.
pub(super) fn enrich_graft_peer_alert_with_log(reason: &str, log_text: &str) -> (String, Value) {
    if !crate::alerts::graft_reason_reports_unhealthy_peers(reason) {
        return (reason.to_owned(), json!({"source": "ops_patrol"}));
    }
    let peers = unhealthy_peer_names(reason);
    if peers.is_empty() {
        return (reason.to_owned(), json!({"source": "ops_patrol"}));
    }
    let errors = parse_peer_reconcile_errors(log_text, &peers);
    build_graft_peer_alert(reason, &errors)
}

/// Fire/clear the idempotent `graft_unhealthy:graftd:` alert set.
pub(super) fn sync_graft_alerts(store: &PostgresStore, action: &GraftAlertAction, now: i64) {
    sync_graft_alerts_inner(store, action, now, None);
}

/// Test seam: persist alerts using an explicit graftd log tail.
#[cfg(test)]
pub(super) fn sync_graft_alerts_with_log(
    store: &PostgresStore,
    action: &GraftAlertAction,
    now: i64,
    log_text: &str,
) {
    sync_graft_alerts_inner(store, action, now, Some(log_text));
}

fn sync_graft_alerts_inner(
    store: &PostgresStore,
    action: &GraftAlertAction,
    now: i64,
    log_text: Option<&str>,
) {
    let open = store
        .open_alert_rows_of(&[GRAFT_ALERT_KIND])
        .unwrap_or_default();
    let keys: Vec<&str> = open
        .iter()
        .filter_map(|row| row["key"].as_str())
        .filter(|key| key.starts_with(GRAFT_ALERT_PREFIX))
        .collect();
    match action {
        GraftAlertAction::Fire { reason } => {
            if keys.is_empty() && !graft_peers_duplicate_open(store, reason) {
                let (text, evidence) = match log_text {
                    Some(tail) => enrich_graft_peer_alert_with_log(reason, tail),
                    None => enrich_graft_peer_alert(reason),
                };
                let rec = json!({"type": "alert.fired",
                    "key": format!("{GRAFT_ALERT_PREFIX}{now}"),
                    "kind": GRAFT_ALERT_KIND, "subject": GRAFT_ALERT_SUBJECT,
                    "evidence": evidence, "text": text, "notice": false});
                let _ = store.alert_record(&rec);
            }
        }
        GraftAlertAction::Clear {} => {
            for key in keys {
                let rec = json!({"type": "alert.cleared", "key": key,
                    "kind": GRAFT_ALERT_KIND, "subject": GRAFT_ALERT_SUBJECT,
                    "evidence": {"source": "ops_patrol"}});
                let _ = store.alert_record(&rec);
            }
        }
        GraftAlertAction::Noop {} | GraftAlertAction::Defer { .. } => {}
    }
}

/// Probe graftd and sync its alert with consecutive-probe debounce; returns the snapshot line.
fn step_graft(
    st: Option<&PostgresStore>,
    state: &mut Map<String, Value>,
    snap_only: bool,
    now: i64,
) -> String {
    let health = match env_value(GRAFT_CONFIG_ENV) {
        None => GraftHealth::Unconfigured {},
        Some(cfg_path) => probe_graft(&cfg_path),
    };
    let prev_streak = state
        .get("graft_unhealthy_streak")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let min_streak = u64::try_from(env_i64(
        "GRAFT_UNHEALTHY_STREAK",
        "SPAWN_OPS_GRAFT_UNHEALTHY_STREAK",
        i64::try_from(GRAFT_UNHEALTHY_MIN_STREAK).unwrap_or(2),
    ))
    .unwrap_or(GRAFT_UNHEALTHY_MIN_STREAK)
    .max(1);
    let (next_streak, action) = evaluate_graft_alert_transition(&health, prev_streak, min_streak);
    if !snap_only {
        if next_streak == 0 {
            state.remove("graft_unhealthy_streak");
        } else {
            state.insert("graft_unhealthy_streak".into(), json!(next_streak));
        }
        if let Some(store) = st {
            sync_graft_alerts(store, &action, now);
        }
    }
    match health {
        GraftHealth::Unconfigured {} => "unconfigured".into(),
        GraftHealth::Healthy { summary } => summary,
        GraftHealth::Unhealthy { summary, .. } => match action {
            GraftAlertAction::Defer { streak, required } => {
                format!("{summary} (debounced {streak}/{required})")
            }
            _ => summary,
        },
    }
}

/// Classify per-repo gate L0->L1 spills and `fallback_local` counts in the rolling window.
pub(super) fn classify_gate_degradation(rows: &[GateDegradationRow]) -> Vec<(String, String)> {
    let mut degraded = Vec::new();
    for r in rows {
        if r.spilled >= GATE_SPILL_ALERT_MIN || r.fallback_local >= GATE_FALLBACK_ALERT_MIN {
            let reason = format!(
                "repo {} degraded in last 60m: l0_to_l1_spills={} (min {}), fallback_local={} (min {})",
                r.repo, r.spilled, GATE_SPILL_ALERT_MIN, r.fallback_local, GATE_FALLBACK_ALERT_MIN
            );
            degraded.push((r.repo.clone(), reason));
        }
    }
    degraded
}

/// Fire/clear idempotent `gate_degradation:<repo>` alerts for repeated L0 spills or fallbacks.
fn sync_gate_degradation_alerts(store: &PostgresStore, degraded: &[(String, String)]) {
    let open = store
        .open_alert_rows_of(&[GATE_DEG_ALERT_KIND])
        .unwrap_or_default();
    let open_keys: BTreeSet<&str> = open
        .iter()
        .filter_map(|row| row["key"].as_str())
        .filter(|key| key.starts_with(GATE_DEG_ALERT_PREFIX))
        .collect();
    let mut active_keys = BTreeSet::new();
    for (repo, reason) in degraded {
        let key = format!("{GATE_DEG_ALERT_PREFIX}{repo}");
        active_keys.insert(key.clone());
        if !open_keys.contains(key.as_str()) {
            let rec = json!({"type": "alert.fired", "key": key,
                "kind": GATE_DEG_ALERT_KIND, "subject": repo,
                "evidence": {"source": "ops_patrol"}, "text": reason, "notice": false});
            let _ = store.alert_record(&rec);
        }
    }
    for key in open_keys {
        if !active_keys.contains(key) {
            let repo = key.strip_prefix(GATE_DEG_ALERT_PREFIX).unwrap_or(key);
            let rec = json!({"type": "alert.cleared", "key": key,
                "kind": GATE_DEG_ALERT_KIND, "subject": repo,
                "evidence": {"source": "ops_patrol"}});
            let _ = store.alert_record(&rec);
        }
    }
}

#[rustfmt::skip]
fn load_registry_bounded(path: &Path) -> Option<spawn_core::feature_coverage::FeatureRegistry> {
    let bytes = crate::coord_cli::read_regular_file_capped(path, crate::coord_cli::MAX_REGISTRY_BYTES, "feature registry").ok()?;
    let reg: spawn_core::feature_coverage::FeatureRegistry = serde_json::from_slice(&bytes).ok()?;
    (reg.schema_version == spawn_core::feature_coverage::SCHEMA_VERSION).then_some(reg)
}
#[rustfmt::skip]
pub(super) fn load_cross_repo_registry(mission: &Value, baseline: &str) -> Option<spawn_core::feature_coverage::FeatureRegistry> {
    if let Some(p) = mission["features_file"].as_str().map(Path::new)
        && p.is_absolute()
        && let Some(reg) = load_registry_bounded(p)
    { return Some(reg); }
    let sources = mission["sources"].as_array()?;
    let spec = format!("{baseline}:docs/feature-map/registry.json");
    for src in sources.iter().filter_map(Value::as_str) {
        let dir = Path::new(src);
        if !dir.is_dir() { continue; }
        if let Ok(bytes) = crate::coord_cli::git_capture_bounded(Some(dir), &["show", &spec], crate::coord_cli::MAX_REGISTRY_BYTES)
            && let Ok(reg) = serde_json::from_slice(&bytes)
        { return Some(reg); }
        if let Some(reg) = load_registry_bounded(&dir.join("docs/feature-map/registry.json")) { return Some(reg); }
    }
    None
}

/// Probe declared `effect_probe` nodes across all active missions (control repo
/// and cross-repo missions) and record fresh runtime observations in
/// `mission_feature_runtime_probes`.
fn step_effect_probes(st: Option<&PostgresStore>, snap_only: bool) -> String {
    if snap_only {
        return "skipped".into();
    }
    let Some(store) = st else {
        return "no-db".into();
    };
    let Ok(raw) = store.objective_missions() else {
        return "query error".into();
    };
    let Some(missions) = raw.as_array() else {
        return "none".into();
    };
    let host = crate::feature_observe::local_host_name();
    let source = format!("ops-patrol:{host}");
    let (mut scanned, mut healthy, mut red, mut recorded) = (0usize, 0usize, 0usize, 0usize);
    for m in missions {
        if m["state"].as_str() != Some("active") || !m["halted"].is_null() {
            continue;
        }
        let Some(mid) = m["id"].as_i64() else {
            continue;
        };
        let Some(baseline) = m["baseline"]
            .as_str()
            .filter(|s| spawn_core::coord::is_commit_sha(s))
        else {
            continue;
        };
        let Some(reg) = load_cross_repo_registry(m, baseline) else {
            continue;
        };
        let target = crate::feature_observe::ProbeRecordTarget {
            store,
            mission_id: mid,
            commit: baseline,
            source: &source,
            ttl_secs: 900,
        };
        if let Ok((counts, _)) = crate::feature_observe::probe_registry(&reg, &host, Some(&target))
        {
            scanned += 1;
            healthy += counts.healthy;
            red += counts.red;
            recorded += counts.recorded;
        }
    }
    format!("missions={scanned} healthy={healthy} red={red} recorded={recorded}")
}

/// Scan recent remote gate spills / fallbacks and sync `gate_degradation` alerts.
fn step_gate_degradation(st: Option<&PostgresStore>, snap_only: bool) -> String {
    let Some(store) = st else {
        return "no-db".into();
    };
    let rows = match store.recent_gate_degradation(GATE_DEG_WINDOW_MS) {
        Ok(rows) => rows,
        Err(err) => return format!("query error: {err}"),
    };
    let degraded = classify_gate_degradation(&rows);
    if !snap_only {
        sync_gate_degradation_alerts(store, &degraded);
    }
    if degraded.is_empty() {
        return "ok".into();
    }
    degraded
        .iter()
        .map(|(_, reason)| reason.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn db_summary(
    st: &PostgresStore,
    ops_s: &str,
    now_ms: i64,
) -> (String, Vec<String>, ResidentState) {
    let (mut out, cut, mut keys) = (String::new(), now_ms.saturating_sub(3_600_000), Vec::new());
    for kind in [RemoteJobKind::Gate, RemoteJobKind::Agent] {
        for job in st.remote_jobs_recent(kind, 10).unwrap_or_default() {
            let st_ = job.state();
            let act = matches!(
                st_,
                RemoteJobState::Queued | RemoteJobState::Leased | RemoteJobState::ResultPending
            );
            let ts = job
                .completion()
                .map_or(job.enqueued_at_ms, |c| c.finished_at_ms);
            if act || ts > cut {
                let _ = writeln!(out, "{}|{:?}|{st_:?}", job.job_id, job.kind);
            }
        }
    }
    let _ = writeln!(out, "== alerts ==");
    if let Ok(Value::Array(rows)) = crate::alerts::active_window(st, None) {
        for it in rows {
            if it["state"].as_str() != Some("open") {
                continue;
            }
            let kind = it["kind"].as_str().unwrap_or("alert");
            let subj = it["subject"].as_str().unwrap_or("");
            let key = it["key"]
                .as_str()
                .map_or_else(|| format!("{kind}:{subj}"), str::to_string);
            let _ = writeln!(
                out,
                "[{kind}] {key} | {}",
                it["text"].as_str().unwrap_or("")
            );
            if is_patrol_wake_alert(kind, subj, ops_s) {
                keys.push(key);
            }
        }
    }
    let fleet = st.fleet_json().ok();
    let rows = fleet.as_ref().and_then(Value::as_array);
    let hit = rows.and_then(|arr| {
        arr.iter()
            .find(|r| r["session_id"].as_str() == Some(ops_s) && r["live"].as_bool() == Some(true))
    });
    let res = match hit {
        None => ResidentState::Offline,
        Some(r) if r["state"].as_str() == Some("WORKING") => ResidentState::Working,
        Some(_) => ResidentState::Idle,
    };
    (out, keys, res)
}

const SUPERVISOR_MAX_ESCALATION_ATTEMPTS: u64 = 3;

pub(super) struct WakeCtx<'a> {
    pub(super) ops: (&'a str, &'a str),
    pub(super) sup: (&'a str, &'a str),
    pub(super) timing: (i64, i64, i64),
    pub(super) snap: &'a Path,
    pub(super) now: i64,
}

fn submit_supervisor_escalation<FSub>(
    state: &mut Map<String, Value>,
    ctx: &WakeCtx<'_>,
    (for_wake, attempt): (u64, u64),
    fp: &str,
    text: String,
    submit_input: &mut FSub,
) -> (String, bool)
where
    FSub: FnMut((&str, &str), &str, String) -> Result<u64, String>,
{
    let key = format!("ops-patrol-escalate-{for_wake}-{attempt}");
    let mut rec =
        json!({"for_wake": for_wake, "fp": fp, "attempts": attempt, "escalated_at": ctx.now});
    match submit_input(ctx.sup, &key, text) {
        Ok(sup_id) => {
            rec["command"] = json!(sup_id);
            state.insert("supervisor_escalation".into(), rec);
            state.insert("last_wake".into(), json!(ctx.now));
            state.insert("last_fp".into(), json!(fp));
            (
                format!("escalated wake #{for_wake} -> supervisor #{sup_id}"),
                false,
            )
        }
        Err(err) => {
            eprintln!("ops-patrol supervisor escalation: {err}");
            rec["pending_retry"] = json!(true);
            state.insert("supervisor_escalation".into(), rec);
            ("supervisor escalate failed".into(), true)
        }
    }
}

fn check_supervisor_escalation<FSub>(
    state: &mut Map<String, Value>,
    ctx: &WakeCtx<'_>,
    uniq_len: usize,
    fp: &str,
    submit_input: &mut FSub,
) -> Option<(String, bool)>
where
    FSub: FnMut((&str, &str), &str, String) -> Result<u64, String>,
{
    let esc = state.get("supervisor_escalation").cloned()?;
    if uniq_len == 0 || esc["fp"].as_str() != Some(fp) {
        state.remove("supervisor_escalation");
        return None;
    }
    if esc["pending_retry"].as_bool() == Some(true) {
        let for_wake = esc["for_wake"].as_u64().unwrap_or(0);
        let attempts = esc["attempts"].as_u64().unwrap_or(0);
        if attempts >= SUPERVISOR_MAX_ESCALATION_ATTEMPTS {
            return Some(("supervisor escalation retries exhausted".into(), true));
        }
        let next_attempt = attempts + 1;
        let text = format!(
            "[ops-patrol] takeover: {} did not consume wake #{for_wake} (retry {next_attempt}/{SUPERVISOR_MAX_ESCALATION_ATTEMPTS}); open_alerts={uniq_len}. Snapshot: {}",
            ctx.ops.1,
            ctx.snap.display()
        );
        return Some(submit_supervisor_escalation(
            state,
            ctx,
            (for_wake, next_attempt),
            fp,
            text,
            submit_input,
        ));
    }
    let sup_cmd = esc["command"].as_u64().filter(|&id| id > 0)?;
    let for_wake = esc["for_wake"].as_u64().unwrap_or(0);
    Some((
        format!("escalated to supervisor #{sup_cmd} (wake #{for_wake})"),
        false,
    ))
}

pub(super) fn step_wake_with<FTaken, FSub>(
    state: &mut Map<String, Value>,
    open_k: &[String],
    res: ResidentState,
    ctx: &WakeCtx<'_>,
    mut find_taken: FTaken,
    mut submit_input: FSub,
) -> (String, bool)
where
    FTaken: FnMut(u64) -> Option<i64>,
    FSub: FnMut((&str, &str), &str, String) -> Result<u64, String>,
{
    let (wake_ttl, cd, per) = ctx.timing;
    let uniq: BTreeSet<_> = open_k.iter().cloned().collect();
    let fp = serde_json::to_string(&uniq).unwrap_or_else(|_| "[]".into());
    if uniq.is_empty() {
        state.remove("supervisor_escalation");
    }
    let mut confirmed = false;
    if let Some(w) = state
        .get("wake")
        .cloned()
        .filter(|w| w["command"].as_u64().unwrap_or(0) > 0)
    {
        let cmd = w["command"].as_u64().unwrap_or(0);
        let sub = w["submitted_at"].as_i64().unwrap_or(0);
        match evaluate_pending_wake(ctx.now, sub, find_taken(cmd), wake_ttl) {
            PendingWakeOutcome::Confirmed { at } => {
                state.insert("last_wake".into(), json!(sub.max(ctx.now.min(at))));
                state.insert("last_fp".into(), json!(w["fp"].as_str().unwrap_or("")));
                state.remove("wake");
                state.remove("supervisor_escalation");
                confirmed = true;
            }
            PendingWakeOutcome::StillPending {} => return (format!("wake #{cmd} pending"), false),
            PendingWakeOutcome::Expired { age_secs } => {
                eprintln!(
                    "ops-patrol: clearing stale unconfirmed wake #{cmd} after {age_secs}s (ttl={wake_ttl}s)"
                );
                state.remove("wake");
                if !uniq.is_empty() {
                    let text = format!(
                        "[ops-patrol] takeover: {} did not consume wake #{cmd} after {age_secs}s (ttl={wake_ttl}s); open_alerts={}. Snapshot: {}",
                        ctx.ops.1,
                        uniq.len(),
                        ctx.snap.display()
                    );
                    return submit_supervisor_escalation(
                        state,
                        ctx,
                        (cmd, 1),
                        &fp,
                        text,
                        &mut submit_input,
                    );
                }
            }
        }
    }
    if let Some(out) = check_supervisor_escalation(state, ctx, uniq.len(), &fp, &mut submit_input) {
        return out;
    }
    let retry = state
        .get("wake_retry")
        .and_then(|w| w["retry_after_at"].as_i64())
        .unwrap_or(0);
    let lw = state.get("last_wake").and_then(Value::as_i64).unwrap_or(0);
    let lfp = state.get("last_fp").and_then(Value::as_str).unwrap_or("");
    let WakeDecision::Wake(why) = decide_wake(
        ctx.now,
        lw,
        (lfp, &fp),
        !uniq.is_empty(),
        (cd, per, retry),
        res,
        confirmed,
    ) else {
        return ("debounced".into(), false);
    };
    let text = format!(
        "[ops-patrol] trigger={why} open_alerts={}. Snapshot: {}",
        uniq.len(),
        ctx.snap.display()
    );
    match submit_input(ctx.ops, &format!("ops-patrol-{}", ctx.now), text) {
        Ok(id) => {
            state.insert(
                "wake".into(),
                json!({"command": id, "fp": fp, "submitted_at": ctx.now}),
            );
            (format!("woke #{id}"), false)
        }
        Err(err) => {
            eprintln!("ops-patrol: {err}");
            ("submit failed".into(), true)
        }
    }
}

fn step_wake(
    st: &PostgresStore,
    state: &mut Map<String, Value>,
    open_k: &[String],
    res: ResidentState,
    snap: &Path,
    now: i64,
) -> (String, bool) {
    let ops_a = env_or("OPS_AGENT", "SPAWN_OPS_AGENT", "agent_resident_ops");
    let ops_s = env_or("OPS_SESSION", "SPAWN_OPS_SESSION", "session_resident_ops");
    let sup_a = env_or(
        "SUPERVISOR_AGENT",
        "SPAWN_SUPERVISOR_AGENT",
        "agent_supervisor",
    );
    let sup_s = env_or(
        "SUPERVISOR_SESSION",
        "SPAWN_SUPERVISOR_SESSION",
        "session_supervisor",
    );
    let wake_ttl = env_i64("OPS_WAKE_TTL_SECS", "SPAWN_OPS_WAKE_TTL_SECS", 900);
    let cd = env_i64(
        "ANOMALY_COOLDOWN_SECS",
        "SPAWN_OPS_ANOMALY_COOLDOWN_SECS",
        1200,
    );
    let per = env_i64(
        "PERIODIC_INTERVAL_SECS",
        "SPAWN_OPS_PERIODIC_INTERVAL_SECS",
        0,
    );
    let ctx = WakeCtx {
        ops: (&ops_a, &ops_s),
        sup: (&sup_a, &sup_s),
        timing: (wake_ttl, cd, per),
        snap,
        now,
    };
    step_wake_with(
        state,
        open_k,
        res,
        &ctx,
        |cmd| {
            let tail = SessionId::new(&ops_s)
                .ok()
                .and_then(|sid| st.tail_json(&sid, 200).ok());
            let evs = tail.as_ref().and_then(|t| t["events"].as_array());
            evs.and_then(|arr| {
                arr.iter().find_map(|e| {
                    let ok = e["event_name"].as_str() == Some("message.taken")
                        && e["detail"]["command_id"].as_u64() == Some(cmd);
                    ok.then(|| e["recorded_at_ms"].as_i64().map_or(now, |m| m / 1_000))
                })
            })
        },
        |target, key, text| submit_patrol_input(st, target, key, text),
    )
}

fn submit_patrol_input(
    st: &PostgresStore,
    (agent, session): (&str, &str),
    key: &str,
    text: String,
) -> Result<u64, String> {
    let sub = Submission {
        agent_id: AgentId::new(agent).map_err(|e| e.to_string())?,
        session_id: SessionId::new(session).map_err(|e| e.to_string())?,
        idempotency_key: IdempotencyKey::new(key).map_err(|e| e.to_string())?,
        action: CommandAction::Input { text, tags: vec![] },
    };
    let res = match env_value("SPAWN_GATEWAY") {
        Some(_) => st.submit_via_gateway(&sub),
        None => st.submit(&Principal::new("spawn-ops-patrol").expect("p"), &sub),
    };
    res.map(|id| id.0).map_err(|e| e.to_string())
}

pub(super) fn format_friction_rsi_wake(
    wakes: &[FrictionBucketTotal],
    rows: &[TaskFriction],
    summary: &FrictionSummary,
    window_hours: u64,
) -> String {
    let tax = summary
        .tax_milli()
        .map_or_else(|| "n/a".into(), |m| format!("{}.{}%", m / 10, m % 10));
    let mut out = format!(
        "[friction-rsi] {} recurring system friction bucket(s) in last {window_hours}h \
         (tax={tax}, incidents={}, wasted={}s). Triage reproducible Spawn platform defects \
         and dispatch scoped Mission #1 repair task(s) (`--difficulty l2` for single-crate fixes):",
        wakes.len(),
        summary.incidents,
        summary.wasted_secs,
    );
    for w in wakes {
        let (mut ms, mut ts, mut ss) = (BTreeSet::new(), BTreeSet::new(), Vec::new());
        for r in rows.iter().filter(|r| r.incident.bucket == w.bucket) {
            ms.extend(r.mission_id);
            ts.insert(r.task_id);
            if ss.len() < 2
                && let Some(s) = r.sample.as_deref()
            {
                let c = redact(s).replace(['\n', '\r'], " ");
                if !c.is_empty() && !ss.contains(&c) {
                    ss.push(c);
                }
            }
        }
        let m = ms
            .into_iter()
            .take(6)
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let t = ts
            .into_iter()
            .take(8)
            .map(|v| format!("#{v}"))
            .collect::<Vec<_>>()
            .join(",");
        let _ = write!(
            out,
            "\n- {}: {} incidents across {} task(s), {}s wasted | missions=[{m}] tasks=[{t}]",
            w.bucket.as_str(),
            w.incidents,
            w.affected_tasks,
            w.wasted_secs,
        );
        if !ss.is_empty() {
            let _ = write!(out, " | samples=[{}]", ss.join(" ; "));
        }
        let _ = write!(out, " | hint: {}", w.bucket.remediation());
    }
    out
}

fn step_friction_rsi(st: &PostgresStore, state: &mut Map<String, Value>, now: i64) -> String {
    let iv = env_i64(
        "FRICTION_RSI_INTERVAL_SECS",
        "SPAWN_FRICTION_RSI_INTERVAL_SECS",
        900,
    );
    if iv <= 0 {
        return "disabled".into();
    }
    let last = state
        .get("friction_last_scan")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if now.saturating_sub(last) < iv {
        return "debounced".into();
    }
    state.insert("friction_last_scan".into(), json!(now));
    let cfg = FrictionAnalystConfig::default();
    let since_ms = now
        .saturating_mul(1_000)
        .saturating_sub(i64::try_from(cfg.window_hours * 3_600_000).unwrap_or(i64::MAX));
    let (Ok(rows), Ok(judged)) = (
        st.grading_frictions(since_ms),
        st.grading_judged_tasks(since_ms),
    ) else {
        return "query failed".into();
    };
    let summary = FrictionSummary::from_incidents(
        rows.iter().map(|r| (r.task_id, r.incident, r.judged)),
        judged,
        FrictionBucket::ALL.len(),
    );
    let mut woken: BTreeMap<String, i64> = state
        .get("friction_last_woken")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let wakes = plan_patrol_friction_wakes(&summary, &woken, now, &cfg);
    if wakes.is_empty() {
        return format!(
            "clear (incidents={} wasted={}s)",
            summary.incidents, summary.wasted_secs
        );
    }
    let text = format_friction_rsi_wake(&wakes, &rows, &summary, cfg.window_hours);
    let target = ("agent_supervisor", "session_supervisor");
    match submit_patrol_input(st, target, &format!("friction-rsi-{now}"), text) {
        Ok(id) => {
            let names: Vec<_> = wakes.iter().map(|w| w.bucket.as_str()).collect();
            woken.extend(names.iter().map(|&n| (n.to_string(), now)));
            state.insert("friction_last_woken".into(), json!(woken));
            format!("woke supervisor #{id} ({})", names.join(","))
        }
        Err(err) => {
            eprintln!("ops-patrol friction-rsi: {err}");
            "submit failed".into()
        }
    }
}

pub(super) const GRADING_RSI_COOLDOWN_SECS: i64 = 24 * 3_600;
pub(super) const GRADING_RSI_UNRESOLVED_COOLDOWN_SECS: i64 = 4 * 3_600;
const RSI_REPAIR_MISSION_ID: i64 = 1;

fn is_pillar_floor_breach(id: &str) -> bool {
    id.strip_prefix("pillar:")
        .and_then(|rest| rest.strip_suffix(":floor-breach"))
        .is_some_and(|name| !name.is_empty() && !name.contains(':'))
}

pub(super) fn is_rsi_repair_brief(brief: &str) -> bool {
    brief
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.trim_start_matches('#').trim_start())
        .and_then(|line| line.get(..11))
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("rsi repair:"))
}

pub(super) fn has_open_rsi_repair_task(episodes: &[TaskEpisode], mission_id: i64) -> bool {
    episodes.iter().any(|ep| {
        ep.mission_id == mission_id
            && ep.outcome == EpisodeOutcome::InFlight
            && is_rsi_repair_brief(&ep.brief)
    })
}

pub(super) fn grading_rsi_cooldown_secs(eval: &Value, has_open_rsi_repair: bool) -> i64 {
    let overall_degraded = eval["system_score"]["overall_score"]
        .as_u64()
        .unwrap_or(100)
        < 80;
    let has_floor_breach = eval["rsi_diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|d| d["id"].as_str().is_some_and(is_pillar_floor_breach));
    if !has_open_rsi_repair && (overall_degraded || has_floor_breach) {
        GRADING_RSI_UNRESOLVED_COOLDOWN_SECS
    } else {
        GRADING_RSI_COOLDOWN_SECS
    }
}

pub(super) fn plan_grading_rsi_wakes(
    eval: &Value,
    last_woken_secs: &BTreeMap<String, i64>,
    now: i64,
    cooldown_secs: i64,
) -> Vec<Value> {
    let overall_degraded = eval["system_score"]["overall_score"]
        .as_u64()
        .unwrap_or(100)
        < 80;
    eval["rsi_diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| {
            let id = d["id"].as_str().unwrap_or("");
            if id.is_empty() || id.starts_with("friction:") {
                return false;
            }
            let actionable = is_pillar_floor_breach(id)
                || (overall_degraded
                    && (d["severity"].as_str() == Some("high")
                        || id == "cold-start:evidence-coverage"));
            actionable
                && last_woken_secs
                    .get(id)
                    .is_none_or(|&at| now.saturating_sub(at) >= cooldown_secs)
        })
        .cloned()
        .collect()
}

pub(super) fn format_grading_rsi_wake(eval: &Value, wakes: &[Value]) -> String {
    let sc = &eval["system_score"];
    let cp = sc["clean_pass_score"]
        .as_u64()
        .map_or_else(|| "n/a".into(), |v| format!("{v}%"));
    let pillars = eval
        .get("pillars")
        .filter(|p| p.is_object())
        .map_or_else(String::new, |p| {
            format!(" | {}", crate::grading::pillars::summary_line(p))
        });
    let mut out = format!(
        "[grading-rsi] EffectFirstRouter {}/100 ({}) | clean_pass={cp} sla={}% evidence={}% | \
         bottleneck={}{pillars} ({} signal(s)). Diagnose root cause from task/gate evidence before acting \
         (never blindly disable fast models; use cooldown or scoped Mission #1 repair PR for \
         reversible/code defects; escalate owner-only catalog disable/unlock/billing via \
         \"For the owner:\" with evidence):",
        sc["overall_score"].as_u64().unwrap_or(0),
        sc["grade"].as_str().unwrap_or("unknown"),
        sc["interactive_sla_score"].as_u64().unwrap_or(0),
        sc["evidence_coverage_score"].as_u64().unwrap_or(0),
        eval["loss_attribution"]["primary_bottleneck"]
            .as_str()
            .unwrap_or("none"),
        wakes.len(),
    );
    for d in wakes {
        let _ = write!(
            out,
            "\n- [{}|{}] {} ({}): {} | next: {}",
            d["severity"].as_str().unwrap_or("info"),
            d["blame_bucket"].as_str().unwrap_or("unknown"),
            d["id"].as_str().unwrap_or(""),
            d["target"].as_str().unwrap_or(""),
            d["finding"].as_str().unwrap_or(""),
            d["recommended_action"].as_str().unwrap_or(""),
        );
    }
    out
}

fn step_grading_rsi(
    st: &PostgresStore,
    state: &mut Map<String, Value>,
    now: i64,
    snap_only: bool,
) -> String {
    let iv = env_i64(
        "GRADING_RSI_INTERVAL_SECS",
        "SPAWN_GRADING_RSI_INTERVAL_SECS",
        3_600,
    );
    if iv <= 0 {
        return "disabled".into();
    }
    let last = state
        .get("grading_rsi_last_scan")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if !snap_only && now.saturating_sub(last) < iv {
        return "debounced".into();
    }
    let Ok(lv) = crate::grading::resource_routing::load_live_routing_inputs(st, false) else {
        return "query failed".into();
    };
    if lv.catalog.is_empty() {
        return "no catalog".into();
    }
    let now_ms = now.saturating_mul(1_000);
    let Ok(fr) = crate::grading::system_friction_view_30d(st, &lv.catalog, now_ms) else {
        return "query failed".into();
    };
    let act = st.grading_activity().unwrap_or_default();
    let ctx = crate::grading::evaluator_report::LiveEvalContext::live(
        &fr,
        &act,
        now_ms,
        crate::grading::reprobe_interval_ms(),
    );
    let telemetry =
        crate::grading::telemetry::load_evaluation_telemetry(st, &lv.catalog, now_ms, None);
    let eval = crate::grading::evaluator_report::api_evaluation_live_with_telemetry(
        &lv.catalog,
        &lv.nodes,
        &lv.episodes,
        &lv.prices,
        &ctx,
        &telemetry,
    );
    let overall = eval["system_score"]["overall_score"].as_u64().unwrap_or(0);
    let mut woken: BTreeMap<String, i64> = state
        .get("grading_rsi_last_woken")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let has_open_repair = has_open_rsi_repair_task(&lv.episodes, RSI_REPAIR_MISSION_ID);
    let cooldown_secs = grading_rsi_cooldown_secs(&eval, has_open_repair);
    let wakes = plan_grading_rsi_wakes(&eval, &woken, now, cooldown_secs);
    if snap_only {
        return format!("score={overall}/100 pending={}", wakes.len());
    }
    state.insert("grading_rsi_last_scan".into(), json!(now));
    if wakes.is_empty() {
        return format!("clear (score={overall}/100)");
    }
    let text = format_grading_rsi_wake(&eval, &wakes);
    let target = ("agent_supervisor", "session_supervisor");
    match submit_patrol_input(st, target, &format!("grading-rsi-{now}"), text) {
        Ok(id) => {
            let ids: Vec<_> = wakes
                .iter()
                .filter_map(|w| w["id"].as_str())
                .filter(|s| !s.is_empty())
                .collect();
            woken.extend(ids.iter().map(|&s| (s.to_string(), now)));
            state.insert("grading_rsi_last_woken".into(), json!(woken));
            format!("woke supervisor #{id} ({})", ids.join(","))
        }
        Err(err) => {
            eprintln!("ops-patrol grading-rsi: {err}");
            "submit failed".into()
        }
    }
}

pub(super) const COMPRESS_RSI_COOLDOWN_SECS: i64 = 7 * 24 * 3_600;
const COMPRESS_RSI_MAX_CANDIDATES: usize = 3;

pub(super) fn plan_compress_rsi_wakes(
    report: &Value,
    last_woken_secs: &BTreeMap<String, i64>,
    now: i64,
    cooldown_secs: i64,
) -> Vec<Value> {
    let coupling = &report["coupling"];
    if coupling["compress_history_due"].as_bool() != Some(true) {
        return Vec::new();
    }
    coupling["compress_candidates"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| {
            let module = c["module"].as_str().unwrap_or("");
            !module.is_empty()
                && last_woken_secs
                    .get(module)
                    .is_none_or(|&prev| now.saturating_sub(prev) >= cooldown_secs)
        })
        .take(COMPRESS_RSI_MAX_CANDIDATES)
        .cloned()
        .collect()
}

pub(super) fn format_compress_rsi_wake(report: &Value, wakes: &[Value]) -> String {
    let c = &report["coupling"];
    let win = c["analyzed_commits"].as_u64().unwrap_or(0);
    let cross = c["cross_crate_commits"].as_u64().unwrap_or(0);
    let mut out = format!(
        "[compress-rsi] {} module(s) exceeded coupling/headroom compression triggers \
         (window={win} commits, cross_crate={cross}). Dispatch one scoped zero-behavior-change \
         refactor on Mission #1 (`RSI compress: <module>`) to fold scattered patches into clean \
         abstractions and lower coupling/file-cap ratchets:\n",
        wakes.len()
    );
    for cand in wakes {
        let module = cand["module"].as_str().unwrap_or("unknown");
        let debt = cand["cochange_debt"].as_f64().unwrap_or(0.0);
        let radius = cand["avg_cochange_radius"].as_f64().unwrap_or(0.0);
        let fan_in = cand["fan_in"].as_u64().unwrap_or(0);
        let fan_out = cand["fan_out"].as_u64().unwrap_or(0);
        let headroom = cand["min_headroom"]
            .as_i64()
            .map_or_else(|| "n/a".into(), |h| h.to_string());
        let reasons: Vec<_> = cand["reasons"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let _ = writeln!(
            out,
            "- {module}: debt={debt:.1} radius={radius:.2} fan={fan_in}/{fan_out} \
             headroom={headroom} triggers=[{}]",
            reasons.join(",")
        );
    }
    out
}

pub(super) fn resolve_compress_health_target(
    env_repos: &[PathBuf],
    mission_source: Option<&Path>,
    controller_roots: &[PathBuf],
) -> Option<(PathBuf, Option<PathBuf>)> {
    for repo in env_repos {
        let p = repo.join("scripts/check-code-health.py");
        if p.is_file() {
            return Some((p, None));
        }
    }
    if let Some(src) = mission_source {
        let p = src.join("scripts/check-code-health.py");
        if p.is_file() {
            return Some((p, None));
        }
    }
    let bare_git = mission_source
        .filter(|src| src.join("HEAD").is_file() && src.join("objects").is_dir())
        .map(Path::to_path_buf);
    for root in controller_roots {
        let p = root.join("controllers/spawn/scripts/check-code-health.py");
        if p.is_file() {
            return Some((p, bare_git));
        }
    }
    None
}

fn find_compress_health_target(st: &PostgresStore) -> Option<(PathBuf, Option<PathBuf>)> {
    let env_repos: Vec<PathBuf> = ["SPAWN_COMPRESS_RSI_REPO", "SPAWN_REPO"]
        .into_iter()
        .filter_map(env_value)
        .map(|raw| PathBuf::from(raw.trim()))
        .collect();
    let m_src = st
        .mission_by_id(RSI_REPAIR_MISSION_ID)
        .ok()
        .flatten()
        .and_then(|m1| m1["sources"][0].as_str().map(PathBuf::from));
    let mut ctrl_roots = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        ctrl_roots.push(cwd);
    }
    if let Some(home) = crate::config::home_dir() {
        ctrl_roots.push(home.join(".local/share/spawn-rsi"));
    }
    resolve_compress_health_target(&env_repos, m_src.as_deref(), &ctrl_roots)
}

fn step_compress_rsi(
    st: &PostgresStore,
    state: &mut Map<String, Value>,
    now: i64,
    snap_only: bool,
) -> String {
    let iv = env_i64(
        "COMPRESS_RSI_INTERVAL_SECS",
        "SPAWN_COMPRESS_RSI_INTERVAL_SECS",
        86_400,
    );
    if iv <= 0 {
        return "disabled".into();
    }
    let last = state
        .get("compress_rsi_last_scan")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if !snap_only && now.saturating_sub(last) < iv {
        return "debounced".into();
    }
    let Some((script, git_dir)) = find_compress_health_target(st) else {
        return "no-repo".into();
    };
    let mut cmd = Command::new("python3");
    cmd.args(["-I"]).arg(&script).args(["--coupling", "--json"]);
    if let Some(ref gd) = git_dir {
        cmd.arg("--git-dir").arg(gd);
    }
    let Ok(out) = cmd.output() else {
        return "exec failed".into();
    };
    if !out.status.success() {
        return "probe failed".into();
    }
    let Ok(report) = serde_json::from_slice::<Value>(&out.stdout) else {
        return "parse failed".into();
    };
    let due = report["coupling"]["compress_history_due"]
        .as_bool()
        .unwrap_or(false);
    let mut woken: BTreeMap<String, i64> = state
        .get("compress_rsi_last_woken")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let wakes = plan_compress_rsi_wakes(&report, &woken, now, COMPRESS_RSI_COOLDOWN_SECS);
    if snap_only {
        return format!("due={due} pending={}", wakes.len());
    }
    state.insert("compress_rsi_last_scan".into(), json!(now));
    if wakes.is_empty() {
        return format!("clear (due={due})");
    }
    let text = format_compress_rsi_wake(&report, &wakes);
    let target = ("agent_supervisor", "session_supervisor");
    match submit_patrol_input(st, target, &format!("compress-rsi-{now}"), text) {
        Ok(id) => {
            let mods: Vec<_> = wakes
                .iter()
                .filter_map(|w| w["module"].as_str())
                .filter(|s| !s.is_empty())
                .collect();
            woken.extend(mods.iter().map(|&s| (s.to_string(), now)));
            state.insert("compress_rsi_last_woken".into(), json!(woken));
            format!("woke supervisor #{id} ({})", mods.join(","))
        }
        Err(err) => {
            eprintln!("ops-patrol compress-rsi: {err}");
            "submit failed".into()
        }
    }
}

pub(super) fn run(args: &[String]) -> Result<i32, String> {
    let snap_only = match args {
        [] => false,
        [a] if a == "--snapshot-only" => true,
        _ => return Ok(2),
    };
    let ops_s = env_or("OPS_SESSION", "SPAWN_OPS_SESSION", "session_resident_ops");
    let def_dir = home().join(".local/state/spawn");
    let def_s = def_dir.to_string_lossy();
    let sdir = PathBuf::from(env_or("STATE_DIR", "SPAWN_OPS_STATE_DIR", &def_s));
    let now_s = spawn_core::server_error::now_ms() / 1_000;
    let now = env_i64("OPS_PATROL_NOW_EPOCH", "SPAWN_OPS_NOW_EPOCH", now_s);
    let mut ua = vec!["--user", "is-active"];
    ua.extend(UNITS.split_whitespace());
    let (units, mut disk, mut load) = (cmd_out("systemctl", &ua), String::new(), "no /proc".into());
    for p in ["/", "/tmp"] {
        if let Ok(st) = statvfs(Path::new(p)) {
            let f = st.figures;
            let (u, a, pct) = (gib(f.used_bytes), gib(f.avail_bytes), f.used_pct());
            let _ = writeln!(disk, "{p} used={u} avail={a} ({pct}%)");
        }
    }
    let proc_dir = env_path("PROC_ROOT", PathBuf::from("/proc"));
    if let Some(l) = read_host_load(&proc_dir) {
        let ([a, b, c], cores, mem) = (l.load, l.cores, l.mem_avail_gib);
        load = format!("load {a:.2} {b:.2} {c:.2} ({cores}c) mem {mem:.1}G");
        for s in l.suspects {
            let _ = write!(load, "\n{:.0}% pid={} {} {}", s.pct, s.pid, s.flags, s.comm);
        }
    }
    let sp = sdir.join("ops-patrol.state.json");
    let sn = sdir.join("ops-health-snapshot.txt");
    let raw_st = fs::read_to_string(&sp).unwrap_or_default();
    let mut state: Map<String, Value> = serde_json::from_str(&raw_st).unwrap_or_default();
    let store = open_store().ok();
    // Probe/sync graft first so a freshly fired/cleared graft alert is visible
    // to the alert listing and wake fingerprint on this same tick.
    let graft_txt = step_graft(store.as_ref(), &mut state, snap_only, now);
    let gate_deg_txt = step_gate_degradation(store.as_ref(), snap_only);
    let effect_txt = step_effect_probes(store.as_ref(), snap_only);
    let (db_txt, open_k, res) = match store.as_ref() {
        Some(st) => db_summary(st, &ops_s, now.saturating_mul(1_000)),
        None => (String::new(), vec![], ResidentState::Offline),
    };
    let host_ok = !units.contains("failed");
    let triage =
        super::triage::step_ops_triage(&mut state, &open_k, store.is_some(), host_ok, snap_only);
    let (wake_txt, failed) = match (!snap_only, store.as_ref()) {
        (true, Some(_)) if triage.suppress_ops_wake && !open_k.is_empty() => {
            (format!("suppressed({})", triage.summary), false)
        }
        (true, Some(st)) => step_wake(st, &mut state, &open_k, res, &sn, now),
        _ => ("skipped".into(), false),
    };
    let friction_txt = match (!snap_only, store.as_ref()) {
        (true, Some(st)) => step_friction_rsi(st, &mut state, now),
        _ => "skipped".into(),
    };
    let grading_rsi_txt = match store.as_ref() {
        Some(st) => step_grading_rsi(st, &mut state, now, snap_only),
        None => "no-db".into(),
    };
    let compress_rsi_txt = match store.as_ref() {
        Some(st) => step_compress_rsi(st, &mut state, now, snap_only),
        None => "no-db".into(),
    };
    let ts = time_text(now.saturating_mul(1_000));
    let body = format!(
        "utc: {ts}\n== load ==\n{load}\n== units ==\n{units}\n== disk ==\n{disk}== graft ==\n{graft_txt}\n== gate_degradation ==\n{gate_deg_txt}\n== effect_probes ==\n{effect_txt}\n== jobs ==\n{db_txt}== ops_triage ==\n{}\n== wake ==\n{wake_txt}\n== friction ==\n{friction_txt}\n== grading_rsi ==\n{grading_rsi_txt}\n== compress_rsi ==\n{compress_rsi_txt}\n",
        triage.summary
    );
    atomic_write(&sn, &body)?;
    if !snap_only {
        let out = serde_json::to_string_pretty(&Value::Object(state)).unwrap_or_default() + "\n";
        atomic_write(&sp, &out)?;
    }
    Ok(i32::from(failed))
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    #[test]
    fn wake_debounce_saturates_and_registry_loading_is_bounded() {
        let (fps, timing) = (("a", "a"), (60, 300, i64::MIN)); assert_eq!(decide_wake(i64::MIN, i64::MAX, fps, true, timing, ResidentState::Idle, false), WakeDecision::Skip("debounced"));
        assert_eq!(decide_wake(i64::MAX, i64::MIN, fps, true, timing, ResidentState::Idle, false), WakeDecision::Wake("anomaly"));
        let sc = crate::test_scratch::TestScratch::new("patrol", "registry-git");
        let (src, log, wrapper) = (sc.path().join("src"), sc.path().join("args"), sc.path().join("git.sh")); std::fs::create_dir_all(&src).unwrap();
        let valid = r#"{"schema_version":1,"initiative_id":"i","boundary":{"project_name":"p","description":"d","included_categories":["code"],"exclusions":[]},"features":[]}"#;
        std::fs::write(&wrapper, format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '%s' '{}'\n", log.display(), valid)).unwrap();
        std::fs::set_permissions(&wrapper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let (baseline, mission) = ("a".repeat(40), json!({"sources": [src.to_str().unwrap()]}));
        crate::sources::set_test_git_bin(Some(wrapper.clone())); assert!(load_cross_repo_registry(&mission, &baseline).unwrap().features.is_empty()); crate::sources::set_test_git_bin(None);
        let logged = std::fs::read_to_string(&log).unwrap(); for want in ["core.fsmonitor=false", "core.hooksPath=/dev/null", "core.attributesFile=/dev/null", &format!("{baseline}:docs/feature-map/registry.json")] { assert!(logged.lines().any(|line| line == want), "missing {want}"); }
        std::fs::write(&wrapper, "#!/bin/sh\ndd if=/dev/zero bs=1048576 count=17 2>/dev/null\n").unwrap();
        crate::sources::set_test_git_bin(Some(wrapper)); assert!(load_cross_repo_registry(&mission, &baseline).is_none()); crate::sources::set_test_git_bin(None);
        let (outside, dir) = (sc.path().join("outside.json"), sc.path().join("linked")); std::fs::write(&outside, valid).unwrap();
        std::fs::create_dir_all(dir.join("docs/feature-map")).unwrap(); std::os::unix::fs::symlink(&outside, dir.join("docs/feature-map/registry.json")).unwrap();
        assert!(load_cross_repo_registry(&json!({"sources": [dir.to_str().unwrap()]}), &baseline).is_none());
    }
}
