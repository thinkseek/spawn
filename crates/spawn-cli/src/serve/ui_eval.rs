//! Cross-project Web & UI evaluation snapshot ingest (`#/grading` panel).
//!
//! Closed anti-inflation ADT per `01-taste/ui-craft.tree.md::12`: L1 verdict is
//! gate-only (never a `0..100` score); score never exceeds its ceiling. One
//! atomic `0600` file capped at 256 KiB; free text is credential-redacted.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::redact::redact;
use tiny_http::{Header, Method, Request, Response};

use super::auth_token::constant_time_eq;
use super::{BAD_REQUEST, header, json_response};
use crate::config::{env_value, read_token_file};

const REPORT_PATH_ENV: &str = "SPAWN_UI_EVAL_REPORT_PATH";
const TELEMETRY_PATH_ENV: &str = "SPAWN_UI_TELEMETRY_PATH";
const TELEMETRY_ALLOW_LOCALHOST_ENV: &str = "SPAWN_UI_TELEMETRY_ALLOW_LOCALHOST";
const TOKEN_FILE_ENV: &str = "SPAWN_UI_EVAL_TOKEN_FILE";
const MAX_FILE_BYTES: usize = 256 * 1024;
const MAX_BEACON_BYTES: usize = 2048;
const MAX_TELEMETRY_FILE_BYTES: usize = 128 * 1024;
const MAX_SAMPLES_PER_PROJECT: usize = 120;
const TELEMETRY_RATE_LIMIT_PER_MIN: usize = 120;
const ALLOWED_PROJECTS: &[&str] = &["spawn", "pa", "creator", "graft", "chenllm.com"];

static WRITE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
static TELEMETRY_RATE: LazyLock<Mutex<VecDeque<Instant>>> =
    LazyLock::new(|| Mutex::new(VecDeque::new()));

/// Pure L1 gate verdict: defect count only, never a score.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub(super) enum UiGateVerdict {
    Pass {},
    Warn { count: u32 },
    Veto { redline: String, view: String },
}

/// Zero-based craft grade bands (95..100 reserved for human benchmarks).
#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub(super) enum UiEvalGrade {
    L0_Broken {},
    L1_Functional {},
    L2_Clear {},
    L3_Crafted {},
    L4_Signature {},
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct L1Counts {
    pub veto: u32,
    pub warn: u32,
    pub pass: u32,
}

