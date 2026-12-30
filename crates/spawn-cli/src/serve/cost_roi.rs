//! Standing automated Token ROI & micro-bloat analysis snapshot (`#/cost?tab=roi`).
//! Closed ADT validated on ingest/read; atomic `0600` persistence (<= 256 KiB), redacted,
//! with a 30-day rolling daily history merge persisted beside `latest.json`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tiny_http::{Method, Request};

use super::auth_token::constant_time_eq;
use super::ui_eval::{read_bounded_file, redact_value};
use super::{BAD_REQUEST, header, json_response};
use crate::config::{env_value, read_token_file};

const REPORT_PATH_ENV: &str = "SPAWN_COST_ROI_REPORT_PATH";
const TOKEN_FILE_ENV: &str = "SPAWN_COST_ROI_TOKEN_FILE";
const MAX_FILE_BYTES: usize = 256 * 1024;
const MAX_HISTORY_BYTES: usize = 32 * 1024;
const MAX_LIST_ITEMS: usize = 24;
const MAX_CASE_ITEMS: usize = 8;
const MAX_HISTORY_DAYS: usize = 30;
static WRITE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub(super) enum RoiHealth {
    Healthy {},
    Watch { alerts: u16 },
    Alert { alerts: u16 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub(super) enum RoiTier {
    High {},
    Medium {},
    Low {},
    Overhead {},
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub(super) enum ModelCostTier {
    Free {},
    CheapPlan {},
    ScarceQuota {},
    HighMult {},
    Retired {},
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RoiCaseRef {
    pub title: String,
    pub model: String,
    pub tokens: u64,
    pub calls: u32,
    pub role_tag: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RoiDirectionRow {
    pub id: String,
    pub label: String,
    pub threads: u32,
    pub total_tokens: u64,
    pub free_cheap_tokens: u64,
    pub scarce_tokens: u64,
    pub ark_weighted_tokens: u64,
    pub merged_prs: u32,
    pub tokens_per_pr: u64,
    pub roi_tier: RoiTier,
    pub model_mix: String,
    pub top_cases: Vec<RoiCaseRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RoiModelRow {
    pub model: String,
    pub channel: String,
    pub tier: ModelCostTier,
    pub multiplier_x10: u16,
    pub threads: u32,
    pub calls: u32,
    pub total_tokens: u64,
    pub ark_weighted_tokens: u64,
    pub share_pct: u8,
    pub ark_share_pct: u8,
    pub top_directions: String,
    pub top_cases: Vec<RoiCaseRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RoiArchetypeRow {
    pub code: String,
    pub label: String,
    pub threads: u32,
    pub free_cheap_tokens: u64,
    pub scarce_tokens: u64,
    pub ark_weighted_tokens: u64,
    pub top_case: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RoiMarathonAlert {
    pub title: String,
    pub direction: String,
    pub model: String,
    pub total_tokens: u64,
    pub calls: u32,
    pub avg_ctx_k: u32,
    pub pct_over_200k: u8,
    pub human_msgs: u32,
    pub wake_msgs: u32,
    pub node: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RoiGpt62Split {
    pub total_threads: u32,
    pub total_raw_tokens: u64,
    pub total_ark_weighted: u64,
    pub micro_review_pct: u8,
    pub hard_p0_pct: u8,
    pub routine_misuse_pct: u8,
    pub cases: Vec<RoiCaseRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RoiModelBench {
    pub repo: String,
    pub task_kind: String,
    pub model: String,
    pub samples: u32,
    pub median_tokens: u64,
    pub median_calls: u32,
    pub median_ark_weighted: u64,
    pub pass_pct: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RoiToolBloatCase {
    pub title: String,
    pub direction: String,
    pub model: String,
    pub total_tokens: u64,
    pub calls: u32,
    pub read_cmds: u32,
    pub dup_cmds: u32,
    pub stdout_kb: u32,
    pub pattern: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RoiHistoryPoint {
    pub day: String,
    pub matched_tokens: u64,
    pub free_pct: u8,
    pub gpt62_raw_tokens: u64,
    pub gpt62_misuse_pct: u8,
    pub marathons: u16,
    pub tool_bloat: u16,
    pub merged_prs: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RoiWindowReport {
    pub health: RoiHealth,
    pub summary: String,
    pub matched_tokens: u64,
    pub threads_analyzed: u32,
    pub match_rate_pct: u8,
    pub total_merged_prs: u32,
    pub free_cheap_tokens: u64,
    pub scarce_tokens: u64,
    pub ark_weighted_tokens: u64,
    pub models: Vec<RoiModelRow>,
    pub directions: Vec<RoiDirectionRow>,
    pub archetypes: Vec<RoiArchetypeRow>,
    pub marathons: Vec<RoiMarathonAlert>,
    pub gpt62: RoiGpt62Split,
    pub model_bench: Vec<RoiModelBench>,
    pub tool_bloat: Vec<RoiToolBloatCase>,
    pub actions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CostRoiSnapshot {
    pub generated_at_ms: i64,
    pub analyzer_version: String,
    pub sources: Vec<String>,
    pub health: RoiHealth,
    pub summary: String,
    pub daily_trend: Vec<RoiHistoryPoint>,
    pub window_7d: RoiWindowReport,
    pub window_24h: RoiWindowReport,
}

fn env_nonempty(k: &str) -> Option<String> {
    env_value(k).filter(|v| !v.trim().is_empty())
}

fn valid_day(day: &str) -> bool {
    let b = day.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && [0, 1, 2, 3, 5, 6, 8, 9]
            .into_iter()
            .all(|i| b[i].is_ascii_digit())
}

fn validate_health(label: &str, h: &RoiHealth) -> Result<(), String> {
    if matches!(
        h,
        RoiHealth::Watch { alerts: 0 } | RoiHealth::Alert { alerts: 0 }
    ) {
        return Err(format!(
            "{BAD_REQUEST}cost-roi {label}: non-healthy status requires alerts > 0"
        ));
    }
    Ok(())
}

fn validate_window(label: &str, w: &RoiWindowReport) -> Result<(), String> {
    let bad = |msg: &str| Err(format!("{BAD_REQUEST}cost-roi {label}: {msg}"));
    validate_health(label, &w.health)?;
    if w.summary.trim().is_empty() {
        return bad("summary required");
    }
    if w.match_rate_pct > 100 {
        return bad("match_rate_pct > 100");
    }
    if w.free_cheap_tokens.saturating_add(w.scarce_tokens) > w.matched_tokens.saturating_add(1024) {
        return bad("free_cheap + scarce exceeds matched_tokens");
    }
    let g = &w.gpt62;
    if u16::from(g.micro_review_pct) + u16::from(g.hard_p0_pct) + u16::from(g.routine_misuse_pct)
        > 101
    {
        return bad("gpt62 split percentages exceed 100");
    }
    let lens = [
        w.models.len(),
        w.directions.len(),
        w.archetypes.len(),
        w.marathons.len(),
        w.model_bench.len(),
        w.tool_bloat.len(),
        w.actions.len(),
    ];
    if lens.into_iter().any(|n| n > MAX_LIST_ITEMS)
        || g.cases.len() > MAX_CASE_ITEMS
        || w.directions
            .iter()
            .any(|d| d.top_cases.len() > MAX_CASE_ITEMS)
        || w.models.iter().any(|m| m.top_cases.len() > MAX_CASE_ITEMS)
    {
        return bad("list exceeds item bound");
    }
    if w.marathons.iter().any(|m| m.pct_over_200k > 100)
        || w.model_bench.iter().any(|b| b.pass_pct > 100)
        || w.models
            .iter()
            .any(|m| m.share_pct > 100 || m.ark_share_pct > 100)
    {
        return bad("percentage field > 100");
    }
    Ok(())
}

pub(super) fn validate(snap: &CostRoiSnapshot) -> Result<(), String> {
    if snap.analyzer_version.trim().is_empty() || snap.summary.trim().is_empty() {
        return Err(format!(
            "{BAD_REQUEST}cost-roi: analyzer_version and summary required"
        ));
    }
    if snap.sources.len() > MAX_LIST_ITEMS || snap.daily_trend.len() > MAX_HISTORY_DAYS {
        return Err(format!("{BAD_REQUEST}cost-roi: list exceeds bound"));
    }
    validate_health("top", &snap.health)?;
    for pt in &snap.daily_trend {
        if !valid_day(&pt.day) || pt.free_pct > 100 || pt.gpt62_misuse_pct > 100 {
            return Err(format!("{BAD_REQUEST}cost-roi: invalid daily_trend point"));
        }
    }
    validate_window("7d", &snap.window_7d)?;
    validate_window("24h", &snap.window_24h)
}

fn merge_history(
    path: &Path,
    incoming: &[RoiHistoryPoint],
) -> Result<Vec<RoiHistoryPoint>, String> {
    let hist_path = path.with_file_name("history.json");
    let mut by_day: BTreeMap<String, RoiHistoryPoint> = BTreeMap::new();
    if let Some(bytes) = read_bounded_file(&hist_path, MAX_HISTORY_BYTES)
        && let Ok(existing) = serde_json::from_slice::<Vec<RoiHistoryPoint>>(&bytes)
    {
        for pt in existing {
            if valid_day(&pt.day) && pt.free_pct <= 100 && pt.gpt62_misuse_pct <= 100 {
                by_day.insert(pt.day.clone(), pt);
            }
        }
    }
    for pt in incoming {
        by_day.insert(pt.day.clone(), pt.clone());
    }
    while by_day.len() > MAX_HISTORY_DAYS {
        let Some(oldest) = by_day.keys().next().cloned() else {
            break;
        };
        by_day.remove(&oldest);
    }
    let merged: Vec<RoiHistoryPoint> = by_day.into_values().collect();
    if !merged.is_empty() {
        let raw =
            serde_json::to_vec(&merged).map_err(|e| format!("encode cost-roi history: {e}"))?;
        if raw.len() <= MAX_HISTORY_BYTES {
            super::hardware::write_atomic_0600(&hist_path, &raw)
                .map_err(|e| format!("write cost-roi history: {e}"))?;
        }
    }
    Ok(merged)
}

pub(super) fn report_path() -> PathBuf {
    if let Some(p) = env_nonempty(REPORT_PATH_ENV) {
        return PathBuf::from(p);
    }
    let base = env_nonempty("SPAWN_STATE_DIR")
        .or_else(|| env_nonempty("XDG_STATE_HOME").map(|p| format!("{p}/spawn")))
        .or_else(|| env_nonempty("HOME").map(|h| format!("{h}/.local/state/spawn")))
        .unwrap_or_else(|| "/tmp/spawn-state".to_string());
    PathBuf::from(base).join("cost-roi").join("latest.json")
}

pub(super) fn report_mtime_ns() -> i64 {
    fs::metadata(report_path())
        .and_then(|m| m.modified())
        .ok()
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

pub(super) fn ingest_bytes(bytes: &[u8], path: &Path) -> Result<CostRoiSnapshot, String> {
    if bytes.len() > MAX_FILE_BYTES {
        return Err(format!(
            "{BAD_REQUEST}cost-roi report exceeds {MAX_FILE_BYTES} bytes"
        ));
    }
    let mut value: Value = serde_json::from_slice(bytes)
        .map_err(|e| format!("{BAD_REQUEST}invalid cost-roi snapshot: {e}"))?;
    redact_value(&mut value);
    let mut snap: CostRoiSnapshot = serde_json::from_value(value)
        .map_err(|e| format!("{BAD_REQUEST}invalid cost-roi snapshot: {e}"))?;
    validate(&snap)?;
    let _guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        super::hardware::ensure_owned_private_dir(parent)
            .map_err(|e| format!("prepare cost-roi dir: {e}"))?;
    }
    snap.daily_trend = merge_history(path, &snap.daily_trend)?;
    let encoded = serde_json::to_vec(&snap).map_err(|e| format!("encode cost-roi report: {e}"))?;
    if encoded.len() > MAX_FILE_BYTES {
        return Err(format!(
            "{BAD_REQUEST}cost-roi report exceeds {MAX_FILE_BYTES} bytes"
        ));
    }
    super::hardware::write_atomic_0600(path, &encoded)
        .map_err(|e| format!("write cost-roi report: {e}"))?;
    super::answers::ANSWERS.forget("/api/cost");
    Ok(snap)
}

pub(super) fn load_snapshot(path: &Path) -> Option<CostRoiSnapshot> {
    let snap: CostRoiSnapshot =
        serde_json::from_slice(&read_bounded_file(path, MAX_FILE_BYTES)?).ok()?;
    validate(&snap).ok()?;
    Some(snap)
}

pub(super) fn snapshot_json() -> Value {
    load_snapshot(&report_path())
        .and_then(|s| serde_json::to_value(s).ok())
        .unwrap_or(Value::Null)
}

fn has_valid_ingest_token(request: &Request) -> bool {
    if super::graft_monitor::has_valid_ingest_token(request) {
        return true;
    }
    let expected = env_nonempty(TOKEN_FILE_ENV)
        .filter(|raw| Path::new(raw.trim()).is_absolute())
        .and_then(|raw| read_token_file(TOKEN_FILE_ENV, Path::new(raw.trim())).ok());
    let given = header(request, "Authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    matches!((expected, given), (Some(e), Some(g)) if constant_time_eq(g.as_bytes(), e.as_bytes()))
}

pub(super) fn pre_session_handler(
    path: &str,
    request: &Request,
) -> Option<fn(Request) -> Result<(), String>> {
    (path == "/api/cost/roi"
        && request.method() == &Method::Post
        && has_valid_ingest_token(request))
    .then_some(respond_ingest)
}

pub(super) fn ingest_request(request: &mut Request) -> Result<(u16, Value), (u16, String)> {
    if super::request_connection_upgrade(request) {
        return Err((400, format!("{BAD_REQUEST}upgrade cannot carry body")));
    }
    let too_big = || {
        (
            413,
            format!("{BAD_REQUEST}cost-roi report exceeds {MAX_FILE_BYTES} bytes"),
        )
    };
    let limit = match request.body_length() {
        Some(len) if len > MAX_FILE_BYTES => return Err(too_big()),
        Some(len) => u64::try_from(len).unwrap_or(u64::MAX),
        None => u64::try_from(MAX_FILE_BYTES).unwrap_or(u64::MAX) + 1,
    };
    let mut body = Vec::new();
    request
        .as_reader()
        .take(limit)
        .read_to_end(&mut body)
        .map_err(|e| (400, format!("{BAD_REQUEST}read body: {e}")))?;
    if body.len() > MAX_FILE_BYTES {
        return Err(too_big());
    }
    let snap = ingest_bytes(&body, &report_path())
        .map_err(|e| (if e.starts_with(BAD_REQUEST) { 400 } else { 500 }, e))?;
    Ok((
        200,
        json!({
            "ok": true,
            "generated_at_ms": snap.generated_at_ms,
            "threads_7d": snap.window_7d.threads_analyzed,
            "threads_24h": snap.window_24h.threads_analyzed,
            "history_days": snap.daily_trend.len(),
        }),
    ))
}

pub(super) fn respond_ingest(mut request: Request) -> Result<(), String> {
    let (status, value) = match ingest_request(&mut request) {
        Ok(pair) => pair,
        Err((code, msg)) => (code, json!({"error": msg})),
    };
    request
        .respond(json_response(status, &value))
        .map_err(|e| e.to_string())
}

#[cfg(test)]
#[path = "cost_roi_tests.rs"]
mod tests;
