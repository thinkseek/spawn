//! Cross-project Web & UI evaluation snapshot ingest (`#/grading` panel).
//!
//! Closed anti-inflation ADT per `01-taste/ui-craft.tree.md::12`: L1 verdict is
//! gate-only (never a `0..100` score); score never exceeds its ceiling. One
//! atomic `0600` file capped at 256 KiB; free text is credential-redacted.

use std::fs;
use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use spawn_core::redact::redact;
use tiny_http::Request;

use super::auth_token::constant_time_eq;
use super::{BAD_REQUEST, header, json_response};
use crate::config::{env_value, read_token_file};

const REPORT_PATH_ENV: &str = "SPAWN_UI_EVAL_REPORT_PATH";
const TOKEN_FILE_ENV: &str = "SPAWN_UI_EVAL_TOKEN_FILE";
const MAX_FILE_BYTES: usize = 256 * 1024;

static WRITE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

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

fn redact_value(v: &mut Value) {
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
    fs::metadata(report_path())
        .and_then(|m| m.modified())
        .ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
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

/// Missing, symlinked, oversized or invalid reports read as `None`.
pub(super) fn load_snapshot(path: &Path) -> Option<UiEvalSnapshot> {
    let flags = (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK)
        .bits()
        .cast_signed();
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_FILE_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::with_capacity(MAX_FILE_BYTES);
    file.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_FILE_BYTES {
        return None;
    }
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

/// Write-only ingest token: the shared Graft monitor token (`..._TOKEN_FILE` /
/// inline) or the UI-eval-specific file/inline token; same shape as monitor.
pub(super) fn has_valid_ingest_token(request: &Request) -> bool {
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

pub(super) fn ingest_request(request: &mut Request) -> Result<(u16, Value), (u16, String)> {
    if super::request_connection_upgrade(request) {
        return Err((
            400,
            format!("{BAD_REQUEST}an upgrade request cannot carry an input body"),
        ));
    }
    let too_big = || {
        (
            413,
            format!("{BAD_REQUEST}ui-eval report exceeds {MAX_FILE_BYTES} bytes"),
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

#[cfg(test)]
#[path = "ui_eval_tests.rs"]
mod tests;