/// Six zero-based axes, each empirically scored `0..=5`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UiEvalAxes {
    pub hierarchy_signal: u8,
    pub rhythm_optical: u8,
    pub feel_ergonomics: u8,
    pub type_surface: u8,
    pub mobile_resilience: u8,
    pub benchmark_fit: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProjectUiEval {
    pub project: String,
    pub target_url: String,
    pub evaluated_commit: String,
    pub views_checked: u32,
    pub l1_verdict: UiGateVerdict,
    pub l1_counts: L1Counts,
    pub score: u8,
    pub ceiling_cap: u8,
    pub ceiling_reason: String,
    pub grade: UiEvalGrade,
    pub axes: UiEvalAxes,
    pub top_bottleneck: String,
    pub next_upgrade: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UiEvalSnapshot {
    pub generated_at_ms: i64,
    pub evaluator_version: String,
    pub projects: Vec<ProjectUiEval>,
}

fn env_nonempty(k: &str) -> Option<String> {
    env_value(k).filter(|v| !v.trim().is_empty())
}

pub(super) fn redact_value(v: &mut Value) {
    match v {
        Value::String(s) => *s = redact(s),
        Value::Array(a) => a.iter_mut().for_each(redact_value),
        Value::Object(o) => o.values_mut().for_each(redact_value),
        _ => {}
    }
}

/// Anti-inflation ratchet: `score <= ceiling_cap <= 100`, `score <= 94`,
/// verdict/count agreement, grade band match, and `http(s)` target URLs.
pub(super) fn validate(snap: &UiEvalSnapshot) -> Result<(), String> {
    for p in &snap.projects {
        let bad = |msg: &str| Err(format!("{BAD_REQUEST}{}: {msg}", p.project));
        let a = &p.axes;
        let (v, w) = (p.l1_counts.veto, p.l1_counts.warn);
        let verdict_ok = match &p.l1_verdict {
            UiGateVerdict::Pass {} => v == 0 && w == 0,
            UiGateVerdict::Warn { count } => v == 0 && *count > 0 && *count == w,
            UiGateVerdict::Veto { .. } => v > 0,
        };
        let band_ok = matches!(
            (&p.grade, p.score),
            (UiEvalGrade::L0_Broken {}, 0..=39)
                | (UiEvalGrade::L1_Functional {}, 40..=59)
                | (UiEvalGrade::L2_Clear {}, 60..=74)
                | (UiEvalGrade::L3_Crafted {}, 75..=84)
                | (UiEvalGrade::L4_Signature {}, 85..=94)
        );
        let url_ok = p.target_url.is_empty()
            || p.target_url.starts_with("https://")
            || p.target_url.starts_with("http://");
        let axes = [
            a.hierarchy_signal,
            a.rhythm_optical,
            a.feel_ergonomics,
            a.type_surface,
            a.mobile_resilience,
            a.benchmark_fit,
        ];
        if p.score > 94 || p.ceiling_cap > 100 || p.score > p.ceiling_cap {
            return bad("invalid score/ceiling_cap");
        }
        if !verdict_ok {
            return bad("l1_verdict disagrees with l1_counts");
        }
        if !band_ok {
            return bad("grade disagrees with score band");
        }
        if !url_ok {
            return bad("target_url must be http(s)");
        }
        if (v > 0 && p.ceiling_cap > 49) || (w > 0 && p.ceiling_cap > 69) {
            return bad("ceiling exceeds L1 defect cap");
        }
        if axes.iter().any(|x| *x > 5) {
            return bad("axes must be 0..=5");
        }
    }
    Ok(())
}

pub(super) fn report_mtime_ns() -> i64 {
    let mtime = |p: PathBuf| {
        fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
    };
    mtime(report_path()).max(mtime(telemetry_path()))
}

pub(super) fn report_path() -> PathBuf {
    if let Some(p) = env_nonempty(REPORT_PATH_ENV) {
        return PathBuf::from(p);
    }
    let base = env_nonempty("SPAWN_STATE_DIR")
        .or_else(|| env_nonempty("XDG_STATE_HOME").map(|p| format!("{p}/spawn")))
        .or_else(|| env_nonempty("HOME").map(|h| format!("{h}/.local/state/spawn")))
        .unwrap_or_else(|| "/tmp/spawn-state".to_string());
    PathBuf::from(base).join("ui-eval").join("latest.json")
}

/// Parse, redact, ratchet-check and atomically persist one report.
pub(super) fn ingest_bytes(bytes: &[u8], path: &Path) -> Result<UiEvalSnapshot, String> {
    if bytes.len() > MAX_FILE_BYTES {
        return Err(format!(
            "{BAD_REQUEST}ui-eval report exceeds {MAX_FILE_BYTES} bytes"
        ));
    }
    let mut value: Value = serde_json::from_slice(bytes)
        .map_err(|e| format!("{BAD_REQUEST}invalid ui-eval snapshot: {e}"))?;
    redact_value(&mut value);
    let snap: UiEvalSnapshot = serde_json::from_value(value)
        .map_err(|e| format!("{BAD_REQUEST}invalid ui-eval snapshot: {e}"))?;
    validate(&snap)?;
    let encoded = serde_json::to_vec(&snap).map_err(|e| format!("encode ui-eval report: {e}"))?;
    if encoded.len() > MAX_FILE_BYTES {
        return Err(format!(
            "{BAD_REQUEST}ui-eval report exceeds {MAX_FILE_BYTES} bytes"
        ));
    }
    let _guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        super::hardware::ensure_owned_private_dir(parent)
            .map_err(|e| format!("prepare ui-eval dir: {e}"))?;
    }
    super::hardware::write_atomic_0600(path, &encoded)
        .map_err(|e| format!("write ui-eval report: {e}"))?;
    super::answers::ANSWERS.forget("/api/grading");
    Ok(snap)
}

pub(super) fn read_bounded_file(path: &Path, max: usize) -> Option<Vec<u8>> {
    let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
        .bits()
        .cast_signed();
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > max as u64 {
        return None;
    }
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(max));
    file.take(max as u64 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= max).then_some(bytes)
}

/// Missing, symlinked, oversized or invalid reports read as `None`.
pub(super) fn load_snapshot(path: &Path) -> Option<UiEvalSnapshot> {
    let bytes = read_bounded_file(path, MAX_FILE_BYTES)?;
    let snap: UiEvalSnapshot = serde_json::from_slice(&bytes).ok()?;
    validate(&snap).ok()?;
    Some(snap)
}

pub(super) fn snapshot_json() -> Value {
    load_snapshot(&report_path())
        .and_then(|s| serde_json::to_value(s).ok())
        .unwrap_or(Value::Null)
}

/// Pre-session token ingest predicate (`SPAWN_UI_EVAL_TOKEN_FILE` or the shared
/// Graft monitor token); lets the write-only reporter bypass browser auth.
pub(super) fn token_ingest(path: &str, request: &Request) -> bool {
    path == "/api/grading/ui-eval"
        && request.method() == &tiny_http::Method::Post
        && has_valid_ingest_token(request)
}

pub(super) fn has_token_or_graft(request: &Request, token_file_env: &str) -> bool {
    if super::graft_monitor::has_valid_ingest_token(request) {
        return true;
    }
    let expected = env_nonempty(token_file_env)
        .filter(|raw| Path::new(raw.trim()).is_absolute())
        .and_then(|raw| read_token_file(token_file_env, Path::new(raw.trim())).ok());
    let given = header(request, "Authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    matches!((expected, given), (Some(e), Some(g)) if constant_time_eq(g.as_bytes(), e.as_bytes()))
}

pub(super) fn read_bounded_body(
    request: &mut Request,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, (u16, String)> {
    if super::request_connection_upgrade(request) {
        return Err((400, format!("{BAD_REQUEST}upgrade cannot carry body")));
    }
    let too_big = || {
        (
            413,
            format!("{BAD_REQUEST}{label} exceeds {max_bytes} bytes"),
        )
    };
    let limit = match request.body_length() {
        Some(len) if len > max_bytes => return Err(too_big()),
        Some(len) => u64::try_from(len).unwrap_or(u64::MAX),
        None => u64::try_from(max_bytes).unwrap_or(u64::MAX) + 1,
    };
    let mut body = Vec::new();
    request
        .as_reader()
        .take(limit)
        .read_to_end(&mut body)
        .map_err(|e| (400, format!("{BAD_REQUEST}read body: {e}")))?;
    if body.len() > max_bytes {
        return Err(too_big());
    }
    Ok(body)
}

/// Write-only ingest token: the shared Graft monitor token (`..._TOKEN_FILE` /
/// inline) or the UI-eval-specific file/inline token; same shape as monitor.
pub(super) fn has_valid_ingest_token(request: &Request) -> bool {
    has_token_or_graft(request, TOKEN_FILE_ENV)
}

pub(super) fn ingest_request(request: &mut Request) -> Result<(u16, Value), (u16, String)> {
    let body = read_bounded_body(request, MAX_FILE_BYTES, "ui-eval report")?;
    let snap = ingest_bytes(&body, &report_path())
        .map_err(|e| (if e.starts_with(BAD_REQUEST) { 400 } else { 500 }, e))?;
    Ok((
        200,
        json!({"ok": true, "projects": snap.projects.len(), "generated_at_ms": snap.generated_at_ms}),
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

// ---------- L3 Real-User UI Telemetry (origin-gated, bounded ring buffer) ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RumBeacon {
    pub project: String,
    pub route: String,
    pub viewport: String,
    #[serde(default)]
    pub lcp_ms: Option<u32>,
    #[serde(default)]
    pub cls_x1000: Option<u32>,
    #[serde(default)]
    pub inp_ms: Option<u32>,
    #[serde(default)]
    pub font_ms: Option<u32>,
    #[serde(default)]
    pub js_errors: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RumSample {
    at_ms: i64,
    route: String,
    viewport: String,
    lcp_ms: Option<u32>,
    cls_x1000: Option<u32>,
    inp_ms: Option<u32>,
    font_ms: Option<u32>,
    js_errors: u16,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RumStore {
    updated_at_ms: i64,
    samples: BTreeMap<String, Vec<RumSample>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct RumProjectSummary {
    pub project: String,
    pub samples: usize,
    pub p75_lcp_ms: Option<u32>,
    pub p75_cls: Option<f64>,
    pub p75_inp_ms: Option<u32>,
    pub p75_font_ms: Option<u32>,
    pub error_rate: f64,
    pub last_seen_ms: i64,
    pub l3_telemetry_pass: bool,
}

pub(super) fn telemetry_path() -> PathBuf {
    env_nonempty(TELEMETRY_PATH_ENV).map_or_else(
        || report_path().with_file_name("telemetry.json"),
        PathBuf::from,
    )
}

enum TelemetryOrigin {
    Bound(&'static str),
    AnyLocal {},
}

fn origin_allowed_project(origin: &str) -> Option<TelemetryOrigin> {
    match origin.trim() {
        "https://chenllm.com" | "https://www.chenllm.com" | "https://linux.chenllm.com" => {
            Some(TelemetryOrigin::Bound("chenllm.com"))
        }
        "https://spawn.chenllm.com" => Some(TelemetryOrigin::Bound("spawn")),
        "https://graft.chenllm.com" => Some(TelemetryOrigin::Bound("graft")),
        "https://pa.chenllm.com" => Some(TelemetryOrigin::Bound("pa")),
        "https://creator.chenllm.com" => Some(TelemetryOrigin::Bound("creator")),
        other
            if env_nonempty(TELEMETRY_ALLOW_LOCALHOST_ENV).as_deref() == Some("1")
                && (other.starts_with("http://127.0.0.1:")
                    || other.starts_with("http://localhost:")) =>
        {
            Some(TelemetryOrigin::AnyLocal {})
        }
        _ => None,
    }
}

fn allow_telemetry_rate() -> bool {
    let mut ring = TELEMETRY_RATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = Instant::now();
    while ring
        .front()
        .is_some_and(|t| now.duration_since(*t) > Duration::from_mins(1))
    {
        ring.pop_front();
    }
    if ring.len() >= TELEMETRY_RATE_LIMIT_PER_MIN {
        return false;
    }
    ring.push_back(now);
    true
}

fn load_rum_store(path: &Path) -> RumStore {
    read_bounded_file(path, MAX_TELEMETRY_FILE_BYTES)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub(super) fn ingest_beacon_bytes(
    bytes: &[u8],
    origin: &str,
    path: &Path,
) -> Result<RumProjectSummary, (u16, String)> {
    let expected = origin_allowed_project(origin)
        .ok_or_else(|| (403, format!("{BAD_REQUEST}disallowed telemetry origin")))?;
    if bytes.len() > MAX_BEACON_BYTES {
        return Err((
            413,
            format!("{BAD_REQUEST}ui-telemetry beacon exceeds {MAX_BEACON_BYTES} bytes"),
        ));
    }
    let b: RumBeacon = serde_json::from_slice(bytes).map_err(|e| {
        (
            400,
            format!("{BAD_REQUEST}invalid ui-telemetry beacon: {e}"),
        )
    })?;
    if !ALLOWED_PROJECTS.contains(&b.project.as_str()) {
        return Err((400, format!("{BAD_REQUEST}unknown telemetry project")));
    }
    if matches!(expected, TelemetryOrigin::Bound(bound) if b.project != bound) {
        return Err((
            403,
            format!("{BAD_REQUEST}telemetry project does not match origin"),
        ));
    }
    if !matches!(b.viewport.as_str(), "desktop" | "mobile") {
        return Err((400, format!("{BAD_REQUEST}invalid telemetry viewport")));
    }
    let route: String = redact(&b.route)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '#' | '-' | '_' | ':' | '.'))
        .take(64)
        .collect();
    let at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0);
    let sample = RumSample {
        at_ms,
        route: if route.is_empty() { "/".into() } else { route },
        viewport: b.viewport,
        lcp_ms: b.lcp_ms.map(|v| v.min(60_000)),
        cls_x1000: b.cls_x1000.map(|v| v.min(10_000)),
        inp_ms: b.inp_ms.map(|v| v.min(60_000)),
        font_ms: b.font_ms.map(|v| v.min(30_000)),
        js_errors: b.js_errors.min(100),
    };
    let _guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut store = load_rum_store(path);
    store.updated_at_ms = at_ms;
    let bucket = store.samples.entry(b.project.clone()).or_default();
    bucket.push(sample);
    if bucket.len() > MAX_SAMPLES_PER_PROJECT {
        bucket.drain(0..(bucket.len() - MAX_SAMPLES_PER_PROJECT));
    }
    let summary = summarize_project(&b.project, bucket);
    let encoded =
        serde_json::to_vec(&store).map_err(|e| (500, format!("encode ui-telemetry: {e}")))?;
    if encoded.len() > MAX_TELEMETRY_FILE_BYTES {
        return Err((
            500,
            format!("ui-telemetry store exceeds {MAX_TELEMETRY_FILE_BYTES} bytes"),
        ));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        super::hardware::ensure_owned_private_dir(parent)
            .map_err(|e| (500, format!("prepare ui-telemetry dir: {e}")))?;
    }
    super::hardware::write_atomic_0600(path, &encoded)
        .map_err(|e| (500, format!("write ui-telemetry: {e}")))?;
    super::answers::ANSWERS.forget("/api/grading");
    Ok(summary)
}

fn p75(mut vals: Vec<u32>) -> Option<u32> {
    if vals.is_empty() {
        return None;
    }
    vals.sort_unstable();
    vals.get(((vals.len() - 1) * 3) / 4).copied()
}

fn summarize_project(project: &str, samples: &[RumSample]) -> RumProjectSummary {
    let n = samples.len();
    let p75_lcp_ms = p75(samples.iter().filter_map(|s| s.lcp_ms).collect());
    let p75_cls =
        p75(samples.iter().filter_map(|s| s.cls_x1000).collect()).map(|v| f64::from(v) / 1000.0);
    let p75_inp_ms = p75(samples.iter().filter_map(|s| s.inp_ms).collect());
    let p75_font_ms = p75(samples.iter().filter_map(|s| s.font_ms).collect());
    let errored =
        u32::try_from(samples.iter().filter(|s| s.js_errors > 0).count()).unwrap_or(u32::MAX);
    let total = u32::try_from(n).unwrap_or(u32::MAX);
    let error_rate = if total == 0 {
        0.0
    } else {
        ((f64::from(errored) / f64::from(total)) * 10_000.0).round() / 10_000.0
    };
    let last_seen_ms = samples.iter().map(|s| s.at_ms).max().unwrap_or(0);
    let l3_telemetry_pass = n >= 1
        && p75_lcp_ms.is_some_and(|v| v <= 2500)
        && p75_cls.is_some_and(|v| v <= 0.1)
        && p75_inp_ms.is_none_or(|v| v <= 200)
        && error_rate <= 0.02;
    RumProjectSummary {
        project: project.to_string(),
        samples: n,
        p75_lcp_ms,
        p75_cls,
        p75_inp_ms,
        p75_font_ms,
        error_rate,
        last_seen_ms,
        l3_telemetry_pass,
    }
}

pub(super) fn telemetry_summary_json_from(path: &Path) -> Value {
    let store = load_rum_store(path);
    let projects: serde_json::Map<String, Value> = ALLOWED_PROJECTS
        .iter()
        .filter_map(|&name| {
            let bucket = store.samples.get(name).filter(|b| !b.is_empty())?;
            Some((
                name.to_string(),
                serde_json::to_value(summarize_project(name, bucket)).ok()?,
            ))
        })
        .collect();
    json!({ "updated_at_ms": store.updated_at_ms, "projects": projects })
}

pub(super) fn telemetry_summary_json() -> Value {
    telemetry_summary_json_from(&telemetry_path())
}

pub(super) fn pre_session_handler(
    path: &str,
    request: &Request,
) -> Option<fn(Request) -> Result<(), String>> {
    if token_ingest(path, request) {
        Some(respond_ingest)
    } else if path == "/api/ui-telemetry"
        && matches!(request.method(), Method::Post | Method::Options)
    {
        Some(respond_telemetry_beacon)
    } else if path == "/api/grading/ui-telemetry"
        && request.method() == &Method::Get
        && has_valid_ingest_token(request)
    {
        Some(respond_telemetry_summary)
    } else {
        None
    }
}

pub(super) fn respond_telemetry_summary(request: Request) -> Result<(), String> {
    request
        .respond(json_response(200, &telemetry_summary_json()))
        .map_err(|e| e.to_string())
}

pub(super) fn respond_telemetry_beacon(mut request: Request) -> Result<(), String> {
    fn add_hdr<R: std::io::Read>(resp: &mut Response<R>, k: &str, v: &str) {
        if let Ok(h) = Header::from_bytes(k.as_bytes(), v.as_bytes()) {
            resp.add_header(h);
        }
    }
    let origin = header(&request, "Origin").map_or("", str::trim).to_string();
    if origin_allowed_project(&origin).is_none() {
        return request
            .respond(json_response(
                403,
                &json!({"error": "disallowed telemetry origin"}),
            ))
            .map_err(|e| e.to_string());
    }
    if request.method() == &Method::Options {
        let mut resp = Response::empty(204);
        for (k, v) in [
            ("Access-Control-Allow-Origin", origin.as_str()),
            ("Access-Control-Allow-Methods", "POST, OPTIONS"),
            ("Access-Control-Allow-Headers", "Content-Type"),
            ("Access-Control-Max-Age", "86400"),
            ("Vary", "Origin"),
        ] {
            add_hdr(&mut resp, k, v);
        }
        return request.respond(resp).map_err(|e| e.to_string());
    }
    let result = (|| -> Result<(u16, Value), (u16, String)> {
        if super::request_connection_upgrade(&request) {
            return Err((400, format!("{BAD_REQUEST}upgrade cannot carry body")));
        }
        if !allow_telemetry_rate() {
            return Err((429, "ui-telemetry rate limit exceeded".into()));
        }
        if request.body_length().is_some_and(|n| n > MAX_BEACON_BYTES) {
            return Err((413, format!("{BAD_REQUEST}beacon too large")));
        }
        let mut body = Vec::new();
        request
            .as_reader()
            .take(MAX_BEACON_BYTES as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|e| (400, format!("{BAD_REQUEST}read body: {e}")))?;
        let s = ingest_beacon_bytes(&body, &origin, &telemetry_path())?;
        Ok((
            202,
            json!({"ok": true, "project": s.project, "samples": s.samples}),
        ))
    })();
    let (status, value) = match result {
        Ok(p) => p,
        Err((c, m)) => (c, json!({"error": m})),
    };
    let mut resp = json_response(status, &value);
    add_hdr(&mut resp, "Access-Control-Allow-Origin", &origin);
    add_hdr(&mut resp, "Vary", "Origin");
    request.respond(resp).map_err(|e| e.to_string())
}

#[cfg(test)]
#[path = "ui_eval_tests.rs"]
mod tests;
